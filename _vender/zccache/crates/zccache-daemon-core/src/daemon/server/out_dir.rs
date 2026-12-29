//! Rustc `OUT_DIR` uses whose path is only an input lookup location.
//!
//! Rustc dep-info records the value of `env!("OUT_DIR")`, but not its use site.
//! Normalizing it for arbitrary crates would serve stale artifacts when a crate
//! embeds the path itself (#1021).
//!
//! Two ways an `OUT_DIR` value becomes location-independent:
//!
//! * a narrow per-release certificate (below), kept for entries recorded
//!   before the general rule existed;
//! * the general rule (zccache#1955): `OUT_DIR` lies under the context's
//!   path-remapped worktree root and no compiler output contains the absolute
//!   `OUT_DIR` text. The output bytes are the ground truth for "the path was
//!   only used to find inputs" -- a crate that embeds `env!("OUT_DIR")` keeps
//!   the physical value and stays per-worktree. The verdict is learned when
//!   the entry is stored, and a lookup uses the root-relative value only when
//!   that is exactly what the entry recorded.
//!
//! An `OUT_DIR` outside the worktree root (an external `CARGO_TARGET_DIR`) is
//! not covered by the root remap, so it gets its own
//! `--remap-path-prefix=<OUT_DIR>=/zccache-out-dir/build/<unit>/out`
//! (zccache#2359). That keeps `include!`d generated paths out of the outputs,
//! letting the same output-text proof pass across checkouts; the destination
//! is keyed instead of the physical path and mapped back in diagnostics.

use super::*;
use sha2::{Digest, Sha256};

enum SourceAttestation<'a> {
    Listed(&'a [(&'a str, &'a str)]),
    RustTreeSha256(&'a str),
}

struct PathOnlyCertificate<'a> {
    package_name: &'a str,
    version: &'a str,
    sources: SourceAttestation<'a>,
    generated_name: &'a str,
    generated_sha256: &'a str,
    required_includes: &'a [&'a str],
    cache_value: &'a str,
}

#[derive(Debug)]
pub(super) struct CertifiedOutDir {
    pub(super) path: String,
    /// The one generated input a certificate attests, or `None` when the
    /// root-relative rule applies and every dep-info path under `OUT_DIR` is
    /// rebased.
    pub(super) generated_name: Option<&'static str>,
}

/// Identity value for an `OUT_DIR` proven to be an input lookup location
/// under the worktree root. Versioned so a rule change re-keys cleanly.
const ROOT_RELATIVE_OUT_DIR_PREFIX: &str = "zccache:root-relative-out-dir:v1:";
/// Identity value for a Cargo `OUT_DIR` outside the remapped root, proven to
/// be an input lookup location (zccache#2269).
const TARGET_RELATIVE_OUT_DIR_PREFIX: &str = "zccache:target-relative-out-dir:v1:";

const PATH_ONLY_OUT_DIR_VALUE: &str = "zccache:path-only-out-dir:libsqlite3-sys-0.30.1:v1";
const LIBSQLITE3_SYS_SOURCES: &[(&str, &str)] = &[
    (
        "src/lib.rs",
        "7efb61223be16f97bb65c4541e0c37b97c624b06356d18041654e30b27fb4114",
    ),
    (
        "src/error.rs",
        "c09656237b7e51eec9cac261de83555e60c401071eeaecb7649f8e94b769c156",
    ),
    (
        "build.rs",
        "11bebc3787657749279375ab2e875e52259f995dce8916b4907103975e2a76ee",
    ),
];
const LIBSQLITE3_SYS_CERTIFICATE: PathOnlyCertificate<'static> = PathOnlyCertificate {
    package_name: "libsqlite3-sys",
    version: "0.30.1",
    sources: SourceAttestation::Listed(LIBSQLITE3_SYS_SOURCES),
    generated_name: "bindgen.rs",
    generated_sha256: "8a77e8d566d1637a551ab4e35837e016f6132aa64e9c92fd07b1039898734559",
    required_includes: &["src/error.rs"],
    cache_value: PATH_ONLY_OUT_DIR_VALUE,
};
const SERDE_CORE_CERTIFICATE: PathOnlyCertificate<'static> = PathOnlyCertificate {
    package_name: "serde_core",
    version: "1.0.228",
    sources: SourceAttestation::RustTreeSha256(
        "cee65f0f50fc6839a93d386652a2c5b75ad44df80c80541b9dba892749042ba1",
    ),
    generated_name: "private.rs",
    generated_sha256: "27ad1b5fb4eebeb1da6419cbfad3ac1922ed1d817fcbab0a1dae1bdfd38d8307",
    required_includes: &[],
    cache_value: "zccache:path-only-out-dir:serde_core-1.0.228:v1",
};
const SERDE_CERTIFICATE: PathOnlyCertificate<'static> = PathOnlyCertificate {
    package_name: "serde",
    version: "1.0.228",
    sources: SourceAttestation::RustTreeSha256(
        "1e12c2c58a2c172af6b651a6e10e1837259adffdb3e4f44fdab39123562b540b",
    ),
    generated_name: "private.rs",
    generated_sha256: "f8e9470772811a1bdcd201fb21e14cbf37a57d192b38cd98f66bd4a83442c26b",
    required_includes: &[],
    cache_value: "zccache:path-only-out-dir:serde-1.0.228:v1",
};
const CERTIFICATES: &[PathOnlyCertificate<'static>] = &[
    LIBSQLITE3_SYS_CERTIFICATE,
    SERDE_CORE_CERTIFICATE,
    SERDE_CERTIFICATE,
];

/// Value used only for zccache artifact identity. The caller must still pass
/// the physical `OUT_DIR` to rustc and preserve its physical dep-info for Cargo.
pub(super) fn rustc_env_dep_cache_value(
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
) -> Option<String> {
    if name == "OUT_DIR" {
        if let Some(certificate) = matching_certificate(client_env, source_path, resolved_includes)
        {
            return Some(certificate.cache_value.to_string());
        }
    }
    rustc_env_dep_value(client_env, name).map(str::to_owned)
}

/// Value used for artifact identity when a successful compile is stored.
///
/// Records the root-relative `OUT_DIR` only after proving, from the compiler's
/// own outputs, that the absolute path did not leak into them.
pub(super) fn rustc_env_dep_store_value(
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
    key_root: Option<&Path>,
    outputs: &[RustcOutputFile],
) -> Option<String> {
    rustc_env_dep_store_value_with_certificates(
        client_env,
        name,
        source_path,
        resolved_includes,
        key_root,
        outputs,
        CERTIFICATES,
    )
}

fn rustc_env_dep_store_value_with_certificates(
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
    key_root: Option<&Path>,
    outputs: &[RustcOutputFile],
    certificates: &[PathOnlyCertificate<'_>],
) -> Option<String> {
    if name == "OUT_DIR" {
        if let Some(candidate) = root_relative_out_dir_value(client_env, key_root) {
            let physical = rustc_env_dep_value(client_env, "OUT_DIR").unwrap_or_default();
            if outputs_omit_text(outputs, physical) {
                return Some(candidate);
            }
        }
        if let Some(certificate) = certificates.iter().find(|certificate| {
            path_only_certificate_matches(client_env, source_path, resolved_includes, certificate)
        }) {
            return Some(certificate.cache_value.to_string());
        }
    } else if let Some(candidate) =
        portable_manifest_env_store_value(client_env, name, key_root, outputs)
    {
        return Some(candidate);
    }
    rustc_env_dep_value(client_env, name).map(str::to_owned)
}

/// Value used for artifact identity when an existing entry is checked.
///
/// `recorded` is [`recorded_root_relative_env_deps`], resolved by the caller
/// *before* it enters the depgraph: the check paths invoke this from inside a
/// held context guard, and reading the graph again from there deadlocks the
/// compile. Root-relative values are used only when the entry recorded
/// exactly them, i.e. a prior compile proved the path absent from its outputs;
/// every other entry keeps its certificate or physical value.
pub(super) fn rustc_env_dep_lookup_value(
    recorded: &RecordedRootRelativeEnvDeps,
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
) -> Option<String> {
    match name {
        "OUT_DIR" => {
            if let Some(candidate) = recorded.out_dir.as_deref() {
                return Some(candidate.to_owned());
            }
        }
        "CARGO_MANIFEST_DIR" => {
            if let Some(candidate) = recorded.manifest_dir.as_deref() {
                return Some(candidate.to_owned());
            }
        }
        "CARGO_MANIFEST_PATH" => {
            if let Some(candidate) = recorded.manifest_path.as_deref() {
                return Some(candidate.to_owned());
            }
        }
        "CLIPPY_CONF_DIR" => {
            if let Some(candidate) = recorded.clippy_conf_dir.as_deref() {
                return Some(candidate.to_owned());
            }
        }
        _ => {}
    }
    rustc_env_dep_cache_value(client_env, name, source_path, resolved_includes)
}

/// `OUT_DIR` relative to the remapped worktree root, or `None` when path
/// remapping is off or `OUT_DIR` lies outside the root (a target dir outside
/// the checkout cannot be rebased, so it keeps its physical identity).
pub(super) fn root_relative_out_dir_value(
    client_env: Option<&[(String, String)]>,
    key_root: Option<&Path>,
) -> Option<String> {
    if !path_remap_auto_enabled(client_env) {
        return None;
    }
    let out_dir = Path::new(rustc_env_dep_value(client_env, "OUT_DIR")?);
    if !out_dir.is_absolute() {
        return None;
    }
    // zccache#2269: Cargo names a build-script `OUT_DIR`
    // `<target>/[<triple>/]<profile>/build/<pkg>-<hash>/out`, where `<hash>`
    // already covers the profile, target and build-script unit.
    // soldr#4774: it keys by that target-relative
    // suffix even inside the root, so in-worktree target dirs
    // (`target/lint-targets/<lane>`) do not embed the lane into the key and
    // `rebase_into_current_out_dir` can serve another lane's entry.
    if let Some(suffix) = target_relative_out_dir_suffix(out_dir) {
        return Some(format!("{TARGET_RELATIVE_OUT_DIR_PREFIX}{suffix}"));
    }
    if let Some(relative) = key_root.and_then(|root| {
        let aliases = WorktreeRootAliases::from_path(root);
        aliases.strip_prefix_any(out_dir)
    }) {
        let relative = crate::core::path::normalize_for_key(&relative);
        return (!relative.is_empty()).then(|| format!("{ROOT_RELATIVE_OUT_DIR_PREFIX}{relative}"));
    }
    None
}

/// The target-relative suffix of a Cargo build-script `OUT_DIR`, in either
/// build-dir layout:
///
/// * `build/<pkg>-<hash>/out` (the classic layout);
/// * `build/<pkg>/<hash>/out` (the new build-dir layout nightly Cargo uses,
///   soldr#4777). Without this spelling every nightly `OUT_DIR` fell back to
///   its physical path, so a second target dir (Clippy vs. Dylint, or a
///   lint lane) missed on every build-script consumer.
pub(super) fn target_relative_out_dir_suffix(out_dir: &Path) -> Option<String> {
    let is_unit_hash = |hash: &str| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    if out_dir.file_name()? != "out" {
        return None;
    }
    let unit_dir = out_dir.parent()?;
    let unit = unit_dir.file_name()?.to_str()?;
    let parent = unit_dir.parent()?;
    if parent.file_name()? == "build" {
        let (_, hash) = unit.rsplit_once('-')?;
        return is_unit_hash(hash).then(|| format!("build/{unit}/out"));
    }
    let package = parent.file_name()?.to_str()?;
    (is_unit_hash(unit) && parent.parent()?.file_name()? == "build")
        .then(|| format!("build/{package}/{unit}/out"))
}

/// Remap destination prefix for a build-script `OUT_DIR` outside the
/// remapped worktree root (zccache#2359). The full destination appends the
/// target-relative suffix, so it is identical across checkouts and distinct
/// per build-script unit.
pub(super) const OUT_DIR_REMAP_TOKEN: &str = "/zccache-out-dir";

/// Validated `<from>=<to>` prefix-map pair (`ADV-7-05`, forge-ci/soldr#5834).
///
/// GCC/Clang split `-f*-prefix-map=OLD=NEW` on the FIRST `=`, whereas rustc
/// splits `--remap-path-prefix=OLD=NEW` on the LAST `=` (`rsplit_once`).
/// Separating the two constructors makes corrupt GCC/Clang `=`-bearing prefix
/// maps unrepresentable while validating rustc remaps consistently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RemapPathPrefix {
    from: String,
    to: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemapPathPrefixError {
    MissingSeparator,
    EmptyFrom,
    EmptyTo,
    FromNotAbsolute,
    FromContainsEquals,
    ToContainsEquals,
}

impl RemapPathPrefix {
    /// Construct a GCC/Clang `-f*-prefix-map` pair, rejecting `'='` in either
    /// `from` or `to` because GCC/Clang split on the first `'='`.
    pub(super) fn for_cc_prefix_map(
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> Result<Self, RemapPathPrefixError> {
        let from = from.into();
        let to = to.into();
        if from.is_empty() {
            return Err(RemapPathPrefixError::EmptyFrom);
        }
        if to.is_empty() {
            return Err(RemapPathPrefixError::EmptyTo);
        }
        if !Path::new(&from).is_absolute() {
            return Err(RemapPathPrefixError::FromNotAbsolute);
        }
        if from.contains('=') {
            return Err(RemapPathPrefixError::FromContainsEquals);
        }
        if to.contains('=') {
            return Err(RemapPathPrefixError::ToContainsEquals);
        }
        Ok(Self { from, to })
    }

    /// Parse a rustc `--remap-path-prefix=<from>=<to>` value using rustc's
    /// last-`=` split semantics (`rsplit_once('=')`).
    pub(super) fn parse_rustc(value: &str) -> Result<Self, RemapPathPrefixError> {
        let Some((from, to)) = value.rsplit_once('=') else {
            return Err(RemapPathPrefixError::MissingSeparator);
        };
        if from.is_empty() {
            return Err(RemapPathPrefixError::EmptyFrom);
        }
        if to.is_empty() {
            return Err(RemapPathPrefixError::EmptyTo);
        }
        if !Path::new(from).is_absolute() {
            return Err(RemapPathPrefixError::FromNotAbsolute);
        }
        if to.contains('=') {
            return Err(RemapPathPrefixError::ToContainsEquals);
        }
        Ok(Self {
            from: from.to_owned(),
            to: to.to_owned(),
        })
    }

    pub(super) fn from_path(&self) -> &Path {
        Path::new(&self.from)
    }

    #[cfg(test)]
    pub(super) fn from_str(&self) -> &str {
        &self.from
    }

    pub(super) fn to_str(&self) -> &str {
        &self.to
    }
}

/// Single authoritative `OUT_DIR` remap plan shared by both injection
/// ([`external_out_dir_remap`]) and diagnostic unmapping
/// ([`out_dir_remap_destination`]) so `=`-bearing paths never diverge
/// asymmetrically (`ADV-7-05`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OutDirRemapPlan<'a> {
    pub(super) physical: &'a str,
    pub(super) remap: RemapPathPrefix,
}

impl<'a> OutDirRemapPlan<'a> {
    pub(super) fn resolve(client_env: Option<&'a [(String, String)]>) -> Option<Self> {
        if !path_remap_auto_enabled(client_env) {
            return None;
        }
        let physical = rustc_env_dep_value(client_env, "OUT_DIR")?;
        let out_dir = Path::new(physical);
        let suffix = target_relative_out_dir_suffix(out_dir)?;
        let destination = format!("{OUT_DIR_REMAP_TOKEN}/{suffix}");
        let remap = RemapPathPrefix::for_cc_prefix_map(physical, destination).ok()?;
        Some(Self { physical, remap })
    }
}

/// `(physical OUT_DIR, remap destination)` for a rustc unit whose `OUT_DIR`
/// has Cargo's `build/<pkg>[-|/]<hash>/out` shape, when path remapping is on.
///
/// Applies both outside AND inside `worktree_root` (`T1-4`) so in-worktree
/// target directories (`target/debug` vs `target/lint-targets/<lane>`) emit
/// identical remapped `.rmeta`/`.rlib` paths when injected after `<WT>=.`.
pub(super) fn external_out_dir_remap<'a>(
    client_env: Option<&'a [(String, String)]>,
    _worktree_root: &Path,
) -> Option<(&'a str, String)> {
    let plan = OutDirRemapPlan::resolve(client_env)?;
    Some((plan.physical, plan.remap.to_str().to_owned()))
}

/// The remap destination for this request's `OUT_DIR`, if the auto remap
/// could have been injected; used to map diagnostics back on replay.
pub(super) fn out_dir_remap_destination(
    client_env: Option<&[(String, String)]>,
) -> Option<(String, String)> {
    let plan = OutDirRemapPlan::resolve(client_env)?;
    Some((plan.remap.to_str().to_owned(), plan.physical.to_owned()))
}

/// Key spelling of an injected `OUT_DIR` remap value (`<old>=<new>`): the
/// physical source is dropped when it is the `OUT_DIR` the destination names,
/// so two checkouts with different target dirs key the same. `None` for any
/// other remap.
pub(super) fn out_dir_remap_key_value(value: &str) -> Option<String> {
    let remap = RemapPathPrefix::parse_rustc(value).ok()?;
    let new = remap.to_str();
    let suffix = new.strip_prefix(OUT_DIR_REMAP_TOKEN)?.strip_prefix('/')?;
    let old = remap.from_path();
    (target_relative_out_dir_suffix(old).as_deref() == Some(suffix))
        .then(|| format!("\0zccache-out-dir-remap={new}"))
}

/// Replace the `OUT_DIR` remap destination with the physical `OUT_DIR` in
/// compiler output, line by line. JSON diagnostic lines get a JSON-escaped
/// replacement so Windows separators stay valid. `None` when nothing matched.
pub(super) fn unmap_out_dir_destination(
    bytes: &[u8],
    destination: &str,
    physical: &str,
) -> Option<Vec<u8>> {
    let finder = memchr::memmem::Finder::new(destination.as_bytes());
    finder.find(bytes)?;
    let json_physical = serde_json::to_string(physical).ok()?;
    let json_physical = &json_physical[1..json_physical.len() - 1];
    let mut out = Vec::with_capacity(bytes.len() + physical.len());
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let json = line.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{');
        let replacement = if json { json_physical } else { physical };
        let mut cursor = 0;
        for at in finder.find_iter(line) {
            out.extend_from_slice(&line[cursor..at]);
            out.extend_from_slice(replacement.as_bytes());
            cursor = at + destination.len();
        }
        out.extend_from_slice(&line[cursor..]);
    }
    Some(out)
}

/// Map a recorded dependency path beneath another checkout's `OUT_DIR` for
/// the same build-script unit onto this request's `OUT_DIR`, so a shared
/// entry verifies *this* checkout's generated files (zccache#2269).
/// `None` when the path needs no rebase.
pub(super) fn rebase_into_current_out_dir(
    path: &Path,
    client_env: Option<&[(String, String)]>,
) -> Option<NormalizedPath> {
    let current = Path::new(rustc_env_dep_value(client_env, "OUT_DIR")?);
    if path.starts_with(current) {
        return None;
    }
    let suffix = target_relative_out_dir_suffix(current)?;
    let text = crate::core::path::normalize_for_key(path);
    let marker = format!("/{suffix}/");
    let index = text.find(&marker)?;
    let rest = &text[index + marker.len()..];
    Some(NormalizedPath::new(current.join(rest)))
}

/// A path's text in either slash spelling, searched for in compiler outputs.
pub(super) struct PathText {
    finders: Vec<memchr::memmem::Finder<'static>>,
}

impl PathText {
    /// `None` for an empty path, which proves nothing.
    pub(super) fn new(text: &str) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        let mut spellings = vec![text.to_owned()];
        let forward = text.replace('\\', "/");
        if forward != text {
            spellings.push(forward);
        }
        let finders = spellings
            .into_iter()
            .map(|spelling| memchr::memmem::Finder::new(spelling.as_bytes()).into_owned())
            .collect();
        Some(Self { finders })
    }

    /// Every spelling of the path is absent from `bytes`.
    pub(super) fn absent_from(&self, bytes: &[u8]) -> bool {
        self.finders
            .iter()
            .all(|finder| finder.find(bytes).is_none())
    }
}

/// True when no compiler output other than dep-info contains `text`, in
/// either slash spelling. Dep-info always names `OUT_DIR` and is rebased on
/// replay; an unreadable output fails closed.
pub(super) fn outputs_omit_text(outputs: &[RustcOutputFile], text: &str) -> bool {
    let Some(text) = PathText::new(text).filter(|_| !outputs.is_empty()) else {
        return false;
    };
    outputs
        .iter()
        .filter(|output| {
            output
                .path
                .as_path()
                .extension()
                .is_none_or(|ext| ext != "d")
        })
        .all(|output| match std::fs::read(output.path.as_path()) {
            Ok(bytes) => text.absent_from(&bytes),
            Err(_) => false,
        })
}

/// Physical `OUT_DIR` to replay in dep-info when a per-release certificate
/// matched. Absent proof must not authorize any dep-info transformation.
pub(super) fn certified_rustc_out_dir_from_certificate(
    state: &SharedState,
    context_key: &ContextKey,
    client_env: Option<&[(String, String)]>,
    source_path: &Path,
) -> Option<CertifiedOutDir> {
    let path = rustc_env_dep_value(client_env, "OUT_DIR")?.to_owned();
    let includes = state.dep_graph.load().get_includes(context_key)?;
    let certificate = matching_certificate(client_env, source_path, &includes)?;
    Some(CertifiedOutDir {
        path,
        generated_name: Some(certificate.generated_name),
    })
}

fn matching_certificate(
    client_env: Option<&[(String, String)]>,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
) -> Option<&'static PathOnlyCertificate<'static>> {
    CERTIFICATES.iter().find(|certificate| {
        path_only_certificate_matches(client_env, source_path, resolved_includes, certificate)
    })
}

#[cfg(test)]
fn cache_value_with_certificate(
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
    certificate: &PathOnlyCertificate<'_>,
) -> Option<String> {
    if name == "OUT_DIR"
        && path_only_certificate_matches(client_env, source_path, resolved_includes, certificate)
    {
        return Some(certificate.cache_value.to_string());
    }
    rustc_env_dep_value(client_env, name).map(str::to_owned)
}

fn path_only_certificate_matches(
    client_env: Option<&[(String, String)]>,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
    certificate: &PathOnlyCertificate<'_>,
) -> bool {
    if !path_remap_auto_enabled(client_env)
        || client_env_value(client_env, "CARGO_PKG_NAME") != Some(certificate.package_name)
        || client_env_value(client_env, "CARGO_PKG_VERSION") != Some(certificate.version)
    {
        return false;
    }
    let Some(manifest) = client_env_value(client_env, "CARGO_MANIFEST_DIR") else {
        return false;
    };
    let manifest = Path::new(manifest);
    if !manifest.is_absolute()
        || NormalizedPath::new(source_path) != NormalizedPath::new(manifest.join("src/lib.rs"))
    {
        return false;
    }

    // A patched/future crate version must be audited independently. The
    // Serde packages have many source modules, so pin the complete Rust
    // source tree; libsqlite3-sys pins its three relevant files explicitly.
    match &certificate.sources {
        SourceAttestation::Listed(files) => {
            for &(relative, digest) in *files {
                let Ok(bytes) = std::fs::read(manifest.join(relative)) else {
                    return false;
                };
                if format!("{:x}", Sha256::digest(bytes)) != digest {
                    return false;
                }
            }
        }
        SourceAttestation::RustTreeSha256(expected) => {
            if rust_source_tree_sha256(manifest).as_deref() != Some(*expected) {
                return false;
            }
        }
    }

    let Some(out_dir) = rustc_env_dep_value(client_env, "OUT_DIR") else {
        return false;
    };
    let out_dir = Path::new(out_dir);
    if !out_dir.is_absolute() {
        return false;
    }
    let generated = out_dir.join(certificate.generated_name);
    let generated_path = NormalizedPath::new(&generated);
    if !resolved_includes.contains(&generated_path) {
        return false;
    }
    // The generated file can include another module without spelling OUT_DIR.
    // The dep-info rebase handles only the generated path, so every other
    // resolved include must be covered by the attested package sources.
    if resolved_includes.iter().any(|include| {
        if include == &generated_path {
            return false;
        }
        let attested = match &certificate.sources {
            SourceAttestation::Listed(files) => files.iter().any(|(relative, _)| {
                include == &NormalizedPath::new(manifest.join(relative))
            }),
            SourceAttestation::RustTreeSha256(_) => include
                .as_path()
                .strip_prefix(manifest)
                .ok()
                .is_some_and(|relative| {
                    relative.extension().is_some_and(|extension| extension == "rs")
                        && !relative.components().any(|component| {
                            matches!(component, std::path::Component::Normal(name) if name == "target" || name == ".git")
                        })
                }),
        };
        !attested
    }) {
        return false;
    }
    if certificate
        .required_includes
        .iter()
        .any(|relative| !resolved_includes.contains(&NormalizedPath::new(manifest.join(relative))))
    {
        return false;
    }
    let Ok(generated_bytes) = std::fs::read(&generated) else {
        return false;
    };
    // Exact generated output attestation closes lexical bypasses such as
    // `env ! ("OUT\u{5f}DIR")` that a byte blacklist cannot recognize.
    if format!("{:x}", Sha256::digest(&generated_bytes)) != certificate.generated_sha256 {
        return false;
    }
    // The build script may select/generate different bindings. Their bytes
    // remain in the depgraph key, but refuse a generated macro that could
    // read or embed OUT_DIR independently of the audited source line.
    for forbidden in [
        b"OUT_DIR".as_slice(),
        b"env!".as_slice(),
        b"option_env!".as_slice(),
        b"include!".as_slice(),
        b"include_str!".as_slice(),
        b"include_bytes!".as_slice(),
        b"macro_rules!".as_slice(),
    ] {
        if generated_bytes
            .windows(forbidden.len())
            .any(|window| window == forbidden)
        {
            return false;
        }
    }
    true
}

/// Hash each Rust source's slash-normalized relative name and bytes, sorted
/// by name. Symlinks and unreadable files fail closed. This pins every macro
/// definition in the audited Serde releases, not just their crate root.
fn rust_source_tree_sha256(manifest: &Path) -> Option<String> {
    let mut directories = vec![manifest.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_symlink() {
                return None;
            }
            let path = entry.path();
            if kind.is_dir() {
                if entry.file_name() != "target" && entry.file_name() != ".git" {
                    directories.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let relative = path.strip_prefix(manifest).ok()?;
                files.push((relative.to_string_lossy().replace('\\', "/"), path));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (relative, path) in files {
        hasher.update(relative.as_bytes());
        hasher.update([0]);
        hasher.update(std::fs::read(path).ok()?);
        hasher.update([0]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::depgraph::{CacheVerdict, IncludeSearchPaths, ScanResult};
    use zccache_hash::hash_bytes;

    fn write(path: &Path, bytes: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, bytes).expect("fixture file");
    }

    fn context(source: &Path) -> CompileContext {
        CompileContext {
            source_file: NormalizedPath::new(source),
            include_search: IncludeSearchPaths::default(),
            defines: Vec::new(),
            undefines: Vec::new(),
            flags: Vec::new(),
            force_includes: Vec::new(),
            unknown_flags: Vec::new(),
            compiler_hash: hash_bytes(b"out-dir-test-compiler"),
        }
    }

    #[test]
    fn serde_style_source_tree_certificate_rejects_modified_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("crate");
        let source = root.join("src/lib.rs");
        let generated = root.join("target/out/private.rs");
        write(
            &source,
            "include!(concat!(env!(\"OUT_DIR\"), \"/private.rs\"));\n",
        );
        write(&root.join("build.rs"), "fn main() {}\n");
        write(&generated, "pub const PRIVATE: u32 = 7;\n");
        let generated_digest = format!("{:x}", Sha256::digest(b"pub const PRIVATE: u32 = 7;\n"));
        let tree_digest = rust_source_tree_sha256(&root).expect("source tree digest");
        let certificate = PathOnlyCertificate {
            package_name: "serde-style-test",
            version: "0.1.0",
            sources: SourceAttestation::RustTreeSha256(&tree_digest),
            generated_name: "private.rs",
            generated_sha256: &generated_digest,
            required_includes: &[],
            cache_value: "zccache:path-only-out-dir:serde-style-test:v1",
        };
        let env = vec![
            ("CARGO_PKG_NAME".to_string(), "serde-style-test".to_string()),
            ("CARGO_PKG_VERSION".to_string(), "0.1.0".to_string()),
            (
                "CARGO_MANIFEST_DIR".to_string(),
                root.to_string_lossy().into_owned(),
            ),
            (
                "OUT_DIR".to_string(),
                generated
                    .parent()
                    .expect("out dir")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        ];
        let includes = [NormalizedPath::new(&generated)];
        assert!(path_only_certificate_matches(
            Some(&env),
            &source,
            &includes,
            &certificate,
        ));
        let sibling = root.join("target/out/sibling.rs");
        write(&generated, "mod sibling;\n");
        write(&sibling, "pub const SIBLING: u32 = 9;\n");
        assert!(
            !path_only_certificate_matches(
                Some(&env),
                &source,
                &[
                    NormalizedPath::new(&generated),
                    NormalizedPath::new(&sibling)
                ],
                &certificate,
            ),
            "a sibling include under OUT_DIR cannot be rebased by this certificate"
        );
        let external = temp.path().join("shared.rs");
        write(&external, "pub const PATH: &str = env!(\"OUT_DIR\");\n");
        write(
            &generated,
            &format!("#[path = \"{}\"] mod shared;\n", external.display()),
        );
        assert!(
            !path_only_certificate_matches(
                Some(&env),
                &source,
                &[
                    NormalizedPath::new(&generated),
                    NormalizedPath::new(&external)
                ],
                &certificate,
            ),
            "an unaudited external module may embed OUT_DIR"
        );
        write(
            &generated,
            r#"pub const PATH: &str = env ! ("OUT\u{5f}DIR");"#,
        );
        assert!(
            !path_only_certificate_matches(Some(&env), &source, &includes, &certificate),
            "generated Rust can spell env! and OUT_DIR without literal substrings"
        );
        write(&source, "pub const PATH: &str = env!(\"OUT_DIR\");\n");
        assert!(!path_only_certificate_matches(
            Some(&env),
            &source,
            &includes,
            &certificate,
        ));
    }

    /// #1749: a certified include-only OUT_DIR use must hit in B, and a
    /// changed generated input must still miss. The same certificate check
    /// is used by the daemon's store, slow-check, and fast-hit paths.
    #[test]
    fn perf_certified_out_dir_include_reuses_sibling_worktree() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = "mod error;\ninclude!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n";
        let error = "pub const ERROR: u32 = 1;\n";
        let build = "fn main() {}\n";
        let source_digest = format!("{:x}", Sha256::digest(source.as_bytes()));
        let error_digest = format!("{:x}", Sha256::digest(error.as_bytes()));
        let build_digest = format!("{:x}", Sha256::digest(build.as_bytes()));
        let generated_digest = format!("{:x}", Sha256::digest(b"pub const GENERATED: u32 = 7;\n"));
        let sources = [
            ("src/lib.rs", source_digest.as_str()),
            ("src/error.rs", error_digest.as_str()),
            ("build.rs", build_digest.as_str()),
        ];
        let certificate = PathOnlyCertificate {
            package_name: "out-dir-test",
            version: "0.1.0",
            sources: SourceAttestation::Listed(&sources),
            generated_name: "generated.rs",
            generated_sha256: &generated_digest,
            required_includes: &["src/error.rs"],
            cache_value: "zccache:path-only-out-dir:test:v1",
        };
        let graph = DepGraph::new();
        let key = ContextKey::from_raw([0x49; 32]);
        let mut roots = Vec::new();
        let mut source_paths = Vec::new();
        let mut generated_paths = Vec::new();
        let mut includes = Vec::new();
        let mut environments = Vec::new();
        for name in ["a", "b"] {
            let root = temp.path().join(name);
            let source_path = root.join("src/lib.rs");
            let generated = root.join("target/out/generated.rs");
            let error_path = root.join("src/error.rs");
            write(&source_path, source);
            write(&error_path, error);
            write(&root.join("build.rs"), build);
            write(&generated, "pub const GENERATED: u32 = 7;\n");
            let current_includes = vec![
                NormalizedPath::new(&error_path),
                NormalizedPath::new(&generated),
            ];
            let env = vec![
                ("CARGO_PKG_NAME".to_string(), "out-dir-test".to_string()),
                ("CARGO_PKG_VERSION".to_string(), "0.1.0".to_string()),
                (
                    "CARGO_MANIFEST_DIR".to_string(),
                    root.to_string_lossy().into_owned(),
                ),
                (
                    "OUT_DIR".to_string(),
                    generated
                        .parent()
                        .expect("out dir")
                        .to_string_lossy()
                        .into_owned(),
                ),
                ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            ];
            assert!(path_only_certificate_matches(
                Some(&env),
                &source_path,
                &current_includes,
                &certificate
            ));
            roots.push(root);
            source_paths.push(source_path);
            generated_paths.push(generated);
            includes.push(current_includes);
            environments.push(env);
        }

        let hash_file = |path: &Path| Some(hash_bytes(&std::fs::read(path).expect("input")));
        let a = graph.register_rustc_with_key_and_root_result(
            key,
            context(&source_paths[0]),
            Some(NormalizedPath::new(&roots[0])),
            Vec::new(),
            None,
        );
        let artifact_a = graph
            .update_with_env(
                &a.map_key,
                ScanResult {
                    resolved: includes[0].clone(),
                    unresolved: Vec::new(),
                    has_computed: false,
                },
                hash_file,
                &["OUT_DIR".to_string()],
                |name| {
                    cache_value_with_certificate(
                        Some(&environments[0]),
                        name,
                        &source_paths[0],
                        &includes[0],
                        &certificate,
                    )
                },
            )
            .expect("warm A");
        let b = graph.register_rustc_with_key_and_root_result(
            key,
            context(&source_paths[1]),
            Some(NormalizedPath::new(&roots[1])),
            Vec::new(),
            None,
        );
        assert!(b.rebased_from_equivalent_root);
        assert!(matches!(
            graph.check_with_env(&b.map_key, |_| true, hash_file, |name| {
                cache_value_with_certificate(
                    Some(&environments[1]),
                    name,
                    &source_paths[1],
                    &includes[1],
                    &certificate,
                )
            }),
            CacheVerdict::Hit { artifact_key } if artifact_key == artifact_a
        ));

        write(
            &source_paths[1],
            "pub const PATH: &str = env!(\"OUT_DIR\");\n",
        );
        assert_eq!(
            cache_value_with_certificate(
                Some(&environments[1]),
                "OUT_DIR",
                &source_paths[1],
                &includes[1],
                &certificate,
            ),
            rustc_env_dep_value(Some(&environments[1]), "OUT_DIR").map(str::to_owned),
            "directly embedding OUT_DIR must keep the physical value"
        );
        write(&source_paths[1], source);

        write(
            &generated_paths[1],
            "pub const PATH: &str = env!(\"OUT_DIR\");\n",
        );
        assert_eq!(
            cache_value_with_certificate(
                Some(&environments[1]),
                "OUT_DIR",
                &source_paths[1],
                &includes[1],
                &certificate,
            ),
            rustc_env_dep_value(Some(&environments[1]), "OUT_DIR").map(str::to_owned),
            "generated source that reads OUT_DIR must not be certified"
        );

        write(&generated_paths[1], "pub const GENERATED: u32 = 8;\n");
        assert!(matches!(
            graph.check_with_env(
                &b.map_key,
                |_| true,
                hash_file,
                |name| {
                    cache_value_with_certificate(
                        Some(&environments[1]),
                        name,
                        &source_paths[1],
                        &includes[1],
                        &certificate,
                    )
                }
            ),
            CacheVerdict::HeadersChanged { .. }
        ));
    }

    fn remap_env(out_dir: &Path) -> Vec<(String, String)> {
        vec![
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            (
                "OUT_DIR".to_string(),
                out_dir.to_string_lossy().into_owned(),
            ),
        ]
    }

    fn output(path: &Path, bytes: &[u8]) -> RustcOutputFile {
        write(path, std::str::from_utf8(bytes).unwrap_or_default());
        RustcOutputFile {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            path: NormalizedPath::new(path),
            size: bytes.len() as u64,
        }
    }

    /// zccache#1955: two worktrees whose OUT_DIRs differ only by their root
    /// share one identity, as long as the outputs never contain the path.
    #[test]
    fn include_only_out_dir_is_root_relative_across_worktrees() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut values = Vec::new();
        for name in ["a", "b"] {
            let root = temp.path().join(name);
            let out_dir = root.join("target/debug/build/dep-0123/out");
            let rmeta = output(
                &root.join("target/debug/deps/libdep.rmeta"),
                b"no paths here",
            );
            let depinfo = output(
                &root.join("target/debug/deps/dep.d"),
                format!("# env-dep:OUT_DIR={}\n", out_dir.display()).as_bytes(),
            );
            let env = remap_env(&out_dir);
            values.push(rustc_env_dep_store_value(
                Some(&env),
                "OUT_DIR",
                &root.join("src/lib.rs"),
                &[],
                Some(&root),
                &[rmeta, depinfo],
            ));
        }
        assert_eq!(values[0], values[1], "{values:?}");
        assert_eq!(
            values[0].as_deref(),
            Some("zccache:root-relative-out-dir:v1:target/debug/build/dep-0123/out")
        );
    }

    /// A crate that embeds `env!("OUT_DIR")` keeps the physical value, so it
    /// can never be served to another worktree.
    #[test]
    fn embedded_out_dir_keeps_the_physical_value() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("a");
        let out_dir = root.join("target/debug/build/dep-0123/out");
        let rmeta = output(
            &root.join("target/debug/deps/libdep.rmeta"),
            format!("const P: &str = \"{}\";", out_dir.display()).as_bytes(),
        );
        let env = remap_env(&out_dir);
        let value = rustc_env_dep_store_value(
            Some(&env),
            "OUT_DIR",
            &root.join("src/lib.rs"),
            &[],
            Some(&root),
            &[rmeta],
        );
        assert_eq!(value.as_deref(), Some(out_dir.to_str().unwrap()));
    }

    /// Fail closed: remap off, OUT_DIR outside the root, or an unreadable
    /// output all keep the physical value.
    #[test]
    fn root_relative_out_dir_requires_remap_root_and_readable_outputs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("a");
        let out_dir = root.join("target/out");
        let rmeta = output(&root.join("target/libdep.rmeta"), b"clean");
        let physical = Some(out_dir.to_string_lossy().into_owned());

        let remap_off = vec![(
            "OUT_DIR".to_string(),
            out_dir.to_string_lossy().into_owned(),
        )];
        let store = |env: &[(String, String)], key_root: &Path, outputs: &[RustcOutputFile]| {
            rustc_env_dep_store_value(
                Some(env),
                "OUT_DIR",
                &root.join("src/lib.rs"),
                &[],
                Some(key_root),
                outputs,
            )
        };
        assert_eq!(
            store(&remap_off, &root, std::slice::from_ref(&rmeta)),
            physical
        );
        let elsewhere = temp.path().join("elsewhere");
        assert_eq!(
            store(
                &remap_env(&out_dir),
                &elsewhere,
                std::slice::from_ref(&rmeta)
            ),
            physical
        );
        let missing = RustcOutputFile {
            name: "libgone.rmeta".to_string(),
            path: NormalizedPath::new(root.join("target/libgone.rmeta")),
            size: 0,
        };
        assert_eq!(
            store(&remap_env(&out_dir), &root, &[rmeta, missing]),
            physical
        );
    }

    /// zccache#2269: a registry crate (root = its source dir) built in two
    /// checkouts records the same target-relative `OUT_DIR`, and a recorded
    /// generated file is verified at this checkout's `OUT_DIR`.
    #[test]
    fn registry_out_dir_is_target_relative_across_checkouts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let registry = temp.path().join("registry/dep-1.0.0");
        let mut values = Vec::new();
        for checkout in ["a/target", "b-longer/target/proof-1"] {
            let out_dir = temp
                .path()
                .join(checkout)
                .join("debug/build/dep-0123456789abcdef/out");
            let rmeta = output(&temp.path().join(checkout).join("libdep.rmeta"), b"clean");
            values.push(rustc_env_dep_store_value(
                Some(&remap_env(&out_dir)),
                "OUT_DIR",
                &registry.join("src/lib.rs"),
                &[],
                Some(&registry),
                &[rmeta],
            ));
        }
        assert_eq!(values[0], values[1]);
        assert_eq!(
            values[0].as_deref(),
            Some("zccache:target-relative-out-dir:v1:build/dep-0123456789abcdef/out")
        );
        let current = temp
            .path()
            .join("b/target/debug/build/dep-0123456789abcdef/out");
        let recorded = temp
            .path()
            .join("a/target/debug/build/dep-0123456789abcdef/out/gen/x.rs");
        assert_eq!(
            rebase_into_current_out_dir(&recorded, Some(&remap_env(&current))),
            Some(NormalizedPath::new(current.join("gen/x.rs")))
        );
        assert_eq!(
            rebase_into_current_out_dir(&current.join("x.rs"), Some(&remap_env(&current))),
            None
        );
    }

    /// soldr#4777: nightly Cargo's new build-dir layout
    /// (`build/<pkg>/<hash>/out`) is target-relative too, so a Clippy target
    /// dir and a Dylint target dir outside the worktree key one `OUT_DIR`.
    #[test]
    fn new_build_dir_layout_out_dir_is_target_relative() {
        let value = |out_dir: &str| {
            let env = vec![
                ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
                ("OUT_DIR".to_string(), out_dir.to_string()),
            ];
            root_relative_out_dir_value(Some(&env), Some(Path::new("/repo")))
        };
        let unit = "debug/build/serde/b6e1bbf8efddbbcb/out";
        let clippy = value(&format!("/scratch/target/{unit}"));
        let dylint = value(&format!(
            "/scratch/target/dylint/target/nightly-x86_64-unknown-linux-gnu/{unit}"
        ));
        assert_eq!(
            clippy.as_deref(),
            Some("zccache:target-relative-out-dir:v1:build/serde/b6e1bbf8efddbbcb/out")
        );
        assert_eq!(clippy, dylint);
        // A hash that is not a 16-hex unit hash is not a Cargo unit dir.
        assert_eq!(
            value("/scratch/target/debug/build/serde/not-a-hash/out"),
            None
        );
        // Recorded generated files rebase onto this request's new-layout OUT_DIR.
        let current = format!("/b/target/{unit}");
        let env = vec![("OUT_DIR".to_string(), current.clone())];
        assert_eq!(
            rebase_into_current_out_dir(Path::new(&format!("/a/target/{unit}/gen.rs")), Some(&env)),
            Some(NormalizedPath::new(Path::new(&current).join("gen.rs")))
        );
    }

    /// soldr#4774: disjoint lint target dirs inside the worktree
    /// (`<repo>/target/lint-targets/<lane>`) must key a build-script
    /// `OUT_DIR` identically, so the lane name cannot split the cache.
    #[test]
    fn in_worktree_lane_target_dirs_share_out_dir_key() {
        let root = Path::new("/repo");
        let value = |out_dir: &str| {
            let env = vec![
                ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
                ("OUT_DIR".to_string(), out_dir.to_string()),
            ];
            root_relative_out_dir_value(Some(&env), Some(root))
        };
        let unit = "debug/build/prost-0123456789abcdef/out";
        let a = value(&format!("/repo/target/lint-targets/clippy-a/{unit}"));
        let b = value(&format!("/repo/target/lint-targets/dylint-b/{unit}"));
        assert!(a.is_some());
        assert_eq!(a, b);
        // A non-Cargo OUT_DIR under the root keeps its root-relative identity.
        assert_eq!(
            value("/repo/gen/out"),
            Some(format!("{ROOT_RELATIVE_OUT_DIR_PREFIX}gen/out"))
        );
    }

    /// soldr#5670 (F2-03): crates covered by a legacy per-release certificate
    /// (such as serde_core / serde 1.0.228) must still record the
    /// target-relative `OUT_DIR` token when the remapped outputs omit the
    /// physical `OUT_DIR`, so external `CARGO_TARGET_DIR` checkouts rebase
    /// their recorded `OUT_DIR` includes and hit.
    #[test]
    fn certified_crate_prefers_target_relative_out_dir_when_outputs_omit_physical_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let registry = temp.path().join("registry/serde_core-1.0.228");
        let source = registry.join("src/lib.rs");
        write(
            &source,
            "include!(concat!(env!(\"OUT_DIR\"), \"/private.rs\"));\n",
        );
        write(&registry.join("build.rs"), "fn main() {}\n");
        let out_dir = temp
            .path()
            .join("target-a/release/build/serde_core-0123456789abcdef/out");
        let generated = out_dir.join("private.rs");
        write(&generated, "pub const PRIVATE: u32 = 1;\n");
        let generated_digest = format!("{:x}", Sha256::digest(b"pub const PRIVATE: u32 = 1;\n"));
        let tree_digest = rust_source_tree_sha256(&registry).expect("source tree digest");
        let certificate = PathOnlyCertificate {
            package_name: "serde_core",
            version: "1.0.228",
            sources: SourceAttestation::RustTreeSha256(&tree_digest),
            generated_name: "private.rs",
            generated_sha256: &generated_digest,
            required_includes: &[],
            cache_value: "zccache:path-only-out-dir:serde_core-1.0.228:v1",
        };
        let env = vec![
            ("CARGO_PKG_NAME".to_string(), "serde_core".to_string()),
            ("CARGO_PKG_VERSION".to_string(), "1.0.228".to_string()),
            (
                "CARGO_MANIFEST_DIR".to_string(),
                registry.to_string_lossy().into_owned(),
            ),
            (
                "OUT_DIR".to_string(),
                out_dir.to_string_lossy().into_owned(),
            ),
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        ];
        let includes = [NormalizedPath::new(&generated)];
        let clean_rmeta = output(
            &temp
                .path()
                .join("target-a/release/deps/libserde_core.rmeta"),
            b"remapped output with /zccache-out-dir/build/serde_core-0123456789abcdef/out",
        );
        let stored = rustc_env_dep_store_value_with_certificates(
            Some(&env),
            "OUT_DIR",
            &source,
            &includes,
            Some(&registry),
            &[clean_rmeta],
            std::slice::from_ref(&certificate),
        );
        assert_eq!(
            stored.as_deref(),
            Some("zccache:target-relative-out-dir:v1:build/serde_core-0123456789abcdef/out"),
            "certified crate with clean remapped outputs must record target-relative OUT_DIR for external target-dir rebase"
        );
        let unremapped_rmeta = output(
            &temp
                .path()
                .join("target-a/release/deps/libserde_core_raw.rmeta"),
            format!("contains physical {}", out_dir.display()).as_bytes(),
        );
        let fallback = rustc_env_dep_store_value_with_certificates(
            Some(&env),
            "OUT_DIR",
            &source,
            &includes,
            Some(&registry),
            &[unremapped_rmeta],
            std::slice::from_ref(&certificate),
        );
        assert_eq!(
            fallback.as_deref(),
            Some("zccache:path-only-out-dir:serde_core-1.0.228:v1"),
            "when outputs still contain physical OUT_DIR, legacy certificate fallback remains active"
        );
    }

    #[test]
    fn adv_7_05_equals_in_out_dir_is_symmetric_between_inject_and_unmap() {
        let env = vec![
            (
                "OUT_DIR".to_string(),
                "/tmp/wt=1/repo/target/debug/build/demo-0123456789abcdef/out".to_string(),
            ),
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        ];
        assert!(
            external_out_dir_remap(Some(&env), Path::new("/tmp/wt=1/repo")).is_none(),
            "OUT_DIR containing '=' must not inject prefix map"
        );
        assert!(
            out_dir_remap_destination(Some(&env)).is_none(),
            "ADV-7-05: out_dir_remap_destination must agree with external_out_dir_remap on '=' paths"
        );
        assert_eq!(
            RemapPathPrefix::for_cc_prefix_map("/tmp/wt=1/repo", "."),
            Err(RemapPathPrefixError::FromContainsEquals)
        );
        let parsed = RemapPathPrefix::parse_rustc("/tmp/wt=1/repo=.")
            .expect("rustc rsplit_once accepts '=' in source path");
        assert_eq!(parsed.from_str(), "/tmp/wt=1/repo");
        assert_eq!(parsed.to_str(), ".");
    }

    #[cfg(unix)]
    #[test]
    fn adv_7_06_root_relative_out_dir_handles_symlinked_worktree_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let real_root = temp.path().join("real-wt");
        let link_root = temp.path().join("link-wt");
        let custom_out = real_root.join("custom-out-dir");
        std::fs::create_dir_all(&custom_out).expect("mkdir");
        std::os::unix::fs::symlink(&real_root, &link_root).expect("symlink");

        let env = vec![
            (
                "OUT_DIR".to_string(),
                std::fs::canonicalize(&custom_out)
                    .expect("canon")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        ];
        let rel = root_relative_out_dir_value(Some(&env), Some(&link_root));
        assert_eq!(
            rel.as_deref(),
            Some("zccache:root-relative-out-dir:v1:custom-out-dir"),
            "ADV-7-06: canonical OUT_DIR must strip symlinked logical worktree root"
        );
    }
}
