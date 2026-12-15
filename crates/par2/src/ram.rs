//! Host RAM detection for the automatic PAR2 memory budget.
//!
//! [`default_ram_bytes`] picks `clamp(total RAM / 16, 128 MiB, 1 GiB)` (never
//! more than a quarter of a machine below 512 MiB).
//! /16 is safe because PAR2 recovery data is the only large allocation the
//! transfer engine makes besides `buffer_budget` (small segment buffers): the
//! engine encodes at most one file at a time, so even a small host has the
//! other 15/16 of RAM for the OS, buffers and GF worker threads.

use std::sync::OnceLock;

/// Lower clamp of the automatic budget (also the fallback when the total RAM
/// cannot be detected).
pub const AUTO_RAM_MIN_BYTES: u64 = 128 * 1024 * 1024;
/// Upper clamp of the automatic budget.
pub const AUTO_RAM_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Share of the total RAM used when `max_ram_bytes` is auto.
pub const AUTO_RAM_DIVISOR: u64 = 16;

/// Overridable total-system-RAM source (bytes), for tests: runtime input, so
/// `OnceLock` (not `LazyLock`) is the right cell here.
static TOTAL_RAM_SOURCE: OnceLock<fn() -> Option<u64>> = OnceLock::new();

/// Installs a total-RAM source; only the first call wins. Production code
/// leaves the default (`detect_total_ram`).
pub fn set_total_ram_source(source: fn() -> Option<u64>) -> bool {
    TOTAL_RAM_SOURCE.set(source).is_ok()
}

/// Detects the RAM this process may use.
/// - Linux: `/proc/meminfo` `MemTotal`, lowered to the tightest cgroup memory
///   limit of the process (containers, systemd `MemoryMax=`).
/// - Windows: physical memory via `GlobalMemoryStatusEx` (`kernel32`).
/// - macOS: physical memory via `sysctlbyname("hw.memsize")`.
/// - Other platforms (or a missing/unreadable source): `None`, and the caller
///   falls back to the 128 MiB lower clamp.
pub fn detect_total_ram() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let host = read_linux_memtotal()?;
        Some(read_linux_cgroup_limit().map_or(host, |limit| limit.min(host)))
    }
    #[cfg(target_os = "windows")]
    {
        read_windows_total_ram()
    }
    #[cfg(target_os = "macos")]
    {
        read_macos_total_ram()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        None
    }
}

#[cfg(target_os = "windows")]
fn read_windows_total_ram() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    const _: () = assert!(std::mem::size_of::<MemoryStatusEx>() == 64);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }

    let mut status = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    // SAFETY: `status` is a valid stack-allocated `MEMORYSTATUSEX` with
    // `dw_length` set to its exact byte size as required by Win32.
    let ok = unsafe { GlobalMemoryStatusEx(&raw mut status) };
    (ok != 0 && status.ull_total_phys > 0).then_some(status.ull_total_phys)
}

#[cfg(target_os = "macos")]
fn read_macos_total_ram() -> Option<u64> {
    use std::ffi::{c_char, c_int, c_void};

    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> c_int;
    }

    let mut total: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    // SAFETY: `"hw.memsize"` is a static NUL-terminated C string, `total` is a
    // writable `u64` whose byte length is passed in `size`, and `newp` is null.
    let rc = unsafe {
        sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut total).cast::<c_void>(),
            &raw mut size,
            std::ptr::null(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<u64>() && total > 0).then_some(total)
}

#[cfg(target_os = "linux")]
fn read_linux_memtotal() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib = line["MemTotal:".len()..]
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kib.saturating_mul(1024))
}

/// Tightest memory limit over the process's cgroup and its ancestors
/// (cgroup v2 `memory.max`, or v1 `memory.limit_in_bytes`). `None` when
/// unlimited or unknown.
#[cfg(target_os = "linux")]
fn read_linux_cgroup_limit() -> Option<u64> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let mut best: Option<u64> = None;
    let mut keep = |v: Option<u64>| {
        if let Some(v) = v {
            best = Some(best.map_or(v, |b| b.min(v)));
        }
    };
    for line in cgroups.lines() {
        // "hierarchy-id:controllers:path"
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (root, file) = if controllers.is_empty() {
            ("/sys/fs/cgroup".to_string(), "memory.max")
        } else if controllers.split(',').any(|c| c == "memory") {
            ("/sys/fs/cgroup/memory".to_string(), "memory.limit_in_bytes")
        } else {
            continue;
        };
        let mut dir = std::path::PathBuf::from(format!("{root}{path}"));
        loop {
            keep(parse_cgroup_limit(
                &std::fs::read_to_string(dir.join(file)).unwrap_or_default(),
            ));
            if dir.as_os_str().len() <= root.len() || !dir.pop() {
                break;
            }
        }
    }
    best
}

/// A cgroup memory limit file: `max` (v2) or a huge value (v1) means none.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_cgroup_limit(raw: &str) -> Option<u64> {
    let v = raw.trim().parse::<u64>().ok()?;
    (v > 0 && v < (1u64 << 60)).then_some(v)
}

/// Effective automatic PAR2 RAM budget for this host:
/// `clamp(total RAM / 16, 128 MiB, 1 GiB)`, or 128 MiB when the total RAM
/// cannot be detected.
pub fn default_ram_bytes() -> u64 {
    let total = TOTAL_RAM_SOURCE.get().copied().unwrap_or(detect_total_ram)();
    total.map(budget_for).unwrap_or(AUTO_RAM_MIN_BYTES)
}

/// `clamp(total / 16, 128 MiB, 1 GiB)`, except that on a machine (or
/// container) too small for the 128 MiB floor the budget never exceeds a
/// quarter of its memory (PAR2 is then capped or skipped, not OOM-killed).
fn budget_for(total: u64) -> u64 {
    let floor = AUTO_RAM_MIN_BYTES.min(total / 4).max(1 << 20);
    (total / AUTO_RAM_DIVISOR).clamp(floor, AUTO_RAM_MAX_BYTES.max(floor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_scales_and_fits_small_containers() {
        const MIB: u64 = 1 << 20;
        assert_eq!(budget_for(64 * 1024 * MIB), 1024 * MIB, "capped at 1 GiB");
        assert_eq!(budget_for(8 * 1024 * MIB), 512 * MIB);
        assert_eq!(budget_for(1024 * MIB), 128 * MIB, "floor");
        assert_eq!(budget_for(256 * MIB), 64 * MIB, "a quarter of a small box");
        assert_eq!(budget_for(64 * MIB), 16 * MIB);
    }

    #[test]
    fn cgroup_limit_parsing() {
        assert_eq!(parse_cgroup_limit("536870912\n"), Some(512 << 20));
        assert_eq!(parse_cgroup_limit("max\n"), None, "v2 unlimited");
        assert_eq!(
            parse_cgroup_limit("9223372036854771712"),
            None,
            "v1 unlimited"
        );
        assert_eq!(parse_cgroup_limit(""), None);
        assert_eq!(parse_cgroup_limit("0"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detected_ram_never_exceeds_the_host() {
        if let (Some(host), Some(seen)) = (read_linux_memtotal(), detect_total_ram()) {
            assert!(seen <= host);
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn detects_real_host_ram_on_desktop_os() {
        let total = detect_total_ram().expect("host RAM should be detected");
        assert!(total >= 64 * 1024 * 1024, "unexpectedly small RAM: {total}");
        let budget = budget_for(total);
        assert!(
            (1024 * 1024..=AUTO_RAM_MAX_BYTES).contains(&budget),
            "budget out of range: {budget}"
        );
    }
}
