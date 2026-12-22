// Copyright (c) 2020 And Group
//
// SPDX-License-Identifier: Apache-2.0 or MIT
//

//! Simple unit tests about the CPU control groups system.
use cgroups_rs::fs::cpu::CpuController;
use cgroups_rs::fs::{Cgroup, Controller, CpuResources, Resources};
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

#[test]
fn test_cfs_burst() {
    let h = cgroups_rs::fs::hierarchies::auto();
    let cg = Cgroup::new(h, String::from("test_cfs_burst")).unwrap();

    let cpu_controller: &CpuController = cg.controller_of().unwrap();

    // The burst needs Linux 5.14 or later and, on cgroup v2, the cpu
    // controller enabled.
    if !cpu_controller.cfs_burst_supported().unwrap() {
        eprintln!("skipping test_cfs_burst: CPU burst unavailable");
        cg.delete().unwrap();
        return;
    }

    // verify default value
    let current_burst = cpu_controller.cfs_burst().unwrap();
    assert_eq!(0, current_burst);

    // case 1 set burst
    cpu_controller.set_cfs_burst(100000).unwrap();
    let current_burst = cpu_controller.cfs_burst().unwrap();
    assert_eq!(100000, current_burst);

    // case 2 reset burst to 0
    cpu_controller.set_cfs_burst(0).unwrap();
    let current_burst = cpu_controller.cfs_burst().unwrap();
    assert_eq!(0, current_burst);

    // case 3 apply quota and burst together. Lowering the quota below the
    // old burst fails if the quota is written first, and raising the burst
    // above the old quota fails if the burst is. The last pair removes
    // the quota so the burst can exceed the previous limit.
    for (quota, burst) in [
        (50000i64, 50000u64),
        (20000, 10000),
        (50000, 40000),
        (-1, 80000),
    ] {
        let res = Resources {
            cpu: CpuResources {
                quota: Some(quota),
                burst: Some(burst),
                ..Default::default()
            },
            ..Default::default()
        };
        cg.apply(&res).unwrap();
        assert_eq!(quota, cpu_controller.cfs_quota().unwrap());
        assert_eq!(burst, cpu_controller.cfs_burst().unwrap());
    }

    cg.delete().unwrap();
}
