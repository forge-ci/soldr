#[derive(Clone, Copy, PartialEq, Eq)]
enum HostOs {
    Windows,
    MacOs,
    Linux,
}

fn opener(os: HostOs) -> &'static str {
    match os {
        HostOs::MacOs => "open",
        HostOs::Windows => "rundll32.exe",
        HostOs::Linux => "xdg-open",
    }
}

fn diagnostic_label() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn main() {
    let _ = (opener(HostOs::Linux), diagnostic_label());
}
