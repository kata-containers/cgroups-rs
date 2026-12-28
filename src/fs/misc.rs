// Copyright (c) 2026 Ant Group
//
// SPDX-License-Identifier: Apache-2.0 or MIT
//

//! This module contains the implementation of the `misc` cgroup subsystem.
//!
//! See the Kernel's documentation for more information about this subsystem, found at:
//!  [Documentation/admin-guide/cgroup-v2.rst](https://docs.kernel.org/admin-guide/cgroup-v2.html#misc)

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

use crate::fs::error::*;
use crate::fs::read_string_from;
use crate::fs::{
    ControllIdentifier, ControllerInternal, Controllers, MiscMaxValue, MiscResources, Resources,
    Subsystem,
};

/// A controller that allows controlling the `misc` subsystem of a Cgroup.
///
/// In essence, using this controller one can limit and track miscellaneous
/// scalar resources that cannot be abstracted like the other cgroup resources
/// (e.g. `sev`, `sev_es`, `tdx`).
///
/// The misc controller is available on both cgroup v1 and v2 (kernel >= 5.13,
/// `CONFIG_CGROUP_MISC`); the interface files are identical on both.
///
/// # Existing cgroups on cgroup v1
///
/// A v1 cgroup created by an older version of this crate may lack a directory
/// in the misc hierarchy. When misc is selected and `misc.maximum` is nonempty,
/// [`Cgroup::apply`] creates the missing directory before writing any limits.
///
/// [`Cgroup::add_task`] and [`Cgroup::add_task_by_tgid`] create the directory
/// before moving any tasks when misc is selected, even when no misc limits
/// are set. This also covers `FsManager` attachments. The selective methods
/// [`Cgroup::add_task_to_subsystems`] and [`Cgroup::add_task_by_tgid_to_subsystems`]
/// do so only if the validated selection includes `Controllers::Misc`.
/// If creation fails, membership in all hierarchies stays unchanged.
///
/// [`Cgroup::apply`]: crate::fs::Cgroup::apply
/// [`Cgroup::add_task`]: crate::fs::Cgroup::add_task
/// [`Cgroup::add_task_by_tgid`]: crate::fs::Cgroup::add_task_by_tgid
/// [`Cgroup::add_task_to_subsystems`]: crate::fs::Cgroup::add_task_to_subsystems
/// [`Cgroup::add_task_by_tgid_to_subsystems`]: crate::fs::Cgroup::add_task_by_tgid_to_subsystems
#[derive(Debug, Clone)]
pub struct MiscController {
    base: PathBuf,
    path: PathBuf,
    v2: bool,
}

impl ControllerInternal for MiscController {
    fn control_type(&self) -> Controllers {
        Controllers::Misc
    }
    fn get_path(&self) -> &PathBuf {
        &self.path
    }
    fn get_path_mut(&mut self) -> &mut PathBuf {
        &mut self.path
    }
    fn get_base(&self) -> &PathBuf {
        &self.base
    }

    fn is_v2(&self) -> bool {
        self.v2
    }

    fn apply(&self, res: &Resources) -> Result<()> {
        // get the resources that apply to this controller
        let res: &MiscResources = &res.misc;
        for (name, val) in &res.maximum {
            self.set_max(name, *val)?;
        }

        Ok(())
    }
}

impl ControllIdentifier for MiscController {
    fn controller_type() -> Controllers {
        Controllers::Misc
    }
}

impl<'a> From<&'a Subsystem> for &'a MiscController {
    fn from(sub: &'a Subsystem) -> &'a MiscController {
        unsafe {
            match sub {
                Subsystem::Misc(c) => c,
                _ => {
                    assert_eq!(1, 0);
                    let v = std::mem::MaybeUninit::uninit();
                    v.assume_init()
                }
            }
        }
    }
}

impl MiscController {
    /// Constructs a new `MiscController` with `root` serving as the root of the control group.
    pub fn new(point: PathBuf, root: PathBuf, v2: bool) -> Self {
        Self {
            base: root,
            path: point,
            v2,
        }
    }

    /// Returns the quantity of each misc resource available on the host,
    /// keyed by resource name.
    ///
    /// Note: `misc.capacity` is only shown in the root cgroup; reading it from
    /// a non-root cgroup fails.
    pub fn capacity(&self) -> Result<HashMap<String, u64>> {
        self.read_flat_keyed("misc.capacity", parse_u64)
    }

    /// Returns the current usage of each misc resource in the cgroup and its
    /// children, keyed by resource name.
    pub fn current(&self) -> Result<HashMap<String, u64>> {
        self.read_flat_keyed("misc.current", parse_u64)
    }

    /// Returns the historical maximum (peak) usage of each misc resource in the
    /// cgroup and its children, keyed by resource name.
    ///
    /// Note: `misc.peak` was added in Linux 6.11; reading it on older kernels fails.
    pub fn peak(&self) -> Result<HashMap<String, u64>> {
        self.read_flat_keyed("misc.peak", parse_u64)
    }

    /// Returns the maximum allowed usage of each misc resource in the cgroup
    /// and its children, keyed by resource name.
    ///
    /// Note: `misc.max` is only shown in non-root cgroups.
    pub fn max(&self) -> Result<HashMap<String, MiscMaxValue>> {
        self.read_flat_keyed("misc.max", parse_misc_max_value)
    }

    /// Sets the maximum allowed usage of a misc resource.
    ///
    /// `resource` is the resource name, and `max` is either a numeric limit or
    /// [`MiscMaxValue::Max`] (no limit). The limit may be set higher than the
    /// resource's capacity.
    ///
    /// Note: `misc.max` only exists in non-root cgroups.
    pub fn set_max(&self, resource: &str, max: MiscMaxValue) -> Result<()> {
        let line = format!("{} {}", resource, max);
        self.open_path("misc.max", true).and_then(|mut file| {
            file.write_all(line.as_ref()).map_err(|e| {
                Error::with_cause(ErrorKind::WriteFailed("misc.max".to_string(), line), e)
            })
        })
    }

    /// Returns the number of times each resource's usage was about to go over
    /// its max boundary. The counts are hierarchical, i.e. they include the
    /// events of all descendant cgroups.
    ///
    /// The map is keyed by event name, which is `<resource>.max`, e.g. `sev.max`.
    ///
    /// Note: `misc.events` was added in Linux 5.16 and is only shown in
    /// non-root cgroups.
    pub fn events(&self) -> Result<HashMap<String, u64>> {
        self.read_flat_keyed("misc.events", parse_u64)
    }

    /// Like [`MiscController::events`], but only counting events local to this
    /// cgroup itself.
    ///
    /// Note: `misc.events.local` was added in Linux 6.11 and is only shown in
    /// non-root cgroups.
    pub fn events_local(&self) -> Result<HashMap<String, u64>> {
        self.read_flat_keyed("misc.events.local", parse_u64)
    }

    fn read_flat_keyed<T>(
        &self,
        file: &str,
        parse: fn(&str) -> Result<T>,
    ) -> Result<HashMap<String, T>> {
        self.open_path(file, false)
            .and_then(read_string_from)
            .and_then(|content| parse_flat_keyed(&content, parse))
    }
}

/// Parses a flat-keyed file, one `<key> <value>` pair per line.
fn parse_flat_keyed<T>(content: &str, parse: fn(&str) -> Result<T>) -> Result<HashMap<String, T>> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next(), fields.next()) {
            (None, _, _) => {}
            (Some(key), Some(value), None) => {
                map.insert(key.to_string(), parse(value)?);
            }
            _ => return Err(Error::new(ErrorKind::ParseError)),
        }
    }
    Ok(map)
}

fn parse_u64(s: &str) -> Result<u64> {
    s.parse()
        .map_err(|e| Error::with_cause(ErrorKind::ParseError, e))
}

fn parse_misc_max_value(s: &str) -> Result<MiscMaxValue> {
    if s == "max" {
        Ok(MiscMaxValue::Max)
    } else {
        parse_u64(s).map(MiscMaxValue::Value)
    }
}
