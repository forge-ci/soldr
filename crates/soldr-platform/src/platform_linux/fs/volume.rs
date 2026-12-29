//! Linux volume identity, filesystem topology, btrfs subvolume detection, and
//! free-space probes.

use crate::platform::fs::volume::{DeviceId, FsTopology, SpacePoolId, VolumeKind};
use std::io;
use std::path::{Path, PathBuf};

const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
const BTRFS_FIRST_FREE_OBJECTID: u64 = 256;
const OVERLAYFS_SUPER_MAGIC: i64 = 0x794c_7630;
const EROFS_SUPER_MAGIC_V1: i64 = 0xE0F5_E1E2;
const SQUASHFS_MAGIC: i64 = 0x7371_7368;
const ISOFS_SUPER_MAGIC: i64 = 0x9660;

/// Volume identity for `path`: the reboot-stable [`SpacePoolId`] string
/// (`f_fsid` when non-zero, falling back to `st_dev` otherwise).
///
/// Using [`SpacePoolId`] ensures sibling btrfs subvolumes on the same
/// filesystem share one `volume_key` for quota accounting, emergency reclaim,
/// and persisted SQLite inventories across reboots (soldr#5828).
pub fn identity(path: &Path) -> Option<String> {
    space_pool_id(path).map(|pool| pool.to_volume_key())
}

/// Raw OS device id (`st_dev`) for `path` (or its nearest existing ancestor).
pub fn device_id(path: &Path) -> Option<DeviceId> {
    use std::os::unix::fs::MetadataExt;
    let existing = nearest_existing_path(path)?;
    let meta = std::fs::metadata(&existing).ok()?;
    Some(DeviceId::new(meta.dev()))
}

/// Shared physical space-pool identity for `path` (soldr#5828).
///
/// Uses `statvfs(2)` `f_fsid` when non-zero (shared by all btrfs subvolumes on
/// the same filesystem and stable across reboots), falling back to [`DeviceId`]
/// when `f_fsid == 0` (e.g. `tmpfs`).
pub fn space_pool_id(path: &Path) -> Option<SpacePoolId> {
    let existing = nearest_existing_path(path)?;
    let c_path = path_to_cstring(&existing)?;
    let fsid = statvfs_fsid(&c_path).unwrap_or(0);
    let dev = device_id(&existing);
    resolve_space_pool(fsid, dev)
}

/// Full filesystem topology for `path` (its nearest existing ancestor).
pub fn topology(path: &Path) -> FsTopology {
    let Some(existing) = nearest_existing_path(path) else {
        return FsTopology::Unknown;
    };
    let Some(c_path) = path_to_cstring(&existing) else {
        return FsTopology::Unknown;
    };
    let (read_only, fsid) = statvfs_flags_and_fsid(&c_path).unwrap_or((false, 0));
    let fs_magic = magic(&c_path);
    let dev = device_id(&existing).map(DeviceId::raw);
    classify_topology(fs_magic, read_only, fsid, dev)
}

/// Zero-spawn check whether `path` is a Btrfs subvolume root
/// (`statfs.f_type == BTRFS_SUPER_MAGIC`, directory, `st_ino == 256`).
pub fn is_btrfs_subvolume(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_dir() {
        return false;
    }
    let Some(c_path) = path_to_cstring(path) else {
        return false;
    };
    classify_btrfs_subvolume(magic(&c_path), meta.file_type().is_dir(), meta.ino())
}

/// Synchronously delete a confirmed Btrfs subvolume using kernel ioctls
/// (`BTRFS_IOC_SUBVOL_GETFLAGS`, `BTRFS_IOC_SUBVOL_SETFLAGS` to clear
/// `BTRFS_SUBVOL_RDONLY`, and `BTRFS_IOC_SNAP_DESTROY`), deleting any nested
/// subvolumes bottom-up first.
///
/// Returns `InvalidInput` if `path` is not a Btrfs subvolume.
pub fn delete_btrfs_subvolume_sync(path: &Path) -> io::Result<()> {
    if !is_btrfs_subvolume(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a btrfs subvolume", path.display()),
        ));
    }
    delete_btrfs_subvolume_recursive(path)
}

#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "x86",
    target_arch = "arm",
    target_arch = "riscv64"
))]
fn delete_btrfs_subvolume_recursive(path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::AsRawFd as _;

    const BTRFS_SUBVOL_RDONLY: u64 = 1 << 1;
    // _IOR(0x94, 25, u64)
    const BTRFS_IOC_SUBVOL_GETFLAGS: libc::c_ulong = 0x8008_9419;
    // _IOW(0x94, 26, u64)
    const BTRFS_IOC_SUBVOL_SETFLAGS: libc::c_ulong = 0x4008_941a;
    // _IOW(0x94, 15, struct btrfs_ioctl_vol_args { fd: i64, name: [c_char; 4088] })
    const BTRFS_IOC_SNAP_DESTROY: libc::c_ulong = 0x5000_940f;
    const BTRFS_VOL_NAME_MAX: usize = 4087;

    #[repr(C)]
    struct BtrfsIoctlVolArgs {
        fd: i64,
        name: [libc::c_char; BTRFS_VOL_NAME_MAX + 1],
    }

    // Step 1: clear read-only flag if set so nested deletes and removal work.
    {
        let dir = open_directory_nofollow(path)?;
        let mut flags: u64 = 0;
        // SAFETY: `dir` is a valid open directory fd on btrfs; `flags` is an
        // initialized `u64` out pointer for BTRFS_IOC_SUBVOL_GETFLAGS.
        let rc = unsafe {
            libc::ioctl(
                dir.as_raw_fd(),
                BTRFS_IOC_SUBVOL_GETFLAGS as libc::Ioctl,
                &mut flags as *mut u64,
            )
        };
        if rc == 0 && (flags & BTRFS_SUBVOL_RDONLY) != 0 {
            let writable_flags = flags & !BTRFS_SUBVOL_RDONLY;
            // SAFETY: `dir` is a valid btrfs subvolume fd and `writable_flags`
            // is a valid `u64` pointer for BTRFS_IOC_SUBVOL_SETFLAGS.
            let set_rc = unsafe {
                libc::ioctl(
                    dir.as_raw_fd(),
                    BTRFS_IOC_SUBVOL_SETFLAGS as libc::Ioctl,
                    &writable_flags as *const u64,
                )
            };
            if set_rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }

    // Step 2: destroy any nested subvolumes bottom-up.
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let child = entry.path();
            if is_btrfs_subvolume(&child) {
                delete_btrfs_subvolume_recursive(&child)?;
            }
        }
    }

    // Step 3: issue BTRFS_IOC_SNAP_DESTROY against the parent directory fd.
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "btrfs subvolume has no parent directory: {}",
                path.display()
            ),
        )
    })?;
    let name_bytes = path
        .file_name()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("btrfs subvolume has no file name: {}", path.display()),
            )
        })?
        .as_bytes();
    if name_bytes.is_empty() || name_bytes.len() > BTRFS_VOL_NAME_MAX || name_bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid btrfs subvolume name: {}", path.display()),
        ));
    }

    let parent_fd = open_directory_nofollow(parent)?;
    let mut args = BtrfsIoctlVolArgs {
        fd: 0,
        name: [0; BTRFS_VOL_NAME_MAX + 1],
    };
    for (slot, &byte) in args.name.iter_mut().zip(name_bytes.iter()) {
        *slot = byte as libc::c_char;
    }

    // SAFETY: `parent_fd` is an open directory fd on the parent of the btrfs
    // subvolume and `args` is a properly initialized `btrfs_ioctl_vol_args`.
    let rc = unsafe {
        libc::ioctl(
            parent_fd.as_raw_fd(),
            BTRFS_IOC_SNAP_DESTROY as libc::Ioctl,
            &args as *const BtrfsIoctlVolArgs,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "x86",
    target_arch = "arm",
    target_arch = "riscv64"
)))]
fn delete_btrfs_subvolume_recursive(path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "direct btrfs subvolume ioctl is unsupported on this architecture: {}",
            path.display()
        ),
    ))
}

#[cfg(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "x86",
    target_arch = "arm",
    target_arch = "riscv64"
))]
fn open_directory_nofollow(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// Free space on the volume containing `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    kernal_api::platform::resources::available_space(path)
}

fn nearest_existing_path(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    abs.ancestors()
        .find(|candidate| candidate.exists())
        .map(|existing| std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf()))
}

fn path_to_cstring(path: &Path) -> Option<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt as _;
    std::ffi::CString::new(path.as_os_str().as_bytes()).ok()
}

/// The nearest existing ancestor of `path`, NUL-terminated.
fn existing_c_path(path: &Path) -> Option<std::ffi::CString> {
    let existing = nearest_existing_path(path).unwrap_or_else(|| PathBuf::from("/"));
    path_to_cstring(&existing)
}

/// Filesystem magic number from `statfs(2)`.
fn magic(c_path: &std::ffi::CStr) -> Option<i64> {
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `fs` is a valid out pointer;
    // `assume_init` runs only after statfs returned 0 and filled it.
    if unsafe { libc::statfs(c_path.as_ptr(), fs.as_mut_ptr()) } == 0 {
        #[expect(
            clippy::allow_attributes,
            reason = "f_type width varies across Linux libc/arch targets so unnecessary_cast only fires on some targets"
        )]
        #[allow(
            clippy::unnecessary_cast,
            reason = "f_type is i64 on x86_64 glibc but unsigned or narrower on musl/other arches"
        )]
        Some(unsafe { fs.assume_init() }.f_type as i64)
    } else {
        None
    }
}

fn statvfs_flags_and_fsid(c_path: &std::ffi::CStr) -> Option<(bool, u64)> {
    let mut vfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `vfs` is a valid out pointer;
    // `assume_init` runs only after statvfs returned 0 and filled it.
    if unsafe { libc::statvfs(c_path.as_ptr(), vfs.as_mut_ptr()) } == 0 {
        let vfs = unsafe { vfs.assume_init() };
        let read_only = (vfs.f_flag & libc::ST_RDONLY) != 0;
        #[expect(
            clippy::allow_attributes,
            reason = "f_fsid width varies across Linux targets (u64 on 64-bit, u32 on 32-bit)"
        )]
        #[allow(
            clippy::unnecessary_cast,
            reason = "c_ulong is u64 on x86_64 Linux but u32 on 32-bit targets"
        )]
        let fsid = vfs.f_fsid as u64;
        Some((read_only, fsid))
    } else {
        None
    }
}

fn statvfs_fsid(c_path: &std::ffi::CStr) -> Option<u64> {
    statvfs_flags_and_fsid(c_path).map(|(_, fsid)| fsid)
}

fn resolve_space_pool(fsid: u64, dev: Option<DeviceId>) -> Option<SpacePoolId> {
    if fsid != 0 {
        Some(SpacePoolId::FsId(fsid))
    } else {
        dev.map(SpacePoolId::Device)
    }
}

fn classify_topology(
    fs_magic: Option<i64>,
    read_only: bool,
    fsid: u64,
    dev: Option<u64>,
) -> FsTopology {
    if read_only
        || matches!(
            fs_magic,
            Some(EROFS_SUPER_MAGIC_V1 | SQUASHFS_MAGIC | ISOFS_SUPER_MAGIC | OVERLAYFS_SUPER_MAGIC)
        )
    {
        return FsTopology::OverlayOrReadOnly;
    }
    let Some(raw_dev) = dev else {
        return FsTopology::Unknown;
    };
    let dev_id = DeviceId::new(raw_dev);
    let pool = if fsid != 0 {
        SpacePoolId::FsId(fsid)
    } else {
        SpacePoolId::Device(dev_id)
    };
    match fs_magic {
        Some(BTRFS_SUPER_MAGIC) => FsTopology::CheckpointingBtrfs { pool, dev: dev_id },
        Some(magic) => FsTopology::NonCheckpointing {
            magic,
            pool,
            dev: dev_id,
        },
        None => FsTopology::Unknown,
    }
}

fn classify_btrfs_subvolume(fs_magic: Option<i64>, is_dir: bool, ino: u64) -> bool {
    is_dir && fs_magic == Some(BTRFS_SUPER_MAGIC) && ino == BTRFS_FIRST_FREE_OBJECTID
}

/// Whether files written below `path` may live in memory (soldr#5373). True
/// for tmpfs and ramfs, and for overlayfs because its upper may be a tmpfs.
pub fn may_use_memory(path: &Path) -> bool {
    existing_c_path(path)
        .and_then(|c_path| magic(&c_path))
        .is_some_and(magic_may_use_memory)
}

fn magic_may_use_memory(magic: i64) -> bool {
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58f6;
    matches!(magic, TMPFS_MAGIC | RAMFS_MAGIC | OVERLAYFS_SUPER_MAGIC)
}

/// Classify the filesystem holding `path` (its nearest existing ancestor).
pub fn kind(path: &Path) -> VolumeKind {
    let Some(c_path) = existing_c_path(path) else {
        return VolumeKind::Writable;
    };
    let read_only = statvfs_flags_and_fsid(&c_path).is_some_and(|(ro, _)| ro);
    classify(magic(&c_path), read_only)
}

fn classify(magic: Option<i64>, read_only: bool) -> VolumeKind {
    match magic {
        _ if read_only => VolumeKind::ReadOnly,
        Some(EROFS_SUPER_MAGIC_V1 | SQUASHFS_MAGIC | ISOFS_SUPER_MAGIC) => VolumeKind::ReadOnly,
        Some(OVERLAYFS_SUPER_MAGIC) => VolumeKind::CopyOnWriteOverlay,
        Some(_) | None => VolumeKind::Writable,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify, classify_btrfs_subvolume, classify_topology, magic_may_use_memory,
        resolve_space_pool, BTRFS_FIRST_FREE_OBJECTID, BTRFS_SUPER_MAGIC,
    };
    use crate::platform::fs::volume::{DeviceId, FsTopology, SpacePoolId, VolumeKind};

    #[test]
    fn overlay_and_read_only_filesystems_are_not_writable_link_sources() {
        assert_eq!(
            classify(Some(0x794c_7630), false),
            VolumeKind::CopyOnWriteOverlay
        );
        assert_eq!(classify(Some(0xE0F5_E1E2), false), VolumeKind::ReadOnly);
        assert_eq!(classify(Some(0xEF53), true), VolumeKind::ReadOnly);
        assert_eq!(classify(Some(0xEF53), false), VolumeKind::Writable);
        assert_eq!(classify(None, false), VolumeKind::Writable);
    }

    #[test]
    fn tmpfs_and_overlay_may_use_memory_and_disks_do_not() {
        for magic in [0x0102_1994, 0x8584_58f6, 0x794c_7630] {
            assert!(magic_may_use_memory(magic), "{magic:#x}");
        }
        // ext4, xfs, btrfs.
        for magic in [0xEF53, 0x5846_5342, 0x9123_683E] {
            assert!(!magic_may_use_memory(magic), "{magic:#x}");
        }
    }

    #[test]
    fn synthetic_btrfs_subvolumes_with_distinct_st_dev_and_shared_fsid_unify_space_pool() {
        let shared_fsid = 0x1234_5678_9abc_def0;
        let subvol_home = classify_topology(Some(BTRFS_SUPER_MAGIC), false, shared_fsid, Some(40));
        let subvol_work = classify_topology(Some(BTRFS_SUPER_MAGIC), false, shared_fsid, Some(41));

        assert_eq!(
            subvol_home,
            FsTopology::CheckpointingBtrfs {
                pool: SpacePoolId::FsId(shared_fsid),
                dev: DeviceId::new(40),
            }
        );
        assert_eq!(
            subvol_work,
            FsTopology::CheckpointingBtrfs {
                pool: SpacePoolId::FsId(shared_fsid),
                dev: DeviceId::new(41),
            }
        );
        assert!(subvol_home.same_space_pool(&subvol_work));
        assert!(subvol_home.same_reflink_domain(&subvol_work));
        assert!(!subvol_home.same_rename_domain(&subvol_work));
        assert_eq!(
            subvol_home.space_pool().unwrap().to_volume_key(),
            subvol_work.space_pool().unwrap().to_volume_key()
        );
    }

    #[test]
    fn zero_fsid_falls_back_to_device_id_for_virtual_filesystems() {
        let tmpfs = classify_topology(Some(0x0102_1994), false, 0, Some(77));
        assert_eq!(
            tmpfs,
            FsTopology::NonCheckpointing {
                magic: 0x0102_1994,
                pool: SpacePoolId::Device(DeviceId::new(77)),
                dev: DeviceId::new(77),
            }
        );
        assert_eq!(
            resolve_space_pool(0, Some(DeviceId::new(77))),
            Some(SpacePoolId::Device(DeviceId::new(77)))
        );
        assert_eq!(
            resolve_space_pool(0x99, Some(DeviceId::new(77))),
            Some(SpacePoolId::FsId(0x99))
        );
    }

    #[test]
    fn overlay_and_readonly_classify_as_overlay_or_read_only() {
        assert_eq!(
            classify_topology(Some(0x794c_7630), false, 0x10, Some(5)),
            FsTopology::OverlayOrReadOnly
        );
        assert_eq!(
            classify_topology(Some(BTRFS_SUPER_MAGIC), true, 0x10, Some(5)),
            FsTopology::OverlayOrReadOnly
        );
        assert_eq!(
            classify_topology(Some(0xE0F5_E1E2), false, 0x10, Some(5)),
            FsTopology::OverlayOrReadOnly
        );
        assert_eq!(
            classify_topology(None, false, 0, Some(5)),
            FsTopology::Unknown
        );
    }

    #[test]
    fn btrfs_subvolume_classification_requires_magic_dir_and_inode_256() {
        assert!(classify_btrfs_subvolume(
            Some(BTRFS_SUPER_MAGIC),
            true,
            BTRFS_FIRST_FREE_OBJECTID
        ));
        assert!(!classify_btrfs_subvolume(
            Some(BTRFS_SUPER_MAGIC),
            true,
            257
        ));
        assert!(!classify_btrfs_subvolume(
            Some(BTRFS_SUPER_MAGIC),
            false,
            BTRFS_FIRST_FREE_OBJECTID
        ));
        assert!(!classify_btrfs_subvolume(
            Some(0xEF53),
            true,
            BTRFS_FIRST_FREE_OBJECTID
        ));
    }

    #[test]
    fn live_temp_dir_reports_non_empty_identity_and_space_pool() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let pool = super::space_pool_id(dir.path()).expect("space pool");
        assert_eq!(super::identity(dir.path()), Some(pool.to_volume_key()));
        assert!(super::device_id(dir.path()).is_some());
        assert_ne!(super::topology(dir.path()), FsTopology::Unknown);
        // Non-existent child under existing dir still resolves via nearest ancestor.
        let nonexistent = dir.path().join("does-not-exist/nested");
        assert_eq!(super::space_pool_id(&nonexistent), Some(pool));
    }
}
