use super::*;
use crate::cache_lib::artifact_lease::try_acquire_exclusive;
use crate::platform::fs::permissions::{make_dir_owner_writable, mode};

fn set_read_only(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).unwrap();
}

fn file(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![0u8; 4096]).unwrap();
}

#[test]
fn one_stuck_path_does_not_keep_the_rest() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    // Windows removes the entries of a read-only directory anyway.
    if mode(temp.path()).is_none() {
        return;
    }
    let target = temp.path().join("target");
    file(&target.join("stuck/held"));
    file(&target.join("other/leftover"));
    file(&target.join("debug/artifact"));
    set_read_only(&target.join("stuck"));
    set_read_only(&target.join("other"));
    // Stands for a directory whose mode may not be changed.
    let unlock = |dir: &Path| {
        if dir.ends_with("stuck") {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        } else {
            make_dir_owner_writable(dir)
        }
    };
    let lease = try_acquire_exclusive(&target).unwrap().unwrap();

    let removal = remove_unblocking(&target, 0, &lease.deletion_proof(), &unlock).unwrap();

    let TreeRemoval::Partial {
        blocked,
        freed_bytes,
        ..
    } = removal
    else {
        panic!("{removal:?}");
    };
    assert_eq!(blocked.as_path(), target.join("stuck/held"));
    assert!(freed_bytes >= 8192, "{freed_bytes}");
    assert!(target.join("stuck/held").exists());
    assert!(!target.join("other").exists());
    assert!(!target.join("debug").exists());
    make_dir_owner_writable(&target.join("stuck")).unwrap();
}

#[test]
fn a_link_out_of_the_tree_is_removed_and_its_destination_left_alone() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let outside = temp.path().join("outside");
    file(&outside.join("kept"));
    set_read_only(&outside);
    let before = mode(&outside);
    let target = temp.path().join("target");
    file(&target.join("locked/leftover"));
    crate::platform::fs::links::create(outside.to_str().unwrap(), &target.join("link"), true)
        .unwrap();
    set_read_only(&target.join("locked"));

    let removal = remove_dir_all_unblocking_exclusive(&target, 0).unwrap();

    assert!(matches!(removal, TreeRemoval::Removed), "{removal:?}");
    assert!(!target.exists());
    assert!(outside.join("kept").exists());
    assert_eq!(mode(&outside), before);
    make_dir_owner_writable(&outside).unwrap();
}
