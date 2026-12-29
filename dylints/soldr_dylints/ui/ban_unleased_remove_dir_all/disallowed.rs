#![allow(dead_code)]

use std::fs::remove_dir_all;
use std::path::Path;

fn direct_call(path: &Path) -> std::io::Result<()> {
    std::fs::remove_dir_all(path)
}

fn imported_call(path: &Path) -> std::io::Result<()> {
    remove_dir_all(path)
}

fn fn_ptr_alias(path: &Path) -> std::io::Result<()> {
    let remover = std::fs::remove_dir_all::<&Path>;
    remover(path)
}

fn main() {
    let _ = direct_call;
    let _ = imported_call;
    let _ = fn_ptr_alias;
}
