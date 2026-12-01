//! Operator-provisioned Go checksum pins. The origin never supplies these pins.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine};
use kernal_api::archive::streaming::ZipArchive;
use sha2::{Digest, Sha256};

pub(super) const MAX_MOD_BYTES: u64 = 16 << 20;
pub(super) const MAX_ZIP_BYTES: u64 = 500 << 20;

#[derive(Default)]
pub(super) struct GoSums(BTreeMap<String, String>);

impl GoSums {
    pub(super) fn load(path: &Path) -> io::Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut sums = BTreeMap::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [module, version, hash] = fields.as_slice() else {
                return Err(io::Error::other("invalid go.sum line"));
            };
            let encoded = hash
                .strip_prefix("h1:")
                .ok_or_else(|| io::Error::other("expected go.sum h1"))?;
            if STANDARD
                .decode(encoded)
                .map_or(true, |bytes| bytes.len() != 32)
            {
                return Err(io::Error::other("invalid go.sum digest"));
            }
            let (version, extension) = version
                .strip_suffix("/go.mod")
                .map_or((*version, "zip"), |v| (v, "mod"));
            let key = format!("/{}/@v/{}.{extension}", escape(module), escape(version));
            if sums
                .insert(key, (*encoded).to_owned())
                .is_some_and(|previous| previous != *encoded)
            {
                return Err(io::Error::other("conflicting go.sum checksums"));
            }
        }
        Ok(Self(sums))
    }

    pub(super) fn get(&self, path: &str) -> Option<&str> {
        self.0.get(path.split('?').next()?).map(String::as_str)
    }
}

fn escape(word: &str) -> String {
    let mut escaped = String::new();
    for ch in word.chars() {
        if ch.is_ascii_uppercase() {
            escaped.push('!');
            escaped.push(ch.to_ascii_lowercase());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

pub(super) fn hash(file: std::fs::File, module_file: bool) -> io::Result<String> {
    let mut summary = Sha256::new();
    if module_file {
        add_file(&mut summary, "go.mod", file)?;
    } else {
        // The Go module zip format limits both the archive and expanded size
        // to 500 MiB. Hash entries directly without writing an extracted tree.
        let mut zip = ZipArchive::new(file)?;
        let mut entries = BTreeMap::new();
        let mut remaining = MAX_ZIP_BYTES;
        for index in 0..zip.len() {
            let entry = zip.by_index(index)?;
            let name = std::str::from_utf8(entry.name_raw()).map_err(io::Error::other)?;
            if name.contains('\n') || entries.insert(name.to_owned(), index).is_some() {
                return Err(io::Error::other("invalid or duplicate Go module zip entry"));
            }
            remaining = remaining
                .checked_sub(entry.size())
                .ok_or_else(|| io::Error::other("Go module expansion exceeds size limit"))?;
        }
        for (name, index) in entries {
            let entry = zip.by_index(index)?;
            let size = entry.size();
            if add_file(&mut summary, &name, entry.take(size + 1))? != size {
                return Err(io::Error::other(
                    "Go zip entry length differs from its declaration",
                ));
            }
        }
    }
    Ok(STANDARD.encode(summary.finalize()))
}

fn add_file(summary: &mut Sha256, name: &str, mut file: impl Read) -> io::Result<u64> {
    let mut digest = Sha256::new();
    let size = io::copy(&mut file, &mut digest)?;
    summary.update(format!("{:x}  {name}\n", digest.finalize()));
    Ok(size)
}
