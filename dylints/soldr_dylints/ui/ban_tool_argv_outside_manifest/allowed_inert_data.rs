//! Compile-pass fixture: inert string literals mentioning tool flags and an
//! unrelated local `Command` lookalike type must NOT trigger false positives.

mod local_non_process {
    pub struct Command {
        label: String,
    }

    impl Command {
        pub fn new(label: &str) -> Self {
            Self {
                label: label.to_owned(),
            }
        }

        pub fn arg(&mut self, value: &str) -> &mut Self {
            self.label.push_str(value);
            self
        }

        pub fn args(&mut self, values: &[&str]) -> &mut Self {
            for value in values {
                self.label.push_str(value);
            }
            self
        }
    }
}

fn main() {
    let doc = "Command::new(\"git\").arg(\"--no-optional-locks\").args([\"status\"])";
    let mut local = local_non_process::Command::new(doc);
    local.arg("--not-a-subprocess").args(&["a", "b"]);
}
