// edition:2021
#![allow(dead_code)]

use std::path::Path;

struct NormalizedPath {
    inner: String,
}

impl NormalizedPath {
    fn new(p: &Path) -> Self {
        Self {
            inner: p.to_string_lossy().into_owned(),
        }
    }

    fn join(&self, seg: &str) -> Self {
        Self {
            inner: format!("{}/{seg}", self.inner),
        }
    }

    fn as_path(&self) -> &Path {
        Path::new(&self.inner)
    }
}

struct WorkspaceRoot(NormalizedPath);
struct TargetDir(NormalizedPath);
struct CargoHomeDir(NormalizedPath);

struct BuildContext {
    root: WorkspaceRoot,
    target: TargetDir,
    cargo_home: CargoHomeDir,
    extra: Option<NormalizedPath>,
}

fn inspect_borrowed(p: &Path) -> Option<&str> {
    p.file_name().and_then(|s| s.to_str())
}

fn join_normalized(root: &NormalizedPath) -> NormalizedPath {
    root.join("target")
}

async fn async_normalized(root: NormalizedPath) -> Result<NormalizedPath, std::io::Error> {
    Ok(root.join("cache"))
}

fn main() {
    let p = Path::new("/workspace");
    let _ = inspect_borrowed(p);
    let norm = NormalizedPath::new(p);
    let _ = join_normalized(&norm);
    let _ctx = BuildContext {
        root: WorkspaceRoot(NormalizedPath::new(p)),
        target: TargetDir(NormalizedPath::new(p).join("target")),
        cargo_home: CargoHomeDir(NormalizedPath::new(p).join("cargo")),
        extra: Some(norm),
    };
    let _ = async_normalized(NormalizedPath::new(p));
}
