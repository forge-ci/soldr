use super::*;

const KEY: &str = include_str!("../../tests/fixtures/forge_index/trusted.pub");
const HOST: &str = "x86_64-unknown-linux-gnu";

/// The signed fixtures, compiled in so that archived tests need no checkout.
fn fixture(name: &str) -> &'static str {
    macro_rules! fixtures {
        ($($file:literal),*) => {
            match name {
                $($file => include_str!(concat!("../../tests/fixtures/forge_index/", $file)),)*
                other => panic!("unknown fixture {other}"),
            }
        };
    }
    fixtures!(
        "bad_version.json",
        "good.json",
        "good.json.minisig",
        "good.other-key.minisig",
        "newer_contract.json",
        "newer_contract.json.minisig",
        "new_schema.json",
        "other_tool.json",
        "revoked.json",
        "bad_version.json.minisig",
        "new_schema.json.minisig",
        "other_tool.json.minisig",
        "revoked.json.minisig"
    )
}

fn commit() -> String {
    "a".repeat(40)
}

fn load(name: &str) -> Result<PinSet, SoldrError> {
    let signature = format!("{name}{SIGNATURE_SUFFIX}");
    let dir = project(name, Some(&signature));
    PinSet::load(&dir.path().join(LOCK_FILE), &[KEY.trim()])
}

/// A project holding `index` and `signature` as its lock, plus a nested crate.
fn project(index: &str, signature: Option<&str>) -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::write(dir.path().join(LOCK_FILE), fixture(index)).unwrap();
    if let Some(signature) = signature {
        std::fs::write(
            dir.path().join(format!("{LOCK_FILE}{SIGNATURE_SUFFIX}")),
            fixture(signature),
        )
        .unwrap();
    }
    std::fs::create_dir_all(dir.path().join("crates/a")).unwrap();
    dir
}

fn discover(dir: &Path, choice: Option<&str>) -> Result<PinSet, SoldrError> {
    PinSet::discover_with(dir, choice.map(OsStr::new), &[KEY.trim()])
}

#[test]
fn a_signed_lock_adds_a_compiler_the_built_ins_do_not_have() {
    assert!(PinSet::builtin().find(HOST, &commit()).is_none());
    let dir = project("good.json", Some("good.json.minisig"));
    let pins = discover(&dir.path().join("crates/a"), None).unwrap();
    assert_eq!(pins.find(HOST, &commit()).unwrap().version, "v9.9.9");
    assert!(pins.lock().is_some());
    assert_ne!(pins.text(), PinSet::builtin().text());
}

#[test]
fn without_a_lock_or_with_builtin_the_compiled_pins_apply() {
    let empty = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    assert!(discover(empty.path(), None).unwrap().lock().is_none());
    let dir = project("good.json", Some("good.json.minisig"));
    assert!(discover(dir.path(), Some("builtin"))
        .unwrap()
        .lock()
        .is_none());
}

#[test]
fn an_index_that_is_not_ours_is_refused() {
    for name in ["other_tool", "new_schema", "revoked", "bad_version"] {
        assert!(
            load(&format!("{name}.json")).is_err(),
            "{name} was accepted"
        );
    }
}

#[test]
fn a_lock_without_a_good_signature_is_fatal() {
    for signature in [None, Some("good.other-key.minisig")] {
        let dir = project("good.json", signature);
        assert!(discover(dir.path(), None).is_err(), "{signature:?}");
    }
    let tampered = project("good.json", Some("good.json.minisig"));
    let lock = tampered.path().join(LOCK_FILE);
    let text = std::fs::read_to_string(&lock).unwrap();
    std::fs::write(&lock, text.replace("v9.9.9", "v9.9.8")).unwrap();
    assert!(discover(tampered.path(), None).is_err());
}

#[test]
fn a_build_with_no_trusted_key_refuses_every_lock() {
    let dir = project("good.json", Some("good.json.minisig"));
    assert!(PinSet::load(&dir.path().join(LOCK_FILE), &[]).is_err());
}

#[test]
fn a_pin_needing_a_newer_plugin_contract_is_skipped() {
    let pins = load("newer_contract.json").unwrap();
    assert!(pins.find(HOST, &commit()).is_none());
}
