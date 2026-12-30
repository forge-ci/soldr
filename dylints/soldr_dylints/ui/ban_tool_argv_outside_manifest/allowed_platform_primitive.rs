//! Compile-pass fixture: typed platform primitive (`PlatformManifest` /
//! `InvocationPlan`) delegating through typed plans without raw `Command`
//! construction or `.arg()`/`.args()` mutations.

#[derive(Clone, Debug)]
struct InvocationPlan {
    program: &'static str,
    argv: Vec<String>,
}

impl InvocationPlan {
    fn new(program: &'static str, argv: Vec<String>) -> Self {
        Self { program, argv }
    }

    fn program(&self) -> &'static str {
        self.program
    }

    fn argv(&self) -> &[String] {
        &self.argv
    }
}

struct HostOps;

impl HostOps {
    pub fn plan_disk_free(&self, path: &str) -> InvocationPlan {
        InvocationPlan::new("df", vec!["-Pk".to_owned(), path.to_owned()])
    }
}

fn main() {
    let plan = HostOps.plan_disk_free("/");
    let _ = (plan.program(), plan.argv());
}
