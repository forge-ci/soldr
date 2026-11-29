//! `soldr proxy`: the read-through download cache for
//! `SOLDR_DOWNLOAD_MIRROR` clients (forge-ci/soldr#4316).

use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(clap::Subcommand)]
pub(crate) enum ProxyCommand {
    /// Serve `<base>/<host>/<path>` mirror requests, caching verified objects.
    Serve {
        /// Address to listen on.
        #[arg(long, default_value = "127.0.0.1:3128")]
        listen: SocketAddr,
        /// Content-addressed blob store directory.
        #[arg(long)]
        store: PathBuf,
        /// Origin base replacing `https://` (fetches `<upstream>/<host>/<path>`).
        #[arg(long)]
        upstream: Option<String>,
    },
}

pub(crate) async fn run(command: ProxyCommand) -> std::io::Result<i32> {
    let ProxyCommand::Serve {
        listen,
        store,
        upstream,
    } = command;
    let proxy = crate::fetch::proxy::Proxy::bind(listen, store, upstream).await?;
    eprintln!("soldr proxy listening at http://{}", proxy.local_addr()?);
    proxy.serve().await?;
    Ok(0)
}
