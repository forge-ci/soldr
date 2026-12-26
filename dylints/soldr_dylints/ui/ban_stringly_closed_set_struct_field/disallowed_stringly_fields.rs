#[allow(dead_code)]
struct StringlyRecord {
    link_mode: &'static str,
    target_triple: String,
    driver_mode: Option<String>,
    soldr_outcome: String,
    codegen_backend: Option<&'static str>,
}

fn main() {
    let _ = StringlyRecord {
        link_mode: "hardlink",
        target_triple: "x86_64-unknown-linux-gnu".to_string(),
        driver_mode: Some("cl".to_string()),
        soldr_outcome: "hit".to_string(),
        codegen_backend: Some("forge"),
    };
}
