// Copyright (c) 2018 Levente Kurusa
// Copyright (c) 2020 And Group
//
// SPDX-License-Identifier: Apache-2.0 or MIT
//

//! Integration test about setting resources using `apply()`
use std::collections::HashMap;

use cgroups_rs::fs::misc::MiscController;
use cgroups_rs::fs::pid::PidController;
use cgroups_rs::fs::{Cgroup, MaxValue, MiscMaxValue, MiscResources, PidResources, Resources};

#[test]
fn pid_resources() {
    let h = cgroups_rs::fs::hierarchies::auto();
    let cg = Cgroup::new(h, String::from("pid_resources")).unwrap();
    {
        let res = Resources {
            pid: PidResources {
                maximum_number_of_processes: Some(MaxValue::Value(512)),
            },
            ..Default::default()
        };
        cg.apply(&res).unwrap();

        // verify
        let pidcontroller: &PidController = cg.controller_of().unwrap();
        let pid_max = pidcontroller.get_pid_max();
        assert!(pid_max.is_ok());
        assert_eq!(pid_max.unwrap(), MaxValue::Value(512));
    }
    cg.delete().unwrap();
}

/// Returns a misc resource with a nonzero capacity on this host, or `None`
/// when there is no misc controller or no such resource. The kernel rejects
/// limits on resources whose capacity is zero.
fn misc_resource_with_capacity() -> Option<String> {
    let root = cgroups_rs::fs::hierarchies::auto().root_control_group();
    let misc: &MiscController = root.controller_of()?;
    misc.capacity()
        .ok()?
        .into_iter()
        .filter(|(_, capacity)| *capacity > 0)
        .map(|(name, _)| name)
        .min()
}

#[test]
fn misc_resources() {
    let res_name = match misc_resource_with_capacity() {
        Some(name) => name,
        None => return,
    };

    let h = cgroups_rs::fs::hierarchies::auto();
    let cg = Cgroup::new(h, String::from("misc_resources")).unwrap();
    {
        let misc: &MiscController = cg.controller_of().unwrap();

        for max in [MiscMaxValue::Value(1), MiscMaxValue::Max].iter() {
            let mut maximum = HashMap::new();
            maximum.insert(res_name.clone(), *max);
            let res = Resources {
                misc: MiscResources { maximum },
                ..Default::default()
            };
            cg.apply(&res).unwrap();

            // verify
            assert_eq!(misc.max().unwrap().get(&res_name), Some(max));
        }
    }
    cg.delete().unwrap();
}
