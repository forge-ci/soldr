// edition:2021
//! Compile-fail fixture: public tool client methods outside `manifest.rs` /
//! `*_manifest.rs` must never leak `std::process::Command` or `ManagedCommand`
//! builders (direct, `Result`-wrapped, aliased, or `async fn`).

use std::process::Command;

mod managed_command {
    pub struct ManagedCommand;
}

type AliasedCmd = Command;

pub struct Client;

impl Client {
    pub fn render_direct(&self) -> Command {
        todo!()
    }

    pub fn render_result(&self) -> Result<Command, &'static str> {
        todo!()
    }

    pub fn render_aliased(&self) -> AliasedCmd {
        todo!()
    }

    pub fn render_managed(&self) -> managed_command::ManagedCommand {
        todo!()
    }

    pub async fn render_async(&self) -> Command {
        todo!()
    }

    fn private_internal_helper(&self) -> Command {
        todo!()
    }
}

fn main() {
    let _ = Client::private_internal_helper;
}
