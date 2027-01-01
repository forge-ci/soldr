//! Typed JSON payloads decoded from the broker's `AdminVerb::Status` reply
//! (soldr#5420, soldr#5753).

/// Typed backend route state from the broker's `AdminVerb::Status` JSON
/// snapshot (soldr#5420, soldr#5753).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum BrokerRouteState {
    #[default]
    Unknown,
    Ready,
    Starting,
    Stopping,
    Draining,
    Failed,
    Other(String),
}

impl BrokerRouteState {
    fn from_wire(raw: String) -> Self {
        match raw.trim() {
            "" | "unknown" => Self::Unknown,
            "ready" => Self::Ready,
            "starting" => Self::Starting,
            "stopping" => Self::Stopping,
            "draining" => Self::Draining,
            "failed" => Self::Failed,
            _ => Self::Other(raw),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Unknown => "unknown",
            Self::Ready => "ready",
            Self::Starting => "starting",
            Self::Stopping => "stopping",
            Self::Draining => "draining",
            Self::Failed => "failed",
            Self::Other(other) => other.as_str(),
        }
    }
}

impl serde::Serialize for BrokerRouteState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for BrokerRouteState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from_wire(raw))
    }
}

/// Typed JSON payload returned by the broker's `AdminVerb::Status` (`json: true`)
/// reply (soldr#5753). Shared between `broker_cmd` and `broker_spawn` so callers
/// never parse `AdminReply.body` through untyped `serde_json::Value` maps.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BrokerAdminRoute {
    #[serde(default)]
    pub(crate) service_name: String,
    #[serde(default)]
    pub(crate) service_version: String,
    #[serde(default)]
    pub(crate) pid: u32,
    #[serde(default)]
    pub(crate) state: BrokerRouteState,
    #[serde(flatten)]
    pub(crate) extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Typed snapshot decoded from `AdminReply.body` for broker admin STATUS queries
/// (soldr#5753).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BrokerAdminSnapshot {
    #[serde(default)]
    pub(crate) broker_instance: Option<String>,
    #[serde(default)]
    pub(crate) broker_pid: Option<u32>,
    #[serde(default)]
    pub(crate) backends: Vec<BrokerAdminRoute>,
    /// Absent from a broker that predates the report: unknown, never clean.
    #[serde(default)]
    pub(crate) handles: Option<crate::core::wire::proto::WireHandleReport>,
}

impl BrokerAdminSnapshot {
    pub(crate) fn from_json_str(body: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(body)
    }

    pub(crate) fn nonzero_broker_pid(&self) -> Option<u32> {
        self.broker_pid.filter(|pid| *pid != 0)
    }
}
