// Copyright (c) 2018 Levente Kurusa
// Copyright (c) 2020 Ant Group
//
// SPDX-License-Identifier: Apache-2.0 or MIT
//

//! This module handles cgroup operations. Start here!

use crate::fs::error::ErrorKind::*;
use crate::fs::error::*;

use crate::fs::hierarchies::V1;
use crate::fs::misc::MiscController;
use crate::fs::{
    CgroupPid, ControllIdentifier, Controller, Controllers, Hierarchy, Resources, Subsystem,
};

use std::collections::HashMap;
use std::convert::From;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const CGROUP_MODE_DOMAIN: &str = "domain";
pub const CGROUP_MODE_DOMAIN_THREADED: &str = "domain threaded";
pub const CGROUP_MODE_DOMAIN_INVALID: &str = "domain invalid";
pub const CGROUP_MODE_THREADED: &str = "threaded";

/// A control group is the central structure to this crate.
///
///
/// # What are control groups?
///
/// Lifting over from the Linux kernel sources:
///
/// > Control Groups provide a mechanism for aggregating/partitioning sets of
/// > tasks, and all their future children, into hierarchical groups with
/// > specialized behaviour.
///
/// This crate is an attempt at providing a Rust-native way of managing these cgroups.
#[derive(Debug)]
pub struct Cgroup {
    /// The list of subsystems that control this cgroup
    subsystems: Vec<Subsystem>,

    /// The hierarchy.
    hier: Box<dyn Hierarchy>,
    path: String,

    /// List of controllers specifically enabled in the control group.
    specified_controllers: Option<Vec<String>>,
}

impl Clone for Cgroup {
    fn clone(&self) -> Self {
        Cgroup {
            subsystems: self.subsystems.clone(),
            hier: crate::fs::hierarchies::auto(),
            path: self.path.clone(),
            specified_controllers: None,
        }
    }
}

impl Default for Cgroup {
    fn default() -> Self {
        Cgroup {
            subsystems: Vec::new(),
            hier: crate::fs::hierarchies::auto(),
            path: "".to_string(),
            specified_controllers: None,
        }
    }
}

impl Cgroup {
    pub fn v2(&self) -> bool {
        self.hier.v2()
    }

    /// Return the path the cgroup is located at.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Create this control group.
    pub fn create(&self) -> Result<()> {
        if self.hier.v2() {
            create_v2_cgroup(self.hier.root(), &self.path, &self.specified_controllers)
        } else {
            self.subsystems
                .iter()
                .try_for_each(|subsystem| subsystem.to_controller().create())?;
            Ok(())
        }
    }

    /// Create a new control group in the hierarchy `hier`, with name `path`.
    ///
    /// Returns a handle to the control group that can be used to manipulate it.
    pub fn new<P: AsRef<Path>>(hier: Box<dyn Hierarchy>, path: P) -> Result<Cgroup> {
        let cg = Cgroup::load(hier, path);
        cg.create()?;
        Ok(cg)
    }

    /// Create a new control group in the hierarchy `hier`, with name `path`.
    ///
    /// Returns a handle to the control group that can be used to manipulate it.
    pub fn new_with_specified_controllers<P: AsRef<Path>>(
        hier: Box<dyn Hierarchy>,
        path: P,
        specified_controllers: Option<Vec<String>>,
    ) -> Result<Cgroup> {
        let cg = if let Some(sc) = specified_controllers {
            Cgroup::load_with_specified_controllers(hier, path, sc)
        } else {
            Cgroup::load(hier, path)
        };
        cg.create()?;
        Ok(cg)
    }

    /// Create a new control group in the hierarchy `hier`, with name `path` and `relative_paths`
    ///
    /// Returns a handle to the control group that can be used to manipulate it.
    ///
    /// Note that this method is only meaningful for cgroup v1, call it is equivalent to call `new` in the v2 mode.
    pub fn new_with_relative_paths<P: AsRef<Path>>(
        hier: Box<dyn Hierarchy>,
        path: P,
        relative_paths: HashMap<String, String>,
    ) -> Result<Cgroup> {
        let cg = Cgroup::load_with_relative_paths(hier, path, relative_paths);
        cg.create()?;
        Ok(cg)
    }

    /// Create a handle for a control group in the hierarchy `hier`, with name `path`.
    ///
    /// Returns a handle to the control group (that possibly does not exist until `create()` has
    /// been called on the cgroup.
    pub fn load<P: AsRef<Path>>(hier: Box<dyn Hierarchy>, path: P) -> Cgroup {
        let path = path.as_ref();
        let mut subsystems = hier.subsystems();
        if path.as_os_str() != "" {
            subsystems = subsystems
                .into_iter()
                .map(|x| x.enter(path))
                .collect::<Vec<_>>();
        }

        Cgroup {
            path: path.to_str().unwrap().to_string(),
            subsystems,
            hier,
            specified_controllers: None,
        }
    }

    /// Create a handle for a specified control group in the hierarchy `hier`, with name `path`.
    ///
    /// Returns a handle to the control group (that possibly does not exist until `create()` has
    /// been called on the cgroup.
    pub fn load_with_specified_controllers<P: AsRef<Path>>(
        hier: Box<dyn Hierarchy>,
        path: P,
        specified_controllers: Vec<String>,
    ) -> Cgroup {
        let path = path.as_ref();
        let mut subsystems = hier.subsystems();
        if path.as_os_str() != "" {
            subsystems = subsystems
                .into_iter()
                .filter(|x| specified_controllers.contains(&x.controller_name()))
                .map(|x| x.enter(path))
                .collect::<Vec<_>>();
        }

        Cgroup {
            path: path.to_str().unwrap().to_string(),
            subsystems,
            hier,
            specified_controllers: Some(specified_controllers),
        }
    }

    /// Create a handle for a control group in the hierarchy `hier`, with name `path` and `relative_paths`
    ///
    /// Returns a handle to the control group (that possibly does not exist until `create()` has
    /// been called on the cgroup.
    ///
    /// Note that this method is only meaningful for cgroup v1, call it is equivalent to call `load` in the v2 mode
    pub fn load_with_relative_paths<P: AsRef<Path>>(
        hier: Box<dyn Hierarchy>,
        path: P,
        relative_paths: HashMap<String, String>,
    ) -> Cgroup {
        // relative_paths only valid for cgroup v1
        if hier.v2() {
            return Self::load(hier, path);
        }

        let path = path.as_ref();
        let mut subsystems = hier.subsystems();
        if path.as_os_str() != "" {
            subsystems = subsystems
                .into_iter()
                .map(|x| {
                    let cn = x.controller_name();
                    if relative_paths.contains_key(&cn) {
                        let rp = relative_paths.get(&cn).unwrap();
                        let valid_path = rp.trim_start_matches('/').to_string();
                        let mut p = PathBuf::from(valid_path);
                        p.push(path);
                        x.enter(p.as_ref())
                    } else {
                        x.enter(path)
                    }
                })
                .collect::<Vec<_>>();
        }

        Cgroup {
            subsystems,
            hier,
            path: path.to_str().unwrap().to_string(),
            specified_controllers: None,
        }
    }

    /// The list of subsystems that this control group supports.
    pub fn subsystems(&self) -> &Vec<Subsystem> {
        &self.subsystems
    }

    /// Deletes the control group.
    ///
    /// Note that this function makes no effort in cleaning up the descendant and the underlying
    /// system call will fail if there are any descendants. Thus, one should check whether it was
    /// actually removed, and remove the descendants first if not. In the future, this behavior
    /// will change.
    pub fn delete(&self) -> Result<()> {
        if self.v2() {
            if !self.path.is_empty() {
                let mut p = self.hier.root();
                p.push(self.path.clone());
                return fs::remove_dir(p).map_err(|e| Error::with_cause(RemoveFailed, e));
            }
            return Ok(());
        }

        self.subsystems.iter().try_for_each(|sub| match sub {
            Subsystem::Pid(pidc) => pidc.delete(),
            Subsystem::Mem(c) => c.delete(),
            Subsystem::CpuSet(c) => c.delete(),
            Subsystem::CpuAcct(c) => c.delete(),
            Subsystem::Cpu(c) => c.delete(),
            Subsystem::Devices(c) => c.delete(),
            Subsystem::Freezer(c) => c.delete(),
            Subsystem::NetCls(c) => c.delete(),
            Subsystem::BlkIo(c) => c.delete(),
            Subsystem::PerfEvent(c) => c.delete(),
            Subsystem::NetPrio(c) => c.delete(),
            Subsystem::HugeTlb(c) => c.delete(),
            Subsystem::Rdma(c) => c.delete(),
            Subsystem::Misc(c) => c.delete(),
            Subsystem::Systemd(c) => c.delete(),
        })
    }

    /// Apply a set of resource limits to the control group.
    pub fn apply(&self, res: &Resources) -> Result<()> {
        if !res.misc.maximum.is_empty() && !self.v2() {
            self.ensure_v1_misc_dir()?;
        }
        self.subsystems
            .iter()
            .try_fold((), |_, e| e.to_controller().apply(res))
    }

    /// Retrieve a container based on type inference.
    ///
    /// ## Example:
    ///
    /// ```text
    /// let pids: &PidController = control_group.controller_of()
    ///                             .expect("No pids controller attached!");
    /// let cpu: &CpuController = control_group.controller_of()
    ///                             .expect("No cpu controller attached!");
    /// ```
    pub fn controller_of<'a, T>(&'a self) -> Option<&'a T>
    where
        &'a T: From<&'a Subsystem>,
        T: Controller + ControllIdentifier,
    {
        for i in &self.subsystems {
            if i.to_controller().control_type() == T::controller_type() {
                // N.B.:
                // https://play.rust-lang.org/?gist=978b2846bacebdaa00be62374f4f4334&version=stable&mode=debug&edition=2015
                return Some(i.into());
            }
        }
        None
    }

    /// Removes tasks from the control group by thread group id.
    ///
    /// Note that this means that the task will be moved back to the root control group in the
    /// hierarchy and any rules applied to that control group will _still_ apply to the proc.
    pub fn remove_task_by_tgid(&self, tgid: CgroupPid) -> Result<()> {
        self.hier.root_control_group().add_task_by_tgid(tgid)
    }

    /// Removes a task from the control group.
    ///
    /// Note that this means that the task will be moved back to the root control group in the
    /// hierarchy and any rules applied to that control group will _still_ apply to the task.
    pub fn remove_task(&self, tid: CgroupPid) -> Result<()> {
        self.hier.root_control_group().add_task(tid)
    }

    /// Moves tasks to the parent control group by thread group id.
    pub fn move_task_to_parent_by_tgid(&self, tgid: CgroupPid) -> Result<()> {
        self.hier
            .parent_control_group(&self.path)
            .add_task_by_tgid(tgid)
    }

    /// Moves a task to the parent control group.
    pub fn move_task_to_parent(&self, tid: CgroupPid) -> Result<()> {
        self.hier.parent_control_group(&self.path).add_task(tid)
    }

    /// Return a handle to the parent control group in the hierarchy.
    pub fn parent_control_group(&self) -> Cgroup {
        self.hier.parent_control_group(&self.path)
    }

    /// Kill every process in the control group. Only supported for v2 cgroups and on
    /// kernels 5.14+. This will fail with InvalidOperation if the 'cgroup.kill' file does
    /// not exist.
    pub fn kill(&self) -> Result<()> {
        if !self.v2() {
            return Err(Error::new(CgroupVersion));
        }

        let val = "1";
        let file_name = "cgroup.kill";
        let p = self.hier.root().join(self.path.clone()).join(file_name);

        // If cgroup.kill doesn't exist they're not on 5.14+ so lets
        // surface some error the caller can check against.
        if !p.exists() {
            return Err(Error::new(InvalidOperation));
        }

        fs::write(p, val)
            .map_err(|e| Error::with_cause(WriteFailed(file_name.to_string(), val.to_string()), e))
    }

    // Older v1 cgroups can predate misc support. Repair only that hierarchy
    // before writing limits or moving tasks, since earlier writes aren't rolled back.
    fn ensure_v1_misc_dir(&self) -> Result<()> {
        if let Some(misc) = self.controller_of::<MiscController>() {
            if !misc.path().is_dir() && self.exists() {
                misc.create()?;
            }
        }
        Ok(())
    }

    /// Attach a task to the control group.
    pub fn add_task(&self, tid: CgroupPid) -> Result<()> {
        if self.v2() {
            let subsystems = self.subsystems();
            if !subsystems.is_empty() {
                let c = subsystems[0].to_controller();
                let cgroup_type = self.get_cgroup_type()?;
                // In cgroup v2, writing to the cgroup.threads file is only supported in thread mode.
                if cgroup_type == *CGROUP_MODE_DOMAIN_THREADED
                    || cgroup_type == *CGROUP_MODE_THREADED
                {
                    // It is used to move the threads of a process into a cgroup in thread mode.
                    c.add_task(&tid)
                } else {
                    // When the cgroup type is domain or domain invalid,
                    // cgroup.threads cannot be written.
                    Err(Error::new(CgroupMode))
                }
            } else {
                Err(Error::new(SubsystemsEmpty))
            }
        } else {
            self.ensure_v1_misc_dir()?;
            self.subsystems()
                .iter()
                .try_for_each(|sub| sub.to_controller().add_task(&tid))
        }
    }

    /// Attach tasks to the control group by thread group id.
    pub fn add_task_by_tgid(&self, tgid: CgroupPid) -> Result<()> {
        if self.v2() {
            let subsystems = self.subsystems();
            if !subsystems.is_empty() {
                let c = subsystems[0].to_controller();
                // It is used to move a thread of the process to a cgroup,
                // and other threads of the process will also move together.
                c.add_task_by_tgid(&tgid)
            } else {
                Err(Error::new(SubsystemsEmpty))
            }
        } else {
            self.ensure_v1_misc_dir()?;
            self.subsystems()
                .iter()
                .try_for_each(|sub| sub.to_controller().add_task_by_tgid(&tgid))
        }
    }

    /// Validate the requested controllers, then prepare the misc directory if selected.
    ///
    /// This is only supported on cgroup v1.
    ///
    /// Returns [`ErrorKind::CgroupVersion`] on a cgroup v2 unified hierarchy,
    /// [`ErrorKind::SubsystemsEmpty`] if `subsystems` is empty, and
    /// [`ErrorKind::SpecifiedControllers`] if any requested controller is not attached to this
    /// control group. Duplicate entries in `subsystems` are deduplicated.
    fn prepare_attachment_targets(&self, subsystems: &[Controllers]) -> Result<Vec<&Subsystem>> {
        if self.v2() {
            return Err(Error::new(CgroupVersion));
        }
        if subsystems.is_empty() {
            return Err(Error::new(SubsystemsEmpty));
        }
        let targets: Vec<&Subsystem> = self
            .subsystems()
            .iter()
            .filter(|s| subsystems.contains(&s.to_controller().control_type()))
            .collect();
        for requested in subsystems {
            if !targets
                .iter()
                .any(|s| s.to_controller().control_type() == *requested)
            {
                return Err(Error::new(SpecifiedControllers));
            }
        }
        if subsystems.contains(&Controllers::Misc) {
            self.ensure_v1_misc_dir()?;
        }
        Ok(targets)
    }

    /// Attach a task to a subset of subsystems in the control group.
    ///
    /// This is only supported on cgroup v1. In cgroup v1 a task belongs to exactly one control
    /// group per hierarchy, and several controllers can be mounted on the same hierarchy (for
    /// example `cpu,cpuacct`). Attaching the task to one controller of such a hierarchy also
    /// moves it for every other controller mounted there, even if those controllers are not
    /// listed in `subsystems`.
    ///
    /// Returns [`ErrorKind::CgroupVersion`] on a cgroup v2 unified hierarchy,
    /// [`ErrorKind::SubsystemsEmpty`] if `subsystems` is empty, and
    /// [`ErrorKind::SpecifiedControllers`] if any requested controller is not attached to this
    /// control group. These checks run before any write, so a call that fails them attaches
    /// nothing. Duplicate entries in `subsystems` are deduplicated.
    ///
    /// After validation, selecting `Controllers::Misc` creates a missing misc directory for
    /// an existing cgroup. If creation fails, no memberships change.
    ///
    /// The selected subsystems are then written one at a time. If a write fails, its error
    /// (such as [`ErrorKind::WriteFailed`]) is returned and the earlier writes are not rolled
    /// back, so the task can be left attached to only part of the selection.
    pub fn add_task_to_subsystems(&self, tid: CgroupPid, subsystems: &[Controllers]) -> Result<()> {
        self.prepare_attachment_targets(subsystems)?
            .iter()
            .try_for_each(|sub| sub.to_controller().add_task(&tid))
    }

    /// Attach tasks to a subset of subsystems in the control group by thread group id.
    ///
    /// This is only supported on cgroup v1. In cgroup v1 a process belongs to exactly one
    /// control group per hierarchy, and several controllers can be mounted on the same
    /// hierarchy (for example `cpu,cpuacct`). Attaching the process to one controller of such a
    /// hierarchy also moves it for every other controller mounted there, even if those
    /// controllers are not listed in `subsystems`.
    ///
    /// Returns [`ErrorKind::CgroupVersion`] on a cgroup v2 unified hierarchy,
    /// [`ErrorKind::SubsystemsEmpty`] if `subsystems` is empty, and
    /// [`ErrorKind::SpecifiedControllers`] if any requested controller is not attached to this
    /// control group. These checks run before any write, so a call that fails them attaches
    /// nothing. Duplicate entries in `subsystems` are deduplicated.
    ///
    /// After validation, selecting `Controllers::Misc` creates a missing misc directory for
    /// an existing cgroup. If creation fails, no memberships change.
    ///
    /// The selected subsystems are then written one at a time. If a write fails, its error
    /// (such as [`ErrorKind::WriteFailed`]) is returned and the earlier writes are not rolled
    /// back, so the process can be left attached to only part of the selection.
    pub fn add_task_by_tgid_to_subsystems(
        &self,
        tgid: CgroupPid,
        subsystems: &[Controllers],
    ) -> Result<()> {
        self.prepare_attachment_targets(subsystems)?
            .iter()
            .try_for_each(|sub| sub.to_controller().add_task_by_tgid(&tgid))
    }

    /// set cgroup.type
    pub fn set_cgroup_type(&self, cgroup_type: &str) -> Result<()> {
        if self.v2() {
            let subsystems = self.subsystems();
            if !subsystems.is_empty() {
                let c = subsystems[0].to_controller();
                c.set_cgroup_type(cgroup_type)
            } else {
                Err(Error::new(SubsystemsEmpty))
            }
        } else {
            Err(Error::new(CgroupVersion))
        }
    }

    /// get cgroup.type
    pub fn get_cgroup_type(&self) -> Result<String> {
        if self.v2() {
            let subsystems = self.subsystems();
            if !subsystems.is_empty() {
                let c = subsystems[0].to_controller();
                let cgroup_type = c.get_cgroup_type()?;
                Ok(cgroup_type)
            } else {
                Err(Error::new(SubsystemsEmpty))
            }
        } else {
            Err(Error::new(CgroupVersion))
        }
    }

    /// Set notify_on_release to the control group.
    pub fn set_notify_on_release(&self, enable: bool) -> Result<()> {
        self.subsystems()
            .iter()
            .try_for_each(|sub| sub.to_controller().set_notify_on_release(enable))
    }

    /// Set release_agent
    pub fn set_release_agent(&self, path: &str) -> Result<()> {
        self.hier
            .root_control_group()
            .subsystems()
            .iter()
            .try_for_each(|sub| sub.to_controller().set_release_agent(path))
    }

    /// Returns an Iterator that can be used to iterate over the procs that are currently in the
    /// control group.
    pub fn procs(&self) -> Vec<CgroupPid> {
        // Collect the procs from all subsystems
        let mut v = if self.v2() {
            let subsystems = self.subsystems();
            if !subsystems.is_empty() {
                let c = subsystems[0].to_controller();
                c.procs()
            } else {
                vec![]
            }
        } else {
            self.subsystems()
                .iter()
                .map(|x| x.to_controller().procs())
                .fold(vec![], |mut acc, mut x| {
                    acc.append(&mut x);
                    acc
                })
        };

        v.sort();
        v.dedup();
        v
    }

    /// Returns an Iterator that can be used to iterate over the tasks that are currently in the
    /// control group.
    pub fn tasks(&self) -> Vec<CgroupPid> {
        // Collect the tasks from all subsystems
        let mut v = if self.v2() {
            let subsystems = self.subsystems();
            if !subsystems.is_empty() {
                let c = subsystems[0].to_controller();
                c.tasks()
            } else {
                vec![]
            }
        } else {
            self.subsystems()
                .iter()
                .map(|x| x.to_controller().tasks())
                .fold(vec![], |mut acc, mut x| {
                    acc.append(&mut x);
                    acc
                })
        };

        v.sort();
        v.dedup();
        v
    }

    /// Checks if the cgroup exists.
    ///
    /// Returns true if at least one subsystem exists.
    pub fn exists(&self) -> bool {
        self.subsystems().iter().any(|e| e.to_controller().exists())
    }
}

pub const UNIFIED_MOUNTPOINT: &str = "/sys/fs/cgroup";

fn enable_controllers(controllers: &[String], path: &Path) {
    let f = path.join("cgroup.subtree_control");
    for c in controllers {
        let body = format!("+{}", c);
        let _rest = fs::write(f.as_path(), body.as_bytes());
    }
}

fn supported_controllers() -> Vec<String> {
    let p = format!("{}/{}", UNIFIED_MOUNTPOINT, "cgroup.controllers");
    let ret = fs::read_to_string(p.as_str());
    ret.unwrap_or_default()
        .split(' ')
        .map(|x| x.trim().to_string())
        .collect::<Vec<String>>()
}

fn create_v2_cgroup(
    root: PathBuf,
    path: &str,
    specified_controllers: &Option<Vec<String>>,
) -> Result<()> {
    // controler list ["memory", "cpu"]
    let controllers = if let Some(s_controllers) = specified_controllers.clone() {
        if verify_supported_controllers(s_controllers.as_ref()) {
            s_controllers
        } else {
            return Err(Error::new(ErrorKind::SpecifiedControllers));
        }
    } else {
        supported_controllers()
    };

    let mut fp = root;

    // enable for root
    enable_controllers(&controllers, &fp);

    // path: "a/b/c"
    let elements = path.split('/').collect::<Vec<&str>>();
    let last_index = elements.len() - 1;
    // Build up the directory hierarchy element by element, enabling the controllers for all
    // parents along the way.
    for (i, ele) in elements.iter().enumerate() {
        // ROOT/a
        fp.push(ele);
        // create dir if necessary
        if let Err(e) = std::fs::create_dir_all(fp.clone()) {
            return Err(Error::with_cause(ErrorKind::FsError, e));
        }

        if i < last_index {
            // enable controllers for subtree
            enable_controllers(&controllers, &fp);
        }
    }

    Ok(())
}

pub fn verify_supported_controllers(controllers: &[String]) -> bool {
    let sc = supported_controllers();
    for controller in controllers.iter() {
        if !sc.contains(controller) {
            return false;
        }
    }
    true
}

pub fn get_cgroups_relative_paths() -> Result<HashMap<String, String>> {
    let path = "/proc/self/cgroup".to_string();
    get_cgroups_relative_paths_by_path(path)
}

pub fn get_cgroups_relative_paths_by_pid(pid: u32) -> Result<HashMap<String, String>> {
    let path = format!("/proc/{}/cgroup", pid);
    get_cgroups_relative_paths_by_path(path)
}

/// Returns the cgroup v2 path of process `pid`, relative to the root of the
/// caller's cgroup namespace. A process in
/// `/sys/fs/cgroup/system.slice/foo.service` gives `system.slice/foo.service`,
/// and one in the root cgroup an empty path.
///
/// In unified mode this is the path [`Cgroup::load`] takes, as long as the
/// hierarchy at `/sys/fs/cgroup` is mounted at the namespace root, as a
/// cgroup2 mount made inside the namespace is. A mount of a subtree, such as
/// a bind mount of one cgroup's directory, has a different root, and nothing
/// here can tell. On a hybrid host the unified hierarchy is mounted elsewhere
/// (usually `/sys/fs/cgroup/unified`), so the path is relative to that mount
/// and doesn't fit this crate's hierarchies.
///
/// Fails with [`ErrorKind::InvalidPath`] when the kernel reports a path that
/// can't be used: a cgroup outside the caller's cgroup namespace shows as
/// `/../<path>`, one that has been removed has a ` (deleted)` suffix, and a
/// name may not be valid UTF-8. A live cgroup whose name ends in
/// ` (deleted)` reads the same as a removed one, so it is rejected too.
/// Fails with [`ErrorKind::CgroupVersion`] when the process is in no v2
/// cgroup, as on a host with cgroup v1 only.
pub fn get_cgroup_v2_path_by_pid(pid: u32) -> Result<PathBuf> {
    let path = format!("/proc/{}/cgroup", pid);
    let content = fs::read(&path).map_err(|e| Error::with_cause(ReadFailed(path), e))?;
    parse_cgroup_v2_path(&content)
}

/// Parses the cgroup v2 path out of `/proc/<pid>/cgroup` contents: the
/// `<path>` of its `0::<path>` line.
fn parse_cgroup_v2_path(content: &[u8]) -> Result<PathBuf> {
    let invalid = |path: &[u8]| {
        Error::with_cause(
            InvalidPath,
            Error::from_string(format!(
                "cgroup v2 path {:?}",
                String::from_utf8_lossy(path)
            )),
        )
    };
    // One line per hierarchy: the kernel rejects cgroup names with a `\n`,
    // so that this file stays parsable. Not `lines()`, which also strips a
    // `\r` that ends a cgroup name.
    let path = content
        .split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"0::"))
        .ok_or_else(|| Error::new(CgroupVersion))?;
    let path_str = std::str::from_utf8(path).map_err(|_| invalid(path))?;
    let valid = path_str.starts_with('/')
        && !path_str.ends_with(" (deleted)")
        && Path::new(path_str)
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    if !valid {
        return Err(invalid(path));
    }
    Ok(PathBuf::from(path_str.trim_start_matches('/')))
}

fn get_cgroup_destination(mut mount_root: String, pidpath: String) -> String {
    if mount_root == "/" {
        mount_root = String::from("");
    }
    pidpath.trim_start_matches(&mount_root).to_string()
}

pub fn existing_path(paths: HashMap<String, String>) -> Result<HashMap<String, String>> {
    let mount_roots_v1 = V1::new();
    let mut mount_roots_subsystems_map = HashMap::new();

    for s in mount_roots_v1.subsystems().iter() {
        let controller_name = s.controller_name();
        let path_from_cgroup = paths
            .get(&controller_name)
            .ok_or(Error::new(Common(format!(
                "controller {} found in mountinfo, but not found in cgroup.",
                controller_name
            ))))?;
        let path_from_mountinfo = s.to_controller().base().to_string_lossy().to_string();

        let des_path = get_cgroup_destination(path_from_mountinfo, path_from_cgroup.to_owned());
        mount_roots_subsystems_map.insert(controller_name, des_path);
    }
    Ok(mount_roots_subsystems_map)
}

fn get_cgroups_relative_paths_by_path(path: String) -> Result<HashMap<String, String>> {
    let mut m = HashMap::new();
    let content =
        fs::read_to_string(path.clone()).map_err(|e| Error::with_cause(ReadFailed(path), e))?;
    // cgroup path may have ":" , likes
    // "2:cpu,cpuacct:/system.slice/containerd.service/test.slice:cri-containerd:96b37a2edf84351487f42039e137427f1812f678850675fac214caf597ee5e4a"
    for line in content.lines() {
        if let Some((first_value_part, remaining_path)) =
            line.split_once(':').unwrap_or_default().1.split_once(':')
        {
            let keys: Vec<&str> = first_value_part.split(',').collect();
            keys.iter().for_each(|key| {
                m.insert(key.to_string(), remaining_path.to_string());
            });
        }
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cgroup_v2_path() {
        let path = |content: &str| parse_cgroup_v2_path(content.as_bytes()).unwrap();
        let err = |content: &str| parse_cgroup_v2_path(content.as_bytes()).unwrap_err();

        assert_eq!(
            path("0::/system.slice/foo.service\n"),
            PathBuf::from("system.slice/foo.service")
        );
        // The root cgroup.
        assert_eq!(path("0::/\n"), PathBuf::new());
        // Hybrid mode: v1 lines come first, and may contain colons.
        assert_eq!(
            path("4:memory:/k.slice:cri-containerd:8\n0::/k.slice:cri-containerd:8\n"),
            PathBuf::from("k.slice:cri-containerd:8")
        );
        // cgroup v1 only.
        assert_eq!(err("4:memory:/foo\n").kind(), &CgroupVersion);
        assert_eq!(err("").kind(), &CgroupVersion);
        // Not absolute.
        assert_eq!(err("0::foo\n").kind(), &InvalidPath);
        assert_eq!(err("0::\n").kind(), &InvalidPath);
        // Outside the reader's cgroup namespace, as the kernel shows it.
        assert_eq!(err("0::/../foo\n").kind(), &InvalidPath);
        assert_eq!(err("0::/a/../../foo\n").kind(), &InvalidPath);
        // Removed.
        assert_eq!(err("0::/foo (deleted)\n").kind(), &InvalidPath);
        // A cgroup name may end in a carriage return.
        assert_eq!(path("0::/foo\r\n"), PathBuf::from("foo\r"));
        // Not UTF-8, which a path for Cgroup::load must be.
        assert_eq!(
            parse_cgroup_v2_path(b"0::/caf\xe9\n").unwrap_err().kind(),
            &InvalidPath
        );
    }

    #[test]
    fn test_get_cgroup_v2_path_by_pid() {
        if !crate::fs::hierarchies::is_cgroup2_unified_mode() {
            eprintln!("skipping: not in cgroup v2 unified mode");
            return;
        }
        let mountpoint = crate::fs::hierarchies::UNIFIED_MOUNTPOINT;
        // The result can only be checked through the mount when the mount is
        // of the namespace root, not of a subtree: the root field of its
        // mountinfo line, as the kernel shows it to this process, is "/". The
        // last line for the mount point is the mount that is visible there.
        let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let visible = mountinfo
            .lines()
            .rev()
            .find(|line| line.split(' ').nth(4) == Some(mountpoint));
        let at_root = visible.is_some_and(|line| {
            line.split(' ').nth(3) == Some("/") && line.contains(" - cgroup2 ")
        });
        if !at_root {
            eprintln!(
                "skipping: {} is not cgroup2 at the namespace root",
                mountpoint
            );
            return;
        }
        // Moved out of its cgroup namespace, this process is in a cgroup that
        // can't be reached, which the function rightly rejects.
        let content = fs::read_to_string("/proc/self/cgroup").unwrap();
        if content
            .split('\n')
            .any(|line| line == "0::/.." || line.starts_with("0::/../"))
        {
            eprintln!("skipping: this process is outside its cgroup namespace");
            return;
        }
        let path = get_cgroup_v2_path_by_pid(std::process::id()).unwrap();
        let dir = Path::new(mountpoint).join(path);
        assert!(dir.join("cgroup.procs").exists(), "{}", dir.display());
    }
}
