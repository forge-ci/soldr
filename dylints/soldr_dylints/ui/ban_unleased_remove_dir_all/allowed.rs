#![allow(dead_code)]

use std::path::Path;

struct DeletionLeaseProof<'a>(&'a ());

fn remove_dir_all_with_lease(_path: &Path, _proof: &DeletionLeaseProof<'_>) -> std::io::Result<()> {
    Ok(())
}

fn leased_caller(path: &Path, proof: &DeletionLeaseProof<'_>) -> std::io::Result<()> {
    remove_dir_all_with_lease(path, proof)
}

fn remove_single_file(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

fn remove_empty_dir(path: &Path) -> std::io::Result<()> {
    std::fs::remove_dir(path)
}

fn main() {
    let token = ();
    let proof = DeletionLeaseProof(&token);
    let _ = leased_caller(Path::new("/tmp/x"), &proof);
    let _ = remove_single_file;
    let _ = remove_empty_dir;
}
