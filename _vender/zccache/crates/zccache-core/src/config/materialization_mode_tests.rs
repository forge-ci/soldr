use super::*;

#[test]
fn mode_parses_each_canonical_value() {
    for mode in MaterializationMode::ALL {
        assert_eq!(MaterializationMode::parse(mode.as_str()), Ok(Some(mode)));
    }
}

#[test]
fn mode_parse_is_case_and_whitespace_insensitive() {
    let cases = [
        (" reflink\n", MaterializationMode::Reflink),
        ("Copy", MaterializationMode::Copy),
        ("link", MaterializationMode::Link),
        ("\tAuTo ", MaterializationMode::Auto),
    ];
    for (raw, expected) in cases {
        assert_eq!(
            MaterializationMode::parse(raw),
            Ok(Some(expected)),
            "{raw:?}"
        );
    }
}

#[test]
fn mode_unset_or_empty_is_absent_not_auto() {
    assert_eq!(parse_materialization_mode(None), Ok(None));
    assert_eq!(parse_materialization_mode(Some("")), Ok(None));
    assert_eq!(parse_materialization_mode(Some("   ")), Ok(None));
}

#[test]
fn mode_rejects_unknown_values_listing_valid_ones() {
    for raw in ["hardlink", "cow", "1", "REFLINK_ALWAYS", "auto-ish"] {
        let error = MaterializationMode::parse(raw).unwrap_err();
        assert_eq!(error.value(), raw);
        let message = error.to_string();
        assert!(message.contains(MATERIALIZATION_MODE_ENV), "{message}");
        for mode in MaterializationMode::ALL {
            assert!(message.contains(mode.as_str()), "{message} lacks {mode}");
        }
    }
}

#[test]
fn mode_display_round_trips_and_from_str_requires_a_value() {
    for mode in MaterializationMode::ALL {
        assert_eq!(mode.to_string().parse::<MaterializationMode>(), Ok(mode));
    }
    assert!("".parse::<MaterializationMode>().is_err());
}

#[test]
fn mode_default_is_auto() {
    assert_eq!(MaterializationMode::default(), MaterializationMode::Auto);
}

#[test]
fn client_env_lookup_ignores_other_variables_and_empty_values() {
    let env = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<Vec<_>>()
    };
    assert_eq!(materialization_mode_from_client_env(None), Ok(None));
    assert_eq!(
        materialization_mode_from_client_env(Some(&env(&[("ZCCACHE_MODEX", "COPY")]))),
        Ok(None)
    );
    assert_eq!(
        materialization_mode_from_client_env(Some(&env(&[(MATERIALIZATION_MODE_ENV, "")]))),
        Ok(None)
    );
    assert_eq!(
        materialization_mode_from_client_env(Some(&env(&[
            ("PATH", "/bin"),
            (MATERIALIZATION_MODE_ENV, "reflink"),
        ]))),
        Ok(Some(MaterializationMode::Reflink))
    );
    assert!(materialization_mode_from_client_env(Some(&env(&[(
        MATERIALIZATION_MODE_ENV,
        "bogus"
    )])))
    .is_err());
}

/// This module is the single owner of the `ZCCACHE_MODE` name: every other
/// crate goes through its typed accessors, so one grammar applies everywhere.
/// Documentation and tests may mention the name; production code may not
/// spell it.
#[test]
fn no_raw_zccache_mode_reads_outside_owner() {
    let needle = concat!("\"ZCCACHE_", "MODE\"");
    let offenders: Vec<String> = production_sources()
        .into_iter()
        .filter(|(relative, source)| {
            source.contains(needle) && relative != "zccache-core/src/config/materialization_mode.rs"
        })
        .map(|(relative, _)| relative)
        .collect();
    assert!(
        offenders.is_empty(),
        "read ZCCACHE_MODE through zccache_core::config's accessors, not by name: {offenders:?}"
    );
}

#[test]
fn shareable_tiers_per_mode() {
    let tiers = |mode: MaterializationMode| {
        let tiers = mode.tiers_for_shareable();
        (tiers.reflink, tiers.hardlink)
    };
    // #1792: AUTO is reflink-else-copy; REFLINK_OR_LINK_OR_COPY is the old AUTO.
    assert_eq!(tiers(MaterializationMode::Auto), (true, false));
    assert_eq!(
        tiers(MaterializationMode::ReflinkOrLinkOrCopy),
        (true, true)
    );
    assert_eq!(tiers(MaterializationMode::Link), (false, true));
    assert_eq!(tiers(MaterializationMode::Copy), (false, false));
    assert_eq!(tiers(MaterializationMode::Reflink), (true, false));
}

/// COPY must own its blocks even where `std::fs::copy` would clone
/// (`copy_file_range` on btrfs/XFS); other modes keep the fast path. On a
/// volume that cannot share blocks both results are trivially exclusive.
#[test]
fn copy_mode_copy_file_owns_its_blocks() {
    use kernal_api::platform::fs::{extent_sharing, ExtentSharing};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.bin");
    let bytes: Vec<u8> = (0..512 * 1024_u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&source, &bytes).unwrap();

    let copied = dir.path().join("copied.bin");
    let written = MaterializationMode::Copy
        .copy_file(&source, &copied)
        .unwrap();
    assert_eq!(written, bytes.len() as u64);
    assert_eq!(std::fs::read(&copied).unwrap(), bytes);
    assert!(
        !matches!(extent_sharing(&copied), Ok(ExtentSharing::Shared)),
        "COPY must not share blocks with its source"
    );
    assert_eq!(
        std::fs::metadata(&copied).unwrap().permissions(),
        std::fs::metadata(&source).unwrap().permissions()
    );

    let fast = dir.path().join("fast.bin");
    MaterializationMode::Auto.copy_file(&source, &fast).unwrap();
    assert_eq!(std::fs::read(&fast).unwrap(), bytes);
}

/// COPY creates its destination exclusively, so it can never truncate a
/// file (for example one a racing delivery just hardlinked to the cache
/// blob), and a failed copy leaves no partial destination behind.
#[test]
fn copy_mode_copy_file_refuses_existing_destinations_and_cleans_up_failures() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.bin");
    std::fs::write(&source, b"fresh bytes").unwrap();
    let existing = dir.path().join("existing.bin");
    std::fs::write(&existing, b"someone else's bytes").unwrap();
    let error = MaterializationMode::Copy
        .copy_file(&source, &existing)
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&existing).unwrap(), b"someone else's bytes");

    // Reading a directory fails after the destination was created.
    let failed = dir.path().join("failed.bin");
    assert!(MaterializationMode::Copy
        .copy_file(dir.path(), &failed)
        .is_err());
    assert!(
        !failed.exists(),
        "a failed copy must not leave a partial file"
    );
}

/// Every raw hardlink or reflink call sits in a module that plans its tiers
/// from `ZCCACHE_MODE` (#1683). A new call site must route through one of
/// them, or join this list with the mode applied.
#[test]
fn raw_link_and_clone_calls_stay_in_mode_aware_modules() {
    const ALLOWED: &[&str] = &[
        // Mode-aware cached reflink-or-copy helper (`CopyExtentPolicy`).
        "zccache-core/src/config/materialization_mode.rs",
        // Cache-hit executor and its capability probe.
        "zccache-daemon-core/src/daemon/server/persist/write_cached.rs",
        "zccache-daemon-core/src/daemon/server/persist/fs_caps.rs",
        // Store direction (`plan_store_tiers`).
        "zccache-daemon-core/src/daemon/server/persist/artifact_io.rs",
        // Independent staged delivery (`copy_output_with`, #1774 moved it
        // into `staged_store/materialize.rs` alongside the rest of the
        // independent-delivery copy logic it already depended on).
        "zccache-daemon-core/src/daemon/server/persist/staged_store/materialize.rs",
    ];
    let needles = [concat!("fs::hard_", "link("), concat!("reflink_", "file(")];
    let offenders: Vec<String> = production_sources()
        .into_iter()
        .filter(|(relative, source)| {
            needles.iter().any(|needle| source.contains(needle))
                && !ALLOWED.contains(&relative.as_str())
        })
        .map(|(relative, _)| relative)
        .collect();
    assert!(
        offenders.is_empty(),
        "raw hardlink/reflink outside ZCCACHE_MODE-aware modules: {offenders:?}"
    );
}

fn is_test_source_filename(name: &str) -> bool {
    name == "tests.rs"
        || name == "test_support.rs"
        || name == "test_util.rs"
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
}

/// `(path relative to crates/, contents)` of every production `.rs` file:
/// test modules, test-support crates, benches and build output excluded.
fn production_sources() -> Vec<(String, String)> {
    let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir");
    let mut sources = Vec::new();
    let mut stack = vec![crates_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                let skip = matches!(
                    name.as_ref(),
                    "target" | "tests" | "benches" | "test_support" | "zccache-test-support"
                ) || name.starts_with('.');
                if !skip {
                    stack.push(path);
                }
                continue;
            }
            if !name.ends_with(".rs") || is_test_source_filename(&name) {
                continue;
            }
            let relative = path
                .strip_prefix(crates_dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            sources.push((relative, std::fs::read_to_string(&path).unwrap()));
        }
    }
    sources
}

#[test]
fn copy_mode_uses_kernel_copy_when_policy_allows_and_userspace_when_required() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.bin");
    let bytes: Vec<u8> = (0..128 * 1024_u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&source, &bytes).unwrap();

    // Non-reflink volume: COPY uses std::fs::copy (kernel copy_file_range),
    // which overwrites an existing destination and matches source bytes.
    let fast_dst = dir.path().join("fast-copy.bin");
    std::fs::write(&fast_dst, b"stale").unwrap();
    let written = MaterializationMode::Copy
        .copy_file_with_policy(&source, &fast_dst, CopyExtentPolicy::KernelCopyFileRange)
        .unwrap();
    assert_eq!(written, bytes.len() as u64);
    assert_eq!(std::fs::read(&fast_dst).unwrap(), bytes);

    // Reflink-capable volume: COPY keeps userspace byte_copy (exclusive create
    // refuses existing destination so it never silently reflinks or truncates).
    let safe_dst = dir.path().join("safe-copy.bin");
    std::fs::write(&safe_dst, b"existing").unwrap();
    let err = MaterializationMode::Copy
        .copy_file_with_policy(&source, &safe_dst, CopyExtentPolicy::UserspaceUnsharedBytes)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&safe_dst).unwrap(), b"existing");

    let fresh_safe_dst = dir.path().join("fresh-safe-copy.bin");
    let written = MaterializationMode::Copy
        .copy_file_with_policy(
            &source,
            &fresh_safe_dst,
            CopyExtentPolicy::UserspaceUnsharedBytes,
        )
        .unwrap();
    assert_eq!(written, bytes.len() as u64);
    assert_eq!(std::fs::read(&fresh_safe_dst).unwrap(), bytes);
}

#[test]
fn kernel_copy_failure_cleans_up_partial_destination() {
    let dir = tempfile::tempdir().unwrap();
    let failed = dir.path().join("partial.bin");
    // Copying from a directory fails; no partial destination file may remain.
    assert!(MaterializationMode::Auto
        .copy_file_with_policy(dir.path(), &failed, CopyExtentPolicy::KernelCopyFileRange)
        .is_err());
    assert!(
        !failed.exists(),
        "Adv-2-11: failed KernelCopyFileRange must not leave a partial destination"
    );
}

#[test]
fn classify_linux_fs_pair_enables_btrfs_subvolume_reflink_and_forces_copy_isolation() {
    let fsid_a = [0x1122_3344, 0x5566_7788];
    let fsid_b = [0x0102_0304, 0x0506_0708];

    // ADV1-01: distinct st_dev on sibling btrfs subvolumes of the SAME fs.
    let cross_subvol = classify_linux_fs_pair(
        40,
        41,
        Some((BTRFS_SUPER_MAGIC, fsid_a)),
        Some((BTRFS_SUPER_MAGIC, fsid_a)),
    );
    assert_eq!(
        cross_subvol,
        ReflinkDomain::SameBtrfsFilesystem {
            cross_subvolume: true
        }
    );
    assert!(cross_subvol.can_attempt_reflink());
    assert!(!cross_subvol.hardlink_possible());
    assert_eq!(
        cross_subvol.copy_extent_policy(),
        CopyExtentPolicy::UserspaceUnsharedBytes,
        "ADV1-01: ZCCACHE_MODE=COPY must use UserspaceUnsharedBytes across sibling btrfs subvolumes"
    );

    // Distinct btrfs filesystems (different f_fsid): genuinely disjoint.
    let other_btrfs = classify_linux_fs_pair(
        40,
        42,
        Some((BTRFS_SUPER_MAGIC, fsid_a)),
        Some((BTRFS_SUPER_MAGIC, fsid_b)),
    );
    assert_eq!(other_btrfs, ReflinkDomain::DistinctFilesystems);
    assert!(!other_btrfs.can_attempt_reflink());
    assert_eq!(
        other_btrfs.copy_extent_policy(),
        CopyExtentPolicy::KernelCopyFileRange
    );

    // Same ext4 volume: never reflinks, COPY uses fast KernelCopyFileRange.
    let ext4 = classify_linux_fs_pair(259, 259, Some((0xEF53, fsid_a)), Some((0xEF53, fsid_a)));
    assert_eq!(ext4, ReflinkDomain::KnownNonReflink);
    assert!(!ext4.can_attempt_reflink());
    assert!(ext4.hardlink_possible());
    assert_eq!(
        ext4.copy_extent_policy(),
        CopyExtentPolicy::KernelCopyFileRange
    );
}

#[test]
fn classify_reflink_error_separates_einval_nocow_from_eopnotsupp() {
    let eopnotsupp = std::io::Error::from_raw_os_error(95);
    let exdev = std::io::Error::from_raw_os_error(18);
    let einval = std::io::Error::from_raw_os_error(22);
    let enospc = std::io::Error::from_raw_os_error(28);
    assert_eq!(
        classify_reflink_error(&eopnotsupp),
        ReflinkErrorClass::VolumeUnsupported
    );
    assert_eq!(
        classify_reflink_error(&exdev),
        ReflinkErrorClass::VolumeUnsupported
    );
    assert_eq!(
        classify_reflink_error(&einval),
        ReflinkErrorClass::FileIneligibleOrTransient
    );
    assert_eq!(
        classify_reflink_error(&enospc),
        ReflinkErrorClass::FileIneligibleOrTransient
    );
}

#[test]
fn reflink_or_copy_file_performs_zero_ficlone_on_known_non_reflink_mount() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.bin");
    std::fs::write(&src, b"ext4 zero-ficlone test payload").unwrap();
    let domain = probe_reflink_domain(&src, &dir.path().join("dst.bin"));
    if domain != ReflinkDomain::KnownNonReflink {
        return;
    }
    let before = reflink_or_copy_clone_attempt_count();
    for i in 0..8 {
        let dst = dir.path().join(format!("out-{i}.bin"));
        let outcome = MaterializationMode::Auto
            .reflink_or_copy_file(&src, &dst)
            .unwrap();
        assert!(matches!(outcome, CopyOutcome::Copied(_)));
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"ext4 zero-ficlone test payload"
        );
    }
    assert_eq!(
        reflink_or_copy_clone_attempt_count(),
        before,
        "Adv-2-01: ext4/tmpfs must perform zero FICLONE attempts"
    );
}

#[test]
fn reflink_or_link_or_copy_parses_in_any_case() {
    for raw in [
        "REFLINK_OR_LINK_OR_COPY",
        "reflink_or_link_or_copy",
        " Reflink_Or_Link_Or_Copy ",
    ] {
        assert_eq!(
            MaterializationMode::parse(raw),
            Ok(Some(MaterializationMode::ReflinkOrLinkOrCopy))
        );
    }
    assert_eq!(
        MaterializationMode::ReflinkOrLinkOrCopy.as_str(),
        "REFLINK_OR_LINK_OR_COPY"
    );
}
