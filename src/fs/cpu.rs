// Copyright (c) 2018 Levente Kurusa
// Copyright (c) 2020 Ant Group
//
// SPDX-License-Identifier: Apache-2.0 or MIT
//

//! This module contains the implementation of the `cpu` cgroup subsystem.
//!
//! See the Kernel's documentation for more information about this subsystem, found at:
//!  [Documentation/scheduler/sched-design-CFS.txt](https://www.kernel.org/doc/Documentation/scheduler/sched-design-CFS.txt)
//!  paragraph 7 ("GROUP SCHEDULER EXTENSIONS TO CFS").
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use crate::fs::error::ErrorKind::*;
use crate::fs::error::*;
use crate::fs::{parse_max_value, read_i64_from, read_u64_from};

use crate::fs::{
    ControllIdentifier, ControllerInternal, Controllers, CpuResources, CustomizedAttribute,
    MaxValue, Resources, Subsystem,
};

// Linux defines max_cfs_runtime as MAX_BW microseconds with BW_SHIFT = 20.
const MAX_RUNTIME_US: i64 = (1 << 44) - 1;

/// A controller that allows controlling the `cpu` subsystem of a Cgroup.
///
/// In essence, it allows gathering information about how much the tasks inside the control group
/// are using the CPU and creating rules that limit their usage. Note that this crate does not yet
/// support managing realtime tasks.
#[derive(Debug, Clone)]
pub struct CpuController {
    base: PathBuf,
    path: PathBuf,
    v2: bool,
}

/// The current state of the control group and its processes.
#[derive(Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Cpu {
    /// Reports CPU time statistics.
    ///
    /// Corresponds the `cpu.stat` file in `cpu` control group.
    pub stat: String,
}

/// CPU time statistics from a control group's `cpu.stat` file, in the same
/// form on cgroup v1 and v2.
///
/// A statistic is `None` when the kernel doesn't report it. Which ones it
/// reports depends on the version: v1 has no usage times (see
/// [`CpuAcctController`](crate::fs::cpuacct::CpuAcctController)), v2 reports
/// the bandwidth ones only when the `cpu` controller is enabled for the
/// control group, and both have the burst ones from Linux 5.16.
///
/// The kernel keeps the counters (`nr_*`) in an `int`, so they wrap around
/// after 2^32.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CpuStat {
    /// CPU time used by the tasks (`usage_usec`, v2 only).
    pub usage: Option<Duration>,
    /// CPU time used in user mode (`user_usec`, v2 only).
    pub user: Option<Duration>,
    /// CPU time used in kernel mode (`system_usec`, v2 only).
    pub system: Option<Duration>,
    /// Number of enforcement intervals that have elapsed (`nr_periods`).
    pub nr_periods: Option<u64>,
    /// Number of times the group was throttled (`nr_throttled`).
    pub nr_throttled: Option<u64>,
    /// Total time the group was throttled for (`throttled_time` on v1,
    /// `throttled_usec` on v2).
    pub throttled: Option<Duration>,
    /// Number of periods in which a burst happened (`nr_bursts`).
    pub nr_bursts: Option<u64>,
    /// Total time the group ran over its quota in bursts (`burst_time` on
    /// v1, `burst_usec` on v2).
    pub burst: Option<Duration>,
}

/// Parses the contents of a `cpu.stat` file, from either cgroup version: the
/// key names tell the units apart. Unknown keys are skipped, so that newer
/// kernels keep working, but a known key with a bad value fails with
/// `ParseError`.
impl FromStr for CpuStat {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let mut stat = CpuStat::default();
        for line in s.lines() {
            // A known key without a value fails to parse below.
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            let value = value.trim();
            let n = || {
                value
                    .parse::<u64>()
                    .map_err(|e| Error::with_cause(ParseError, e))
            };
            // The kernel prints these counters as a signed int, so once one
            // passes i32::MAX it shows as negative: read it back as a u32.
            let count = || {
                value
                    .parse::<u64>()
                    .or_else(|_| value.parse::<i32>().map(|v| v as u32 as u64))
                    .map_err(|e| Error::with_cause(ParseError, e))
            };
            let us = || n().map(Duration::from_micros);
            let ns = || n().map(Duration::from_nanos);
            match key {
                "usage_usec" => stat.usage = Some(us()?),
                "user_usec" => stat.user = Some(us()?),
                "system_usec" => stat.system = Some(us()?),
                "nr_periods" => stat.nr_periods = Some(count()?),
                "nr_throttled" => stat.nr_throttled = Some(count()?),
                "throttled_usec" => stat.throttled = Some(us()?),
                "throttled_time" => stat.throttled = Some(ns()?),
                "nr_bursts" => stat.nr_bursts = Some(count()?),
                "burst_usec" => stat.burst = Some(us()?),
                "burst_time" => stat.burst = Some(ns()?),
                _ => {}
            }
        }
        Ok(stat)
    }
}

/// The current state of the control group and its processes.
#[derive(Debug)]
struct CfsQuotaAndPeriod {
    quota: MaxValue,
    period: u64,
}

impl ControllerInternal for CpuController {
    fn control_type(&self) -> Controllers {
        Controllers::Cpu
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
        let res: &CpuResources = &res.cpu;

        let quota = self.validate_cfs_quota_and_period(res.quota, res.period)?;
        let other_writes = res.period.is_some() || res.shares.is_some();
        let (early_burst, late_burst) = self.split_cfs_burst(quota, res.burst, other_writes)?;

        update_and_test!(self, set_shares, res.shares, shares);
        update_and_test!(self, set_cfs_burst, early_burst, cfs_burst);
        update_and_test!(self, set_cfs_period, res.period, cfs_period);
        update_and_test!(self, set_cfs_quota, quota, cfs_quota);
        update_and_test!(self, set_cfs_burst, late_burst, cfs_burst);

        res.attrs.iter().for_each(|(k, v)| {
            let _ = self.set(k, v);
        });

        // TODO: rt properties (CONFIG_RT_GROUP_SCHED) are not yet supported

        Ok(())
    }
}

impl ControllIdentifier for CpuController {
    fn controller_type() -> Controllers {
        Controllers::Cpu
    }
}

impl<'a> From<&'a Subsystem> for &'a CpuController {
    fn from(sub: &'a Subsystem) -> &'a CpuController {
        unsafe {
            match sub {
                Subsystem::Cpu(c) => c,
                _ => {
                    assert_eq!(1, 0);
                    let v = std::mem::MaybeUninit::uninit();
                    v.assume_init()
                }
            }
        }
    }
}

impl CpuController {
    /// Contructs a new `CpuController` with `root` serving as the root of the control group.
    pub fn new(point: PathBuf, root: PathBuf, v2: bool) -> Self {
        Self {
            base: root,
            path: point,
            v2,
        }
    }

    /// Returns CPU time statistics based on the processes in the control group.
    pub fn cpu(&self) -> Cpu {
        Cpu {
            stat: self
                .open_path("cpu.stat", false)
                .and_then(|mut file| {
                    let mut s = String::new();
                    let res = file.read_to_string(&mut s);
                    match res {
                        Ok(_) => Ok(s),
                        Err(e) => Err(Error::with_cause(ReadFailed("cpu.stat".to_string()), e)),
                    }
                })
                .unwrap_or_default(),
        }
    }

    /// Reads the control group's CPU time statistics from `cpu.stat`.
    ///
    /// Unlike [`cpu`](Self::cpu), fails with the read or parse error rather
    /// than returning nothing.
    pub fn cpu_stat(&self) -> Result<CpuStat> {
        let mut content = String::new();
        self.open_path("cpu.stat", false)?
            .read_to_string(&mut content)
            .map_err(|e| {
                let path = self.get_path().join("cpu.stat");
                Error::with_cause(ReadFailed(path.display().to_string()), e)
            })?;
        content.parse()
    }

    /// Configures the CPU bandwidth (in relative relation to other control groups and this control
    /// group's parent).
    ///
    /// For example, setting control group `A`'s `shares` to `100`, and control group `B`'s
    /// `shares` to `200` ensures that control group `B` receives twice as much as CPU bandwidth.
    /// (Assuming both `A` and `B` are of the same parent)
    pub fn set_shares(&self, shares: u64) -> Result<()> {
        let mut file_name = "cpu.shares";
        if self.v2 {
            file_name = "cpu.weight";
        }
        // NOTE: .CpuShares is not used here. Conversion is the caller's responsibility.
        self.open_path(file_name, true).and_then(|mut file| {
            file.write_all(shares.to_string().as_ref()).map_err(|e| {
                Error::with_cause(WriteFailed(file_name.to_string(), shares.to_string()), e)
            })
        })
    }

    /// Retrieve the CPU bandwidth that this control group (relative to other control groups and
    /// this control group's parent) can use.
    pub fn shares(&self) -> Result<u64> {
        let mut file = "cpu.shares";
        if self.v2 {
            file = "cpu.weight";
        }
        self.open_path(file, false).and_then(read_u64_from)
    }

    /// Set the CFS period in microseconds, from 1,000 to 1,000,000 inclusive.
    pub fn set_cfs_period(&self, us: u64) -> Result<()> {
        self.set_cfs_quota_and_period(None, Some(us))
    }

    /// Retrieve the period of time of how often this cgroup's access to the CPU should be
    /// reallocated in microseconds.
    pub fn cfs_period(&self) -> Result<u64> {
        if self.v2 {
            let current_value = self
                .open_path("cpu.max", false)
                .and_then(parse_cfs_quota_and_period)?;
            return Ok(current_value.period);
        }
        self.open_path("cpu.cfs_period_us", false)
            .and_then(read_u64_from)
    }

    /// Set the CFS quota in microseconds per period. A finite quota must be at least
    /// 1,000 microseconds. A negative quota removes the limit, as does zero on v2.
    pub fn set_cfs_quota(&self, us: i64) -> Result<()> {
        self.set_cfs_quota_and_period(Some(us), None)
    }

    /// Retrieve the quota of time for which all tasks in this cgroup can run during one period, in
    /// microseconds.
    pub fn cfs_quota(&self) -> Result<i64> {
        if self.v2 {
            let current_value = self
                .open_path("cpu.max", false)
                .and_then(parse_cfs_quota_and_period)?;
            return Ok(current_value.quota.to_i64());
        }

        self.open_path("cpu.cfs_quota_us", false)
            .and_then(read_i64_from)
    }

    /// Check the bounds from Linux's `tg_set_cfs_bandwidth` before any writes.
    /// Return the quota as it will be read back, with unlimited mapped to -1.
    pub(crate) fn validate_cfs_quota_and_period(
        &self,
        quota: Option<i64>,
        period: Option<u64>,
    ) -> Result<Option<i64>> {
        if period.is_some_and(|p| !(1_000..=1_000_000).contains(&p)) {
            return Err(Error::new(InvalidOperation));
        }

        match quota {
            // Only the v2 setter also translates zero to "max".
            Some(q) if q < 0 || (self.v2 && q == 0) => Ok(Some(-1)),
            None | Some(1_000..=MAX_RUNTIME_US) => Ok(quota),
            _ => Err(Error::new(InvalidOperation)),
        }
    }

    /// Check both requested values before writing either one. On v1 the writes
    /// are separate, so a later I/O error can leave the quota changed.
    pub fn set_cfs_quota_and_period(&self, quota: Option<i64>, period: Option<u64>) -> Result<()> {
        let quota = self.validate_cfs_quota_and_period(quota, period)?;
        if period.is_some() {
            self.validate_cfs_pair(quota, None)?;
        }
        if !self.v2 {
            if let Some(q) = quota {
                self.set("cpu.cfs_quota_us", &q.to_string())?;
            }
            if let Some(p) = period {
                self.set("cpu.cfs_period_us", &p.to_string())?;
            }
            return Ok(());
        }

        // https://www.kernel.org/doc/html/latest/admin-guide/cgroup-v2.html

        // cpu.max
        // A read-write two value file which exists on non-root cgroups. The default is “max 100000”.
        // The maximum bandwidth limit. It’s in the following format:
        // $MAX $PERIOD
        // which indicates that the group may consume upto $MAX in each $PERIOD duration.
        // “max” for $MAX indicates no limit. If only one number is written, $MAX is updated.

        let current_value = self
            .open_path("cpu.max", false)
            .and_then(parse_cfs_quota_and_period)?;

        let new_quota = if let Some(q) = quota {
            if q > 0 {
                q.to_string()
            } else {
                "max".to_string()
            }
        } else {
            current_value.quota.to_string()
        };

        let new_period = if let Some(p) = period {
            p.to_string()
        } else {
            current_value.period.to_string()
        };

        let line = format!("{} {}", new_quota, new_period);
        self.open_path("cpu.max", true).and_then(|mut file| {
            file.write_all(line.as_ref())
                .map_err(|e| Error::with_cause(WriteFailed("cpu.max".to_string(), line), e))
        })
    }

    pub fn set_rt_runtime(&self, us: i64) -> Result<()> {
        self.open_path("cpu.rt_runtime_us", true)
            .and_then(|mut file| {
                file.write_all(us.to_string().as_ref()).map_err(|e| {
                    Error::with_cause(
                        WriteFailed("cpu.rt_runtime_us".to_string(), us.to_string()),
                        e,
                    )
                })
            })
    }

    pub fn set_rt_period_us(&self, us: u64) -> Result<()> {
        self.open_path("cpu.rt_period_us", true)
            .and_then(|mut file| {
                file.write_all(us.to_string().as_ref()).map_err(|e| {
                    Error::with_cause(
                        WriteFailed("cpu.rt_period_us".to_string(), us.to_string()),
                        e,
                    )
                })
            })
    }

    fn cfs_burst_file(&self) -> &'static str {
        if self.v2 {
            "cpu.max.burst"
        } else {
            "cpu.cfs_burst_us"
        }
    }

    /// Whether this control group has a CFS burst to set. That requires Linux 5.14 or later and,
    /// on cgroup v2, the `cpu` controller enabled for the control group.
    ///
    /// Returns `Ok(false)` only when the cgroup exists but has no burst file.
    /// A missing cgroup or any other inspection failure returns an error.
    pub fn cfs_burst_supported(&self) -> Result<bool> {
        let dir = self.get_path();
        let path = dir.join(self.cfs_burst_file());
        match std::fs::metadata(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // ENOENT can also mean the cgroup itself is missing.
                let metadata = std::fs::metadata(dir)
                    .map_err(|e| Error::with_cause(ReadFailed(dir.display().to_string()), e))?;
                if !metadata.is_dir() {
                    return Err(Error::new(InvalidPath));
                }
                Ok(false)
            }
            Err(e) => Err(Error::with_cause(ReadFailed(path.display().to_string()), e)),
        }
    }

    fn validate_cfs_burst(us: u64) -> Result<()> {
        // Linux's tg_set_cfs_burst converts microseconds to u64 nanoseconds
        // even when the quota is unlimited.
        if us.checked_mul(1_000).is_none() {
            return Err(Error::new(InvalidOperation));
        }
        Ok(())
    }

    /// Check the resulting pair without scheduling writes for omitted fields.
    fn validate_cfs_pair(&self, quota: Option<i64>, burst: Option<u64>) -> Result<()> {
        let (q, b) = match (quota, burst) {
            (Some(q), Some(b)) => (q, b),
            (None, Some(b)) => (self.cfs_quota()?, b),
            (Some(q), None) if q > 0 && self.cfs_burst_supported()? => (q, self.cfs_burst()?),
            _ => return Ok(()),
        };
        if q > 0 {
            let runtime = q.checked_add_unsigned(b);
            if b > q as u64 || runtime.is_none_or(|us| us > MAX_RUNTIME_US) {
                return Err(Error::new(InvalidOperation));
            }
        }
        Ok(())
    }

    /// Returns `(burst_before_quota, burst_after_quota)` with at most one value set.
    /// When the update also writes period or shares, use the current value of
    /// an omitted quota or burst to validate the pair before those writes.
    /// For a single setting the kernel checks the pair at write time.
    ///
    /// For a finite quota, the kernel requires `burst <= quota` and
    /// `quota + burst <= max_cfs_runtime`. Write a smaller or unchanged burst first
    /// and a larger burst last. This pairs the smaller burst with both quotas, so
    /// the intermediate state satisfies both bounds when the old and new pairs do.
    pub(crate) fn split_cfs_burst(
        &self,
        quota: Option<i64>,
        burst: Option<u64>,
        other_writes: bool,
    ) -> Result<(Option<u64>, Option<u64>)> {
        if let Some(b) = burst {
            Self::validate_cfs_burst(b)?;
        }
        if other_writes || (quota.is_some() && burst.is_some()) {
            self.validate_cfs_pair(quota, burst)?;
        }

        if let (Some(_), Some(b)) = (quota, burst) {
            if b <= self.cfs_burst()? {
                return Ok((burst, None));
            }
        }
        Ok((None, burst))
    }

    /// Specify a burst (when using the CFS scheduler) of time in microseconds for which all tasks
    /// in this control group can run beyond the quota in one period, out of the quota they left
    /// unused in earlier periods (see: `set_cfs_quota()`).
    ///
    /// The burst must fit in a `u64` when converted to nanoseconds.
    /// For a finite quota, the burst must fit within the quota and their sum must stay
    /// within the kernel's runtime limit. Requires Linux 5.14 or later.
    /// See [`cfs_burst_supported`](Self::cfs_burst_supported).
    pub fn set_cfs_burst(&self, us: u64) -> Result<()> {
        Self::validate_cfs_burst(us)?;
        let file_name = self.cfs_burst_file();
        self.open_path(file_name, true).and_then(|mut file| {
            file.write_all(us.to_string().as_ref()).map_err(|e| {
                Error::with_cause(WriteFailed(file_name.to_string(), us.to_string()), e)
            })
        })
    }

    /// Retrieve the burst of time for which all tasks in this cgroup can run beyond the quota in
    /// one period, in microseconds.
    pub fn cfs_burst(&self) -> Result<u64> {
        self.open_path(self.cfs_burst_file(), false)
            .and_then(read_u64_from)
    }
}

impl CustomizedAttribute for CpuController {}

fn parse_cfs_quota_and_period(mut file: File) -> Result<CfsQuotaAndPeriod> {
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|e| Error::with_cause(ReadFailed("cpu.max".to_string()), e))?;

    let fields = content.trim().split(' ').collect::<Vec<&str>>();
    if fields.len() != 2 {
        return Err(Error::from_string(format!("invaild format: {}", content)));
    }

    let quota = parse_max_value(fields[0])?;
    let period = fields[1]
        .parse::<u64>()
        .map_err(|e| Error::with_cause(ParseError, e))?;

    Ok(CfsQuotaAndPeriod { quota, period })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cpu_stat_v2() {
        // A 6.x kernel with the cpu controller enabled; nice_usec isn't a field.
        let stat: CpuStat = "usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnice_usec 0\n\
            nr_periods 10\nnr_throttled 2\nthrottled_usec 300\nnr_bursts 1\nburst_usec 40\n"
            .parse()
            .unwrap();
        assert_eq!(
            stat,
            CpuStat {
                usage: Some(Duration::from_micros(1500)),
                user: Some(Duration::from_micros(1000)),
                system: Some(Duration::from_micros(500)),
                nr_periods: Some(10),
                nr_throttled: Some(2),
                throttled: Some(Duration::from_micros(300)),
                nr_bursts: Some(1),
                burst: Some(Duration::from_micros(40)),
            }
        );

        // Without the cpu controller, v2 reports only the usage times.
        let stat: CpuStat = "usage_usec 1500\nuser_usec 1000\nsystem_usec 500\n"
            .parse()
            .unwrap();
        assert_eq!(stat.usage, Some(Duration::from_micros(1500)));
        assert_eq!(stat.nr_periods, None);
        assert_eq!(stat.throttled, None);
    }

    #[test]
    fn test_parse_cpu_stat_v1() {
        // v1 reports times in nanoseconds, and no usage (that's cpuacct).
        let stat: CpuStat =
            "nr_periods 10\nnr_throttled 2\nthrottled_time 300000\nnr_bursts 1\nburst_time 40000\n"
                .parse()
                .unwrap();
        assert_eq!(
            stat,
            CpuStat {
                nr_periods: Some(10),
                nr_throttled: Some(2),
                throttled: Some(Duration::from_micros(300)),
                nr_bursts: Some(1),
                burst: Some(Duration::from_micros(40)),
                ..Default::default()
            }
        );

        // Kernels before 5.16 have no burst statistics.
        let stat: CpuStat = "nr_periods 0\nnr_throttled 0\nthrottled_time 0\n"
            .parse()
            .unwrap();
        assert_eq!(stat.throttled, Some(Duration::ZERO));
        assert_eq!(stat.nr_bursts, None);
        assert_eq!(stat.burst, None);
    }

    #[test]
    fn test_parse_cpu_stat_wrapped_counters() {
        // The kernel prints the counters with %d, so past i32::MAX they read
        // as negative; that's a count, not a parse error.
        let stat: CpuStat = "nr_periods -2147483648\nnr_throttled -1\nnr_bursts 5\n"
            .parse()
            .unwrap();
        assert_eq!(stat.nr_periods, Some(1 << 31));
        assert_eq!(stat.nr_throttled, Some(u32::MAX as u64));
        assert_eq!(stat.nr_bursts, Some(5));
    }

    #[test]
    fn test_parse_cpu_stat_errors() {
        assert_eq!("".parse::<CpuStat>().unwrap(), CpuStat::default());
        // An unknown key may have any value, or none.
        assert_eq!(
            "wait_sum\nnew_key x\n".parse::<CpuStat>().unwrap(),
            CpuStat::default()
        );
        // A bad or missing value for a known key is an error, not a zero.
        for bad in [
            "usage_usec x\n",
            "usage_usec\n",
            "nr_periods \n",
            "throttled_time -1\n",
            "throttled_time 1.5\n",
            "nr_throttled 1.5\n",
        ] {
            assert_eq!(
                bad.parse::<CpuStat>().unwrap_err().kind(),
                &ErrorKind::ParseError,
                "{:?}",
                bad
            );
        }
    }

    /// A directory that this test alone created, removed again on drop.
    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new() -> Self {
            let name = format!("cgroups-rs-cpu-stat-{:016x}", rand::random::<u64>());
            let dir = std::env::temp_dir().join(name);
            // Not create_dir_all: an existing directory isn't ours to remove.
            std::fs::create_dir(&dir).unwrap();
            TestDir(dir)
        }

        fn cpu_with_cfs_limits(&self, v2: bool) -> CpuController {
            let c = CpuController::new(self.0.clone(), self.0.clone(), v2);
            if v2 {
                std::fs::write(self.0.join("cpu.max"), "50000 100000\n").unwrap();
            } else {
                std::fs::write(self.0.join("cpu.cfs_quota_us"), "50000\n").unwrap();
                std::fs::write(self.0.join("cpu.cfs_period_us"), "100000\n").unwrap();
            }
            c.set_cfs_burst(10000).unwrap();
            c
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_cpu_stat() {
        let dir = TestDir::new();
        let c = CpuController::new(dir.0.clone(), dir.0.clone(), true);

        assert!(matches!(
            c.cpu_stat().unwrap_err().kind(),
            ErrorKind::ReadFailed(_)
        ));

        std::fs::write(dir.0.join("cpu.stat"), "usage_usec 7\n").unwrap();
        assert_eq!(c.cpu_stat().unwrap().usage, Some(Duration::from_micros(7)));
    }

    #[test]
    fn test_cfs_burst_order_at_runtime_limit() {
        for v2 in [false, true] {
            let dir = TestDir::new();
            let c = CpuController::new(dir.0.clone(), dir.0.clone(), v2);
            if v2 {
                std::fs::write(dir.0.join("cpu.max"), "max 100000\n").unwrap();
            }
            c.set_cfs_quota(MAX_RUNTIME_US).unwrap();
            c.set_cfs_burst(0).unwrap();

            // An explicit zero still schedules a burst write before the quota.
            assert_eq!(
                c.split_cfs_burst(Some(50000), Some(0), false).unwrap(),
                (Some(0), None)
            );

            // Even a 1 us burst would exceed the limit with the current quota.
            for quota in [-1, MAX_RUNTIME_US - 1] {
                assert_eq!(
                    c.split_cfs_burst(Some(quota), Some(1), false).unwrap(),
                    (None, Some(1))
                );
            }

            // In the reverse direction the burst must drop before raising the quota.
            c.set_cfs_quota(MAX_RUNTIME_US - 1).unwrap();
            c.set_cfs_burst(1).unwrap();
            assert_eq!(
                c.split_cfs_burst(Some(MAX_RUNTIME_US), Some(0), false)
                    .unwrap(),
                (Some(0), None)
            );

            // An unchanged burst keeps its place before the quota write.
            assert_eq!(
                c.split_cfs_burst(Some(-1), Some(1), false).unwrap(),
                (Some(1), None)
            );
        }
    }

    #[test]
    fn test_cfs_burst_nanosecond_limit() {
        let max_us = u64::MAX / 1_000;
        for v2 in [false, true] {
            let dir = TestDir::new();
            let c = CpuController::new(dir.0.clone(), dir.0.clone(), v2);
            c.set_cfs_burst(0).unwrap();

            for quota in [None, Some(-1)] {
                assert_eq!(
                    c.split_cfs_burst(quota, Some(max_us), false).unwrap(),
                    (None, Some(max_us))
                );
                let err = c
                    .split_cfs_burst(quota, Some(max_us + 1), false)
                    .unwrap_err();
                assert_eq!(err.kind(), &ErrorKind::InvalidOperation);
            }

            let err = c.set_cfs_burst(max_us + 1).unwrap_err();
            assert_eq!(err.kind(), &ErrorKind::InvalidOperation);
            assert_eq!(c.cfs_burst().unwrap(), 0);
        }
    }

    #[test]
    fn test_invalid_cfs_pair_preserves_quota_and_burst() {
        for v2 in [false, true] {
            let dir = TestDir::new();
            let c = CpuController::new(dir.0.clone(), dir.0.clone(), v2);
            let (file, value) = if v2 {
                ("cpu.max", "100000 100000\n")
            } else {
                ("cpu.cfs_quota_us", "100000\n")
            };
            std::fs::write(dir.0.join(file), value).unwrap();

            for (initial_burst, quota, burst) in [
                // Burst exceeds quota, whether decreasing or increasing.
                (90000, 50000, 80000),
                (90000, 50000, 120000),
                // Quota alone exceeds the limit, even with no burst.
                (90000, MAX_RUNTIME_US + 1, 0),
                // The sum exceeds the limit in either write order.
                (0, MAX_RUNTIME_US, 1),
                (90000, MAX_RUNTIME_US, 1),
                // Extreme inputs must not wrap during validation.
                (0, i64::MAX, 1),
                (0, 50000, u64::MAX),
                // Reject the burst before removing the existing quota.
                (90000, -1, u64::MAX),
            ] {
                c.set_cfs_burst(initial_burst).unwrap();
                let res = Resources {
                    cpu: CpuResources {
                        quota: Some(quota),
                        burst: Some(burst),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let err = c.apply(&res).unwrap_err();
                assert_eq!(err.kind(), &ErrorKind::InvalidOperation);
                assert_eq!(c.cfs_quota().unwrap(), 100000);
                assert_eq!(c.cfs_burst().unwrap(), initial_burst);
            }
        }
    }

    #[test]
    fn test_invalid_cfs_quota_or_period_preserves_bandwidth() {
        for v2 in [false, true] {
            let dir = TestDir::new();
            let c = dir.cpu_with_cfs_limits(v2);
            let assert_unchanged = || {
                assert_eq!(c.cfs_quota().unwrap(), 50000);
                assert_eq!(c.cfs_period().unwrap(), 100000);
                assert_eq!(c.cfs_burst().unwrap(), 10000);
            };

            for (quota, period, burst) in [
                // A smaller burst would otherwise be written first.
                (Some(500), None, Some(250)),
                (Some(100000), Some(1_000_001), Some(5000)),
                // A larger burst would be deferred until after the quota and period.
                (Some(100000), Some(500), Some(80000)),
                // Check the bounds even when no burst was requested.
                (Some(999), Some(50000), None),
                (Some(MAX_RUNTIME_US + 1), Some(50000), None),
                (Some(-1), Some(999), None),
                (None, Some(0), None),
                // The current burst exceeds the new quota or its remaining runtime.
                (Some(5000), Some(200000), None),
                (Some(MAX_RUNTIME_US), Some(200000), None),
            ] {
                let res = Resources {
                    cpu: CpuResources {
                        quota,
                        period,
                        burst,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let err = c.apply(&res).unwrap_err();
                assert_eq!(err.kind(), &ErrorKind::InvalidOperation);
                assert_unchanged();

                let err = c.set_cfs_quota_and_period(quota, period).unwrap_err();
                assert_eq!(err.kind(), &ErrorKind::InvalidOperation);
                assert_unchanged();
            }

            // A burst above the current quota must not leave the period changed.
            let res = Resources {
                cpu: CpuResources {
                    period: Some(200000),
                    burst: Some(80000),
                    ..Default::default()
                },
                ..Default::default()
            };
            let err = c.apply(&res).unwrap_err();
            assert_eq!(err.kind(), &ErrorKind::InvalidOperation);
            assert_unchanged();

            // The same request is valid with an unlimited quota.
            c.set_cfs_quota(-1).unwrap();
            c.apply(&res).unwrap();
            assert_eq!(c.cfs_quota().unwrap(), -1);
            assert_eq!(c.cfs_period().unwrap(), 200000);
            assert_eq!(c.cfs_burst().unwrap(), 80000);
        }
    }

    #[test]
    fn test_partial_cfs_updates_with_shares() {
        for v2 in [false, true] {
            let dir = TestDir::new();
            let c = dir.cpu_with_cfs_limits(v2);
            c.set_shares(100).unwrap();

            for (quota, burst) in [(Some(5000), None), (None, Some(80000))] {
                let res = Resources {
                    cpu: CpuResources {
                        shares: Some(200),
                        quota,
                        burst,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let err = c.apply(&res).unwrap_err();
                assert_eq!(err.kind(), &ErrorKind::InvalidOperation);
                assert_eq!(c.shares().unwrap(), 100);
                assert_eq!(c.cfs_quota().unwrap(), 50000);
                assert_eq!(c.cfs_burst().unwrap(), 10000);
            }
        }
    }

    #[test]
    fn test_unparseable_current_burst_preserves_period() {
        for v2 in [false, true] {
            let dir = TestDir::new();
            let c = dir.cpu_with_cfs_limits(v2);
            std::fs::write(dir.0.join(c.cfs_burst_file()), "invalid\n").unwrap();

            let res = Resources {
                cpu: CpuResources {
                    quota: Some(60000),
                    period: Some(200000),
                    ..Default::default()
                },
                ..Default::default()
            };
            let err = c.apply(&res).unwrap_err();
            assert_eq!(err.kind(), &ErrorKind::ParseError);
            assert_eq!(c.cfs_quota().unwrap(), 50000);
            assert_eq!(c.cfs_period().unwrap(), 100000);
        }
    }

    #[test]
    fn test_cfs_quota_and_period_boundaries() {
        for v2 in [false, true] {
            let dir = TestDir::new();
            let c = CpuController::new(dir.0.clone(), dir.0.clone(), v2);
            if v2 {
                std::fs::write(dir.0.join("cpu.max"), "max 100000\n").unwrap();
            }

            for (q, p) in [(-1, 100000), (1000, 1000), (MAX_RUNTIME_US, 1_000_000)] {
                c.set_cfs_quota_and_period(Some(q), Some(p)).unwrap();
                assert_eq!(c.cfs_quota().unwrap(), q);
                assert_eq!(c.cfs_period().unwrap(), p);
            }

            let res = Resources {
                cpu: CpuResources {
                    quota: Some(0),
                    period: Some(50000),
                    ..Default::default()
                },
                ..Default::default()
            };
            if v2 {
                c.apply(&res).unwrap();
                assert_eq!(c.cfs_quota().unwrap(), -1);
                assert_eq!(c.cfs_period().unwrap(), 50000);
            } else {
                let err = c.apply(&res).unwrap_err();
                assert_eq!(err.kind(), &ErrorKind::InvalidOperation);
                assert_eq!(c.cfs_quota().unwrap(), MAX_RUNTIME_US);
                assert_eq!(c.cfs_period().unwrap(), 1_000_000);
            }
        }
    }

    #[test]
    fn test_cfs_burst_support() {
        for v2 in [false, true] {
            let dir = TestDir::new();
            let group = dir.0.join("group");
            let c = CpuController::new(group.clone(), dir.0.clone(), v2);

            let err = c.cfs_burst_supported().unwrap_err();
            assert_eq!(
                err.kind(),
                &ErrorKind::ReadFailed(group.display().to_string())
            );
            let cause = std::error::Error::source(&err)
                .unwrap()
                .downcast_ref::<std::io::Error>()
                .unwrap();
            assert_eq!(cause.raw_os_error(), Some(libc::ENOENT));

            std::fs::create_dir(&group).unwrap();
            assert!(!c.cfs_burst_supported().unwrap());

            std::fs::write(group.join(c.cfs_burst_file()), "100000\n").unwrap();
            assert!(c.cfs_burst_supported().unwrap());
            assert_eq!(c.cfs_burst().unwrap(), 100000);
        }
    }

    #[test]
    fn test_cfs_burst_support_propagates_metadata_errors() {
        for v2 in [false, true] {
            let dir = TestDir::new();
            let c = CpuController::new(dir.0.clone(), dir.0.clone(), v2);
            let path = dir.0.join(c.cfs_burst_file());

            // A self-referencing symlink fails even when the test runs as root.
            std::os::unix::fs::symlink(c.cfs_burst_file(), &path).unwrap();
            let err = c.cfs_burst_supported().unwrap_err();
            assert_eq!(
                err.kind(),
                &ErrorKind::ReadFailed(path.display().to_string())
            );
            let cause = std::error::Error::source(&err)
                .unwrap()
                .downcast_ref::<std::io::Error>()
                .unwrap();
            assert_eq!(cause.raw_os_error(), Some(libc::ELOOP));
        }
    }
}
