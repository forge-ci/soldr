// edition:2021
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

// 1. Explicit PathBuf types (struct field, enum variant, fn param/return, generics).
struct ExplicitStruct {
    bare: PathBuf,
    opt: Option<PathBuf>,
    list: Vec<PathBuf>,
    map: HashMap<PathBuf, u32>,
}

enum ExplicitEnum {
    Direct(PathBuf),
    Resulted(Result<PathBuf, std::io::Error>),
}

fn explicit_fn(p: PathBuf) -> Result<PathBuf, std::io::Error> {
    Ok(p)
}

// 2. Type aliases, associated types, and async fn hiding PathBuf.
type RawP = PathBuf;
type ChainedRawP = RawP;
type AssocOwnedPath = <Path as ToOwned>::Owned;

struct AliasedStruct {
    field: RawP,
    assoc: AssocOwnedPath,
}

fn aliased_fn(p: RawP) -> ChainedRawP {
    p
}

fn assoc_fn(p: <Path as ToOwned>::Owned) -> <Path as ToOwned>::Owned {
    p
}

async fn async_aliased_fn() -> RawP {
    std::env::temp_dir()
}

async fn async_explicit_fn() -> PathBuf {
    std::env::temp_dir()
}

// 3. Explicit PathBuf::* associated calls (including via type alias).
fn explicit_assoc_calls() {
    let _a = PathBuf::new();
    let _b = PathBuf::from("a");
    let _c = PathBuf::with_capacity(8);
    let _d = RawP::new();
}

// 4. Inferred PathBuf expressions & bindings (zero textual mention of `PathBuf`).
fn inferred_producers(p: &Path, entry: &std::fs::DirEntry) -> std::io::Result<()> {
    let owned = p.to_path_buf();
    let _ = owned.display(); // plain local read must not cascade

    let joined = p.join("x");
    let _ = joined.as_os_str();

    let entry_path = entry.path();
    let _ = entry_path.exists();

    let _canon = std::fs::canonicalize(p)?;
    let _cwd = std::env::current_dir()?;
    let _exe = std::env::current_exe()?;
    let _tmp = std::env::temp_dir();
    let _ext = p.with_extension("rs");
    let _name = p.with_file_name("a");
    let _link = std::fs::read_link(p)?;

    let Ok(cwd2) = std::env::current_dir() else {
        return Ok(());
    };
    let _ = cwd2.as_os_str();

    let _via_into: RawP = "foo".into();

    Ok(())
}

fn main() {}
