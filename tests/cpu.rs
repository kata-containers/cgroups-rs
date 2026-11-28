// Copyright (c) 2020 And Group
//
// SPDX-License-Identifier: Apache-2.0 or MIT
//

//! Simple unit tests about the CPU control groups system.
use cgroups_rs::fs::cpu::CpuController;
use cgroups_rs::fs::{Cgroup, Controller};
use std::time::Duration;

#[test]
fn test_cfs_quota_and_periods() {
    let h = cgroups_rs::fs::hierarchies::auto();
    let cg = Cgroup::new(h, String::from("test_cfs_quota_and_periods")).unwrap();

    let cpu_controller: &CpuController = cg.controller_of().unwrap();

    let current_quota = cpu_controller.cfs_quota().unwrap();
    let current_peroid = cpu_controller.cfs_period().unwrap();

    // verify default value
    // The default is “max 100000”.
    assert_eq!(-1, current_quota);
    assert_eq!(100000, current_peroid);

    // case 1 set quota
    let _ = cpu_controller.set_cfs_quota(2000);

    let current_quota = cpu_controller.cfs_quota().unwrap();
    let current_peroid = cpu_controller.cfs_period().unwrap();
    assert_eq!(2000, current_quota);
    assert_eq!(100000, current_peroid);

    // case 2 set period
    cpu_controller.set_cfs_period(1000000).unwrap();
    let current_quota = cpu_controller.cfs_quota().unwrap();
    let current_peroid = cpu_controller.cfs_period().unwrap();
    assert_eq!(2000, current_quota);
    assert_eq!(1000000, current_peroid);

    // case 3 set both quota and period
    cpu_controller
        .set_cfs_quota_and_period(Some(5000), Some(100000))
        .unwrap();

    let current_quota = cpu_controller.cfs_quota().unwrap();
    let current_peroid = cpu_controller.cfs_period().unwrap();
    assert_eq!(5000, current_quota);
    assert_eq!(100000, current_peroid);

    // case 4 set both quota and period, set quota to -1
    cpu_controller
        .set_cfs_quota_and_period(Some(-1), None)
        .unwrap();

    let current_quota = cpu_controller.cfs_quota().unwrap();
    let current_peroid = cpu_controller.cfs_period().unwrap();
    assert_eq!(-1, current_quota);
    assert_eq!(100000, current_peroid);

    cg.delete().unwrap();
}

#[test]
fn test_cpu_stat() {
    let h = cgroups_rs::fs::hierarchies::auto();
    let v2 = h.v2();
    let cg = Cgroup::new(h, String::from("test_cpu_stat")).unwrap();
    {
        let cpu_controller: &CpuController = cg.controller_of().unwrap();
        let stat = cpu_controller.cpu_stat().unwrap();
        // Only v2 has usage times in cpu.stat. The bandwidth statistics are
        // always there on v1, where cpu.stat exists only with bandwidth
        // control, and on v2 when the cpu controller is enabled, which shows
        // as a cpu.max file.
        assert_eq!(stat.usage.is_some(), v2);
        let bandwidth = !v2 || cpu_controller.path().join("cpu.max").exists();
        if bandwidth {
            assert_eq!(stat.nr_periods, Some(0));
            assert_eq!(stat.nr_throttled, Some(0));
            assert_eq!(stat.throttled, Some(Duration::ZERO));
        } else {
            assert_eq!(stat.nr_periods, None);
            assert_eq!(stat.throttled, None);
        }
    }

    cg.delete().unwrap();
}
