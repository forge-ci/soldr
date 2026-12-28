//! Protobuf status snapshot for `soldr agent status`, atomically replaced.
use crate::Result;
use prost::Message;
use serde::Serialize;
use std::{
    fmt,
    io::{Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Closed set of `soldr-agent` outbound lifecycle states (soldr#5753).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, prost::Enumeration, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(i32)]
pub enum AgentState {
    Unspecified = 0,
    Connecting = 1,
    Connected = 2,
    Disconnected = 3,
    Stopped = 4,
}

impl AgentState {
    /// Canonical lowercase wire/display label written into legacy tag 1 and CLI output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::Stopped => "stopped",
        }
    }

    /// Parse a legacy tag-1 state string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "connecting" => Some(Self::Connecting),
            "connected" => Some(Self::Connected),
            "disconnected" => Some(Self::Disconnected),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }
}

impl fmt::Display for AgentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, PartialEq, Message, Serialize)]
pub struct Status {
    #[prost(string, tag = "1")]
    pub state: String,
    #[prost(uint64, tag = "2")]
    pub updated_ms: u64,
    #[prost(string, tag = "3")]
    pub signal_url: String,
    #[prost(string, tag = "4")]
    pub detail: String,
    #[prost(enumeration = "AgentState", tag = "5")]
    pub state_kind: i32,
}
impl Status {
    pub fn write(dir: &Path, state: AgentState, signal_url: &str, detail: &str) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let status = Self {
            state: state.as_str().into(),
            updated_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
            signal_url: signal_url.into(),
            detail: detail.into(),
            state_kind: state as i32,
        };
        let mut staged = kernal_api::fs::TemporaryFile::new_in(dir)?;
        staged.write_all(&status.encode_to_vec())?;
        staged.persist(dir.join("status.pb"))?;
        Ok(())
    }

    /// Typed lifecycle state, preferring additive `state_kind` (tag 5) and
    /// falling back to legacy tag 1 for `status.pb` files written by older agents.
    #[must_use]
    pub fn agent_state(&self) -> AgentState {
        match AgentState::try_from(self.state_kind) {
            Ok(state) if state != AgentState::Unspecified => state,
            _ => AgentState::parse(&self.state).unwrap_or(AgentState::Unspecified),
        }
    }

    pub fn read(dir: &Path) -> Result<Self> {
        let mut data = Vec::new();
        std::fs::File::open(dir.join("status.pb"))?
            .take(16 * 1024 + 1)
            .read_to_end(&mut data)?;
        if data.len() > 16 * 1024 {
            return Err("agent status too large".into());
        }
        Ok(Self::decode(data.as_slice())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_typed_agent_state_and_legacy_label() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        for state in [
            AgentState::Connecting,
            AgentState::Connected,
            AgentState::Disconnected,
            AgentState::Stopped,
        ] {
            Status::write(dir.path(), state, "wss://signal.example", "detail").expect("write");
            let read = Status::read(dir.path()).expect("read");
            assert_eq!(read.agent_state(), state);
            assert_eq!(read.state, state.as_str());
            assert_eq!(read.state_kind, state as i32);
        }
    }

    #[test]
    fn legacy_status_without_state_kind_decodes_from_tag_1() {
        let legacy = Status {
            state: "connected".into(),
            updated_ms: 42,
            signal_url: "wss://signal.example".into(),
            detail: "legacy".into(),
            state_kind: AgentState::Unspecified as i32,
        };
        let decoded = Status::decode(legacy.encode_to_vec().as_slice()).expect("decode");
        assert_eq!(decoded.agent_state(), AgentState::Connected);
    }
}
