//! One Signal grant per authenticated Iroh connection, one piece per stream.
//! No remote paths, arbitrary digest lookups or user-visible disconnect errors.
use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kernal_api::p2p::{Connection, Endpoint, PeerId};
use kernal_api::rt::tokio::{self, task::JoinSet, time::timeout};

use super::signal::Lease;
use super::{now, CacheBlock, ChunkStore};

pub(super) const ALPN: &[u8] = b"soldr-cache/1";
const HANDSHAKE: Duration = Duration::from_secs(2);

pub(super) async fn connect(
    endpoint: &Endpoint,
    id: PeerId,
    addr: SocketAddr,
    lease: &Lease,
) -> io::Result<Connection> {
    let connection = endpoint.connect_direct(id, addr, ALPN).await?;
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(&serde_json::to_vec(lease)?).await?;
    send.finish()?;
    if recv.read_to_end(1).await? != [1] {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(connection)
}

pub(super) async fn fetch(
    connection: &Connection,
    index: u32,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(&index.to_be_bytes()).await?;
    send.finish()?;
    // Reset the stall deadline on progress. A deliberately paced connection
    // can take several seconds to send a full piece.
    let mut data = vec![0; limit + 1];
    let mut n = 0;
    while let Some(count) = timeout(super::STALL, recv.read(&mut data[n..])).await?? {
        n += count;
        if n > limit || count == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    data.truncate(n);
    Ok(data)
}

pub(super) struct Seeder {
    pub endpoint: Endpoint,
    pub key: [u8; 32],
    pub block: Arc<CacheBlock>,
    pub chunks: ChunkStore,
    pub bytes_per_second: u64,
}

impl Seeder {
    /// Expiring endpoint for one block. Dropping this future aborts its children.
    pub async fn serve(self) {
        let mut sessions = JoinSet::new();
        let mut used = HashSet::new();
        let pacing = Arc::new(soldr_platform::sync::Mutex::new(tokio::time::Instant::now()));
        loop {
            tokio::select! {
                _ = sessions.join_next(), if !sessions.is_empty()=>{}
                incoming=self.endpoint.accept_incoming(), if sessions.len()<4 => {
                    let Some(incoming)=incoming else {break};
                    // Bound unauthenticated work and replay state over this short-lived endpoint.
                    let handshake=async {
                        let conn=incoming.handshake().await.ok()?;
                        let (mut ack,mut request)=conn.accept_bi().await.ok()?;
                        let bytes=request.read_to_end(8192).await.ok()?;
                        let lease:Lease=serde_json::from_slice(&bytes).ok()?;
                        lease.verify(&self.key,self.endpoint.id(),conn.remote_id(),&self.block,now()).ok()?;
                        if used.len()>=128 || !used.insert(lease.nonce_b64.clone()) {return None;}
                        ack.write_all(&[1]).await.ok()?;
                        ack.finish().ok()?;
                        Some((conn,lease))
                    };
                    if let Ok(Some((conn,lease)))=timeout(HANDSHAKE,handshake).await {
                        let block=self.block.clone();
                        let store=self.chunks.clone();
                        let pace=pacing.clone();
                        let rate=self.bytes_per_second;
                        sessions.spawn(async move {
                            let ttl=Duration::from_secs(lease.expires_at.saturating_sub(now()).min(90));
                            let _=timeout(ttl,serve_connection(&conn,&block,store,lease.max_bytes,pace,rate)).await;
                            conn.close(0,b"");
                        });
                    }
                }
            }
        }
    }
}

async fn serve_connection(
    conn: &Connection,
    block: &CacheBlock,
    store: ChunkStore,
    mut remaining: u64,
    pace: Arc<soldr_platform::sync::Mutex<tokio::time::Instant>>,
    rate: u64,
) -> io::Result<()> {
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        let index: [u8; 4] = recv
            .read_to_end(4)
            .await?
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let Some(piece) = block
            .manifest
            .chunks
            .get(u32::from_be_bytes(index) as usize)
        else {
            break;
        };
        let Some(left) = remaining.checked_sub(piece.wire_len) else {
            break;
        };
        let Ok(data) = super::read_verified(&store, piece) else {
            // A partial seeder may still be downloading this particular piece.
            send.finish()?;
            continue;
        };
        remaining = left;
        for frame in data.chunks(64 * 1024) {
            let start = {
                let mut next = pace.lock();
                let start = (*next).max(tokio::time::Instant::now());
                *next = start + Duration::from_secs_f64(frame.len() as f64 / rate as f64);
                start
            };
            tokio::time::sleep_until(start).await;
            send.write_all(frame).await?;
        }
        send.finish()?;
    }
    Ok(())
}
