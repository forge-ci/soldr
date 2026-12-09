use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use kernal_api::fs::{DirectoryWalk, PatternSetBuilder};

use crate::platform::fs::permissions;

use super::super::wire::{self, Artifact, Artifacts, Fetch};
use super::{key, retention};

pub(super) struct FinishedOutput {
    pub(super) path: PathBuf,
    _retention: Option<std::sync::Arc<retention::OutputDirectory>>,
}

pub(super) fn publish_session_failure(root: &Path, id: &str, error: &io::Error) -> io::Result<()> {
    let session = root.join("sessions").join(id);
    let mut staging = kernal_api::fs::TemporaryFile::new_in(&session)?;
    let message: String = error.to_string().chars().take(1024).collect();
    staging.write_all(message.as_bytes())?;
    staging.persist(session.join("failure.txt"))?;
    Ok(())
}

pub(super) fn finished_output(
    root: &Path,
    id: &str,
    connection: &retention::Connection,
) -> io::Result<FinishedOutput> {
    let id = key(id, 32)?;
    let leased = connection.output(id);
    let path = leased.as_ref().map_or_else(
        || root.join("sessions").join(id).join("output"),
        |lease| lease.path().join("output"),
    );
    if !path.join("attestation.json").is_file() {
        let session = root.join("sessions").join(id);
        match fs::read_to_string(session.join("failure.txt")) {
            Ok(message) => return Err(io::Error::other(message)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if session.join("started").is_file()
            && leased.as_ref().is_none_or(|lease| !lease.path().is_dir())
        {
            return Err(io::Error::other(
                "remote build started, but its worker no longer holds the result",
            ));
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "remote artifact session unavailable",
        ));
    }
    Ok(FinishedOutput {
        path,
        _retention: leased,
    })
}

pub(super) fn fetch(output: &Path, request: Fetch) -> io::Result<Vec<u8>> {
    let mut builder = PatternSetBuilder::new().literal_separator(true);
    for pattern in request.globs {
        builder = builder.add_pattern(&pattern);
    }
    let patterns = builder.build()?;
    let mut files = Vec::new();
    let mut size = 0_u64;
    for entry in DirectoryWalk::new(output.to_path_buf()).walk() {
        let entry = entry?;
        if !entry.is_file() {
            continue;
        }
        let absolute = entry.into_path();
        let path = absolute.strip_prefix(output).map_err(io::Error::other)?;
        if !patterns.is_match(path) {
            continue;
        }
        let metadata = fs::symlink_metadata(&absolute)?;
        size = size.saturating_add(metadata.len());
        if size > wire::MAX_FRAME as u64 {
            return Err(io::Error::other(
                "remote artifacts exceed 256 MiB. Fetch a narrower glob.",
            ));
        }
        let executable = permissions::mode(&absolute).is_some_and(|mode| mode & 0o111 != 0);
        let path = path
            .components()
            .map(|part| {
                part.as_os_str()
                    .to_str()
                    .ok_or_else(|| io::Error::other("non-UTF-8 artifact path"))
            })
            .collect::<io::Result<Vec<_>>>()?
            .join("/");
        files.push(Artifact {
            path,
            data: fs::read(absolute)?,
            executable,
        });
    }
    wire::encode(&Artifacts { files })
}
