//! Process re-entrancy guard (soldr#2547 / soldr#2566, first slice).
//!
//! Every Soldr process stamps `IN_SOLDR_PID=<its pid>` into the environment
//! its children inherit. An ordinary Soldr CLI entry that inherits a foreign
//! marker is a `soldr -> tool -> ... -> soldr` re-entry — the class behind
//! months of hang-shaped incidents (a broker probing `soldr --version`,
//! delegation spawn storms, nested daemon launches). Sanctioned re-entries
//! are mechanically distinguishable: compiler-wrapper invocations, multicall
//! shim identities, and internal spawn edges that already carry their own
//! marker variables.
//!
//! **Enforcement is on by default** (soldr#2739, closing soldr#2547's
//! endgame): an unsanctioned re-entry is an immediate diagnostic + exit 1
//! rather than a silent recursive process tree. Marker stamping happens
//! unconditionally so a child can always judge its parentage, whichever mode
//! the parent ran under.
//!
//! Per-lane opt-in was fragile in exactly the way default-on fixes.
//! soldr#2566 enabled the guard by exporting `strict` from eleven workflows;
//! soldr#2698 then found a lane that had escaped that sweep, i.e. the
//! configuration silently did not apply where it was most needed. A default
//! cannot be missed off a new workflow.
//!
//! `SOLDR_REENTRANCY_GUARD=off` is the single escape hatch, and it is
//! emergency-only: it exists so a user blocked by a false positive can make
//! progress while the false positive is reported, not as a supported
//! configuration. **An unrecognised value is a hard error**, never a silent
//! fallback in either direction — a typo like `SOLDR_REENTRANCY_GUARD=strck`
//! must not quietly disable a safety check, and under the old opt-in default
//! it would have.
//!
//! ### Why the role set is three, not seven
//!
//! soldr#2547 item 2 sketched seven roles; [`Role`] implements three
//! (`FrontDoor`, `Wrapper`, `Broker`). This is deliberate and is the final
//! shape for the default-on flip. A role is only meaningful if some process
//! can *set* it: `soldr-daemon` is a separate binary that never reaches
//! [`enforce_and_mark`], so a `Daemon` variant would be a label nothing could
//! produce. The remaining three — version-probe, version-trampoline and
//! self-relocate — are *edges*, not identities: they describe how a single
//! process was entered, they already carry their own marker variables, and
//! they are matched as such by [`SANCTIONED_EDGE_ENV_VARS`]. Modelling them
//! as roles would mean a process claiming to *be* a trampoline, which is not
//! a thing that outlives the exec.

mod mode;

pub use mode::GuardMode;

/// Marker every Soldr process exports for its children.
pub const IN_SOLDR_PID_ENV: &str = "IN_SOLDR_PID";

/// Enforcement switch. Enforcing unless explicitly set to [`GUARD_MODE_OFF`];
/// see [`GuardMode`] for why an unrecognised value is an error.
pub const GUARD_MODE_ENV: &str = "SOLDR_REENTRANCY_GUARD";

/// The one spelling that disables enforcement.
pub const GUARD_MODE_OFF: &str = "off";

/// Spellings that select enforcement explicitly. `strict` is the historical
/// name and stays accepted: soldr#2566 put it in eleven workflows and in
/// `ci/perf_local.py`, and those exports are now redundant rather than wrong.
pub const GUARD_MODE_ENFORCING: &[&str] = &["strict", "on"];

/// Role this process exports for its children, beside [`IN_SOLDR_PID_ENV`].
///
/// soldr#2547 item 2: an edge variable says *how* a child was spawned but not
/// *who* spawned it, and item 4's matrix needs both.
pub const IN_SOLDR_ROLE_ENV: &str = "IN_SOLDR_ROLE";

/// The edge a user-facing global-version probe/delegation carries.
const GLOBAL_DELEGATION_EDGE: &str = "SOLDR_GLOBAL_DELEGATING";

pub(crate) const LINT_EXTRA_EDGE: &str = "SOLDR_INTERNAL_LINT_EXTRA";

/// Internal spawn edges that legitimately re-enter Soldr. Each variable is
/// set by exactly one sanctioned producer at its spawn/exec boundary; their
/// presence identifies the edge without argv guessing.
const SANCTIONED_EDGE_ENV_VARS: &[crate::core::EnvKey] = &[
    crate::core::EnvKey::SoldrInternalBrokerInstanceId,
    crate::core::EnvKey::SoldrInternalDaemonExe,
    crate::core::EnvKey::SoldrInternalDaemonReexeced,
    crate::core::EnvKey::SoldrInternalInheritProcessGroup,
    crate::core::EnvKey::SoldrTrampolining,
    crate::core::EnvKey::SoldrGlobalDelegating,
    crate::core::EnvKey::SoldrInternalLintExtra,
    // soldr#2739: self-relocation re-runs soldr from `~/.soldr/runtime/` and
    // is a *spawn*, not an exec -- the child has its own pid, so the same-pid
    // self-exec rule cannot recognise it and it read as an unsanctioned
    // front-door entry. Latent until enforcement became the default; it is
    // the gap the flip surfaced.
    //
    // Deliberately the one-hop marker, not the persistent `SOLDR_RELOCATED_EXE`
    // that `relocation_guard_active` reads: that one is inherited by every
    // descendant, so sanctioning on it would exempt the whole subtree beneath
    // a relocated soldr. This one is consumed below, right after judgment.
    crate::core::EnvKey::SoldrInternalSelfSpawnEdge,
];

/// What kind of Soldr process this is, as far as the guard needs to care.
///
/// Only the roles this entry point can actually *be*: `soldr-daemon` is a
/// different binary and never reaches `enforce_and_mark`, so inventing a
/// `Daemon` variant here would be a label nothing could ever set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    FrontDoor,
    Wrapper,
    Broker,
}

impl Role {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Role::FrontDoor => "front-door",
            Role::Wrapper => "wrapper",
            Role::Broker => "broker",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "front-door" => Some(Role::FrontDoor),
            "wrapper" => Some(Role::Wrapper),
            "broker" => Some(Role::Broker),
            _ => None,
        }
    }
}

/// This process's own role, from the shape of its invocation.
pub(crate) fn own_role(raw_args: &[String], wrapper_invocation: bool) -> Role {
    if wrapper_invocation {
        return Role::Wrapper;
    }
    if raw_args.get(1).is_some_and(|arg| arg == "broker") {
        return Role::Broker;
    }
    Role::FrontDoor
}

/// soldr#2547 item 4's matrix, as a deny-list of one.
///
/// Written this way on purpose. The guard runs strict in soldr's own CI, so a
/// matrix that enumerated what is *allowed* would reject every edge nobody
/// thought to list — turning an unfinished table into a broad outage. Every
/// pair keeps today's behaviour except the one the incident named.
///
/// That pair: a **broker** must never authorize a user-facing global-version
/// probe. `probe_version` spawns `<global soldr> --version` carrying
/// `SOLDR_GLOBAL_DELEGATING`, which the flat allowlist accepted from anyone —
/// so `soldr-broker broker serve -> soldr --version`, the exact shape that
/// consumed a core for 17 s and pushed broker readiness past its deadline,
/// was *sanctioned*. A top-level front door probing the global version stays
/// legitimate, which is why the rule keys on the parent's role rather than on
/// the edge alone.
///
/// `is_delegation_exempt` already stops a broker from reaching the probe, so
/// this is the structural backstop for that policy, not its only enforcement.
fn edge_permitted(parent_role: Option<Role>, edge: &str) -> bool {
    match edge {
        LINT_EXTRA_EDGE => parent_role == Some(Role::FrontDoor),
        GLOBAL_DELEGATION_EDGE => parent_role != Some(Role::Broker),
        _ => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuardDecision {
    Allow,
    Reject {
        inherited_pid: u32,
        reason: RejectReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RejectReason {
    /// An ordinary CLI entry inherited a foreign marker with no sanctioned
    /// edge at all.
    UnsanctionedEntry,
    /// A sanctioned edge was present, but not one this parent role may
    /// authorize (soldr#2547 item 4).
    ForbiddenRoleTransition,
}

impl RejectReason {
    fn as_str(self) -> &'static str {
        match self {
            RejectReason::UnsanctionedEntry => "unsanctioned-entry",
            RejectReason::ForbiddenRoleTransition => "forbidden-role-transition",
        }
    }

    fn explain(self) -> &'static str {
        match self {
            RejectReason::UnsanctionedEntry => {
                "a soldr -> tool -> ... -> soldr chain reached an ordinary CLI entry; \
                 this looks like a hang in the wild and is forbidden under strict mode \
                 (soldr#2547, soldr#2566)"
            }
            RejectReason::ForbiddenRoleTransition => {
                "the spawning Soldr's role may not authorize this transition: a broker \
                 must never launch a user-facing global-version probe (soldr#2547 item 4) \
                 -- that is the 17s core-burning re-entry this guard exists for"
            }
        }
    }
}

/// Whether an inherited marker names a process that still exists.
///
/// soldr#2739 required this be checked or explicitly ruled out, because a
/// stale marker under default-on enforcement means `exit 1` on a machine
/// where nothing is wrong. It is checked: a marker can outlive its writer
/// whenever a Soldr-spawned process outlives the Soldr that spawned it (a
/// build script, a backgrounded shell) and then re-enters Soldr. The parent
/// is gone, so that entry is not re-entrancy at all.
///
/// PID recycling can make a dead parent look alive, which only ever costs a
/// missed rejection -- the same outcome as before this check existed. It
/// cannot manufacture one, so the check is safe in the direction that
/// matters for a default-on flip.
fn inherited_process_is_alive(pid: u32) -> bool {
    crate::platform::process::inspect::is_alive(pid)
}

/// Pure decision core, unit-tested exhaustively.
pub(crate) fn decide(
    strict: bool,
    inherited: Option<&str>,
    current_pid: u32,
    shim_identity: bool,
    wrapper_invocation: bool,
    sanctioned_edges: &[&str],
    parent_role: Option<Role>,
) -> GuardDecision {
    if !strict {
        return GuardDecision::Allow;
    }
    let Some(inherited_pid) = inherited.and_then(|value| value.trim().parse::<u32>().ok()) else {
        // Absent or unparseable marker: nothing to judge. An unparseable
        // value is treated as absent rather than hostile — the marker is a
        // cooperative signal, not an auth token.
        return GuardDecision::Allow;
    };
    if inherited_pid == current_pid {
        // Same-PID exec (self-relocation, trampoline re-exec) is the same
        // logical process continuing under a new image.
        return GuardDecision::Allow;
    }
    if shim_identity || wrapper_invocation {
        return GuardDecision::Allow;
    }
    if sanctioned_edges.is_empty() {
        return GuardDecision::Reject {
            inherited_pid,
            reason: RejectReason::UnsanctionedEntry,
        };
    }
    // Any one permitted edge authorizes the entry, matching the flat
    // allowlist this replaced. What changed is that an edge the parent's
    // role may not authorize no longer counts as one.
    if sanctioned_edges
        .iter()
        .any(|edge| edge_permitted(parent_role, edge))
    {
        return GuardDecision::Allow;
    }
    GuardDecision::Reject {
        inherited_pid,
        reason: RejectReason::ForbiddenRoleTransition,
    }
}

/// Enforce (when strict) and stamp the marker. Returns `Some(exit_code)`
/// when the process must terminate instead of dispatching.
pub(crate) fn enforce_and_mark(raw_args: &[String], compiler_callback: bool) -> Option<i32> {
    let strict = match GuardMode::from_env_value(
        crate::core::EnvKey::SoldrReentrancyGuard
            .var()
            .ok()
            .as_deref(),
    ) {
        Ok(mode) => mode.is_enforcing(),
        Err(value) => {
            // Loud, not silent. Guessing either way is worse than stopping:
            // reading a typo as "off" disables a safety check the operator
            // believed they had, and reading it as "on" hides their mistake.
            eprintln!(
                "soldr: {GUARD_MODE_ENV}={value:?} is not a recognised value; \
                 expected one of {:?} to enforce, or {GUARD_MODE_OFF:?} to \
                 disable (soldr#2739)",
                GUARD_MODE_ENFORCING
            );
            return Some(1);
        }
    };
    let current_pid = std::process::id();
    // Drop a marker whose writer has exited, so `decide` sees it as absent.
    // The liveness probe lives here rather than in `decide` to keep that
    // function pure and exhaustively unit-testable; see
    // `inherited_process_is_alive` for why a stale marker is not re-entrancy.
    let inherited = crate::core::EnvKey::InSoldrPid.var().ok().filter(|value| {
        match value.trim().parse::<u32>() {
            Ok(pid) => pid == current_pid || inherited_process_is_alive(pid),
            // Unparseable: leave it for `decide`'s cooperative-signal rule.
            Err(_) => true,
        }
    });
    let shim_identity = raw_args
        .first()
        .is_some_and(|argv0| crate::multicall::is_shim_identity(argv0));
    let wrapper_invocation = raw_args
        .get(1)
        .is_some_and(|arg| crate::wrapper::is_wrapper_invocation(arg));
    let subcommand = raw_args.get(1).map(String::as_str);
    let lint_extra_command = matches!(subcommand, Some("cargo" | "dylint" | "rustup"));
    let sanctioned_edges: Vec<&str> = SANCTIONED_EDGE_ENV_VARS
        .iter()
        .copied()
        .filter(|name| name.get_os().is_some())
        .map(crate::core::EnvKey::name)
        .filter(|name| *name != LINT_EXTRA_EDGE || lint_extra_command)
        .chain(crate::remote_build::auto::runtime_edge(raw_args))
        .collect();
    let parent_role = crate::core::EnvKey::InSoldrRole
        .var()
        .ok()
        .and_then(|value| Role::parse(&value));

    let decision = decide(
        strict,
        inherited.as_deref(),
        current_pid,
        shim_identity,
        wrapper_invocation,
        &sanctioned_edges,
        parent_role,
    );

    if let GuardDecision::Reject {
        inherited_pid,
        reason,
    } = decision
    {
        emit_rejection(inherited_pid, current_pid, raw_args, reason, parent_role);
        return Some(1);
    }

    // Consume the one-hop relocation edge (soldr#2739). It authorized *this*
    // entry; leaving it set would hand the same exemption to every descendant,
    // since env vars are inherited transitively.
    crate::core::EnvKey::SoldrInternalSelfSpawnEdge.remove_var();
    crate::core::EnvKey::SoldrInternalLintExtra.remove_var();

    // Stamp unconditionally, after judgment: children inherit OUR pid, and
    // a wrapper-shaped entry refreshes ownership to itself exactly as
    // soldr#2547's design requires. The role goes with it, so a child can
    // judge *who* spawned it and not merely *how* (item 4's matrix).
    crate::core::EnvKey::InSoldrPid.set_var(current_pid.to_string());
    crate::core::EnvKey::InSoldrRole.set_var(own_role(raw_args, compiler_callback).as_str());
    None
}

/// Legacy native version-forward edges use the same cooperative provenance
/// contract as the guard. Image/ancestry validation remains with the caller.
pub(crate) fn native_forward_edge_allowed(pid: u32) -> bool {
    let role = crate::core::EnvKey::InSoldrRole
        .var()
        .ok()
        .and_then(|value| Role::parse(&value));
    if role != Some(Role::FrontDoor) {
        return false;
    }
    let edges: Vec<_> = [
        crate::core::EnvKey::SoldrGlobalDelegating,
        crate::core::EnvKey::SoldrTrampolining,
    ]
    .into_iter()
    .filter(|key| key.get_os().is_some())
    .map(crate::core::EnvKey::name)
    .collect();
    !edges.is_empty()
        && decide(
            true,
            Some(&pid.to_string()),
            std::process::id(),
            false,
            false,
            &edges,
            role,
        ) == GuardDecision::Allow
}

/// Routing variables the diagnostic is allowed to disclose. An allowlist,
/// not a denylist: the guard fires on process graphs that may carry
/// credentials, registry tokens, or signing material elsewhere in the
/// environment, and soldr#2547 item 5 requires everything unrelated to how
/// this process came to exist to stay out of the record.
const DISCLOSED_ROUTING_ENV_VARS: &[crate::core::EnvKey] = &[
    crate::core::EnvKey::RustcWrapper,
    crate::core::EnvKey::SoldrRustcWrapper,
    crate::core::EnvKey::SoldrGlobalDelegating,
    crate::core::EnvKey::SoldrTrampolining,
];

/// How many argv entries the record keeps. Bounded per soldr#2547 item 5;
/// a rejected re-entry is identified by its head, and a cargo-shaped argv
/// can run to hundreds of entries.
const RECORDED_ARGV_LIMIT: usize = 16;

/// Bounded diagnostic: both processes, the argv head, and only the routing
/// variables relevant to how this process came to exist — never the full
/// environment (soldr#2547 item 5).
fn emit_rejection(
    inherited_pid: u32,
    current_pid: u32,
    raw_args: &[String],
    reason: RejectReason,
    parent_role: Option<Role>,
) {
    let argv_head = raw_args
        .iter()
        .take(4)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let exe = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    eprintln!(
        "soldr: rejected unsanctioned Soldr re-entrancy ({GUARD_MODE_ENV}=strict):\n\
         soldr:   reason: {reason}\n\
         soldr:   inherited {IN_SOLDR_PID_ENV}={inherited_pid} (role {role}), this pid={current_pid}\n\
         soldr:   argv: {argv_head}\n\
         soldr:   exe: {exe}\n\
         soldr:   cwd: {cwd}",
        reason = reason.as_str(),
        role = parent_role.map_or("unknown", Role::as_str),
    );
    for (name, value) in disclosed_routing_env() {
        eprintln!("soldr:   {name}={value}");
    }
    eprintln!("soldr: {}", reason.explain());
    // soldr#2547 item 5: the diagnostic must survive stderr being redirected
    // or absent. The processes this guard exists to catch are precisely the
    // ones nobody is watching — a detached `broker serve` writes its stderr
    // into a spawn log at best, and a rejected child of a tool chain writes
    // it wherever that tool decided. Persist the same facts where `soldr
    // logs` can find them afterwards.
    match write_rejection_record(inherited_pid, current_pid, raw_args, reason, parent_role) {
        Some(path) => eprintln!("soldr:   record: {}", path.display()),
        // Deliberately quiet: a rejection that cannot be journalled is still
        // a rejection, and the stderr text above already carries every field.
        None => eprintln!("soldr:   record: <not written>"),
    }
}

/// Persist the rejection as JSON under `<soldr root>/logs/reentrancy/`,
/// mirroring the `debug-trace` layout. Best effort in every step: this runs
/// on a path that is already exiting 1, so a read-only disk or an
/// unresolvable home must not turn a clean refusal into a crash.
fn write_rejection_record(
    inherited_pid: u32,
    current_pid: u32,
    raw_args: &[String],
    reason: RejectReason,
    parent_role: Option<Role>,
) -> Option<std::path::PathBuf> {
    let dir = crate::core::SoldrPaths::new()
        .ok()?
        .root
        .join("logs")
        .join("reentrancy");
    std::fs::create_dir_all(&dir).ok()?;
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("{unix_ms}-{current_pid}.json"));
    let record = render_rejection_record(&RejectionRecord {
        inherited_pid,
        current_pid,
        raw_args,
        unix_ms,
        exe: std::env::current_exe()
            .map(|exe| exe.display().to_string())
            .ok(),
        cwd: std::env::current_dir()
            .map(|cwd| cwd.display().to_string())
            .ok(),
        routing_env: &disclosed_routing_env(),
        reason,
        parent_role,
    });
    std::fs::write(&path, record).ok()?;
    Some(path)
}

/// The routing variables actually present, in allowlist order.
fn disclosed_routing_env() -> Vec<(String, String)> {
    DISCLOSED_ROUTING_ENV_VARS
        .iter()
        .filter_map(|name| {
            name.var()
                .ok()
                .map(|value| (name.name().to_string(), value))
        })
        .collect()
}

/// Render the record. Pure so the schema and — more importantly — the
/// redaction are unit-testable without touching the process environment or
/// the filesystem.
/// Everything one rejection record reports. A struct rather than nine
/// positional arguments: the two pids and the two roles are all easy to
/// transpose at a call site, and a swapped pair here would misattribute the
/// incident the record exists to explain.
struct RejectionRecord<'a> {
    inherited_pid: u32,
    current_pid: u32,
    raw_args: &'a [String],
    unix_ms: u128,
    exe: Option<String>,
    cwd: Option<String>,
    routing_env: &'a [(String, String)],
    reason: RejectReason,
    parent_role: Option<Role>,
}

fn render_rejection_record(record: &RejectionRecord<'_>) -> String {
    let argv: Vec<&String> = record.raw_args.iter().take(RECORDED_ARGV_LIMIT).collect();
    let routing: serde_json::Map<String, serde_json::Value> = record
        .routing_env
        .iter()
        .map(|(name, value)| (name.clone(), serde_json::Value::String(value.clone())))
        .collect();
    serde_json::json!({
        "schema_version": REJECTION_SCHEMA_VERSION,
        "event": "reentrancy_rejected",
        "unix_ms": record.unix_ms as u64,
        "reason": record.reason.as_str(),
        "inherited_in_soldr_pid": record.inherited_pid,
        "inherited_role": record.parent_role.map(Role::as_str),
        "pid": record.current_pid,
        "exe": record.exe,
        "cwd": record.cwd,
        "argv": argv,
        "argv_truncated": record.raw_args.len() > RECORDED_ARGV_LIMIT,
        "routing_env": routing,
    })
    .to_string()
}

/// Stable shape for consumers of `logs/reentrancy/*.json`.
///
/// Version 1 carries the spawning process's role and the rejection reason as
/// of soldr#2547 item 4; both are additive fields on an unreleased schema, so
/// the version does not move. Still absent is the immediate parent pid, which
/// needs a new cross-platform primitive in `soldr-platform` — Windows has no
/// std `getppid`.
///
const REJECTION_SCHEMA_VERSION: u32 = 1;

#[cfg(test)]
#[path = "reentrancy_guard_tests.rs"]
mod tests;
