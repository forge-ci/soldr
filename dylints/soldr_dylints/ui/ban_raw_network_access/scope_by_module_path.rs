// aux-build:kernal_api.rs

// Each module sits at the path of a real one, so the lint applies the same
// scope to it as in the workspace (soldr#6008).

extern crate kernal_api;

#[path = "crates/soldr-cli/src/cache/snapshot_remote.rs"]
mod outside_soldr_fetch;
#[path = "crates/soldr-cli/src/remote_build/control.rs"]
mod reads_a_body;
#[path = "crates/soldr-fetch/src/fetch/stream_download.rs"]
mod owner;

fn main() {
    outside_soldr_fetch::publish();
    reads_a_body::drain();
    owner::send();
}
