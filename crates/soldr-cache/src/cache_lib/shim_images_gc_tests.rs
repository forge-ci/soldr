use super::*;
use kernal_api::fs::{set_file_mtime, FileTime};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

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

/// Child of the test below: stays alive until the parent closes its stdin.
#[test]
#[ignore = "helper for a_running_process_keeps_its_image"]
fn subprocess_use_image() {
    println!("ready");
    std::io::stdin().read_line(&mut String::new()).unwrap();
}

fn spawn_user(mut command: Command) -> std::process::Child {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let ready = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|line| line.contains("ready"));
    assert!(ready, "the helper never started");
    child
}

/// The real process table: each way a process can be using an image.
#[test]
fn a_running_process_keeps_its_image() {
    let (_temp, paths, now) = fixture();
    let directory = paths.root.join("v0.9.1/shims/images");
    // Digests no unrelated process can mention.
    let unique = now.duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let images: Vec<PathBuf> = (0..9)
        .map(|index| directory.join(format!("{unique:032x}{index:032x}")))
        .collect();
    for image in &images {
        fs::create_dir_all(image).unwrap();
    }
    let [argument, environment, directory_held, executable, unused] =
        [4, 5, 6, 7, 8].map(|index| images[index].clone());
    let exe = std::env::current_exe().unwrap();
    let staged = executable.join(exe.file_name().unwrap());
    if fs::hard_link(&exe, &staged).is_err() {
        fs::copy(&exe, &staged).unwrap();
    }
    let helper = |program: &Path| {
        let mut command = Command::new(program);
        command.args([
            "--ignored",
            "--exact",
            "cache_lib::shim_images_gc::tests::subprocess_use_image",
            "--nocapture",
        ]);
        command
    };
    let mut by_argument = helper(&exe);
    by_argument.arg(argument.join("zccache-soldr"));
    let mut by_environment = helper(&exe);
    by_environment.env("CC", environment.join("cc"));
    let mut by_directory = helper(&exe);
    by_directory.current_dir(&directory_held);
    let children = [
        spawn_user(by_argument),
        spawn_user(by_environment),
        spawn_user(by_directory),
        spawn_user(helper(&staged)),
    ];
    // Images 0..=3 are the newest four; the rest are past the grace period.
    for (index, image) in images.iter().enumerate() {
        let age = if index < 4 { index } else { 10 + index };
        let stamp = FileTime::from_system_time(now - DAY * age as u32);
        set_file_mtime(image, stamp).unwrap();
    }

    let report = sweep(&paths, now, MAX_AGE, &[]);
    let kept = [&argument, &environment, &directory_held, &executable].map(|path| path.exists());
    for mut child in children {
        drop(child.stdin.take());
        child.wait().unwrap();
    }

    assert_eq!(kept, [true; 4], "{report:?}");
    assert!(!unused.exists(), "{report:?}");
}
