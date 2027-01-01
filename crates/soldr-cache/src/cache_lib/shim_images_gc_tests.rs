use super::*;
use kernal_api::fs::{set_file_mtime, FileTime};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Images aged `ages` days, newest first as given.
fn images(paths: &SoldrPaths, now: SystemTime, ages: &[u64]) -> Vec<PathBuf> {
    let directory = paths.root.join("v0.9.1/shims/images");
    ages.iter()
        .map(|&days| {
            let image = directory.join(format!("{days:064x}"));
            fs::create_dir_all(&image).unwrap();
            fs::write(image.join("zccache-soldr"), b"binary").unwrap();
            let stamp = FileTime::from_system_time(now - DAY * days as u32);
            set_file_mtime(&image, stamp).unwrap();
            image
        })
        .collect()
}

fn fixture() -> (kernal_api::fs::TemporaryDirectory, SoldrPaths, SystemTime) {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
    (temp, paths, SystemTime::now())
}

fn nothing(needles: &[String]) -> Option<Vec<bool>> {
    Some(vec![false; needles.len()])
}

#[test]
fn keeps_young_in_use_and_leased_images_and_unrelated_directories() {
    let (_temp, paths, now) = fixture();
    // Days 0..=3 are the newest four.
    let made = images(&paths, now, &[0, 1, 2, 3, 10, 11, 12]);
    let unrelated = paths.root.join("v0.9.1/shims/images/notes");
    fs::create_dir_all(&unrelated).unwrap();
    let _leased = crate::cache_lib::artifact_lease::acquire_use(&made[5]).unwrap();
    let in_use = |needles: &[String]| {
        Some(
            needles
                .iter()
                .map(|needle| *needle == format!("{:064x}", 12))
                .collect(),
        )
    };
    let report = sweep_with(&paths, now, MAX_AGE, &[], &in_use);
    assert!(!made[4].exists(), "{report:?}");
    assert!(made[5].exists(), "leased: {report:?}");
    assert!(made[6].exists(), "in use: {report:?}");
    assert!(unrelated.exists());
    assert_eq!(report.removed, 1, "{report:?}");
}

#[test]
fn an_unreadable_process_table_keeps_everything() {
    let (_temp, paths, now) = fixture();
    let made = images(&paths, now, &[10, 11, 12, 13, 14, 15]);
    let report = sweep_with(&paths, now, MAX_AGE, &[], &|_| None);
    assert!(made.iter().all(|image| image.exists()), "{report:?}");
}

#[test]
fn a_resolved_image_counts_as_used_now() {
    let (_temp, paths, now) = fixture();
    let made = images(&paths, now, &[10, 11, 12, 13, 14]);
    stamp_use(&made[4]).unwrap();
    sweep_with(&paths, SystemTime::now(), MAX_AGE, &[], &nothing);
    assert!(made[4].exists());
    assert!(!made[3].exists());
}

/// A process may pick an image up between the listing and the deletion.
#[test]
fn an_image_taken_into_use_after_the_listing_is_kept() {
    let (_temp, paths, now) = fixture();
    let made = images(&paths, now, &[10, 11, 12, 13, 14]);
    let calls = std::cell::Cell::new(0);
    let later = |needles: &[String]| {
        calls.set(calls.get() + 1);
        Some(vec![calls.get() > 1; needles.len()])
    };
    let report = sweep_with(&paths, now, MAX_AGE, &[], &later);
    assert!(made[4].exists(), "{report:?}");
}
