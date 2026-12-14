//! File system side of the renamer: renames that never replace an existing
//! file, name validation and conflict detection.
//!
//! * macOS: `renamex_np(RENAME_EXCL)`; Linux: `renameat2(RENAME_NOREPLACE)`;
//!   Windows: `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`. All three
//!   fail atomically when the target exists.
//! * Where the file system does not support those (some network or FAT
//!   volumes), a hard link + unlink keeps the same guarantee; as a last
//!   resort the target is checked right before a plain rename.
//! * Renames that only change letter case go through a temporary name, so
//!   they work on case-insensitive volumes too.

use std::io;
use std::path::{Path, PathBuf};

/// Renames `from` to `to`; fails with `AlreadyExists` instead of replacing.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    if same_file(from, to) {
        if from.as_os_str() == to.as_os_str() {
            return Ok(());
        }
        // same file, different spelling: a case-only rename
        let tmp = temp_sibling(from)?;
        atomic_no_replace(from, &tmp)?;
        if let Err(e) = atomic_no_replace(&tmp, to) {
            let _ = atomic_no_replace(&tmp, from);
            return Err(e);
        }
        return Ok(());
    }
    if to.symlink_metadata().is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "target exists",
        ));
    }
    atomic_no_replace(from, to)
}

fn temp_sibling(path: &Path) -> io::Result<PathBuf> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
    for i in 0..1000u32 {
        let candidate = dir.join(format!(".reborn-rename-{}-{i}.tmp", std::process::id()));
        if candidate.symlink_metadata().is_err() {
            return Ok(candidate);
        }
    }
    Err(io::Error::other("no free temporary name"))
}

/// True when both paths name the same existing file (same device/inode, or
/// the same file index on Windows).
pub fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (a.symlink_metadata(), b.symlink_metadata()) {
            (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(x), Ok(y)) => {
                x.to_string_lossy().to_lowercase() == y.to_string_lossy().to_lowercase()
            }
            _ => false,
        }
    }
}

#[cfg(not(windows))]
fn fallback(from: &Path, to: &Path) -> io::Result<()> {
    // hard link fails atomically when `to` exists
    match std::fs::hard_link(from, to) {
        Ok(()) => {
            if let Err(e) = std::fs::remove_file(from) {
                let _ = std::fs::remove_file(to);
                return Err(e);
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            if to.symlink_metadata().is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "target exists",
                ));
            }
            std::fs::rename(from, to)
        }
    }
}

#[cfg(target_vendor = "apple")]
fn atomic_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let f = CString::new(from.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let t = CString::new(to.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: both pointers are valid NUL-terminated paths for the call.
    let r = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOTSUP) | Some(libc::EINVAL) => fallback(from, to),
        _ => Err(e),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn atomic_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let f = CString::new(from.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let t = CString::new(to.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: both pointers are valid NUL-terminated paths for the call.
    let r = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            libc::RENAME_NOREPLACE as _,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::ENOTSUP) => fallback(from, to),
        _ => Err(e),
    }
}

#[cfg(windows)]
fn atomic_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (f, t) = (wide(from), wide(to));
    // SAFETY: both buffers are NUL-terminated UTF-16 paths. Without
    // MOVEFILE_REPLACE_EXISTING the call fails if `to` exists.
    let ok = unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(unix, windows)))]
fn atomic_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    fallback(from, to)
}

#[cfg(all(
    unix,
    not(any(target_vendor = "apple", target_os = "linux", target_os = "android"))
))]
fn atomic_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    fallback(from, to)
}

/// Why a proposed file name cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameProblem {
    Empty,
    TooLong,
    Reserved,
    BadCharacter,
}

/// Longest file or folder name, in bytes, every common file system takes.
pub const MAX_NAME_BYTES: usize = 255;

/// `name` cut to at most `max` bytes, on a character boundary, without the
/// separators the cut leaves at the end. Unchanged when it already fits.
pub fn shorten(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    let mut end = max;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end]
        .trim_end_matches(|c: char| c.is_whitespace() || " .,-_([{".contains(c))
        .to_string()
}

/// Checks one path component against the rules of all three platforms, so
/// names stay portable between them.
pub fn check_component(name: &str) -> Result<(), NameProblem> {
    if name.trim().is_empty() || name == "." || name == ".." {
        return Err(NameProblem::Empty);
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(NameProblem::TooLong);
    }
    if name.chars().any(|c| {
        matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
    }) {
        return Err(NameProblem::BadCharacter);
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err(NameProblem::BadCharacter);
    }
    let stem = name.split('.').next().unwrap_or("").trim().to_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved {
        return Err(NameProblem::Reserved);
    }
    Ok(())
}

/// Key to compare targets: case-insensitive (macOS and Windows volumes
/// usually are), Unicode-insensitive enough for the names we produce.
pub fn compare_key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_replaces() {
        let dir = tempfile::tempdir().expect("tmp");
        let a = dir.path().join("a.mkv");
        let b = dir.path().join("b.mkv");
        std::fs::write(&a, b"A").expect("write");
        std::fs::write(&b, b"B").expect("write");
        let e = rename_no_replace(&a, &b).expect_err("must not replace");
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&b).expect("read"), b"B");
        assert_eq!(std::fs::read(&a).expect("read"), b"A");

        let c = dir.path().join("c.mkv");
        rename_no_replace(&a, &c).expect("rename");
        assert!(!a.exists());
        assert_eq!(std::fs::read(&c).expect("read"), b"A");
    }

    #[test]
    fn atomic_refuses_existing_target() {
        let dir = tempfile::tempdir().expect("tmp");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"A").expect("write");
        std::fs::write(&b, b"B").expect("write");
        // bypass the pre-check: the system call itself must refuse
        assert!(atomic_no_replace(&a, &b).is_err());
        assert_eq!(std::fs::read(&b).expect("read"), b"B");
    }

    #[test]
    fn case_only_rename() {
        let dir = tempfile::tempdir().expect("tmp");
        let a = dir.path().join("movie.mkv");
        std::fs::write(&a, b"A").expect("write");
        let b = dir.path().join("Movie.mkv");
        rename_no_replace(&a, &b).expect("rename");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Movie.mkv".to_string()]);
    }

    #[test]
    fn components() {
        assert!(check_component("Dune (2021) [tmdbid=438631] 1080p.mkv").is_ok());
        assert_eq!(check_component(""), Err(NameProblem::Empty));
        assert_eq!(check_component("a/b"), Err(NameProblem::BadCharacter));
        assert_eq!(check_component("x."), Err(NameProblem::BadCharacter));
        assert_eq!(check_component("CON.mkv"), Err(NameProblem::Reserved));
        assert_eq!(check_component("COM1"), Err(NameProblem::Reserved));
        assert!(check_component("COM0").is_ok());
        assert!(check_component("Console.mkv").is_ok());
        assert_eq!(check_component(&"a".repeat(256)), Err(NameProblem::TooLong));
    }

    #[test]
    fn shortens_on_char_boundaries() {
        assert_eq!(shorten("Dune (2021)", 255), "Dune (2021)");
        assert_eq!(shorten("Dune (2021)", 6), "Dune");
        // «ガ» takes three bytes: never cut in half
        assert_eq!(shorten("aガンダム", 2), "a");
        let long = format!("{} (720p)", "ガ".repeat(100));
        let short = shorten(&long, MAX_NAME_BYTES);
        assert!(short.len() <= MAX_NAME_BYTES);
        assert!(check_component(&short).is_ok());
    }
}
