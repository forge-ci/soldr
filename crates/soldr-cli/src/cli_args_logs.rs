//! `soldr logs` subcommand surface, split from `cli_args_subcommands.rs`
//! to keep that file under the 1000-line production ceiling. Re-exported
//! from `cli_args.rs` like its siblings, so `crate::cli_args::LogsSubcommand`
//! is unchanged.

/// `soldr logs` subcommand surface — issue #820.
///
/// `list` / `show` / `paths` are implemented; `view` / `prune` stay
/// follow-up work tracked by the issue.
#[derive(clap::Subcommand)]
pub(crate) enum LogsSubcommand {
    /// List recent cargo launches recorded by the soldr daemon DB.
    List {
        /// Maximum number of launches to return. Defaults to the most
        /// recent 10.
        #[arg(long, default_value_t = 10)]
        limit: u32,
        /// Emit the stable machine-facing JSON form for this command
        /// (`schema_version: 1`). Stable enough for consumers; field
        /// additions are additive.
        #[arg(long)]
        json: bool,
    },
    /// Show one launch summary, cache hit/miss counts, slow compiles,
    /// miss reasons, and log paths.
    Show {
        /// Launch id from `soldr logs list`. Exact decimal ids are
        /// accepted, as are unique decimal or lower-hex prefixes.
        launch_id: String,
        /// Emit the stable machine-facing JSON form for this command
        /// (`schema_version: 1`). Stable enough for consumers; field
        /// additions are additive.
        #[arg(long)]
        json: bool,
    },
    /// Print every directory soldr writes logs into, annotated with
    /// what each directory contains. Self-documenting escape hatch
    /// so an agent or human triaging a slow build can locate the
    /// right journal without grepping source. JSON form for tooling.
    Paths {
        /// Emit the stable machine-facing JSON form for this command
        /// (`schema_version: 1`). Stable enough for consumers; field
        /// additions are additive.
        #[arg(long)]
        json: bool,
    },
    /// Stream a launch's archived JSONL journal(s) to stdout.
    View {
        /// Launch id from `soldr logs list` (exact or unique decimal prefix).
        launch_id: String,
    },
    /// Bounded retention: keep the newest N archived launches under the
    /// build-history directory reported by `soldr logs paths`.
    Prune {
        /// Number of most recent launches to keep.
        #[arg(long)]
        keep: usize,
        /// Report what would be removed without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Emit the stable machine-facing JSON form (`schema_version: 1`).
        #[arg(long)]
        json: bool,
    },
}
