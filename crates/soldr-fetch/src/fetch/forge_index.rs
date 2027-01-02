//! Signed Forge pin index: adopt a new plugin release without a new Soldr.
//!
//! A project commits `soldr-forge.lock.json` and its `.minisig`. When present
//! they replace the built-in pins entirely; builds never fetch a newer one.
//! The plugin is native code that rustc loads, so the index must carry a
//! prehashed minisign signature from a key compiled into Soldr. See
//! `docs/FORGE_PIN_INDEX.md`.
use std::borrow::Cow;
use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;

use kernal_api::crypto::minisign;

use crate::core::{NormalizedPath, SoldrError};

pub const LOCK_FILE: &str = "soldr-forge.lock.json";
const SIGNATURE_SUFFIX: &str = ".minisig";
const BUILTIN: &str = include_str!("forge-pins.json");
const TOOL: &str = "rustc-codegen-forge";
const SCHEMA_VERSION: u32 = 1;
/// Bundle layout and load flags this Soldr understands.
const PLUGIN_CONTRACT: u32 = 1;
/// Raised only to revoke every index below it.
const MIN_SERIAL: u64 = 1;
const MAX_BYTES: u64 = 1024 * 1024;

/// Public keys allowed to sign an index. Empty until the maintainer publishes
/// one, so every lock file is refused rather than trusted.
const TRUSTED_KEYS: &[&str] = &[];

/// One plugin: a Forge release built for one compiler on one host.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Pin {
    /// Upstream Forge release the catalogue bundle was produced from.
    /// Kept in the pin row so the asset name can never disagree with the
    /// digests beside it (soldr#5147).
    pub version: String,
    pub host: String,
    pub commit: String,
    pub archive: String,
    pub plugin: String,
    /// Absent in the built-in rows, which are this contract by construction.
    #[serde(default = "current_contract")]
    plugin_contract: u32,
}

fn current_contract() -> u32 {
    PLUGIN_CONTRACT
}

#[derive(serde::Deserialize)]
struct Index {
    schema_version: u32,
    tool: String,
    serial: u64,
    pins: Vec<Pin>,
}

/// The pins one build uses.
#[derive(Debug)]
pub struct PinSet {
    text: Cow<'static, str>,
    pins: Vec<Pin>,
    lock: Option<NormalizedPath>,
}

fn refuse(path: &Path, what: impl std::fmt::Display) -> SoldrError {
    SoldrError::IntegrityVerification {
        message: format!("Forge pin index {}: {what}", path.display()),
    }
}

fn is_hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `version` and `host` become part of a file name.
fn is_name(text: &str) -> bool {
    !text.is_empty()
        && !text.contains("..")
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn read_capped(path: &Path) -> Result<Vec<u8>, SoldrError> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| refuse(path, format!("unreadable: {e}")))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(refuse(path, "larger than 1 MiB"));
    }
    Ok(bytes)
}

fn signed_by(key: &str, content: &[u8], signature: &minisign::Signature) -> bool {
    let Ok(key) = minisign::PublicKey::from_base64(key) else {
        return false;
    };
    let Ok(mut stream) = key.verify_stream(signature) else {
        return false;
    };
    stream.update(content);
    stream.finalize().is_ok()
}

impl PinSet {
    /// The pins compiled into this Soldr.
    pub fn builtin() -> Self {
        Self {
            text: Cow::Borrowed(BUILTIN),
            pins: serde_json::from_str(BUILTIN).expect("Forge pins"),
            lock: None,
        }
    }

    /// `choice` is `SOLDR_FORGE_INDEX`: `builtin`, or the path of an index.
    /// Without it, the nearest lock file at or above `start` wins.
    pub fn discover(start: &Path, choice: Option<&OsStr>) -> Result<Self, SoldrError> {
        Self::discover_with(start, choice, TRUSTED_KEYS)
    }

    fn discover_with(
        start: &Path,
        choice: Option<&OsStr>,
        keys: &[&str],
    ) -> Result<Self, SoldrError> {
        match choice.filter(|value| !value.is_empty()) {
            Some(value) if value == "builtin" => Ok(Self::builtin()),
            Some(path) => Self::load(Path::new(path), keys),
            None => match start
                .ancestors()
                .map(|dir| NormalizedPath::new(dir).join(LOCK_FILE))
                .find(|path| path.as_path().is_file())
            {
                Some(path) => Self::load(path.as_path(), keys),
                None => Ok(Self::builtin()),
            },
        }
    }

    fn load(path: &Path, keys: &[&str]) -> Result<Self, SoldrError> {
        if keys.is_empty() {
            return Err(refuse(path, "this Soldr has no trusted index key yet"));
        }
        let content = read_capped(path)?;
        let mut signature_path = path.as_os_str().to_owned();
        signature_path.push(SIGNATURE_SUFFIX);
        let signature_path = NormalizedPath::new(signature_path);
        let signature = String::from_utf8(read_capped(signature_path.as_path())?)
            .ok()
            .and_then(|text| minisign::Signature::decode(&text).ok())
            .ok_or_else(|| refuse(signature_path.as_path(), "not a minisign signature"))?;
        if !keys.iter().any(|key| signed_by(key, &content, &signature)) {
            return Err(refuse(path, "signature does not match a trusted key"));
        }
        let text = String::from_utf8(content).map_err(|_| refuse(path, "not UTF-8"))?;
        let index: Index =
            serde_json::from_str(&text).map_err(|e| refuse(path, format!("invalid: {e}")))?;
        if index.schema_version != SCHEMA_VERSION {
            return Err(refuse(path, "unsupported schema_version"));
        }
        if index.tool != TOOL {
            return Err(refuse(
                path,
                format!("signed for another tool: {}", index.tool),
            ));
        }
        if index.serial < MIN_SERIAL {
            return Err(refuse(path, "revoked serial"));
        }
        if let Some(pin) = index.pins.iter().find(|pin| {
            !is_name(&pin.version)
                || !is_name(&pin.host)
                || !is_hex(&pin.commit, 40)
                || !is_hex(&pin.archive, 64)
                || !is_hex(&pin.plugin, 64)
        }) {
            return Err(refuse(path, format!("malformed pin for {}", pin.commit)));
        }
        let mut pins = index.pins;
        pins.retain(|pin| pin.plugin_contract == PLUGIN_CONTRACT);
        Ok(Self {
            text: Cow::Owned(text),
            pins,
            lock: Some(NormalizedPath::new(path)),
        })
    }

    pub fn find(&self, host: &str, commit: &str) -> Option<&Pin> {
        self.pins
            .iter()
            .find(|pin| pin.host == host && pin.commit == commit)
    }

    /// The exact document in force, for fingerprints.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The lock file these pins came from, if they are not built in.
    pub fn lock(&self) -> Option<&Path> {
        self.lock.as_ref().map(NormalizedPath::as_path)
    }
}

#[cfg(test)]
#[path = "forge_index_tests.rs"]
mod tests;
