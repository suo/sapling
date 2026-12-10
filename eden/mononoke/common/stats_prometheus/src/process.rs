/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Metrics about this process, under the conventional `process_` names.

use crate::render::BUILD_INFO;
use crate::render::write_header;
use crate::render::write_sample;

/// Append build information and, on Linux, process metrics.
pub fn render(out: &mut String) {
    write_header(out, BUILD_INFO, "gauge", "Build of the running binary.");
    write_sample(
        out,
        BUILD_INFO,
        &[
            ("revision", build_revision().to_string()),
            ("version", env!("CARGO_PKG_VERSION").to_string()),
        ],
        None,
        1,
    );
    #[cfg(target_os = "linux")]
    if let Some(stats) = linux::ProcessStats::read() {
        stats.render(out);
    }
}

/// The source revision, when the build sets `MONONOKE_BUILD_REVISION`.
fn build_revision() -> &'static str {
    option_env!("MONONOKE_BUILD_REVISION").unwrap_or("unknown")
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;

    use super::write_header;
    use super::write_sample;

    pub(super) struct ProcessStats {
        cpu_seconds: f64,
        resident_bytes: u64,
        virtual_bytes: u64,
        threads: u64,
        start_time_seconds: Option<f64>,
        open_fds: Option<u64>,
        max_fds: Option<u64>,
    }

    /// The fields of `/proc/<pid>/stat` this module reports. Resident
    /// memory is not one of them: the kernel keeps that count per CPU and
    /// `stat` shows an approximation that can be far off on large hosts.
    #[derive(Debug, PartialEq)]
    pub(super) struct Stat {
        pub(super) utime_ticks: u64,
        pub(super) stime_ticks: u64,
        pub(super) threads: u64,
        pub(super) start_ticks: u64,
        pub(super) virtual_bytes: u64,
    }

    /// Parse `/proc/<pid>/stat`. The command name is in parentheses and may
    /// itself contain spaces and parentheses, so fields count from the last
    /// `)`.
    pub(super) fn parse_stat(stat: &str) -> Option<Stat> {
        let fields: Vec<&str> = stat
            .get(stat.rfind(')')? + 1..)?
            .split_ascii_whitespace()
            .collect();
        // `fields[0]` is field 3 (state) of proc(5).
        let field = |number: usize| fields.get(number - 3)?.parse::<u64>().ok();
        Some(Stat {
            utime_ticks: field(14)?,
            stime_ticks: field(15)?,
            threads: field(20)?,
            start_ticks: field(22)?,
            virtual_bytes: field(23)?,
        })
    }

    /// Resident memory in bytes, from `VmRSS` in `/proc/<pid>/status`.
    pub(super) fn parse_resident_bytes(status: &str) -> Option<u64> {
        let kilobytes: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))?
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse()
            .ok()?;
        kilobytes.checked_mul(1024)
    }

    /// Boot time in seconds since the epoch, from `/proc/stat`.
    pub(super) fn parse_boot_time(stat: &str) -> Option<u64> {
        stat.lines()
            .find_map(|line| line.strip_prefix("btime "))?
            .trim()
            .parse()
            .ok()
    }

    /// The soft limit on open files, from `/proc/<pid>/limits`. `None` when
    /// unlimited.
    pub(super) fn parse_max_fds(limits: &str) -> Option<u64> {
        limits
            .lines()
            .find_map(|line| line.strip_prefix("Max open files"))?
            .split_ascii_whitespace()
            .next()?
            .parse()
            .ok()
    }

    fn sysconf(name: libc::c_int) -> Option<f64> {
        // SAFETY: sysconf has no preconditions.
        let value = unsafe { libc::sysconf(name) };
        (value > 0).then_some(value as f64)
    }

    impl ProcessStats {
        pub(super) fn read() -> Option<Self> {
            let stat = parse_stat(&fs::read_to_string("/proc/self/stat").ok()?)?;
            let ticks_per_second = sysconf(libc::_SC_CLK_TCK)?;
            let resident_bytes =
                parse_resident_bytes(&fs::read_to_string("/proc/self/status").ok()?)?;
            let boot_time = fs::read_to_string("/proc/stat")
                .ok()
                .and_then(|stat| parse_boot_time(&stat));
            // The directory handle used to list the descriptors is one of them.
            let open_fds = fs::read_dir("/proc/self/fd")
                .ok()
                .map(|entries| (entries.count() as u64).saturating_sub(1));
            let max_fds = fs::read_to_string("/proc/self/limits")
                .ok()
                .and_then(|limits| parse_max_fds(&limits));
            Some(Self {
                cpu_seconds: (stat.utime_ticks + stat.stime_ticks) as f64 / ticks_per_second,
                resident_bytes,
                virtual_bytes: stat.virtual_bytes,
                threads: stat.threads,
                start_time_seconds: boot_time
                    .map(|boot| boot as f64 + stat.start_ticks as f64 / ticks_per_second),
                open_fds,
                max_fds,
            })
        }

        pub(super) fn render(&self, out: &mut String) {
            let mut metric = |name: &str, kind: &str, help: &str, value: String| {
                write_header(out, name, kind, help);
                write_sample(out, name, &[], None, value);
            };
            metric(
                "process_cpu_seconds_total",
                "counter",
                "Total user and system CPU time spent in seconds.",
                self.cpu_seconds.to_string(),
            );
            metric(
                "process_resident_memory_bytes",
                "gauge",
                "Resident memory size in bytes.",
                self.resident_bytes.to_string(),
            );
            metric(
                "process_virtual_memory_bytes",
                "gauge",
                "Virtual memory size in bytes.",
                self.virtual_bytes.to_string(),
            );
            metric(
                "process_threads",
                "gauge",
                "Number of OS threads in the process.",
                self.threads.to_string(),
            );
            if let Some(open_fds) = self.open_fds {
                metric(
                    "process_open_fds",
                    "gauge",
                    "Number of open file descriptors.",
                    open_fds.to_string(),
                );
            }
            if let Some(max_fds) = self.max_fds {
                metric(
                    "process_max_fds",
                    "gauge",
                    "Maximum number of open file descriptors.",
                    max_fds.to_string(),
                );
            }
            if let Some(start_time_seconds) = self.start_time_seconds {
                metric(
                    "process_start_time_seconds",
                    "gauge",
                    "Start time of the process since unix epoch in seconds.",
                    start_time_seconds.to_string(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn build_info_is_rendered() {
        let mut out = String::new();
        render(&mut out);
        assert!(out.contains("# TYPE mononoke_build_info gauge\n"), "{out}");
        assert!(out.contains("mononoke_build_info{revision=\""), "{out}");
    }

    #[cfg(target_os = "linux")]
    #[mononoke::test]
    fn proc_stat_is_parsed_past_the_command_name() {
        let stat = "4242 (a b) c) R 1 4242 4242 0 -1 4194560 100 0 0 0 150 50 0 0 20 0 7 0 \
                    123456 1048576 256 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0";
        assert_eq!(
            linux::parse_stat(stat),
            Some(linux::Stat {
                utime_ticks: 150,
                stime_ticks: 50,
                threads: 7,
                start_ticks: 123456,
                virtual_bytes: 1048576,
            })
        );
        assert_eq!(linux::parse_stat("garbage"), None);
        assert_eq!(linux::parse_stat("1 (x) R 1"), None);
    }

    #[cfg(target_os = "linux")]
    #[mononoke::test]
    fn resident_memory_is_read_from_status() {
        let status =
            "Name:\tmononoke\nVmSize:\t  204800 kB\nVmRSS:\t   99392 kB\nRssAnon:\t 1 kB\n";
        assert_eq!(linux::parse_resident_bytes(status), Some(99392 * 1024));
        assert_eq!(linux::parse_resident_bytes("Name:\tkthreadd\n"), None);
        assert_eq!(linux::parse_resident_bytes("VmRSS:\t12 MB\n"), None);

        // The rendered value is what the kernel reports as VmRSS now, give
        // or take what this test itself allocates in between.
        let mut out = String::new();
        render(&mut out);
        let rendered: f64 = out
            .lines()
            .find_map(|line| line.strip_prefix("process_resident_memory_bytes "))
            .expect("resident memory is rendered")
            .parse()
            .expect("a number");
        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        let now = linux::parse_resident_bytes(&status).expect("VmRSS") as f64;
        assert!(
            (rendered - now).abs() < 64.0 * 1024.0 * 1024.0,
            "{rendered} vs {now}"
        );
    }

    #[cfg(target_os = "linux")]
    #[mononoke::test]
    fn boot_time_and_fd_limit_are_parsed() {
        assert_eq!(
            linux::parse_boot_time("cpu  1 2 3\nbtime 1700000000\nprocesses 5\n"),
            Some(1700000000)
        );
        assert_eq!(linux::parse_boot_time("cpu 1 2 3\n"), None);
        let limits = "Limit                     Soft Limit           Hard Limit           Units\n\
                      Max open files            1024                 4096                 files\n";
        assert_eq!(linux::parse_max_fds(limits), Some(1024));
        let unlimited =
            "Max open files            unlimited            unlimited            files\n";
        assert_eq!(linux::parse_max_fds(unlimited), None);
    }

    #[cfg(target_os = "linux")]
    #[mononoke::test]
    fn this_process_reports_plausible_values() {
        let mut out = String::new();
        render(&mut out);
        let value = |name: &str| -> f64 {
            out.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
                .unwrap_or_else(|| panic!("no {name} in {out}"))
                .parse()
                .expect("a number")
        };
        assert!(value("process_resident_memory_bytes") > 1_000_000.0);
        assert!(value("process_virtual_memory_bytes") >= value("process_resident_memory_bytes"));
        assert!(value("process_open_fds") >= 3.0);
        assert!(value("process_threads") >= 1.0);
        assert!(value("process_cpu_seconds_total") >= 0.0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs_f64();
        let start = value("process_start_time_seconds");
        assert!(
            start > now - 86_400.0 && start <= now + 1.0,
            "{start} vs {now}"
        );
    }
}
