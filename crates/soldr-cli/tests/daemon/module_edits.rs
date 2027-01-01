//! An edited source file must never be answered with old compiler output
//! (soldr#5971).

use super::*;

/// Every way the fixture reaches a source file other than its crate root.
const MODULE_FILES: [&str; 4] = [
    "src/plain.rs",
    "src/plain/nested.rs",
    "elsewhere/custom.rs",
    "src/included.in",
];

fn module_text(file: &str, value: &str) -> String {
    match file {
        "src/plain.rs" => format!("pub mod nested;\npub const V: u32 = {value};\n"),
        "src/included.in" => value.to_string(),
        _ => format!("pub const V: u32 = {value};\n"),
    }
}

/// soldr#5971: an edited non-root module must reach the next build, test and
/// clippy, with a new target directory and after a daemon restart.
#[test]
fn a_changed_module_is_never_replayed() {
    let Some(fixture) = ModuleFixture::new("changed-module") else {
        return;
    };
    fixture.assert_cargo("cold", "test", true);
    fixture.assert_cargo("cold", "clippy", true);

    for (index, file) in MODULE_FILES.into_iter().enumerate() {
        // Same size and mtime, so only the content gives the edit away. Cargo
        // trusts the mtime, so the target directory has to be new.
        fixture.edit_keeping_mtime(file, &module_text(file, "2222"));
        fixture.write("expected.txt", &(1111 * (5 + index)).to_string());
        fixture.assert_cargo(&format!("value-{index}"), "test", true);

        let verb = if index % 2 == 0 { "clippy" } else { "build" };
        fixture.edit_keeping_mtime(file, &module_text(file, "\"no\""));
        let output = fixture.assert_cargo(&format!("broken-{index}"), verb, false);
        assert!(output.contains("E0308"), "{verb} {file}: {output}");

        fixture.edit_keeping_mtime(file, &module_text(file, "2222"));
        fixture.assert_cargo(&format!("fixed-{index}"), verb, true);
        if index == 1 {
            fixture.guard.stop_and_assert_exited();
        }
    }

    // Rebase-style: every file changes at once under a target directory that
    // is already built, without and then with a daemon restart in between.
    for (value, restart) in [(3333, false), (4444, true)] {
        for file in MODULE_FILES {
            fixture.write(file, &module_text(file, &value.to_string()));
        }
        fixture.write("expected.txt", &(4 * value).to_string());
        if restart {
            fixture.guard.stop_and_assert_exited();
        }
        for verb in ["test", "clippy"] {
            fixture.assert_cargo("cold", verb, true);
        }
    }
}

/// soldr#5971: the error for a missing module must not outlive the missing file.
#[test]
fn a_module_file_added_after_an_error_is_seen() {
    let Some(fixture) = ModuleFixture::new("added-module") else {
        return;
    };
    fixture.write(
        "src/plain.rs",
        "pub mod nested;\npub mod late;\npub const V: u32 = late::V;\n",
    );
    for verb in ["check", "clippy"] {
        let output = fixture.assert_cargo(&format!("{verb}-missing"), verb, false);
        assert!(output.contains("E0583"), "{verb}: {output}");
    }
    fixture.write("src/plain/late.rs", "pub const V: u32 = 1111;\n");
    for verb in ["check", "clippy"] {
        fixture.assert_cargo(&format!("{verb}-added"), verb, true);
    }
}

/// soldr#5971: when a module changes while rustc runs, the output belongs to
/// the old text and must not be stored under the new text's key. Once stored
/// there, it survives a clean, a restart and a new target directory.
#[test]
fn an_edit_during_the_compile_is_never_replayed() {
    let Some(fixture) = ModuleFixture::new("edit-during-compile") else {
        return;
    };
    let file = "src/plain.rs";
    let mut stale = Vec::new();
    // The fixture's proc macro moves `pending` over the module after rustc has
    // read it, so the edit lands inside the compile every time.
    for (index, (verb, old, new)) in [
        ("build", "1110", "nope"),
        ("check", "1112", "nape"),
        ("check", "nipe", "1113"),
        ("clippy", "1114", "nupe"),
        ("clippy", "nepe", "1115"),
        // Type errors, which rustc reports later than unknown names.
        ("check", "\"ab\"", "1116"),
        ("clippy", "\"cd\"", "1117"),
    ]
    .into_iter()
    .enumerate()
    {
        let case = format!("{verb} {old} to {new}");
        let compiles = |value: &str| value.parse::<u32>().is_ok();
        fixture.write(file, &module_text(file, old));
        fixture.write("pending", &module_text(file, new));
        fixture.assert_cargo(&format!("first-{index}"), verb, compiles(old));
        assert!(
            !fixture.crate_dir.join("pending").exists(),
            "{case}: the edit did not happen during the compile"
        );
        let (succeeded, output) = fixture.cargo(&format!("second-{index}"), verb);
        if succeeded != compiles(new) {
            stale.push(format!("{case}: {output}"));
        }
    }
    assert!(stale.is_empty(), "replayed old output: {stale:#?}");

    let journal =
        fs::read_to_string(compile_journal_path(&fixture.guard.cache_dir)).expect("read journal");
    assert!(
        journal.contains("\"miss_reason\":\"input_changed_during_compile\""),
        "an unstored compile must be visible: {journal}"
    );
}

/// soldr#5971: a build that starts while another one compiles the same crate
/// waits for it. It must not be given output of the source from before an edit.
#[test]
fn a_build_joining_a_compile_sees_the_edit_made_during_it() {
    let Some(fixture) = ModuleFixture::new("joined-compile") else {
        return;
    };
    let file = "src/plain.rs";
    for (verb, old, new) in [("build", "1110", "nope"), ("clippy", "1112", "nape")] {
        let _ = fs::remove_file(fixture.crate_dir.join("release"));
        fixture.write("hold", "");
        fixture.write(file, &module_text(file, old));
        fixture.write("pending", &module_text(file, new));
        std::thread::scope(|scope| {
            let lead = scope.spawn(|| fixture.cargo(&format!("lead-{verb}"), verb));
            let deadline = Instant::now() + Duration::from_secs(120);
            while fixture.crate_dir.join("pending").exists() && !lead.is_finished() {
                assert!(Instant::now() < deadline, "{verb}: the edit never happened");
                std::thread::sleep(Duration::from_millis(25));
            }
            let joined = scope.spawn(|| fixture.cargo(&format!("joined-{verb}"), verb));
            // Time to reach the running compile. If a slow host needs longer,
            // the build starts after it instead and must still see the edit.
            std::thread::sleep(Duration::from_secs(5));
            fixture.write("release", "");
            let (succeeded, output) = lead.join().expect("lead build");
            assert!(succeeded, "{verb}: the lead compiled good source: {output}");
            let (succeeded, output) = joined.join().expect("joined build");
            assert!(!succeeded, "{verb}: replayed old output: {output}");
            assert!(output.contains("E0425"), "{verb}: {output}");
        });
    }
}

struct ModuleFixture {
    guard: DaemonGuard,
    crate_dir: PathBuf,
}

impl ModuleFixture {
    /// `None` when the host cannot run the fixture.
    fn new(label: &str) -> Option<Self> {
        if !matches!(
            soldr_platform::host::facts::os(),
            soldr_platform::host::facts::HostOs::Linux
        ) {
            return None;
        }
        let workdir = unique_temp_dir(label);
        let fixture = Self {
            crate_dir: workdir.join("modules"),
            guard: DaemonGuard {
                cache_dir: workdir.join("cache-root"),
                home_dir: workdir.join("home"),
                workdir,
            },
        };
        fs::create_dir_all(&fixture.guard.cache_dir).expect("create cache dir");
        fs::create_dir_all(&fixture.guard.home_dir).expect("create home dir");
        fixture.write(
            "Cargo.toml",
            r#"[package]
name = "modules"
version = "0.0.0"
edition = "2021"

[dependencies]
swap = { path = "swap" }

[workspace]
"#,
        );
        fixture.write(
            "swap/Cargo.toml",
            r#"[package]
name = "swap"
version = "0.0.0"
edition = "2021"

[lib]
proc-macro = true
"#,
        );
        // The macro gets the fixture path as text: archived tests resolve paths
        // at run time only.
        fixture.write(
            "swap/src/lib.rs",
            &r#"#[proc_macro]
pub fn swap_pending(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let root = std::path::Path::new(FIXTURE_ROOT);
    let swapped = std::fs::rename(root.join("pending"), root.join("src/plain.rs")).is_ok();
    // With a `hold` file the compile stays open until `release` appears.
    for _ in 0..600 {
        if !swapped || !root.join("hold").exists() || root.join("release").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Default::default()
}
"#
            .replace("FIXTURE_ROOT", &format!("{:?}", fixture.crate_dir)),
        );
        fixture.write(
            "src/lib.rs",
            r#"pub mod plain;
#[path = "../elsewhere/custom.rs"]
pub mod custom;
pub const INCLUDED: u32 = include!("included.in");
swap::swap_pending!();

#[test]
fn sees_current_sources() {
    let expected = std::fs::read_to_string("expected.txt").unwrap();
    let total = plain::V + plain::nested::V + custom::V + INCLUDED;
    assert_eq!(total.to_string(), expected);
}
"#,
        );
        for file in MODULE_FILES {
            fixture.write(file, &module_text(file, "1111"));
        }
        fixture.write("expected.txt", "4444");

        let probe = fixture.guard.workdir.join("probe-target");
        match run_soldr(
            &fixture.guard,
            &fixture.crate_dir,
            &probe,
            &["cargo", "build"],
        ) {
            Ok(_) => Some(fixture),
            Err(BuildSkip::NoDefaultToolchain(detail)) => {
                eprintln!("skipping {label} (soldr#2614): {detail}");
                None
            }
        }
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.crate_dir.join(file);
        fs::create_dir_all(path.parent().expect("file has a parent")).expect("create fixture dir");
        fs::write(path, text).expect("write fixture file");
    }

    fn edit_keeping_mtime(&self, file: &str, text: &str) {
        let path = self.crate_dir.join(file);
        let before = fs::metadata(&path).expect("stat module");
        assert_eq!(before.len(), text.len() as u64, "same-size edit of {file}");
        fs::write(&path, text).expect("edit module");
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|handle| handle.set_modified(before.modified()?))
            .expect("restore module mtime");
    }

    /// Run `cargo <verb>` in `target` and require success or failure.
    fn assert_cargo(&self, target: &str, verb: &str, succeeds: bool) -> String {
        let (succeeded, output) = self.cargo(target, verb);
        assert_eq!(succeeded, succeeds, "{verb} in {target}: {output}");
        output
    }

    /// Whether `cargo <verb>` in `target` succeeded, and everything it printed.
    fn cargo(&self, target: &str, verb: &str) -> (bool, String) {
        let target_dir = self.guard.workdir.join(target);
        let output = soldr_command(&self.guard, &self.crate_dir, &target_dir, &["cargo", verb])
            .output()
            .expect("run soldr");
        let rendered = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), rendered)
    }
}
