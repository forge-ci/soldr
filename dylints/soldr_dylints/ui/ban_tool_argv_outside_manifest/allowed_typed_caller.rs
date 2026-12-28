//! Compile-pass fixture: legal typed tool caller delegating through a typed
//! request enum without constructing `std::process::Command` or raw argv.

#[derive(Clone, Copy, Debug)]
enum GitRequest {
    WorktreeState,
    HeadState,
}

struct TypedClient;

impl TypedClient {
    fn execute(&self, req: GitRequest) -> &'static str {
        match req {
            GitRequest::WorktreeState => "clean",
            GitRequest::HeadState => "attached",
        }
    }
}

fn main() {
    let client = TypedClient;
    let _ = client.execute(GitRequest::WorktreeState);
    let _ = client.execute(GitRequest::HeadState);
}
