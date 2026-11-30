use std::collections::HashSet;

use tokio::io::AsyncSeekExt;

use super::*;

const MAX_BLOCK: usize = 128 << 20;

pub(super) fn staging(store: &Path, id: &str, upload: &str) -> PathBuf {
    store
        .join("tmp")
        .join("actions-uploads")
        .join(id)
        .join(upload)
}

pub(super) async fn read_body(
    socket: &mut TcpStream,
    head: &Head,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    copy_body(socket, head, limit, &mut body).await?;
    Ok(body)
}

async fn copy_body(
    socket: &mut TcpStream,
    head: &Head,
    limit: usize,
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> io::Result<()> {
    let length: usize = head
        .header("content-length")
        .unwrap_or("0")
        .parse()
        .map_err(io::Error::other)?;
    if head.header("transfer-encoding").is_some() || length > limit || head.body.len() > length {
        return Err(io::Error::other("invalid Actions request body length"));
    }
    if head
        .header("expect")
        .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
    {
        socket.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    output.write_all(&head.body).await?;
    let remaining = (length - head.body.len()) as u64;
    if tokio::io::copy(&mut socket.take(remaining), output).await? != remaining {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "incomplete Actions request",
        ));
    }
    Ok(())
}

pub(super) async fn handle(
    store: &Path,
    socket: &mut TcpStream,
    head: &Head,
    path: &str,
) -> io::Result<()> {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let parts = path.split('/').collect::<Vec<_>>();
    let [id, secret, mode, value] = parts.as_slice() else {
        return respond_status(socket, 404).await;
    };
    let authorized = Job::load(store, id).is_some_and(|job| job.blob_secret == *secret);
    if !authorized || !is_sha256_hex(value) {
        return respond_status(socket, 404).await;
    }
    let Ok(_lease) = quota::lease(store).await else {
        return respond_status(socket, 502).await;
    };
    match (*mode, head.method.as_str()) {
        ("put", "PUT") => {
            let path = staging(store, id, value);
            if !path.join("reserved").is_file() {
                return respond_status(socket, 404).await;
            }
            if upload(store, socket, head, &path, query).await.is_err() {
                return respond_status(socket, 400).await;
            }
            respond_status(socket, 201).await
        }
        ("get", "GET" | "HEAD") => {
            if !store
                .join("tmp")
                .join("actions-downloads")
                .join(id)
                .join(value)
                .is_file()
            {
                return respond_status(socket, 404).await;
            }
            download(store, socket, head, value).await
        }
        _ => respond_status(socket, 405).await,
    }
}

async fn upload(
    store: &Path,
    socket: &mut TcpStream,
    head: &Head,
    path: &Path,
    query: &str,
) -> io::Result<()> {
    let params: HashMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let target = match params.get("comp").map(|value| value.as_ref()) {
        Some("block") => {
            let id = params
                .get("blockid")
                .filter(|id| valid_block_id(id))
                .ok_or_else(|| io::Error::other("invalid Azure block id"))?;
            path.join(store::sha256_hex(id.as_bytes()))
        }
        Some("blocklist") => {
            let body = read_body(socket, head, 4 << 20).await?;
            return commit_blocks(store, path, &body).await;
        }
        None => path.join("committed"),
        _ => return Err(io::Error::other("unsupported Azure operation")),
    };
    let temp = tempfile::NamedTempFile::new_in(store.join("tmp"))?;
    let mut file = tokio::fs::File::from_std(temp.reopen()?);
    copy_body(socket, head, MAX_BLOCK, &mut file).await?;
    file.sync_all().await?;
    drop(file);
    temp.persist(target).map_err(|error| error.error)?;
    Ok(())
}

fn valid_block_id(id: &str) -> bool {
    use base64::Engine as _;
    id.len() <= 88
        && base64::engine::general_purpose::STANDARD
            .decode(id)
            .is_ok_and(|bytes| !bytes.is_empty())
}

/// The Azure SDK emits a list of Latest block IDs in archive order.
async fn commit_blocks(store: &Path, path: &Path, body: &[u8]) -> io::Result<()> {
    let invalid = || io::Error::other("invalid Azure block list");
    let mut xml = std::str::from_utf8(body).map_err(io::Error::other)?.trim();
    if xml.starts_with("<?xml") {
        xml = xml.split_once("?>").ok_or_else(invalid)?.1.trim_start();
    }
    let list = xml
        .strip_prefix("<BlockList>")
        .and_then(|xml| xml.strip_suffix("</BlockList>"))
        .ok_or_else(invalid)?;
    let temp = tempfile::NamedTempFile::new_in(store.join("tmp"))?;
    let mut output = tokio::fs::File::from_std(temp.reopen()?);
    let mut remaining = list.trim();
    let mut seen = HashSet::new();
    while !remaining.is_empty() {
        let (tag, body) = remaining
            .strip_prefix('<')
            .and_then(|xml| xml.split_once('>'))
            .ok_or_else(invalid)?;
        if !matches!(tag, "Latest" | "Uncommitted") {
            return Err(invalid());
        }
        let (id, rest) = body.split_once(&format!("</{tag}>")).ok_or_else(invalid)?;
        if !valid_block_id(id) || !seen.insert(id) {
            return Err(invalid());
        }
        let mut block = tokio::fs::File::open(path.join(store::sha256_hex(id.as_bytes()))).await?;
        tokio::io::copy(&mut block, &mut output).await?;
        remaining = rest.trim_start();
    }
    output.sync_all().await?;
    drop(output);
    temp.persist(path.join("committed"))
        .map_err(|error| error.error)?;
    Ok(())
}

pub(super) async fn publish(store: &Path, staging: &Path, size: u64) -> io::Result<Option<String>> {
    let mut input = match tokio::fs::File::open(staging.join("committed")).await {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if input.metadata().await?.len() != size {
        return Ok(None);
    }
    let temp = tempfile::NamedTempFile::new_in(store.join("tmp"))?;
    let mut output = tokio::fs::File::from_std(temp.reopen()?);
    let mut hasher = Sha256Hasher::new();
    let mut buffer = vec![0; 256 << 10];
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        output.write_all(&buffer[..read]).await?;
    }
    output.sync_all().await?;
    drop(output);
    let digest = hasher.finalize().to_hex();
    let blob = store::actions_blob_path(store, &digest);
    if let Some(parent) = blob.parent() {
        fs::create_dir_all(parent)?;
    }
    match temp.persist_noclobber(&blob) {
        Ok(_) => {}
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.error),
    }
    store::touch(&blob);
    Ok(Some(digest))
}

async fn download(
    store: &Path,
    socket: &mut TcpStream,
    head: &Head,
    digest: &str,
) -> io::Result<()> {
    let Ok(mut file) = tokio::fs::File::open(store::actions_blob_path(store, digest)).await else {
        return respond_status(socket, 404).await;
    };
    let size = file.metadata().await?.len();
    let range = head.header("x-ms-range").or_else(|| head.header("range"));
    let (status, start, length, content_range) = if let Some(range) = range {
        let Some((start, end)) = parse_range(range, size) else {
            return respond_status(socket, 416).await;
        };
        (
            206,
            start,
            end - start + 1,
            format!("Content-Range: bytes {start}-{end}/{size}\r\n"),
        )
    } else {
        (200, 0, size, String::new())
    };
    socket.write_all(format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {length}\r\n{content_range}Accept-Ranges: bytes\r\nETag: \"{digest}\"\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
        reason(status)
    ).as_bytes()).await?;
    if head.method == "GET" {
        if start == 0 && length == size {
            send_body(socket, file.into_std().await, size).await?;
        } else {
            file.seek(io::SeekFrom::Start(start)).await?;
            tokio::io::copy(&mut file.take(length), socket).await?;
        }
    }
    socket.shutdown().await
}

fn parse_range(range: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = range.strip_prefix("bytes=")?.split_once('-')?;
    let last = size.checked_sub(1)?;
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() {
        last
    } else {
        last.min(end.parse().ok()?)
    };
    (start <= end).then_some((start, end))
}
