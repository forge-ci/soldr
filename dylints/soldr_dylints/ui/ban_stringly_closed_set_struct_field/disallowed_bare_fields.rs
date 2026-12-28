#[allow(dead_code)]
struct BareStringlyRecord {
    mode: &'static str,
    triple: String,
    kind: Option<String>,
    status: String,
    verdict: Option<&'static str>,
    backend: &'static str,
    tier: String,
    outcome: String,
    state: String,
    format: &'static str,
    // Non-matching words that merely end with closed-set letters must stay allowed.
    chmod: &'static str,
    mankind: String,
    estate: String,
    frontier: String,
    reformat: String,
}

fn main() {
    let _ = BareStringlyRecord {
        mode: "purge",
        triple: "x86_64-unknown-linux-gnu".to_string(),
        kind: Some("cargo_target".to_string()),
        status: "ok".to_string(),
        verdict: Some("excluded"),
        backend: "embedded",
        tier: "primary".to_string(),
        outcome: "hit".to_string(),
        state: "running".to_string(),
        format: "json",
        chmod: "0644",
        mankind: "ok".to_string(),
        estate: "ok".to_string(),
        frontier: "ok".to_string(),
        reformat: "ok".to_string(),
    };
}
