//! Whether a volume can keep several copies of a file in the same blocks,
//! which makes further workspaces of a repository nearly free.

use std::path::Path;

/// `None` when that cannot be told. `path` itself need not exist.
pub fn shares_blocks(path: &Path) -> Option<bool> {
    let dir = path.ancestors().find(|p| p.is_dir())?;
    imp::shares_blocks(&dir.canonicalize().ok()?)
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};

    /// `FILE_SUPPORTS_BLOCK_REFCOUNTING`: ReFS and Dev Drive.
    const BLOCK_REFCOUNTING: u32 = 0x0800_0000;

    pub fn shares_blocks(dir: &Path) -> Option<bool> {
        let dir: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let mut volume = [0u16; 1024];
        let mut flags = 0u32;
        // SAFETY: both strings end with a zero, and the length passed is the
        // buffer's; the parameters left out may be null.
        let ok = unsafe {
            GetVolumePathNameW(dir.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) != 0
                && GetVolumeInformationW(
                    volume.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut flags,
                    std::ptr::null_mut(),
                    0,
                ) != 0
        };
        ok.then_some(flags & BLOCK_REFCOUNTING != 0)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::Path;

    pub fn shares_blocks(dir: &Path) -> Option<bool> {
        let mounts = std::fs::read_to_string("/proc/self/mounts").ok()?;
        super::in_mounts(&mounts, dir)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    pub fn shares_blocks(_: &std::path::Path) -> Option<bool> {
        None
    }
}

/// Looks `dir` up in the format of `/proc/self/mounts`.
#[cfg(any(target_os = "linux", test))]
fn in_mounts(mounts: &str, dir: &Path) -> Option<bool> {
    let (_, fs) = mounts
        .lines()
        .filter_map(|l| {
            let mut f = l.split(' ').skip(1);
            let at = f.next()?.replace("\\040", " ");
            dir.starts_with(&at).then_some((at.len(), f.next()?))
        })
        // The last of several mounts at one place is the visible one.
        .max_by_key(|m| m.0)?;
    match fs {
        "btrfs" | "bcachefs" => Some(true),
        // Only when it was formatted for that.
        "xfs" => None,
        _ => Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_systems() {
        let m = "/dev/a / ext4 rw 0 0\n/dev/b /home btrfs rw 0 0\n/dev/c /home/my\\040disk xfs rw 0 0\n";
        let of = |p: &str| in_mounts(m, Path::new(p));
        assert_eq!(of("/etc"), Some(false));
        assert_eq!(of("/home/ann"), Some(true));
        assert_eq!(of("/home/my disk/x"), None);
        assert_eq!(of("/homeless"), Some(false));
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn missing_folders_ask_the_nearest_one() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(
            shares_blocks(&t.path().join("a/b/c")),
            shares_blocks(t.path())
        );
    }
}
