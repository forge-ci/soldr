use super::{is_cacheable_probe_args, probe_cache_key, run_or_load_probe, CachedProbeOutput};
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn cacheable_probe_classifier_accepts_readonly_probes_and_rejects_emits() {
    assert!(is_cacheable_probe_args(&["-vV".into()]));
    assert!(is_cacheable_probe_args(&[
        "--print".into(),
        "cfg".into(),
        "--target".into(),
        "x86_64-unknown-linux-gnu".into()
    ]));
    assert!(is_cacheable_probe_args(&["--print=sysroot".into()]));
    assert!(!is_cacheable_probe_args(&[
        "--print=cfg".into(),
        "-".into()
    ]));
    assert!(!is_cacheable_probe_args(&[
        "--emit=dep-info".into(),
        "src/lib.rs".into()
    ]));
    assert!(!is_cacheable_probe_args(&[
        "--crate-name".into(),
        "foo".into(),
        "src/lib.rs".into()
    ]));
}

/// soldr#4639 RED -> GREEN: second identical probe hits the cache without
/// spawning rustc, and modifying the compiler binary invalidates the key.
#[test]
fn second_identical_probe_skips_spawn_and_binary_change_invalidates() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let cache_root = tmp.path().join("cache");
    let fake_rustc = tmp.path().join("fake-rustc");
    std::fs::write(&fake_rustc, b"rustc-v1").expect("write v1");

    let args = vec!["-vV".to_string()];
    let env = vec![("RUSTUP_TOOLCHAIN".to_string(), "1.100.1".to_string())];
    let spawns = AtomicUsize::new(0);

    let (first, hit1) = run_or_load_probe(&cache_root, &fake_rustc, &args, &env, || {
        spawns.fetch_add(1, Ordering::SeqCst);
        Ok(CachedProbeOutput {
            schema_version: 1,
            exit_code: 0,
            stdout: b"rustc 1.100.1\nhost: x86_64-unknown-linux-gnu\n".to_vec(),
            stderr: Vec::new(),
        })
    })
    .expect("first probe");
    assert!(!hit1);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);

    let (second, hit2) = run_or_load_probe(&cache_root, &fake_rustc, &args, &env, || {
        spawns.fetch_add(1, Ordering::SeqCst);
        panic!("second identical probe must not spawn rustc");
    })
    .expect("second probe");
    assert!(hit2);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    assert_eq!(second, first);

    // Changing the compiler binary (different size) must invalidate the cache.
    std::fs::write(&fake_rustc, b"rustc-v2-upgraded").expect("write v2");
    let key_v2 = probe_cache_key(&fake_rustc, &args, &env).expect("key v2");
    assert!(!key_v2.is_empty());
    let (third, hit3) = run_or_load_probe(&cache_root, &fake_rustc, &args, &env, || {
        spawns.fetch_add(1, Ordering::SeqCst);
        Ok(CachedProbeOutput {
            schema_version: 1,
            exit_code: 0,
            stdout: b"rustc 1.101.0\n".to_vec(),
            stderr: Vec::new(),
        })
    })
    .expect("third probe");
    assert!(!hit3);
    assert_eq!(spawns.load(Ordering::SeqCst), 2);
    assert_eq!(third.stdout, b"rustc 1.101.0\n");
}

#[test]
fn non_zero_probe_output_is_not_cached() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let cache_root = tmp.path().join("cache");
    let fake_rustc = tmp.path().join("fake-rustc");
    std::fs::write(&fake_rustc, b"rustc-v1").expect("write");

    let args = vec!["--print".into(), "bogus".into()];
    let spawns = AtomicUsize::new(0);
    for _ in 0..2 {
        let (out, hit) = run_or_load_probe(&cache_root, &fake_rustc, &args, &[], || {
            spawns.fetch_add(1, Ordering::SeqCst);
            Ok(CachedProbeOutput {
                schema_version: 1,
                exit_code: 1,
                stdout: Vec::new(),
                stderr: b"unknown print request\n".to_vec(),
            })
        })
        .expect("probe");
        assert!(!hit);
        assert_eq!(out.exit_code, 1);
    }
    assert_eq!(spawns.load(Ordering::SeqCst), 2);
}
