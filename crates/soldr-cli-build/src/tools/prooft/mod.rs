//! Typed client and fail-closed JSON decoders for `prooft` (soldr#5518).

mod manifest;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use crate::tools::{execute_async, RenderedArgv, ToolError, ToolManifest as _};

pub use manifest::{ProoftEmitRequest, ProoftLaunch, ProoftOptions, ProoftProbeRequest};

/// Decoded JSON outcome of `prooft verify --format json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProoftVerifyOutcome {
    pub authorized: bool,
    pub lane: Option<String>,
    pub tree: Option<String>,
    pub reason: Option<String>,
}

/// Decoded JSON outcome of `prooft inspect --format json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProoftInspectOutcome {
    pub schema_version: u32,
    pub lane: String,
    pub tree: String,
    pub gates: Vec<String>,
}

/// Decoded JSON outcome of `prooft emit --format json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProoftEmitOutcome {
    pub emitted: bool,
    pub dry_run: bool,
    pub trailer: Option<String>,
}

/// Typed `prooft` client. Read-only probes and mutating/signing emission are
/// distinct methods taking distinct request types.
pub struct ProoftTool {
    manifest: manifest::Manifest,
}

impl ProoftTool {
    pub fn new(options: ProoftOptions) -> Self {
        Self {
            manifest: manifest::Manifest::new(options),
        }
    }

    pub fn plan_probe(&self, request: ProoftProbeRequest<'_>) -> Command {
        self.manifest
            .render(manifest::ManifestRequest::Probe(request))
    }

    pub fn plan_probe_argv(&self, request: ProoftProbeRequest<'_>) -> RenderedArgv {
        RenderedArgv::from_command(&self.plan_probe(request))
    }

    pub fn plan_emit(&self, request: ProoftEmitRequest<'_>) -> Command {
        self.manifest
            .render(manifest::ManifestRequest::Emit(request))
    }

    pub fn plan_emit_argv(&self, request: ProoftEmitRequest<'_>) -> RenderedArgv {
        RenderedArgv::from_command(&self.plan_emit(request))
    }

    /// Run read-only `prooft verify` and decode its JSON result fail-closed.
    /// Non-zero exits preserve stdout-only diagnostics when stderr is empty.
    pub async fn verify(
        &self,
        proof_path: &Path,
        expected_tree: Option<&str>,
        policy_path: Option<&Path>,
    ) -> Result<ProoftVerifyOutcome, ToolError> {
        if let Some(tree) = expected_tree {
            validate_hex_tree(tree)?;
        }
        let output = execute_async(
            &self.manifest,
            manifest::ManifestRequest::Probe(ProoftProbeRequest::Verify {
                proof_path,
                expected_tree,
                policy_path,
            }),
        )
        .await?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "prooft verify",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        decode_verify_json(&output.stdout)
    }

    /// Run read-only `prooft inspect` and decode its JSON result fail-closed.
    pub async fn inspect(&self, proof_path: &Path) -> Result<ProoftInspectOutcome, ToolError> {
        let output = execute_async(
            &self.manifest,
            manifest::ManifestRequest::Probe(ProoftProbeRequest::Inspect { proof_path }),
        )
        .await?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "prooft inspect",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        decode_inspect_json(&output.stdout)
    }

    /// Run explicit `prooft emit` (dry-run or live signing/emission).
    pub async fn emit(
        &self,
        request: ProoftEmitRequest<'_>,
    ) -> Result<ProoftEmitOutcome, ToolError> {
        validate_lane(request.lane)?;
        validate_hex_tree(request.commit_tree)?;
        let output =
            execute_async(&self.manifest, manifest::ManifestRequest::Emit(request)).await?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "prooft emit",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        let decoded = decode_emit_json(&output.stdout)?;
        if request.dry_run && !decoded.dry_run {
            return Err(ToolError::MalformedOutput {
                context: "prooft emit",
                detail: "requested dry-run emit but tool reported dry_run=false".to_owned(),
            });
        }
        Ok(decoded)
    }
}

fn validate_hex_tree(tree: &str) -> Result<(), ToolError> {
    if !matches!(tree.len(), 40 | 64) || !tree.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ToolError::InvalidInput {
            field: "commit tree SHA",
            detail: format!("expected 40- or 64-char hex SHA, got {tree:?}"),
        });
    }
    Ok(())
}

fn validate_lane(lane: &str) -> Result<(), ToolError> {
    if lane.is_empty()
        || lane.starts_with('-')
        || !lane
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(ToolError::InvalidInput {
            field: "prooft lane",
            detail: format!("invalid lane identifier {lane:?}"),
        });
    }
    Ok(())
}

pub fn decode_verify_json(stdout: &[u8]) -> Result<ProoftVerifyOutcome, ToolError> {
    let fields = parse_json_object(stdout, "prooft verify")?;
    let authorized = require_bool(&fields, "authorized", "prooft verify")?;
    let lane = optional_string(&fields, "lane", "prooft verify")?;
    let tree = optional_string(&fields, "tree", "prooft verify")?;
    let reason = optional_string(&fields, "reason", "prooft verify")?;
    Ok(ProoftVerifyOutcome {
        authorized,
        lane,
        tree,
        reason,
    })
}

pub fn decode_inspect_json(stdout: &[u8]) -> Result<ProoftInspectOutcome, ToolError> {
    let fields = parse_json_object(stdout, "prooft inspect")?;
    let schema_version = require_u32(&fields, "schema_version", "prooft inspect")?;
    let lane = require_string(&fields, "lane", "prooft inspect")?;
    let tree = require_string(&fields, "tree", "prooft inspect")?;
    let gates = optional_string_array(&fields, "gates", "prooft inspect")?;
    Ok(ProoftInspectOutcome {
        schema_version,
        lane,
        tree,
        gates,
    })
}

pub fn decode_emit_json(stdout: &[u8]) -> Result<ProoftEmitOutcome, ToolError> {
    let fields = parse_json_object(stdout, "prooft emit")?;
    let emitted = require_bool(&fields, "emitted", "prooft emit")?;
    let dry_run = require_bool(&fields, "dry_run", "prooft emit")?;
    let trailer = optional_string(&fields, "trailer", "prooft emit")?;
    Ok(ProoftEmitOutcome {
        emitted,
        dry_run,
        trailer,
    })
}

// ---- Strict zero-dependency JSON decoder for prooft outcomes --------------

#[derive(Debug)]
enum JsonVal {
    Null,
    Bool(bool),
    UInt(u64),
    Str(String),
    Array(Vec<JsonVal>),
    Object,
}

fn malformed(context: &'static str, detail: impl Into<String>) -> ToolError {
    ToolError::MalformedOutput {
        context,
        detail: detail.into(),
    }
}

fn require_bool(
    fields: &BTreeMap<String, JsonVal>,
    key: &str,
    context: &'static str,
) -> Result<bool, ToolError> {
    if let Some(JsonVal::Bool(value)) = fields.get(key) {
        Ok(*value)
    } else {
        Err(malformed(context, format!("missing boolean field `{key}`")))
    }
}

fn require_u32(
    fields: &BTreeMap<String, JsonVal>,
    key: &str,
    context: &'static str,
) -> Result<u32, ToolError> {
    if let Some(JsonVal::UInt(value)) = fields.get(key) {
        u32::try_from(*value)
            .map_err(|_| malformed(context, format!("integer overflow in `{key}`")))
    } else {
        Err(malformed(context, format!("missing u32 field `{key}`")))
    }
}

fn require_string(
    fields: &BTreeMap<String, JsonVal>,
    key: &str,
    context: &'static str,
) -> Result<String, ToolError> {
    if let Some(JsonVal::Str(value)) = fields.get(key) {
        Ok(value.clone())
    } else {
        Err(malformed(context, format!("missing string field `{key}`")))
    }
}

fn optional_string(
    fields: &BTreeMap<String, JsonVal>,
    key: &str,
    context: &'static str,
) -> Result<Option<String>, ToolError> {
    match fields.get(key) {
        None | Some(JsonVal::Null) => Ok(None),
        Some(JsonVal::Str(value)) => Ok(Some(value.clone())),
        Some(JsonVal::Bool(_) | JsonVal::UInt(_) | JsonVal::Array(_) | JsonVal::Object) => Err(
            malformed(context, format!("expected string or null for `{key}`")),
        ),
    }
}

fn optional_string_array(
    fields: &BTreeMap<String, JsonVal>,
    key: &str,
    context: &'static str,
) -> Result<Vec<String>, ToolError> {
    match fields.get(key) {
        None | Some(JsonVal::Null) => Ok(Vec::new()),
        Some(JsonVal::Array(items)) => items
            .iter()
            .map(|item| {
                if let JsonVal::Str(s) = item {
                    Ok(s.clone())
                } else {
                    Err(malformed(
                        context,
                        format!("expected string element in `{key}`"),
                    ))
                }
            })
            .collect(),
        Some(JsonVal::Bool(_) | JsonVal::UInt(_) | JsonVal::Str(_) | JsonVal::Object) => {
            Err(malformed(context, format!("expected array for `{key}`")))
        }
    }
}

fn parse_json_object(
    raw: &[u8],
    context: &'static str,
) -> Result<BTreeMap<String, JsonVal>, ToolError> {
    let text = std::str::from_utf8(raw).map_err(|err| malformed(context, err.to_string()))?;
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        pos: 0,
        context,
    };
    let map = parser.parse_object()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(malformed(context, "trailing tokens after JSON object"));
    }
    Ok(map)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    context: &'static str,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self
            .bytes
            .get(self.pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, expected: u8) -> Result<(), ToolError> {
        self.skip_ws();
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(malformed(
                self.context,
                format!("expected `{}` at byte {}", expected as char, self.pos),
            ))
        }
    }

    fn parse_object(&mut self) -> Result<BTreeMap<String, JsonVal>, ToolError> {
        self.expect(b'{')?;
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(map);
        }
        loop {
            let key = self.parse_string()?;
            self.expect(b':')?;
            let value = self.parse_value()?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(map);
                }
                _ => {
                    return Err(malformed(
                        self.context,
                        "expected `,` or `}` in JSON object",
                    ))
                }
            }
        }
    }

    fn parse_value(&mut self) -> Result<JsonVal, ToolError> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b'{') => {
                let _ = self.parse_object()?;
                Ok(JsonVal::Object)
            }
            Some(b'[') => self.parse_array().map(JsonVal::Array),
            Some(b't') => self.consume_literal(b"true", JsonVal::Bool(true)),
            Some(b'f') => self.consume_literal(b"false", JsonVal::Bool(false)),
            Some(b'n') => self.consume_literal(b"null", JsonVal::Null),
            Some(b'0'..=b'9') => self.parse_uint().map(JsonVal::UInt),
            _ => Err(malformed(
                self.context,
                format!("unexpected JSON token at byte {}", self.pos),
            )),
        }
    }

    fn consume_literal(&mut self, literal: &[u8], val: JsonVal) -> Result<JsonVal, ToolError> {
        if self.bytes[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(val)
        } else {
            Err(malformed(self.context, "invalid JSON literal"))
        }
    }

    fn parse_array(&mut self) -> Result<Vec<JsonVal>, ToolError> {
        self.expect(b'[')?;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(items);
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(items);
                }
                _ => return Err(malformed(self.context, "expected `,` or `]` in JSON array")),
            }
        }
    }

    fn parse_uint(&mut self) -> Result<u64, ToolError> {
        let start = self.pos;
        while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|err| malformed(self.context, err.to_string()))?;
        slice
            .parse::<u64>()
            .map_err(|err| malformed(self.context, format!("invalid integer: {err}")))
    }

    fn parse_string(&mut self) -> Result<String, ToolError> {
        self.expect(b'"')?;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err(malformed(
                            self.context,
                            "unterminated escape in JSON string",
                        ));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => {
                            return Err(malformed(
                                self.context,
                                format!("unsupported escape `\\{}`", esc as char),
                            ))
                        }
                    }
                }
                ch if ch < 0x20 => {
                    return Err(malformed(self.context, "unescaped control character"));
                }
                _ => {
                    let start = self.pos - 1;
                    while self
                        .bytes
                        .get(self.pos)
                        .is_some_and(|next| *next >= 0x20 && *next != b'"' && *next != b'\\')
                    {
                        self.pos += 1;
                    }
                    let chunk = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|err| malformed(self.context, err.to_string()))?;
                    out.push_str(chunk);
                }
            }
        }
        Err(malformed(self.context, "unterminated JSON string"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_decoder_fails_closed_when_authorized_field_missing_or_malformed() {
        assert!(decode_verify_json(b"{}").is_err());
        assert!(decode_verify_json(b"not json").is_err());
        assert!(decode_verify_json(b"{\"authorized\": \"yes\"}").is_err());
        let ok = decode_verify_json(b"{\"authorized\": false, \"reason\": \"stale tree\"}")
            .expect("valid json");
        assert!(!ok.authorized);
        assert_eq!(ok.reason.as_deref(), Some("stale tree"));

        let inspect = decode_inspect_json(
            b"{\"schema_version\": 3, \"lane\": \"lint\", \"tree\": \"abc\", \"gates\": [\"rust/x64/clippy\"]}",
        )
        .expect("valid inspect json");
        assert_eq!(inspect.schema_version, 3);
        assert_eq!(inspect.gates, ["rust/x64/clippy"]);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn emit_rejects_flag_shaped_lane_and_bad_tree_before_spawn() {
        let tool = ProoftTool::new(ProoftOptions::direct("/nonexistent/prooft", "/tmp"));
        let bad_lane = tool
            .emit(ProoftEmitRequest {
                report_path: Path::new("/tmp/r.json"),
                out_path: Path::new("/tmp/p.json"),
                lane: "--bad",
                commit_tree: &"a".repeat(40),
                dry_run: true,
            })
            .await
            .expect_err("bad lane rejected");
        assert!(matches!(bad_lane, ToolError::InvalidInput { .. }));

        let bad_tree = tool
            .emit(ProoftEmitRequest {
                report_path: Path::new("/tmp/r.json"),
                out_path: Path::new("/tmp/p.json"),
                lane: "lint",
                commit_tree: "not-a-sha",
                dry_run: true,
            })
            .await
            .expect_err("bad tree rejected");
        assert!(matches!(bad_tree, ToolError::InvalidInput { .. }));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn verify_preserves_stdout_only_failure_message_from_real_subprocess() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("temp");
        let fake_prooft = soldr_core::core::tool_output::write_fake_tool(
            tmp.path(),
            "prooft",
            "PROOFT_STDOUT_ONLY_FAILURE_5518: missing required gate rust/x86_64/dylint\n",
            "",
            1,
        );
        let tool = ProoftTool::new(ProoftOptions::direct(&fake_prooft, tmp.path()));
        let err = tool
            .verify(&tmp.path().join("proof.json"), None, None)
            .await
            .expect_err("non-zero exit must error");
        assert!(matches!(err, ToolError::UnexpectedExit { .. }));
        assert!(
            err.diagnostic_detail()
                .contains("PROOFT_STDOUT_ONLY_FAILURE_5518"),
            "stdout-only failure must not be lost: {}",
            err.diagnostic_detail()
        );
        assert!(
            err.to_string().contains("PROOFT_STDOUT_ONLY_FAILURE_5518"),
            "Display must include stdout-only primary error: {err}"
        );
    }
}
