//! Offline content-addressed (blake3) dedupe of workspace-independent
//! `target/` outputs across worktrees (soldr#4033, soldr#5835).
//!
//! Collapses already-produced byte-identical `deps/*.rlib`, `deps/*.rmeta`,
//! and `build/*/out/**` files into a shared store without attempting unsound
//! build-script caching (Cargo still decides when build scripts rerun).
//!
//! ## Safety invariants
//!
//! * **Reflink (CoW) only — never hardlink:** build scripts rewrite `OUT_DIR`
//!   in place (`fs::write` on a hardlink corrupts other worktrees,
//!   zccache#1791), and rustc opens existing `.rmeta`/`.rlib` for writing on
//!   rebuild (read-only shared inodes fail with `EACCES`, soldr#4333).
//! * **One upfront reflink-domain probe per `(store, target)` pair:** volumes
//!   without reflink (e.g. ext4) or cross-filesystem pairs fail the single
//!   probe before walking/hashing `deps/` or creating any `cow/<xx>`
//!   directories (both `DryRun` and `Apply`). On Linux Btrfs, sibling
//!   subvolumes on the same filesystem (`f_fsid` identical, distinct `st_dev`)
//!   pass the probe symmetrically for both `Deps` and `BuildOut` (ADV1-03,
//!   Adv-2-02, ST-15). Legacy `hard/` hardlinks are still detached into
//!   private writable copies when `<store>/hard/` exists.
//! * **Locking & eligibility:** targets with a live cargo build are skipped;
//!   `.cargo-lock` is held across the pass; files younger than `min_age_secs`,
//!   smaller than `min_size`, or modified during hashing are skipped. Hosts
//!   without device/inode/link-count identity (Windows) report `unsupported`.

use serde::Serialize;
use std::path::{Path, PathBuf};

/// Default lower bound on file size worth deduplicating.
pub(crate) const DEDUPE_MIN_SIZE_BYTES: u64 = 4 * 1024;

/// Reflinked blobs older than this are pruned from the store. Reflinks are
/// independent copies, so pruning only drops the dedupe source; the next
/// pass reseeds it from a surviving target.
pub(crate) const COW_BLOB_RETENTION_SECS: u64 = 30 * 24 * 60 * 60;

/// Execution mode for a target-dedupe pass (ST-15).
///
/// Replaces bare `dry_run: bool` so dry-run and apply enforce identical
/// reflink-domain checks and never report phantom savings on non-reflink or
/// cross-device pairs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DedupeMode {
    #[default]
    Apply,
    DryRun,
}

impl DedupeMode {
    #[must_use]
    pub(crate) const fn is_dry_run(self) -> bool {
        matches!(self, Self::DryRun)
    }
}

/// How a target-relative path may be shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArtifactClass {
    /// `deps/*.rlib|rmeta`: reflink only (soldr#4333).
    Deps,
    /// `build/<pkg>/out/**`: reflink only.
    BuildOut,
}

/// Classify a path relative to the `target/` root. `None` means the file
/// is not an immutable workspace-independent artifact and is never touched.
pub(crate) fn classify_target_path(rel: &Path) -> Option<ArtifactClass> {
    let raw_comps: Vec<&str> = rel
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()?;
    let name = *raw_comps.last()?;
    if name.starts_with('.') || name.ends_with(".soldr-dedupe") {
        return None;
    }
    // Support nested `target/lint-targets/<lane>/...` layouts transparently.
    let comps: &[&str] = if raw_comps.first() == Some(&"lint-targets") && raw_comps.len() >= 3 {
        &raw_comps[2..]
    } else {
        &raw_comps[..]
    };
    // target/<profile>/deps/<f> or target/<triple>/<profile>/deps/<f>
    if (comps.len() == 3 || comps.len() == 4) && comps[comps.len() - 2] == "deps" {
        let ext = Path::new(name).extension().and_then(|e| e.to_str());
        return matches!(ext, Some("rlib") | Some("rmeta")).then_some(ArtifactClass::Deps);
    }
    // Classic:              target/<profile>/build/<pkg>-<hash>/out/**
    // build-dir-new-layout: target/<profile>/build/<pkg>/<hash>/out/**
    // (optionally under <triple>/ and/or lint-targets/<lane>/)
    for i in 1..=2 {
        if comps.get(i) != Some(&"build") {
            continue;
        }
        let is_classic_out = comps.get(i + 2) == Some(&"out") && comps.len() > i + 3;
        let is_new_layout_out = comps.get(i + 3) == Some(&"out") && comps.len() > i + 4;
        if is_classic_out || is_new_layout_out {
            return Some(ArtifactClass::BuildOut);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub(crate) struct DedupeOptions {
    /// Store root; blobs live in `<store>/hard/` and `<store>/cow/`.
    pub store: PathBuf,
    pub min_age_secs: u64,
    pub min_size: u64,
    pub mode: DedupeMode,
}

impl DedupeOptions {
    pub(crate) fn for_paths(paths: &crate::core::SoldrPaths, min_age_secs: u64) -> Self {
        Self {
            store: paths.root.join("target-store"),
            min_age_secs,
            min_size: DEDUPE_MIN_SIZE_BYTES,
            mode: DedupeMode::Apply,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DedupeReport {
    pub supported: bool,
    pub dry_run: bool,
    pub targets_scanned: usize,
    pub targets_skipped_active: usize,
    pub files_examined: u64,
    pub files_hashed: u64,
    pub files_hardlinked: u64,
    pub files_reflinked: u64,
    pub files_added_to_store: u64,
    pub files_already_shared: u64,
    /// `deps/` files detached from a legacy read-only `hard/` store link.
    pub files_unshared: u64,
    pub bytes_saved: u64,
    pub skipped_unsupported: u64,
    pub errors: u64,
    pub blobs_pruned: u64,
}

/// Per-target split of on-disk bytes into those shared with another link
/// (not freed by deleting this target) and those unique to it.
#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct TargetSharing {
    pub total_bytes: u64,
    pub shared_bytes: u64,
    pub unique_bytes: u64,
}

/// Walk `target` and split its regular-file bytes into shared (link count
/// above one) and unique. Reflinked extents are not visible to userspace
/// and count as unique.
pub(crate) fn measure_target_sharing(target: &Path) -> TargetSharing {
    let mut out = TargetSharing::default();
    for (path, _) in walk_files(target) {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        out.total_bytes = out.total_bytes.saturating_add(meta.len());
        if link_count(&meta) > 1 {
            out.shared_bytes = out.shared_bytes.saturating_add(meta.len());
        } else {
            out.unique_bytes = out.unique_bytes.saturating_add(meta.len());
        }
    }
    out
}

/// Every regular file under `root` (symlinks not followed), with its path
/// relative to `root`.
fn walk_files(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() {
                pending.push(path);
            } else if ft.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    let rel = rel.to_path_buf();
                    out.push((path, rel));
                }
            }
        }
    }
    out.sort();
    out
}

fn link_count(meta: &std::fs::Metadata) -> u64 {
    identity(meta).map_or(1, |id| id.links)
}

/// Device, inode and link count, or `None` where the host does not expose
/// them (Windows), in which case the dedupe pass is unsupported.
fn identity(meta: &std::fs::Metadata) -> Option<soldr_platform::fs::identity::HardlinkIdentity> {
    soldr_platform::fs::identity::hardlink_identity(meta)
}

/// Deduplicate eligible artifacts across `targets` into the store.
pub(crate) fn dedupe_targets(targets: &[PathBuf], opts: &DedupeOptions) -> DedupeReport {
    let mut report = DedupeReport {
        dry_run: opts.mode.is_dry_run(),
        ..DedupeReport::default()
    };
    imp::run(targets, opts, &mut report);
    report
}

mod imp {
    use super::{
        classify_target_path, identity, walk_files, ArtifactClass, DedupeMode, DedupeOptions,
        DedupeReport,
    };
    use soldr_core::core::Blake3Digest;
    use std::collections::{HashMap, HashSet};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BlobBucket {
        LegacyHard,
        Cow,
    }

    impl BlobBucket {
        const fn dir_name(self) -> &'static str {
            match self {
                Self::LegacyHard => "hard",
                Self::Cow => "cow",
            }
        }
    }

    /// Result of probing whether `(store, target_dir)` share a CoW reflink
    /// domain (e.g. same Btrfs filesystem across sibling subvolumes, XFS
    /// `reflink=1`, APFS, or ReFS).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ReflinkDomainCap {
        Supported,
        Unsupported,
    }

    /// Sealed witness minted only after probing that `(store, target_dir)`
    /// supports CoW reflinks. Required by [`link_or_store`] so no code path
    /// can hash/store/report reflink savings without first proving capability.
    #[derive(Debug, Clone, Copy)]
    struct ReflinkProof(());

    /// Structured outcome of an atomic file swap, preserving real I/O errors
    /// (`ENOSPC`, `EACCES`, `EROFS`) instead of erasing them into
    /// `skipped_unsupported` (ST-15).
    #[derive(Debug)]
    pub(super) enum SwapError {
        Unsupported,
        Io(io::Error),
    }

    impl SwapError {
        pub(super) fn from_reflink_io(err: io::Error) -> Self {
            if is_reflink_unsupported(&err) {
                Self::Unsupported
            } else {
                Self::Io(err)
            }
        }
    }

    fn is_reflink_unsupported(err: &io::Error) -> bool {
        matches!(
            err.kind(),
            io::ErrorKind::Unsupported
                | io::ErrorKind::CrossesDevices
                | io::ErrorKind::InvalidInput
        ) || err
            .raw_os_error()
            .and_then(soldr_platform::fs::contention::classify_reflink_raw_os_error)
            .is_some()
    }

    /// Structured extent-sharing stamp persisted under `<store>/seen/`.
    ///
    /// Omits ephemeral anonymous Btrfs `st_dev` (`0:N`) so reboots do not
    /// invalidate 100% of `seen/` markers (ADV1-03, ST-15).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct SharedExtentStamp {
        pub(super) ino: u64,
        pub(super) len: u64,
        pub(super) mtime_nanos: u128,
    }

    impl SharedExtentStamp {
        pub(super) fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
            let id = identity(meta)?;
            let mtime = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            Some(Self {
                ino: id.index,
                len: meta.len(),
                mtime_nanos: mtime.as_nanos(),
            })
        }

        pub(super) fn encode(self) -> String {
            format!("v2 {} {} {}", self.ino, self.len, self.mtime_nanos)
        }

        pub(super) fn parse(raw: &str) -> Option<Self> {
            let mut parts = raw.split_whitespace();
            let first = parts.next()?;
            if first == "v2" {
                let ino = parts.next()?.parse().ok()?;
                let len = parts.next()?.parse().ok()?;
                let mtime_nanos = parts.next()?.parse().ok()?;
                if parts.next().is_some() {
                    return None;
                }
                return Some(Self {
                    ino,
                    len,
                    mtime_nanos,
                });
            }
            // Legacy v1 format: "<dev> <ino> <len> <mtime_nanos>".
            let _dev: u64 = first.parse().ok()?;
            let ino = parts.next()?.parse().ok()?;
            let len = parts.next()?.parse().ok()?;
            let mtime_nanos = parts.next()?.parse().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(Self {
                ino,
                len,
                mtime_nanos,
            })
        }
    }

    /// Probe whether `target_dir` can CoW-reflink into `store` (or its nearest
    /// existing ancestor when `store` has not been created yet).
    ///
    /// Performs one tiny `reflink_file` test and immediately unlinks both
    /// probe files, never creating `<store>` or `<store>/cow/`. On Linux
    /// Btrfs, `ioctl(FICLONE)` checks superblock identity (`f_fsid`), so
    /// sibling subvolumes with distinct `st_dev` pass this probe while
    /// distinct filesystems (`EXDEV`) and ext4 (`EOPNOTSUPP`) fail fast.
    pub(super) fn probe_reflink_pair(store: &Path, target_dir: &Path) -> ReflinkDomainCap {
        let Some(store_probe_dir) = existing_ancestor_dir(store) else {
            return ReflinkDomainCap::Unsupported;
        };
        if !target_dir.is_dir() {
            return ReflinkDomainCap::Unsupported;
        }
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let src = target_dir.join(format!(".soldr-dedupe-probe-{pid}-{seq}.src"));
        let dst = store_probe_dir.join(format!(".soldr-dedupe-probe-{pid}-{seq}.dst"));
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);
        if std::fs::write(&src, b"soldr-dedupe-cap").is_err() {
            return ReflinkDomainCap::Unsupported;
        }
        let ok = reflink(&src, &dst).is_ok();
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);
        if ok {
            ReflinkDomainCap::Supported
        } else {
            ReflinkDomainCap::Unsupported
        }
    }

    fn existing_ancestor_dir(path: &Path) -> Option<PathBuf> {
        path.ancestors()
            .find(|candidate| candidate.is_dir())
            .map(Path::to_path_buf)
    }

    struct Ctx<'a, F: Fn(&Path, &Path) -> ReflinkDomainCap> {
        opts: &'a DedupeOptions,
        has_legacy_hard: bool,
        probe_fn: F,
        /// Cached reflink capability per target device id (`st_dev`), allowing
        /// distinct Btrfs subvolumes on the same filesystem (`f_fsid`) to each
        /// probe `Supported` while ext4 / cross-fs pairs cache `Unsupported`.
        reflink_caps: HashMap<u64, ReflinkDomainCap>,
        verified: HashSet<PathBuf>,
        /// Dry run: blobs that would exist after this pass.
        virtual_blobs: HashSet<PathBuf>,
        now: std::time::SystemTime,
    }

    impl<F: Fn(&Path, &Path) -> ReflinkDomainCap> Ctx<'_, F> {
        fn reflink_cap_for_dir(&mut self, dir: &Path) -> ReflinkDomainCap {
            let dev = std::fs::metadata(dir)
                .ok()
                .and_then(|m| identity(&m))
                .map(|id| id.dev);
            if let Some(dev) = dev {
                if let Some(&cached) = self.reflink_caps.get(&dev) {
                    return cached;
                }
                let probed = (self.probe_fn)(&self.opts.store, dir);
                self.reflink_caps.insert(dev, probed);
                return probed;
            }
            (self.probe_fn)(&self.opts.store, dir)
        }

        fn prove_reflink_for_file(&mut self, path: &Path, file_dev: u64) -> Option<ReflinkProof> {
            let cap = if let Some(&cached) = self.reflink_caps.get(&file_dev) {
                cached
            } else {
                let probe_dir = path.parent().unwrap_or(path);
                let probed = (self.probe_fn)(&self.opts.store, probe_dir);
                self.reflink_caps.insert(file_dev, probed);
                probed
            };
            match cap {
                ReflinkDomainCap::Supported => Some(ReflinkProof(())),
                ReflinkDomainCap::Unsupported => None,
            }
        }
    }

    pub(super) fn run(targets: &[PathBuf], opts: &DedupeOptions, report: &mut DedupeReport) {
        run_with_probe(targets, opts, report, probe_reflink_pair);
    }

    pub(super) fn run_with_probe<F>(
        targets: &[PathBuf],
        opts: &DedupeOptions,
        report: &mut DedupeReport,
        probe_fn: F,
    ) where
        F: Fn(&Path, &Path) -> ReflinkDomainCap,
    {
        // Without device/inode/link-count identity (Windows) neither the
        // already-shared check nor store pruning is sound: do nothing.
        report.supported = std::fs::metadata(std::env::temp_dir())
            .ok()
            .and_then(|m| identity(&m))
            .is_some();
        if !report.supported {
            return;
        }
        let has_legacy_hard = opts.store.join(BlobBucket::LegacyHard.dir_name()).is_dir();
        let mut ctx = Ctx {
            opts,
            has_legacy_hard,
            probe_fn,
            reflink_caps: HashMap::new(),
            verified: HashSet::new(),
            virtual_blobs: HashSet::new(),
            now: std::time::SystemTime::now(),
        };
        for target in targets {
            if !target.is_dir() {
                continue;
            }
            // Hold every .cargo-lock for the whole target so no build can
            // start while files are being swapped.
            let _guard = match crate::cache_lib::cargo_lock::probe(target) {
                Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(guard)) => guard,
                Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Active(_)) => {
                    report.targets_skipped_active += 1;
                    continue;
                }
                Err(_) => {
                    report.errors += 1;
                    continue;
                }
            };
            report.targets_scanned += 1;

            // Probe reflink capability ONCE per (store, target) pair BEFORE
            // walking or BLAKE3-hashing any files or creating `cow/<xx>` dirs
            // (Adv-2-02, ADV1-03).
            let target_cap = ctx.reflink_cap_for_dir(target);
            if target_cap == ReflinkDomainCap::Unsupported && !ctx.has_legacy_hard {
                continue;
            }

            for (path, rel) in walk_files(target) {
                let Some(class) = classify_target_path(&rel) else {
                    continue;
                };
                // On a non-reflink volume with legacy `hard/` present, only
                // `Deps` can hold legacy hardlinks — skip `BuildOut` completely
                // without examining/hashing it.
                if target_cap == ReflinkDomainCap::Unsupported && class != ArtifactClass::Deps {
                    continue;
                }
                report.files_examined += 1;
                if let Err(()) = process_file(&mut ctx, &path, class, report) {
                    report.errors += 1;
                }
            }
        }
        if opts.mode == DedupeMode::Apply {
            report.blobs_pruned = prune_store(&opts.store, ctx.now);
        }
    }

    fn hash_file(path: &Path) -> io::Result<Blake3Digest> {
        let mut file = std::fs::File::open(path)?;
        let mut hasher = kernal_api::hash::Blake3Hasher::new();
        io::copy(&mut file, &mut hasher)?;
        Ok(Blake3Digest::from_bytes(*hasher.finalize().as_bytes()))
    }

    fn blob_path(store: &Path, bucket: BlobBucket, digest: &Blake3Digest) -> PathBuf {
        let hex = digest.to_hex();
        let shard = format!("{:02x}", digest.as_bytes()[0]);
        store.join(bucket.dir_name()).join(shard).join(hex)
    }

    fn tmp_sibling(path: &Path) -> PathBuf {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{}.soldr-dedupe", std::process::id()));
        path.with_file_name(name)
    }

    /// Atomically replace `file` with `make(tmp)`'s result, distinguishing
    /// unsupported reflink operations from real I/O failures (ST-15).
    fn swap_in(
        file: &Path,
        make: impl FnOnce(&Path) -> Result<(), SwapError>,
    ) -> Result<(), SwapError> {
        let tmp = tmp_sibling(file);
        let _ = std::fs::remove_file(&tmp);
        if let Err(err) = make(&tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = std::fs::rename(&tmp, file) {
            let _ = std::fs::remove_file(&tmp);
            return Err(SwapError::Io(err));
        }
        Ok(())
    }

    fn reflink(src: &Path, dst: &Path) -> io::Result<()> {
        soldr_platform::fs::reflink::reflink_file(src, dst)
    }

    fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
        match (identity(a), identity(b)) {
            (Some(a), Some(b)) => a.dev == b.dev && a.index == b.index,
            _ => false,
        }
    }

    fn process_file<F: Fn(&Path, &Path) -> ReflinkDomainCap>(
        ctx: &mut Ctx<'_, F>,
        path: &Path,
        class: ArtifactClass,
        report: &mut DedupeReport,
    ) -> Result<(), ()> {
        let meta = std::fs::symlink_metadata(path).map_err(|_| ())?;
        if !meta.is_file() || meta.len() < ctx.opts.min_size {
            return Ok(());
        }
        let mtime = meta.modified().map_err(|_| ())?;
        let age = ctx.now.duration_since(mtime).unwrap_or_default().as_secs();
        if age < ctx.opts.min_age_secs {
            return Ok(());
        }
        let Some(id) = identity(&meta) else {
            report.skipped_unsupported += 1;
            return Ok(());
        };

        // Fast-path: check legacy `hard/` unshare for multi-linked `Deps`
        // BEFORE checking reflink capability so legacy hardlinks are still
        // detached on ext4 without hashing single-link files.
        if class == ArtifactClass::Deps && id.links > 1 {
            if ctx.has_legacy_hard {
                let digest = hash_file(path).map_err(|_| ())?;
                report.files_hashed += 1;
                let after = std::fs::symlink_metadata(path).map_err(|_| ())?;
                if after.len() != meta.len() || after.modified().ok() != Some(mtime) {
                    return Ok(());
                }
                let legacy = blob_path(&ctx.opts.store, BlobBucket::LegacyHard, &digest);
                if let Ok(bmeta) = std::fs::symlink_metadata(&legacy) {
                    if same_file(&bmeta, &meta) {
                        return unshare(ctx, path, report);
                    }
                }
            }
            // Linked by someone else (cargo uplift, zccache); not ours to rewrite.
            report.files_already_shared += 1;
            return Ok(());
        }

        // Symmetric same-reflink-domain check for BOTH `Deps` and `BuildOut`
        // BEFORE hashing or touching the store (ADV1-03, Adv-2-02, ST-15).
        let Some(proof) = ctx.prove_reflink_for_file(path, id.dev) else {
            report.skipped_unsupported += 1;
            return Ok(());
        };

        if ctx.opts.mode == DedupeMode::Apply && shared_stamp_matches(&ctx.opts.store, path, &meta)
        {
            report.files_already_shared += 1;
            return Ok(());
        }

        let digest = hash_file(path).map_err(|_| ())?;
        report.files_hashed += 1;
        // Changed while hashing: leave it for a later pass.
        let after = std::fs::symlink_metadata(path).map_err(|_| ())?;
        if after.len() != meta.len() || after.modified().ok() != Some(mtime) {
            return Ok(());
        }

        let blob = blob_path(&ctx.opts.store, BlobBucket::Cow, &digest);
        link_or_store(ctx, path, &meta, &blob, &digest, &proof, report)
    }

    /// Replace a `deps/` file that shares its inode with a legacy `hard/`
    /// blob by a private, writable copy (soldr#4333). Only the new inode's
    /// mode is set; the shared blob is left untouched.
    fn unshare<F: Fn(&Path, &Path) -> ReflinkDomainCap>(
        ctx: &Ctx<'_, F>,
        path: &Path,
        report: &mut DedupeReport,
    ) -> Result<(), ()> {
        if ctx.opts.mode == DedupeMode::DryRun {
            report.files_unshared += 1;
            return Ok(());
        }
        swap_in(path, |tmp| {
            let source = std::fs::metadata(path).map_err(SwapError::Io)?;
            std::fs::copy(path, tmp).map_err(SwapError::Io)?;
            // fchmod needs no write access; the copy is still read-only here.
            let file = std::fs::File::open(tmp).map_err(SwapError::Io)?;
            crate::platform::fs::permissions::make_writable_like(&file, &source.permissions())
                .map_err(SwapError::Io)?;
            drop(file);
            // Keep the artifact's mtime so cargo does not see dependents as
            // stale. File times go through zccache's mtime owner (soldr#3462).
            let modified = source.modified().map_err(SwapError::Io)?;
            zccache::core::mtime::stamp_mtime(
                tmp,
                zccache::core::mtime::FileTime::from_system_time(modified),
            )
            .map_err(SwapError::Io)
        })
        .map_err(|_| ())?;
        report.files_unshared += 1;
        Ok(())
    }

    /// Point `path` at a reflink of the stored copy of its content, or seed
    /// the store from it. Never hardlinks (soldr#4333). Requires a
    /// [`ReflinkProof`] witness minted by the reflink-domain probe.
    fn link_or_store<F: Fn(&Path, &Path) -> ReflinkDomainCap>(
        ctx: &mut Ctx<'_, F>,
        path: &Path,
        meta: &std::fs::Metadata,
        blob: &Path,
        digest: &Blake3Digest,
        _proof: &ReflinkProof,
        report: &mut DedupeReport,
    ) -> Result<(), ()> {
        match ctx.opts.mode {
            DedupeMode::DryRun => {
                if blob.exists() || ctx.virtual_blobs.contains(blob) {
                    report.bytes_saved = report.bytes_saved.saturating_add(meta.len());
                    report.files_reflinked += 1;
                } else {
                    ctx.virtual_blobs.insert(blob.to_path_buf());
                    report.files_added_to_store += 1;
                }
                return Ok(());
            }
            DedupeMode::Apply => {}
        }

        match std::fs::symlink_metadata(blob) {
            Ok(bmeta) => {
                if bmeta.len() != meta.len() {
                    return Err(());
                }
                if !ctx.verified.contains(blob) {
                    if hash_file(blob).map_err(|_| ())? != *digest {
                        // Corrupt blob: drop it; the next pass reseeds.
                        let _ = remove_blob(blob);
                        return Err(());
                    }
                    ctx.verified.insert(blob.to_path_buf());
                }
                let mtime = meta.modified().map_err(|_| ())?;
                match swap_in(path, |tmp| {
                    reflink(blob, tmp).map_err(SwapError::from_reflink_io)?;
                    // A fresh inode carries a fresh mtime; keep the artifact's
                    // so cargo does not see dependents as stale (soldr#3462).
                    zccache::core::mtime::stamp_mtime(
                        tmp,
                        zccache::core::mtime::FileTime::from_system_time(mtime),
                    )
                    .map_err(SwapError::Io)
                }) {
                    Ok(()) => {
                        report.files_reflinked += 1;
                        report.bytes_saved = report.bytes_saved.saturating_add(meta.len());
                        record_shared(&ctx.opts.store, path);
                        Ok(())
                    }
                    Err(SwapError::Unsupported) => {
                        report.skipped_unsupported += 1;
                        Ok(())
                    }
                    Err(SwapError::Io(err)) => {
                        kernal_api::log::tracing::debug!(
                            path = %path.display(),
                            error = %err,
                            "target_dedupe swap failed with I/O error"
                        );
                        Err(())
                    }
                }
            }
            Err(_) => {
                let parent = blob.parent().ok_or(())?;
                std::fs::create_dir_all(parent).map_err(|_| ())?;
                let tmp = tmp_sibling(blob);
                let _ = std::fs::remove_file(&tmp);
                match reflink(path, &tmp) {
                    Ok(()) => {}
                    Err(err) => {
                        let _ = std::fs::remove_file(&tmp);
                        return match SwapError::from_reflink_io(err) {
                            SwapError::Unsupported => {
                                report.skipped_unsupported += 1;
                                Ok(())
                            }
                            SwapError::Io(io_err) => {
                                kernal_api::log::tracing::debug!(
                                    path = %path.display(),
                                    error = %io_err,
                                    "target_dedupe store seed failed with I/O error"
                                );
                                Err(())
                            }
                        };
                    }
                }
                if std::fs::rename(&tmp, blob).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(());
                }
                ctx.verified.insert(blob.to_path_buf());
                report.files_added_to_store += 1;
                record_shared(&ctx.opts.store, path);
                Ok(())
            }
        }
    }

    /// Reflinked extents are invisible to userspace, so a file that already
    /// shares a stored blob looks unique to the next pass. Record the file's
    /// identity when it is linked; any rewrite gives it a new inode or mtime,
    /// so a stale record never hides changed content.
    fn shared_marker(store: &Path, path: &Path) -> PathBuf {
        let mut hasher = kernal_api::hash::Blake3Hasher::new();
        // Writing to a hasher cannot fail.
        let _ = io::Write::write_all(&mut hasher, path.as_os_str().as_encoded_bytes());
        let digest = Blake3Digest::from_bytes(*hasher.finalize().as_bytes());
        let shard = format!("{:02x}", digest.as_bytes()[0]);
        store.join("seen").join(shard).join(digest.to_hex())
    }

    fn shared_stamp_matches(store: &Path, path: &Path, meta: &std::fs::Metadata) -> bool {
        SharedExtentStamp::from_metadata(meta).is_some_and(|stamp| {
            std::fs::read_to_string(shared_marker(store, path))
                .ok()
                .and_then(|raw| SharedExtentStamp::parse(&raw))
                .is_some_and(|seen| seen == stamp)
        })
    }

    /// Best effort: a missing record only costs the next pass a rehash.
    fn record_shared(store: &Path, path: &Path) {
        let Some(stamp) = std::fs::symlink_metadata(path)
            .ok()
            .and_then(|m| SharedExtentStamp::from_metadata(&m))
        else {
            return;
        };
        let marker = shared_marker(store, path);
        if let Some(parent) = marker.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(marker, stamp.encode());
    }

    fn remove_blob(blob: &Path) -> io::Result<()> {
        std::fs::remove_file(blob)
    }

    /// Drop hardlink blobs no worktree references any more (link count 1)
    /// and reflink blobs older than `COW_BLOB_RETENTION_SECS`.
    fn prune_store(store: &Path, now: std::time::SystemTime) -> u64 {
        let mut pruned = 0;
        for (path, _) in walk_files(&store.join(BlobBucket::LegacyHard.dir_name())) {
            if std::fs::symlink_metadata(&path)
                .ok()
                .and_then(|m| identity(&m))
                .is_some_and(|id| id.links == 1)
                && remove_blob(&path).is_ok()
            {
                pruned += 1;
            }
        }
        let stale = |path: &Path| {
            std::fs::symlink_metadata(path)
                .and_then(|m| m.modified())
                .map(|t| {
                    now.duration_since(t).unwrap_or_default().as_secs()
                        >= super::COW_BLOB_RETENTION_SECS
                })
                .unwrap_or(false)
        };
        for (path, _) in walk_files(&store.join(BlobBucket::Cow.dir_name())) {
            if stale(&path) && remove_blob(&path).is_ok() {
                pruned += 1;
            }
        }
        // Identity records age out with the blobs they point at; they are
        // not blobs, so they are not counted.
        for (path, _) in walk_files(&store.join("seen")) {
            if stale(&path) {
                let _ = std::fs::remove_file(&path);
            }
        }
        pruned
    }
}

/// `soldr gc dedupe` (soldr#4033): collapse byte-identical immutable
/// artifacts across worktree `target/` dirs into one content-addressed
/// stored copy, then report per-target shared vs. unique bytes.
pub(crate) fn run_gc_dedupe_command(
    targets: Vec<std::path::PathBuf>,
    dry_run: bool,
    json: bool,
) -> Result<(), crate::core::SoldrError> {
    let paths = crate::core::SoldrPaths::new()?;
    let config = paths
        .load_config()
        .map_err(|error| crate::core::SoldrError::Other(error.to_string()))?;
    let targets = if targets.is_empty() {
        super::auto::collect_workspace_targets(&paths).0
    } else {
        targets
    };
    let mut opts = DedupeOptions::for_paths(&paths, config.auto_gc.min_age_secs);
    opts.mode = if dry_run {
        DedupeMode::DryRun
    } else {
        DedupeMode::Apply
    };
    let report = dedupe_targets(&targets, &opts);
    let sharing: Vec<GcDedupeTargetOutput> = targets
        .iter()
        .filter(|t| t.is_dir())
        .map(|t| {
            let s = measure_target_sharing(t);
            GcDedupeTargetOutput {
                path: t.display().to_string(),
                total_bytes: s.total_bytes,
                shared_bytes: s.shared_bytes,
                unique_bytes: s.unique_bytes,
            }
        })
        .collect();
    if json {
        return crate::cache::print_json(&GcDedupeOutput {
            schema_version: 1,
            report,
            targets: sharing,
        });
    }
    if !report.supported {
        println!("soldr gc dedupe: unsupported on this platform; nothing done.");
        return Ok(());
    }
    let human = crate::cache_lib::target_registry::human_size;
    println!(
        "soldr gc dedupe{}: {} target dir(s) scanned, {} skipped (active build); \
         {} saved ({} hardlinked, {} reflinked, {} newly stored, {} already shared, \
         {} unsupported, {} errors, {} store blobs pruned)",
        if opts.mode.is_dry_run() {
            " (dry run)"
        } else {
            ""
        },
        report.targets_scanned,
        report.targets_skipped_active,
        human(report.bytes_saved),
        report.files_hardlinked,
        report.files_reflinked,
        report.files_added_to_store,
        report.files_already_shared,
        report.skipped_unsupported,
        report.errors,
        report.blobs_pruned,
    );
    for t in &sharing {
        println!(
            "  {}  total={}  shared={}  unique={}",
            t.path,
            human(t.total_bytes),
            human(t.shared_bytes),
            human(t.unique_bytes)
        );
    }
    Ok(())
}

#[derive(Serialize)]
struct GcDedupeOutput {
    schema_version: u32,
    report: DedupeReport,
    targets: Vec<GcDedupeTargetOutput>,
}

#[derive(Serialize)]
struct GcDedupeTargetOutput {
    path: String,
    total_bytes: u64,
    shared_bytes: u64,
    unique_bytes: u64,
}

#[cfg(test)]
#[path = "target_dedupe_tests.rs"]
mod tests;
