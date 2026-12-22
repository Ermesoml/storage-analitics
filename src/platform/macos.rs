use std::{
    collections::BTreeMap,
    ffi::{CString, OsString},
    fs, io,
    mem::MaybeUninit,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};

use super::{DriveInfo, display_text};

pub(crate) fn discover_drives() -> io::Result<Vec<DriveInfo>> {
    let mut drives = Vec::new();
    push_volume(&mut drives, PathBuf::from("/"), "Root".to_string());

    match fs::read_dir("/Volumes") {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = display_text(&entry.file_name().to_string_lossy());
                push_volume(&mut drives, path, name);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    drives.sort_by(|left, right| left.root.cmp(&right.root));
    drives.dedup_by(|left, right| left.root == right.root);
    Ok(drives)
}

fn push_volume(drives: &mut Vec<DriveInfo>, root: PathBuf, name: String) {
    if root != Path::new("/")
        && matches!(fs::canonicalize(&root), Ok(target) if target == Path::new("/"))
    {
        return;
    }
    if !fs::metadata(&root).is_ok_and(|metadata| metadata.is_dir()) {
        return;
    }

    let Ok(stats) = statfs_for_path(&root) else {
        return;
    };
    let block_size = u64::from(stats.f_bsize);
    let total_bytes = stats.f_blocks.saturating_mul(block_size);
    let free_bytes = stats.f_bavail.saturating_mul(block_size);
    let drive_type = file_system_type(&statfs_name(&stats.f_fstypename)).to_string();

    drives.push(DriveInfo {
        root,
        name,
        label: None,
        drive_type,
        total_bytes,
        free_bytes,
    });
}

pub(super) fn mount_boundaries() -> io::Result<BTreeMap<PathBuf, bool>> {
    let mut mounts = BTreeMap::new();
    for stats in read_mounts()? {
        let path = statfs_path(&stats.f_mntonname);
        if !path.is_absolute() {
            continue;
        }
        let virtual_fs = is_virtual_filesystem(&statfs_name(&stats.f_fstypename));
        mounts.insert(path, virtual_fs);
    }
    Ok(mounts)
}

fn statfs_for_path(path: &Path) -> io::Result<libc::statfs> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let mut stats = MaybeUninit::<libc::statfs>::uninit();
    // statfs writes the complete structure on success; the path is NUL-terminated.
    if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { stats.assume_init() })
}

fn read_mounts() -> io::Result<Vec<libc::statfs>> {
    let initial = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if initial < 0 {
        return Err(io::Error::last_os_error());
    }

    let initial = usize::try_from(initial)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut capacity = initial.saturating_add(8).max(8);

    loop {
        let mut buffer = Vec::with_capacity(capacity);
        buffer.resize_with(capacity, MaybeUninit::<libc::statfs>::uninit);
        let byte_len = capacity
            .checked_mul(std::mem::size_of::<libc::statfs>())
            .and_then(|len| i32::try_from(len).ok())
            .ok_or_else(|| io::Error::other("mount table is too large"))?;

        let count = unsafe {
            libc::getfsstat(
                buffer.as_mut_ptr().cast::<libc::statfs>(),
                byte_len,
                libc::MNT_NOWAIT,
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }

        let count = usize::try_from(count)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if count < capacity {
            // getfsstat filled only the first `count` entries on success.
            return Ok(buffer
                .into_iter()
                .take(count)
                .map(|entry| unsafe { entry.assume_init() })
                .collect());
        }

        capacity = capacity
            .checked_mul(2)
            .filter(|new_capacity| *new_capacity <= (1 << 20))
            .ok_or_else(|| io::Error::other("mount table is too large"))?;
    }
}

fn statfs_path(field: &[libc::c_char]) -> PathBuf {
    PathBuf::from(OsString::from_vec(statfs_bytes(field)))
}

fn statfs_name(field: &[libc::c_char]) -> String {
    String::from_utf8_lossy(&statfs_bytes(field)).into_owned()
}

fn statfs_bytes(field: &[libc::c_char]) -> Vec<u8> {
    field
        .iter()
        .take_while(|value| **value != 0)
        .map(|value| *value as u8)
        .collect()
}

fn is_virtual_filesystem(filesystem: &str) -> bool {
    matches!(
        filesystem,
        "devfs" | "autofs" | "fdesc" | "nullfs" | "volfs" | "procfs" | "tmpfs" | "mtmfs"
    )
}

fn file_system_type(filesystem: &str) -> &'static str {
    match filesystem {
        "apfs" | "hfs" => "local",
        "smbfs" | "afpfs" | "webdav" | "nfs" => "network",
        "exfat" | "msdos" | "ntfs" => "remov.",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_filesystem_types() {
        assert_eq!(file_system_type("apfs"), "local");
        assert_eq!(file_system_type("hfs"), "local");
        assert_eq!(file_system_type("smbfs"), "network");
        assert_eq!(file_system_type("exfat"), "remov.");
        assert_eq!(file_system_type("unknown"), "other");
    }

    #[test]
    fn detects_virtual_filesystems() {
        assert!(is_virtual_filesystem("devfs"));
        assert!(is_virtual_filesystem("autofs"));
        assert!(!is_virtual_filesystem("apfs"));
        assert!(!is_virtual_filesystem("smbfs"));
    }

    #[test]
    fn decodes_fixed_size_c_strings() {
        let field = [
            b'a' as libc::c_char,
            b'p' as libc::c_char,
            b'f' as libc::c_char,
            b's' as libc::c_char,
            0,
            0,
        ];
        assert_eq!(statfs_name(&field), "apfs");
    }

    #[test]
    fn decodes_non_utf8_mount_names() {
        let field = [0xffu8 as libc::c_char, 0xfeu8 as libc::c_char, 0];
        assert_eq!(statfs_path(&field).as_os_str().as_bytes(), b"\xff\xfe");
    }

    #[test]
    fn discovers_a_real_filesystem_with_usable_capacity() {
        let drives = discover_drives().unwrap();
        let root = drives
            .iter()
            .find(|drive| drive.root == Path::new("/"))
            .unwrap();
        assert!(root.total_bytes > 0);
        assert!(root.free_bytes <= root.total_bytes);
        assert!(drives.iter().all(|drive| drive.root != Path::new("/dev")));
        assert!(
            drives
                .iter()
                .all(|drive| drive.root != Path::new("/System/Volumes/Data"))
        );
    }

    #[test]
    fn mount_boundaries_include_root_and_virtual_filesystems() {
        let boundaries = mount_boundaries().unwrap();
        assert_eq!(boundaries.get(Path::new("/")), Some(&false));
        assert_eq!(boundaries.get(Path::new("/dev")), Some(&true));
    }
}
