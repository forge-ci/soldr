#[derive(Clone, Copy)]
enum LinkMode {
    Hardlink,
}

#[derive(Clone, Copy)]
enum TargetTriple {
    X86_64LinuxGnu,
}

#[derive(Clone, Copy)]
enum DriverMode {
    Cl,
}

#[allow(dead_code)]
struct TypedRecord {
    link_mode: LinkMode,
    target_triple: TargetTriple,
    driver_mode: Option<DriverMode>,
    crate_name: String,
    message: &'static str,
}

fn main() {
    let _ = TypedRecord {
        link_mode: LinkMode::Hardlink,
        target_triple: TargetTriple::X86_64LinuxGnu,
        driver_mode: Some(DriverMode::Cl),
        crate_name: "soldr-core".to_string(),
        message: "ok",
    };
}
