struct ManagedCommand;

impl ManagedCommand {
    fn new(_program: &str) -> Self {
        Self
    }
}

fn main() {
    let _cmd = ManagedCommand::new("cargo");
}
