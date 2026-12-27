//! A warning, before an analysis starts, when the memory it may need is more
//! than the machine has free.
//!
//! An analysis holds many times the source it reads — the engine assumes
//! `MUUNDO_RSS_AMPLIFICATION` bytes per source byte (160 by default), the
//! figure the servers admit requests with. On a large tree that is more than
//! a laptop has, and the first sign is the kernel killing the process, long
//! after it started. This says so at the start, once.
//!
//! It only warns. The factor is a ceiling measured on dense code, not a
//! forecast: real trees need a third to a half of it, so refusing to run on
//! it would refuse analyses that fit.

use muundo_core::AnalyzeOptions;

const KIB: u64 = 1024;
const MIB: u64 = KIB * KIB;
const GIB: u64 = MIB * KIB;

/// What the memory an analysis may need comes to, and what is there.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Shortage {
    pub(crate) source_bytes: u64,
    pub(crate) amplification: u64,
    pub(crate) needed: u64,
    pub(crate) available: u64,
}

/// The shortage of an analysis of `source_bytes` of source that is assumed to
/// hold `amplification` bytes per source byte, where `available` bytes are
/// free; `None` where it fits.
pub(crate) fn shortage(source_bytes: u64, amplification: u64, available: u64) -> Option<Shortage> {
    let needed = source_bytes.saturating_mul(amplification);
    (needed > available).then_some(Shortage {
        source_bytes,
        amplification,
        needed,
        available,
    })
}

/// A size, in the largest unit that keeps it above one.
fn sized(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    }
}

/// What to tell the caller; `parse_cache` is whether the parse cache is on,
/// since turning it off is one of the ways out.
pub(crate) fn warning(s: &Shortage, parse_cache: bool) -> String {
    let mut ways = Vec::new();
    if parse_cache {
        ways.push("--no-parse-cache");
    }
    ways.push("a narrower --languages or --root");
    format!(
        "this analysis may need up to {} ({} of source x MUUNDO_RSS_AMPLIFICATION={}), \
         but only {} of memory is available. The estimate is a ceiling: most trees \
         need well under half of it. If the analysis is killed, try {}, or more memory",
        sized(s.needed),
        sized(s.source_bytes),
        s.amplification,
        sized(s.available),
        ways.join(", ")
    )
}

/// The memory free for one more process: what `/proc/meminfo` calls available
/// (`meminfo` is its text), or, under a memory limit of a control group
/// (`cgroups`: each limit that is set, with what the group holds now), what is
/// left of the tightest one, whichever is less. `None` where neither says.
pub(crate) fn available_memory(meminfo: &str, cgroups: &[(u64, u64)]) -> Option<u64> {
    let system = meminfo.lines().find_map(|line| {
        let kib = line
            .strip_prefix("MemAvailable:")?
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse::<u64>()
            .ok()?;
        kib.checked_mul(KIB)
    });
    cgroups
        .iter()
        .map(|&(max, current)| max.saturating_sub(current))
        .chain(system)
        .min()
}

/// The limits that bind this process's control group and the ones above it
/// (version 2), as `(limit, in use)`.
fn cgroup_limits() -> Vec<(u64, u64)> {
    let Ok(own) = std::fs::read_to_string("/proc/self/cgroup") else {
        return Vec::new();
    };
    let Some(mut path) = own.lines().find_map(|l| l.strip_prefix("0::")) else {
        return Vec::new();
    };
    let mut limits = Vec::new();
    loop {
        let dir = std::path::Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok();
        if let Some(max) = read("memory.max").and_then(|t| t.trim().parse::<u64>().ok()) {
            if let Some(current) = read("memory.current").and_then(|t| t.trim().parse().ok()) {
                limits.push((max, current));
            }
        }
        match path.rsplit_once('/') {
            Some((parent, _)) if !path.is_empty() => path = parent,
            _ => return limits,
        }
    }
}

/// The memory free for one more process now; `None` where this system cannot
/// say.
fn available_now() -> Option<u64> {
    // Where there is no way to read it, there is no warning.
    if !cfg!(target_os = "linux") {
        return None;
    }
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    available_memory(&meminfo, &cgroup_limits())
}

/// The bytes of the source files `options` would analyse; `None` where the
/// tree cannot be read.
fn source_bytes(options: &AnalyzeOptions) -> Option<u64> {
    let found = muundo_core::discover_source_files(options).ok()?;
    let base = if options.root.is_file() {
        options.root.parent()?
    } else {
        options.root.as_path()
    };
    Some(
        found
            .files
            .iter()
            .filter_map(|file| std::fs::metadata(base.join(file)).ok())
            .map(|m| m.len())
            .sum(),
    )
}

/// Warn once, on stderr, when the analysis of `options` may need more memory
/// than is available. `parse_cache` is whether the parse cache is on.
pub(crate) fn warn_when_short(options: &AnalyzeOptions, parse_cache: bool) {
    let Some(available) = available_now() else {
        return;
    };
    // A value that is not a number is the server's to refuse; here it only
    // means there is nothing to estimate with.
    let amplification = match std::env::var("MUUNDO_RSS_AMPLIFICATION") {
        Err(_) => muundo_core::DEFAULT_RSS_AMPLIFICATION,
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(n) if n >= 1 => n,
            _ => return,
        },
    };
    let Some(source) = source_bytes(options) else {
        return;
    };
    if let Some(s) = shortage(source, amplification, available) {
        tracing::warn!("{}", warning(&s, parse_cache));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_fits_is_not_warned_about() {
        assert_eq!(shortage(10 * MIB, 160, 2 * GIB), None);
        // Exactly what is there fits.
        assert_eq!(shortage(MIB, 160, 160 * MIB), None);
        assert_eq!(shortage(0, 160, 0), None);
    }

    #[test]
    fn more_than_is_there_is_a_shortage() {
        let s = shortage(106 * MIB, 160, 6 * GIB).expect("17 GiB asked of 6");
        assert_eq!(s.needed, 106 * MIB * 160);
        assert_eq!(s.available, 6 * GIB);
        assert!(shortage(MIB + 1, 160, 160 * MIB).is_some());
    }

    #[test]
    fn the_estimate_does_not_overflow() {
        assert!(shortage(u64::MAX, u64::MAX, u64::MAX - 1).is_some());
    }

    #[test]
    fn the_warning_gives_the_numbers_and_the_ways_out() {
        let s = shortage(106 * MIB, 160, 6 * GIB).expect("short");
        let text = warning(&s, true);
        for part in [
            "16.6 GiB",
            "106.0 MiB",
            "MUUNDO_RSS_AMPLIFICATION=160",
            "6.0 GiB",
            "--no-parse-cache",
            "--languages",
            "more memory",
        ] {
            assert!(text.contains(part), "{part} missing from {text}");
        }
        assert!(
            !warning(&s, false).contains("--no-parse-cache"),
            "no use telling a caller to turn off what is off"
        );
        assert!(!text.contains('\n'), "one line");
    }

    #[test]
    fn memory_is_what_the_system_calls_available() {
        let meminfo =
            "MemTotal:       16000000 kB\nMemFree:  100 kB\nMemAvailable:    8000000 kB\n";
        assert_eq!(available_memory(meminfo, &[]), Some(8_000_000 * KIB));
        assert_eq!(available_memory("MemTotal: 1 kB\n", &[]), None);
        assert_eq!(available_memory("MemAvailable: lots\n", &[]), None);
    }

    #[test]
    fn a_limit_of_the_control_group_binds_when_it_leaves_less() {
        let meminfo = "MemAvailable:    8000000 kB\n";
        // 4 GiB of limit, 1 GiB in use: 3 GiB left, under the 7.6 GiB free.
        assert_eq!(available_memory(meminfo, &[(4 * GIB, GIB)]), Some(3 * GIB));
        // The tightest of several levels.
        assert_eq!(
            available_memory(meminfo, &[(4 * GIB, GIB), (2 * GIB, GIB)]),
            Some(GIB)
        );
        // A limit above what the system has free does not bind.
        assert_eq!(
            available_memory(meminfo, &[(64 * GIB, GIB)]),
            Some(8_000_000 * KIB)
        );
        // A group over its limit has nothing left, and no underflow.
        assert_eq!(available_memory(meminfo, &[(GIB, 2 * GIB)]), Some(0));
        // Only the group says.
        assert_eq!(available_memory("", &[(GIB, 0)]), Some(GIB));
    }
}
