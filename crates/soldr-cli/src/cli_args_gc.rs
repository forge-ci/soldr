//! `soldr gc` subcommand and argument types (split from
//! `cli_args_subcommands.rs` to keep it under the 1,000-line production
//! ceiling, issue #2493). Pure clap declarations; the parent `cli_args`
//! module re-exports every name, so `crate::cli_args::<Type>` paths are
//! unchanged.

#[derive(clap::Subcommand)]
pub(crate) enum GcSubcommand {
    /// Delete eligible Cargo `target/` directories.
    Purge {
        /// Delete every eligible candidate without prompting.
        #[arg(long)]
        all: bool,
        /// Report what would be uninstalled and exit without deleting
        /// anything. Only supported with `--kind rustup_toolchain`
        /// (soldr#3507); every other kind rejects it rather than
        /// silently ignoring it.
        #[arg(long)]
        dry_run: bool,
        /// With `--kind rustup_toolchain`: only toolchains no pin has used
        /// within this many days are eligible (soldr#4027).
        #[arg(long, value_name = "DAYS")]
        unused_days: Option<u64>,
        /// Minimum age before a `target/` is considered stale
        /// (e.g. `10d`, `4w`).
        #[arg(long, default_value = "10d", value_name = "DURATION")]
        older_than: String,
        /// Minimum on-disk size before a `target/` is considered for
        /// reclamation (e.g. `256M`, `1GB`).
        #[arg(long, default_value = "256M", value_name = "SIZE")]
        larger_than: String,
        /// Emit the stable machine-facing JSON form for this command.
        #[arg(long)]
        json: bool,
        /// Narrow the purge to a single taxonomy kind. Mutually exclusive
        /// with shorthand flags. The cargo-owned primary kinds
        /// (`cargo_registry_cache`, `cargo_git_db`,
        /// `cargo_installed_binaries`) are accepted for parse consistency
        /// but rejected before deletion; `rustup_toolchain` purges for
        /// real by delegating to `rustup toolchain uninstall`
        /// (soldr#3507).
        #[arg(
            long,
            value_enum,
            conflicts_with_all = [
                "registry_src",
                "git_checkouts",
                "target_incremental",
                "build_scripts",
                "doc",
                "subcommand_caches",
            ]
        )]
        kind: Option<GcListKind>,
        /// Shorthand for `--kind cargo_registry_src`. Walks
        /// `$CARGO_HOME/registry/src/<reg>/<crate>-<vers>/` and deletes
        /// the listed directories (#323 slice 2).
        #[arg(
            long,
            conflicts_with_all = [
                "kind",
                "git_checkouts",
                "target_incremental",
                "build_scripts",
                "doc",
                "subcommand_caches",
            ]
        )]
        registry_src: bool,
        /// Shorthand for `--kind cargo_git_checkouts`. Walks
        /// `$CARGO_HOME/git/checkouts/<repo>/<commit>/` and deletes
        /// the listed directories (#323 slice 3).
        #[arg(
            long,
            conflicts_with_all = [
                "kind",
                "registry_src",
                "target_incremental",
                "build_scripts",
                "doc",
                "subcommand_caches",
            ]
        )]
        git_checkouts: bool,
        /// Shorthand for `--kind cargo_target_incremental`.
        #[arg(
            long,
            conflicts_with_all = [
                "kind",
                "registry_src",
                "git_checkouts",
                "build_scripts",
                "doc",
                "subcommand_caches",
            ]
        )]
        target_incremental: bool,
        /// Shorthand for `--kind cargo_target_build_script_binaries`.
        #[arg(
            long,
            conflicts_with_all = [
                "kind",
                "registry_src",
                "git_checkouts",
                "target_incremental",
                "doc",
                "subcommand_caches",
            ]
        )]
        build_scripts: bool,
        /// Shorthand for `--kind cargo_target_doc`.
        #[arg(
            long,
            conflicts_with_all = [
                "kind",
                "registry_src",
                "git_checkouts",
                "target_incremental",
                "build_scripts",
                "subcommand_caches",
            ]
        )]
        doc: bool,
        /// Shorthand for `--kind cargo_target_subcommand_caches`.
        #[arg(
            long,
            conflicts_with_all = [
                "kind",
                "registry_src",
                "git_checkouts",
                "target_incremental",
                "build_scripts",
                "doc",
            ]
        )]
        subcommand_caches: bool,
    },
    /// List every `target/` directory currently tracked in the soldr
    /// registry, showing active thresholds and per-directory eligibility or
    /// skip reason without deleting anything.
    List {
        /// Emit the stable machine-facing JSON form for this command.
        #[arg(long)]
        json: bool,
        /// Narrow the listing to a single taxonomy kind.
        #[arg(long, value_enum)]
        kind: Option<GcListKind>,
        /// Minimum age threshold used to classify each `target/` as eligible
        /// or skipped (e.g. `10d`, `4w`).
        #[arg(long, default_value = "10d", value_name = "DURATION")]
        older_than: String,
        /// Minimum on-disk size threshold used to classify each `target/` as
        /// eligible or skipped (e.g. `256M`, `1GB`).
        #[arg(long, default_value = "256M", value_name = "SIZE")]
        larger_than: String,
    },
    /// Report GC health: last maintenance/auto-gc pass, bytes reclaimed in the
    /// last 24h, top registered target candidates, grouped skip reasons, and
    /// zero-reclamation warnings (soldr#3978, soldr#4489 Spec §5).
    Status {
        /// Emit the stable machine-facing JSON form for this command.
        #[arg(long)]
        json: bool,
    },
    /// Run cargo's native `clean gc` against `$CARGO_HOME`. Requires
    /// a nightly toolchain because the command lives behind the
    /// unstable `-Zgc` flag.
    Cargo(Box<GcCargoArgs>),
    /// Read-only enumeration of every cache directory soldr knows
    /// about. Does not delete anything.
    Locations {
        /// Emit the stable machine-facing JSON form for this command.
        #[arg(long)]
        json: bool,
    },
    /// Orchestrator that runs `gc locations`, then conservative cargo
    /// `clean gc`, then the soldr target purge — and, with
    /// `--aggressive`, a second cargo GC pass with tighter ages.
    Sweep(Box<GcSweepArgs>),
    /// Walk a configurable root (default `~/dev`, override via `--root`
    /// or `SOLDR_GC_TARGET_ROOT`) for every workspace with a sibling
    /// `target/` directory, then either report (default) or purge them
    /// (issue #574). Designed for cross-repo `target/` reclamation —
    /// independent of the per-repo `target/` taxonomy walks above.
    Target(Box<GcTargetArgs>),
    /// Collapse byte-identical immutable artifacts (`deps/*.rlib|rmeta`,
    /// build-script `out/` files) across worktree `target/` dirs into one
    /// content-addressed store under `~/.soldr/target-store`, then report
    /// per-target shared vs. unique bytes (soldr#4033). With no paths, uses
    /// every registered or discovered target under the GC allowlist roots.
    Dedupe {
        /// `target/` directories to dedupe (default: all known targets).
        paths: Vec<std::path::PathBuf>,
        /// Report what would be shared without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Emit the stable machine-facing JSON form for this command.
        #[arg(long)]
        json: bool,
    },
    /// Find private soldr roots (registered `SOLDR_CACHE_DIR` roots,
    /// `~/.soldr/scopes/*`, roots left in temp/scratch dirs) and report which
    /// are orphaned: idle, unlocked, and referenced by no live process
    /// (soldr#4828). Report-only unless `--purge`.
    Roots {
        /// Delete every reclaimable root.
        #[arg(long)]
        purge: bool,
        /// Idle hours before a root counts as orphaned (default 24).
        #[arg(long, value_name = "N")]
        idle_hours: Option<u64>,
        /// Emit the stable machine-facing JSON form for this command.
        #[arg(long)]
        json: bool,
    },
    /// Run one full maintenance pass against an explicitly supplied orphaned
    /// soldr root. Refuses live daemons, relative paths, and directory links;
    /// never discovers sibling product roots.
    Maintain {
        #[arg(long, value_name = "ABSOLUTE_PATH")]
        root: std::path::PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Issue #1286 (F5): run the auto-GC sweep synchronously in this
    /// process. Internal — the cargo front door spawns this detached at
    /// build end so the sweep survives the wrapper process exiting; the
    /// spawner owns the throttle, so this verb runs unconditionally.
    #[command(name = "auto-sweep", hide = true)]
    AutoSweep,
    /// Internal PEP517 delegate helper. Holds the root build lease until its
    /// stdin pipe closes; an abruptly terminated Python parent therefore
    /// releases the OS lock automatically.
    #[command(name = "hold-build-lease", hide = true)]
    HoldBuildLease,
}

#[derive(clap::Args)]
pub(crate) struct GcTargetArgs {
    /// Filesystem root to walk. Defaults to the value of
    /// `$SOLDR_GC_TARGET_ROOT`, falling back to `~/dev`.
    #[arg(long, value_name = "PATH")]
    pub(crate) root: Option<std::path::PathBuf>,
    /// Maximum walk depth. Default raised from 4 to 8 in #680 — clud's
    /// `/clud-pr` worktree layout puts targets at
    /// `~/dev/<repo>/.claude/worktrees/<branch>/target` (depth 6), and
    /// workspace-member projects routinely sit one or two levels deeper
    /// than that. `jwalk` scan time is roughly linear in depth, and a
    /// shallow `~/dev` adds <1s at depth 8.
    #[arg(long, default_value_t = 8, value_name = "N")]
    pub(crate) max_depth: usize,
    /// Report-only (the default).
    #[arg(long, conflicts_with = "purge")]
    pub(crate) dry_run: bool,
    /// Delete every reported `target/` directory after confirming a
    /// single y/n prompt (skipped when `--yes` is also passed).
    #[arg(long, conflicts_with = "dry_run")]
    pub(crate) purge: bool,
    /// Skip the interactive y/n prompt before purging. Without
    /// `--purge` this is a no-op.
    #[arg(long)]
    pub(crate) yes: bool,
    /// Emit the stable machine-facing JSON form for this command.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Taxonomy kinds accepted by `gc list --kind` / `gc purge --kind`
/// (#323 slice 2). Unknown values are rejected at clap-parse time.
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum GcListKind {
    /// Workspace `target/` dirs tracked by the soldr registry.
    #[value(name = "cargo_target")]
    CargoTarget,
    /// `target/<profile>/incremental/` directories under tracked targets.
    #[value(name = "cargo_target_incremental")]
    CargoTargetIncremental,
    /// `target/<profile>/build/*/build-script-build*` binaries.
    #[value(name = "cargo_target_build_script_binaries")]
    CargoTargetBuildScriptBinaries,
    /// `target/doc/` directories under tracked targets.
    #[value(name = "cargo_target_doc")]
    CargoTargetDoc,
    /// Tool-owned cache directories under tracked targets.
    #[value(name = "cargo_target_subcommand_caches")]
    CargoTargetSubcommandCaches,
    /// `$CARGO_HOME/registry/src/<reg>/<crate>-<vers>/` extracted
    /// crate sources.
    #[value(name = "cargo_registry_src")]
    CargoRegistrySrc,
    /// `$CARGO_HOME/registry/cache/<reg>/*.crate` package archives.
    #[value(name = "cargo_registry_cache")]
    CargoRegistryCache,
    /// `$CARGO_HOME/git/checkouts/<repo>/<commit>/` git-source crate
    /// checkouts (#323 slice 3).
    #[value(name = "cargo_git_checkouts")]
    CargoGitCheckouts,
    /// `$CARGO_HOME/git/db/<repo>/` primary bare git clones.
    #[value(name = "cargo_git_db")]
    CargoGitDb,
    /// `$CARGO_HOME/bin/<bin>` binaries installed by cargo.
    #[value(name = "cargo_installed_binaries")]
    CargoInstalledBinaries,
    /// `$RUSTUP_HOME/toolchains/<channel>` installed Rust toolchains.
    #[value(name = "rustup_toolchain")]
    RustupToolchain,
}

#[derive(clap::Args)]
pub(crate) struct GcCargoArgs {
    /// Report the plan and exit without invoking cargo.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Override the nightly toolchain. Defaults to
    /// `$SOLDR_GC_CARGO_TOOLCHAIN` if set, else `nightly`.
    #[arg(long, value_name = "TOOLCHAIN")]
    pub(crate) toolchain: Option<String>,
    /// Forwarded directly to cargo `--max-src-age`.
    #[arg(long, value_name = "DURATION")]
    pub(crate) max_src_age: Option<String>,
    /// Forwarded directly to cargo `--max-crate-age`.
    #[arg(long, value_name = "DURATION")]
    pub(crate) max_crate_age: Option<String>,
    /// Forwarded directly to cargo `--max-index-age`.
    #[arg(long, value_name = "DURATION")]
    pub(crate) max_index_age: Option<String>,
    /// Forwarded directly to cargo `--max-git-co-age`.
    #[arg(long, value_name = "DURATION")]
    pub(crate) max_git_co_age: Option<String>,
    /// Forwarded directly to cargo `--max-git-db-age`.
    #[arg(long, value_name = "DURATION")]
    pub(crate) max_git_db_age: Option<String>,
    /// Forwarded directly to cargo `--max-download-age`.
    #[arg(long, value_name = "DURATION")]
    pub(crate) max_download_age: Option<String>,
    /// Forwarded directly to cargo `--max-src-size`.
    #[arg(long, value_name = "SIZE")]
    pub(crate) max_src_size: Option<String>,
    /// Forwarded directly to cargo `--max-crate-size`.
    #[arg(long, value_name = "SIZE")]
    pub(crate) max_crate_size: Option<String>,
    /// Forwarded directly to cargo `--max-git-size`.
    #[arg(long, value_name = "SIZE")]
    pub(crate) max_git_size: Option<String>,
    /// Forwarded directly to cargo `--max-download-size`.
    #[arg(long, value_name = "SIZE")]
    pub(crate) max_download_size: Option<String>,
    /// Emit the stable machine-facing JSON form for this command.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(clap::Args)]
pub(crate) struct GcSweepArgs {
    /// Delete every eligible target/ candidate without prompting (used
    /// when the orchestrator runs the soldr target purge stage).
    #[arg(long)]
    pub(crate) all: bool,
    /// Plan and report without deleting anything.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Run cargo's `clean gc`. Default is on; pass `--no-cargo-gc` to
    /// skip cargo entirely. `--cargo-gc` is accepted but is the
    /// default.
    #[arg(long, conflicts_with = "no_cargo_gc")]
    pub(crate) cargo_gc: bool,
    /// Skip cargo's `clean gc` (e.g. on CI runners with no nightly).
    #[arg(long, conflicts_with = "cargo_gc")]
    pub(crate) no_cargo_gc: bool,
    /// After the standard pipeline, run cargo's `clean gc` again with
    /// tighter ages
    /// (`--max-src-age=7days --max-crate-age=14days --max-git-co-age=7days`).
    /// Floor: each value is clamped to `auto_gc.min_age_secs` before
    /// being forwarded.
    #[arg(long)]
    pub(crate) aggressive: bool,
    /// Emit the stable machine-facing JSON form for this command.
    #[arg(long)]
    pub(crate) json: bool,
}
