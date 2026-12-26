fn is_windows() -> bool {
    std::env::consts::OS == "windows"
}

fn is_not_x64() -> bool {
    std::env::consts::ARCH != "x86_64"
}

fn opener() -> &'static str {
    match std::env::consts::OS {
        "macos" => "open",
        "windows" => "rundll32.exe",
        _ => "xdg-open",
    }
}

fn pair() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x64",
        _ => "other",
    }
}

fn main() {
    let _ = (is_windows(), is_not_x64(), opener(), pair());
}
