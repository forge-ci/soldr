use std::io::{self, Read};

use prost::Message;

pub const MAX_FRAME: usize = 256 * 1024 * 1024;

#[derive(Clone, PartialEq, Message)]
pub struct Start {
    #[prost(string, tag = "1")]
    pub commit: String,
    #[prost(message, repeated, tag = "2")]
    pub files: Vec<Source>,
    #[prost(enumeration = "Action", tag = "3")]
    pub action: i32,
    #[prost(string, repeated, tag = "4")]
    pub args: Vec<String>,
    #[prost(sint32, optional, tag = "5")]
    pub cache_zstd_level: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "6")]
    pub manifest_json: Option<Vec<u8>>,
    #[prost(bool, tag = "7")]
    pub working_tree: bool,
    #[prost(string, optional, tag = "8")]
    pub work_dir: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Source {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(string, tag = "2")]
    pub digest: String,
    #[prost(bool, tag = "3")]
    pub executable: bool,
    #[prost(bool, tag = "4")]
    pub symlink: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum Action {
    Build = 0,
    Test = 1,
    Dylint = 2,
    Lint = 3,
    CargoBuild = 4,
    CargoCheck = 5,
    CargoClippy = 6,
    CargoTestCompile = 7,
    CargoTestRuntime = 8,
}

impl Action {
    pub fn stats_name(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Test => "test",
            Self::Dylint => "dylint",
            Self::Lint => "lint",
            Self::CargoBuild => "cargo-build",
            Self::CargoCheck => "cargo-check",
            Self::CargoClippy => "cargo-clippy",
            Self::CargoTestCompile => "cargo-test-compile",
            Self::CargoTestRuntime => "cargo-test-runtime",
        }
    }

    pub fn worker_command(self, args: &mut Vec<String>) -> &'static str {
        let cargo_verb = match self {
            Self::Build => return "build",
            Self::Test => return "test",
            Self::Dylint => return "dylint",
            Self::Lint => return "lint",
            Self::CargoBuild => "build",
            Self::CargoCheck => "check",
            Self::CargoClippy => "clippy",
            Self::CargoTestRuntime => "test",
            Self::CargoTestCompile => {
                args.insert(0, "--no-run".into());
                "test"
            }
        };
        args.insert(0, cargo_verb.into());
        "cargo"
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct Session {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, repeated, tag = "2")]
    pub missing: Vec<String>,
    #[prost(bool, tag = "3")]
    pub manifest_accepted: bool,
    #[prost(bool, tag = "4")]
    pub working_tree_accepted: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct TestRuntimeResult {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub stdout: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub stderr: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
pub struct Capabilities {
    #[prost(string, tag = "1")]
    pub host: String,
    #[prost(bool, tag = "2")]
    pub working_tree_builds: bool,
    #[prost(bool, tag = "3")]
    pub cargo_check: bool,
    #[prost(enumeration = "Action", repeated, tag = "4")]
    pub compile_actions: Vec<i32>,
    #[prost(bool, tag = "5")]
    pub worktree_subdirectories: bool,
    #[prost(bool, tag = "6")]
    pub test_executables: bool,
    #[prost(bool, tag = "7")]
    pub worktree_without_commit: bool,
}

impl Capabilities {
    pub fn worker() -> io::Result<Self> {
        Ok(Self {
            host: crate::core::TargetTriple::host()
                .map_err(io::Error::other)?
                .triple(),
            working_tree_builds: true,
            cargo_check: true,
            worktree_subdirectories: true,
            test_executables: true,
            worktree_without_commit: true,
            compile_actions: [
                Action::CargoClippy,
                Action::CargoTestCompile,
                Action::CargoTestRuntime,
            ]
            .into_iter()
            .map(|action| action as i32)
            .collect(),
        })
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct Blob {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct WorkspaceBatch {
    #[prost(message, repeated, tag = "1")]
    pub blobs: Vec<WorkspaceBlob>,
    #[prost(message, optional, tag = "2")]
    pub runtime_reply: Option<TestRuntimeReply>,
}

#[derive(Clone, PartialEq, Message)]
pub struct TestRuntimeReply {
    #[prost(string, tag = "1")]
    pub invocation: String,
    #[prost(message, optional, tag = "2")]
    pub result: Option<TestRuntimeResult>,
}

#[derive(Clone, PartialEq, Message)]
pub struct WorkspaceBlob {
    #[prost(string, tag = "1")]
    pub digest: String,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ResultFrame {
    #[prost(int32, tag = "1")]
    pub exit_code: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub stdout: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    pub stderr: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    pub attestation: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Fetch {
    #[prost(string, repeated, tag = "1")]
    pub globs: Vec<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Artifact {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
    #[prost(bool, tag = "3")]
    pub executable: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct Artifacts {
    #[prost(message, repeated, tag = "1")]
    pub files: Vec<Artifact>,
}

pub fn encode(message: &impl Message) -> io::Result<Vec<u8>> {
    encode_at_level(message, 3)
}

pub fn encode_at_level(message: &impl Message, level: i32) -> io::Result<Vec<u8>> {
    if message.encoded_len() > MAX_FRAME {
        return Err(io::Error::other("remote build message exceeds 256 MiB"));
    }
    kernal_api::archive::zstd_encode(message.encode_to_vec().as_slice(), level)
}

pub fn decode<M: Message + Default>(compressed: &[u8]) -> io::Result<M> {
    let data = decompress(compressed)?;
    M::decode(data.as_slice()).map_err(io::Error::other)
}

pub fn decompress(compressed: &[u8]) -> io::Result<Vec<u8>> {
    let decoder = kernal_api::archive::streaming::ZstdDecoder::new(compressed)?;
    let mut data = Vec::new();
    decoder.take(MAX_FRAME as u64 + 1).read_to_end(&mut data)?;
    if data.len() > MAX_FRAME {
        return Err(io::Error::other("remote build message exceeds 256 MiB"));
    }
    Ok(data)
}
