#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetTriple {
    X86_64WindowsMsvc,
    Aarch64Darwin,
    X86_64LinuxGnu,
}

impl TargetTriple {
    fn is_windows_msvc(self) -> bool {
        matches!(self, Self::X86_64WindowsMsvc)
    }

    fn is_darwin(self) -> bool {
        matches!(self, Self::Aarch64Darwin)
    }
}

fn is_azure_blob_host(host: &str) -> bool {
    host.ends_with(".blob.core.windows.net")
}

fn asset_mentions_msvc(asset_name: &str) -> bool {
    asset_name.contains("msvc")
}

#[allow(ban_raw_target_triple_string_ops)]
fn edge_parser_exempt(raw: &str) -> bool {
    raw.ends_with("-pc-windows-msvc")
}

fn main() {
    let t = TargetTriple::X86_64WindowsMsvc;
    let _ = (
        t.is_windows_msvc(),
        t.is_darwin(),
        is_azure_blob_host("foo.blob.core.windows.net"),
        asset_mentions_msvc("tool-msvc.zip"),
        edge_parser_exempt("x86_64-pc-windows-msvc"),
    );
}
