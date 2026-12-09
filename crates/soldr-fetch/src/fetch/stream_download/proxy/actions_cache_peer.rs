//! Host-only Actions archive exchange. The requesting proxy attests the scope
//! of a current supervisor grant. Each credential is restricted to its tenants.
use super::*;
use std::time::Duration;

pub(super) const PATH: &str = "/_soldr/actions-peer/v1";
const INDEX: &str = "actions-peer";
const TTL: u64 = 24 * 60 * 60;
const DEADLINE: Duration = Duration::from_secs(30);
const MAX_ARCHIVE: u64 = 4 << 30;

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    incoming: HashMap<String, Vec<String>>,
    origin: Option<String>,
    secret: Option<String>,
    #[serde(default)]
    allow_hdd: bool,
}

impl Config {
    fn load(inner: &Inner) -> Option<Self> {
        read_json(&inner.store.join("actions-peers.json"))
    }

    fn hdd(&self, inner: &Inner) -> Option<PathBuf> {
        (self.allow_hdd && inner.routes.quotas.tiers.contains_key("hdd"))
            .then(|| policy::tier_store(&inner.store, Some("hdd")).into_owned())
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Lookup {
    tenant: String,
    repository: String,
    refs: Vec<String>,
    version: String,
    key: String,
    prefixes: Vec<String>,
    generation: Option<String>,
    expires_at: u64,
}

impl Lookup {
    pub(super) fn from_job(job: &Job, request: &CacheRequest) -> Option<Self> {
        Some(Self {
            tenant: job.peer_tenant.as_ref()?.clone(),
            repository: job.repository.clone(),
            refs: job.refs().map(str::to_owned).collect(),
            version: request.version.clone(),
            key: request.key.clone(),
            prefixes: request.restore_keys.clone(),
            generation: None,
            expires_at: job.expires_at,
        })
    }

    pub(super) fn delegated(job: &Job, version: &str, key: &str, generation: &str) -> Option<Self> {
        Some(Self {
            tenant: job.peer_tenant.as_ref()?.clone(),
            repository: job.repository.clone(),
            refs: job.refs().map(str::to_owned).collect(),
            version: version.to_owned(),
            key: key.to_owned(),
            prefixes: Vec::new(),
            generation: Some(generation.to_owned()),
            expires_at: job.expires_at,
        })
    }

    fn scope(&self, root: &Path, reference: &str) -> PathBuf {
        root.join(INDEX).join(hash_parts([
            &self.tenant,
            &self.repository,
            reference,
            &self.version,
            self.generation.as_deref().unwrap_or_default(),
        ]))
    }

    fn matches(&self, key: &str) -> bool {
        key == self.key
            || (self.generation.is_none()
                && std::iter::once(&self.key)
                    .chain(&self.prefixes)
                    .any(|prefix| !prefix.is_empty() && key.starts_with(prefix)))
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Record {
    tenant: String,
    repository: String,
    reference: String,
    version: String,
    generation: Option<String>,
    pub(super) key: String,
    pub(super) digest: String,
    size: u64,
    expires_at: u64,
}

impl Record {
    fn valid(&self) -> bool {
        self.expires_at > seconds() && is_sha256_hex(&self.digest) && self.size <= MAX_ARCHIVE
    }

    fn authorizes(&self, lookup: &Lookup) -> bool {
        self.valid()
            && self.tenant == lookup.tenant
            && self.repository == lookup.repository
            && lookup.refs.contains(&self.reference)
            && self.version == lookup.version
            && self.generation == lookup.generation
            && lookup.matches(&self.key)
    }

    fn write(&self, root: &Path, lookup: &Lookup) -> io::Result<()> {
        store::write_atomic(
            root,
            &lookup
                .scope(root, &self.reference)
                .join(store::sha256_hex(self.key.as_bytes())),
            &serde_json::to_vec(self)?,
        )
    }
}

fn available(root: &Path, record: &Record) -> bool {
    record.valid()
        && fs::metadata(store::actions_blob_path(root, &record.digest))
            .is_ok_and(|meta| meta.is_file() && meta.len() == record.size)
}

pub(super) fn prune(root: &Path) {
    let mut paths = Vec::new();
    store::files(&root.join(INDEX), &mut paths);
    for path in paths {
        if !read_json::<Record>(&path).is_some_and(|record| available(root, &record)) {
            let _ = fs::remove_file(path);
        }
    }
}

fn find(root: &Path, lookup: &Lookup) -> Option<Record> {
    for reference in &lookup.refs {
        let scope = lookup.scope(root, reference);
        let load = |path: &Path| {
            read_json::<Record>(path).filter(|record| {
                record.reference == *reference
                    && record.authorizes(lookup)
                    && available(root, record)
            })
        };
        if let Some(record) = load(&scope.join(store::sha256_hex(lookup.key.as_bytes()))) {
            return Some(record);
        }
        if lookup.generation.is_some() {
            continue;
        }
        let mut candidates: Vec<_> = fs::read_dir(scope)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|file| Some((file.metadata().ok()?.modified().ok()?, load(&file.path())?)))
            .collect();
        candidates
            .sort_unstable_by(|(a, first), (b, second)| (b, &second.key).cmp(&(a, &first.key)));
        for prefix in std::iter::once(&lookup.key)
            .chain(&lookup.prefixes)
            .filter(|key| !key.is_empty())
        {
            if let Some((_, record)) = candidates
                .iter()
                .find(|(_, record)| record.key == *prefix)
                .or_else(|| {
                    candidates
                        .iter()
                        .find(|(_, record)| record.key.starts_with(prefix))
                })
            {
                return Some(record.clone());
            }
        }
    }
    None
}

#[derive(Deserialize, Serialize)]
struct Request {
    lookup: Lookup,
    expected: Option<Record>,
}

pub(super) async fn serve(inner: &Inner, socket: &mut TcpStream, head: &Head) -> io::Result<()> {
    kernal_api::rt::tokio::time::timeout(DEADLINE, serve_request(inner, socket, head)).await?
}

async fn serve_request(inner: &Inner, socket: &mut TcpStream, head: &Head) -> io::Result<()> {
    let Some(config) = Config::load(inner) else {
        return respond_status(socket, 403).await;
    };
    let Some(tenants) = bearer(head)
        .filter(|token| is_sha256_hex(token))
        .and_then(|token| config.incoming.get(&store::sha256_hex(token.as_bytes())))
    else {
        return respond_status(socket, 403).await;
    };
    if head.method != "POST" {
        return respond_status(socket, 405).await;
    }
    let Ok(body) = blob::read_body(socket, head, 64 << 10).await else {
        return respond_status(socket, 400).await;
    };
    let Ok(Request { lookup, expected }) = serde_json::from_slice::<Request>(&body) else {
        return respond_status(socket, 400).await;
    };
    let house = lookup
        .repository
        .split_once('/')
        .is_some_and(|(owner, repo)| !repo.is_empty() && house_org(&inner.store, owner));
    if !house || !tenants.contains(&lookup.tenant) || lookup.expires_at <= seconds() {
        return respond_status(socket, 403).await;
    }
    let roots = std::iter::once(inner.store.clone()).chain(config.hdd(inner));
    for root in roots {
        let Ok(_lease) = quota::lease(&root).await else {
            continue;
        };
        let Some(record) = find(&root, &lookup) else {
            continue;
        };
        if let Some(expected) = &expected {
            if expected != &record {
                return respond_status(socket, 404).await;
            }
            let file = kernal_api::rt::tokio::fs::File::open(store::actions_blob_path(
                &root,
                &record.digest,
            ))
            .await?;
            socket.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                record.size
            ).as_bytes()).await?;
            send_body(socket, file.into_std().await, record.size).await?;
            return socket.shutdown().await;
        }
        return send_json(socket, serde_json::to_value(record)?).await;
    }
    respond_status(socket, 404).await
}

pub(super) async fn record(inner: &Inner, lookup: &Lookup, digest: &str, size: u64) {
    let Some(config) = Config::load(inner) else {
        return;
    };
    let Some(reference) = lookup.refs.first() else {
        return;
    };
    let record = Record {
        tenant: lookup.tenant.clone(),
        repository: lookup.repository.clone(),
        reference: reference.clone(),
        version: lookup.version.clone(),
        generation: lookup.generation.clone(),
        key: lookup.key.clone(),
        digest: digest.to_owned(),
        size,
        expires_at: seconds() + TTL,
    };
    if !available(&inner.store, &record) || record.write(&inner.store, lookup).is_err() {
        return;
    }
    if let Some(hdd) = config
        .hdd(inner)
        .filter(|_| size <= inner.routes.quotas.tiers["hdd"])
    {
        let _ = kernal_api::rt::tokio::time::timeout(DEADLINE, async {
            let _lease = quota::lease(&hdd).await.ok()?;
            copy(&inner.store, &hdd, &record).await.ok()?;
            record.write(&hdd, lookup).ok()
        })
        .await;
    }
}

async fn copy(from: &Path, to: &Path, record: &Record) -> io::Result<()> {
    let input =
        kernal_api::rt::tokio::fs::File::open(store::actions_blob_path(from, &record.digest))
            .await?;
    let temp = kernal_api::fs::TemporaryFile::new_in(to.join("tmp"))?;
    let mut output = kernal_api::rt::tokio::fs::File::from_std(temp.reopen()?);
    let count =
        kernal_api::rt::tokio::io::copy(&mut input.take(record.size + 1), &mut output).await?;
    if count != record.size {
        return Err(io::Error::other("wrong Actions archive size"));
    }
    output.flush().await?;
    drop(output);
    blob::commit_expected(to, temp, &record.digest).await
}

pub(super) async fn restore(inner: &Inner, lookup: Lookup) -> Option<Record> {
    let config = Config::load(inner)?;
    if let Some(record) = find(&inner.store, &lookup) {
        return Some(record);
    }
    if let Some(hdd) = config.hdd(inner) {
        let hit = kernal_api::rt::tokio::time::timeout(DEADLINE, async {
            let _lease = quota::lease(&hdd).await.ok()?;
            let record = find(&hdd, &lookup)?;
            copy(&hdd, &inner.store, &record).await.ok()?;
            Some(record)
        })
        .await;
        if let Ok(Some(record)) = hit {
            let store = inner.store.clone();
            let record_to_save = record.clone();
            let lookup_to_save = lookup.clone();
            let _ = kernal_api::rt::tokio::task::spawn_blocking(move || {
                record_to_save.write(&store, &lookup_to_save)
            })
            .await;
            return Some(record);
        }
    }
    let origin = config
        .origin
        .as_deref()
        .filter(|origin| valid_origin(origin, cfg!(test)))?;
    let secret = config
        .secret
        .as_deref()
        .filter(|secret| is_sha256_hex(secret))?;
    let client = inner.actions_client.as_ref()?;
    let url = format!("{}{PATH}", origin.trim_end_matches('/'));
    let send = |request: &Request| {
        let body = serde_json::to_vec(request);
        let pending = post_request(client, &url)
            .header("authorization", format!("Bearer {secret}"))
            .header("content-type", "application/json")
            .header("accept-encoding", "identity");
        let url = &url;
        async move { pending.execute(url, &body.ok()?).await.ok() }
    };
    kernal_api::rt::tokio::time::timeout(DEADLINE, async {
        let mut request = Request {
            lookup,
            expected: None,
        };
        let mut reply = send(&request).await?;
        if reply.status() != 200 {
            return None;
        }
        let mut body = Vec::new();
        while let Some(chunk) = next_asset_chunk(&mut reply).await.ok()? {
            if body.len() + chunk.as_ref().len() > 64 << 10 {
                return None;
            }
            body.extend_from_slice(chunk.as_ref());
        }
        let record: Record = serde_json::from_slice(&body).ok()?;
        if !record.authorizes(&request.lookup) {
            return None;
        }
        request.expected = Some(record.clone());
        let reply = send(&request).await?;
        if reply.status() != 200
            || header_str(&reply, "content-encoding").is_some_and(|v| v != "identity")
        {
            return None;
        }
        blob::save_expected(&inner.store, reply, record.size, &record.digest)
            .await
            .ok()?;
        if !record.valid() {
            return None;
        }
        let store = inner.store.clone();
        let record_to_save = record.clone();
        let lookup_to_save = request.lookup.clone();
        let _ = kernal_api::rt::tokio::task::spawn_blocking(move || {
            record_to_save.write(&store, &lookup_to_save)
        })
        .await;
        inner.stats.account(
            "actions-cache-peer",
            RouteBytes {
                upstream: record.size,
                ..RouteBytes::default()
            },
        );
        Some(record)
    })
    .await
    .ok()?
}
