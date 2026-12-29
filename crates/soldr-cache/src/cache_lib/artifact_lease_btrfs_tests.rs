//! Tests for topology-aware btrfs subvolume reaping in [`super`] (ADV1-12, soldr#5828).

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn readonly_btrfs_subvolume_is_dispatched_to_subvol_deleter_instead_of_erofs_loop() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let subvol = temp.path().join("ro-snap");
    fs::create_dir_all(&subvol).unwrap();
    fs::write(subvol.join("payload"), b"immutable").unwrap();

    let plain_calls = AtomicUsize::new(0);
    let btrfs_calls = AtomicUsize::new(0);
    remove_dir_topology_aware(
        &subvol,
        |p| p == subvol,
        |_p| {
            plain_calls.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::from(io::ErrorKind::ReadOnlyFilesystem))
        },
        |p| {
            btrfs_calls.fetch_add(1, Ordering::SeqCst);
            fs::remove_dir_all(p)
        },
    )
    .expect("btrfs subvolume handler must clear ro and delete subvolume");

    assert_eq!(plain_calls.load(Ordering::SeqCst), 0);
    assert_eq!(btrfs_calls.load(Ordering::SeqCst), 1);
    assert!(!subvol.exists());
}

#[test]
fn nested_readonly_btrfs_subvolume_recovers_after_erofs_and_clears_pending_record() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let books = LeaseDirectory::at(temp.path().join("books")).unwrap();
    let staging = temp.path().join(format!("{STAGING_PREFIX}999-abc-1"));
    let nested_subvol = staging.join("base-snap");
    fs::create_dir_all(&nested_subvol).unwrap();
    fs::write(nested_subvol.join("file"), b"ro").unwrap();

    let record = books.record_pending(&staging).expect("record pending");
    assert!(record.is_file());

    let btrfs_deleted = AtomicUsize::new(0);
    let reaped = books.reap_pending_with(|path, _proof| {
        remove_dir_topology_aware(
            path,
            |p| p == nested_subvol,
            |p| {
                if nested_subvol.exists() {
                    Err(io::Error::from(io::ErrorKind::ReadOnlyFilesystem))
                } else {
                    fs::remove_dir_all(p)
                }
            },
            |p| {
                btrfs_deleted.fetch_add(1, Ordering::SeqCst);
                fs::remove_dir_all(p)
            },
        )
    });

    assert_eq!(reaped, 1);
    assert_eq!(btrfs_deleted.load(Ordering::SeqCst), 1);
    assert!(!staging.exists());
    assert!(
        !record.exists(),
        "pending record must be removed after btrfs subvolume cleanup"
    );
}
