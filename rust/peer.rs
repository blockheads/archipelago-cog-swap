//! Host-to-client P2P sync & auto-accept YAML upload over `iroh`.
//!
//! Protocol (`ALPN = b"acs/1"`), one bidirectional stream per request:
//! - `pack` / `pack.gz` -> current `Pack` JSON (live-reloadable on `/cog-swap`)
//! - `file <hash> <offset>` -> `1` + raw bytes from offset, or `0`
//! - `zfile <hash> <offset>` -> `1` + u64_le(compressed_size) + zstd bytes, or `2` (use `file`), or `0`
//! - `upload_yaml <token> <size> <filename>\n<yaml bytes>` -> `1` + JSON `{"saved": "..."}` or `0` + error message
//! - `upload_world <token> <size> <filename>\n<.apworld bytes>` -> `1` + JSON `{"saved": "...", "kept_existing": bool}` or `0` + error
//! - `upload_extra <token> <size> <relpath>\n<bytes>` -> same reply as `upload_world`; saved at
//!   `<relpath>` inside the host's Archipelago folder (e.g. `sm64hack_jsons/custom_jsons/x.json`)
//! - `tunnel <token>\n` -> `1` + raw bidirectional TCP tunnel to host's local Archipelago MultiServer, or `0`
use crate::{files, pack::Pack, store::Store, Error, Result};
use iroh::{
    endpoint::{presets, BindOpts, Connection, RelayMode},
    protocol::{AcceptError, ProtocolHandler, Router},
    Endpoint, EndpointAddr, EndpointId, SecretKey,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

const ALPN: &[u8] = b"acs/1";
const STREAMS: usize = 8;
const MAX_YAML_BYTES: u64 = 512 * 1024;
const MAX_WORLD_BYTES: u64 = 512 << 20;
const MAX_EXTRA_BYTES: u64 = 64 << 20;
/// Extra files may be data only: anything Archipelago or the OS could run is refused.
const BLOCKED_EXTRA_EXTS: &[&str] = &[
    "py", "pyc", "pyd", "pyw", "pyz", "pth", "apworld", "so", "dll", "dylib", "exe", "com", "bat",
    "cmd", "ps1", "sh", "msi", "scr", "lnk", "jar", "appimage", "desktop", "app",
];

/// Checks a friend-sent extra file path (relative to the Archipelago folder, `/`-separated).
pub fn check_extra_path(rel: &str) -> Result<()> {
    files::relative(rel)?;
    let ext = rel
        .rsplit('/')
        .next()
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, e)| files::fold(e))
        .unwrap_or_default();
    if ext.is_empty() || BLOCKED_EXTRA_EXTS.contains(&ext.as_str()) {
        return Err(Error::new(
            "blocked_file",
            format!("{rel}: only data files (like .json) can be sent, not programs."),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum UploadKind {
    World,
    Extra,
}

/// Parsed shareable room code (`<iroh_endpoint_id>` or `<iroh_endpoint_id>:<token>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomCode {
    pub endpoint_id: String,
    pub token: Option<String>,
}

impl RoomCode {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        let (id_part, token) = match s.split_once(':') {
            Some((id, tok)) if !tok.trim().is_empty() => (id.trim(), Some(tok.trim().to_owned())),
            _ => (s, None),
        };
        let _: EndpointId = id_part
            .parse()
            .map_err(|_| Error::new("invalid_code", "That is not a valid acs room code."))?;
        Ok(Self {
            endpoint_id: id_part.to_owned(),
            token,
        })
    }

    pub fn format(endpoint_id: &str, token: Option<&str>) -> String {
        match token {
            Some(t) if !t.is_empty() => format!("{endpoint_id}:{t}"),
            _ => endpoint_id.to_owned(),
        }
    }
}

/// Generates or loads a persistent 16-hex-char room token for auto-accepting friend YAMLs.
pub fn room_token(path: &Path) -> Result<String> {
    if let Ok(s) = std::fs::read_to_string(path) {
        let t = s.trim();
        if !t.is_empty() {
            return Ok(t.to_owned());
        }
    }
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| Error::new("io_error", e.to_string()))?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    files::write_atomic(path, hex.as_bytes())?;
    Ok(hex)
}

/// Host's persistent iroh secret key.
pub fn secret(path: &Path) -> Result<SecretKey> {
    if let Ok(bytes) = std::fs::read(path) {
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| Error::new("invalid_key", "The host key file is damaged."))?;
        return Ok(SecretKey::from_bytes(&key));
    }
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| Error::new("io_error", e.to_string()))?;
    files::write_atomic(path, &key)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(SecretKey::from_bytes(&key))
}

/// Current host-published state (wrapped in `RwLock` so `/cog-swap` swaps it atomically in-place).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Published {
    pub pack: Pack,
    /// BLAKE3 hash -> absolute path on host disk.
    pub files: BTreeMap<String, PathBuf>,
    /// Cache directory for zstd-compressed variants of larger files.
    pub cache_dir: PathBuf,
}

impl Published {
    pub fn file(&self, hash: &str) -> Option<PathBuf> {
        self.files.get(hash).cloned().filter(|p| p.is_file())
    }

    pub fn compressed(&self, hash: &str) -> Result<Option<PathBuf>> {
        let Some(path) = self.file(hash) else {
            return Ok(None);
        };
        let packed = self.cache_dir.join(format!("{hash}.zst"));
        let raw_flag = self.cache_dir.join(format!("{hash}.raw"));
        if packed.is_file() {
            return Ok(Some(packed));
        }
        if raw_flag.is_file() {
            return Ok(None);
        }
        std::fs::create_dir_all(&self.cache_dir)?;
        let temp = tempfile::NamedTempFile::new_in(&self.cache_dir)?;
        let mut src = std::fs::File::open(&path)?;
        let orig_len = src.metadata()?.len();
        let mut enc = zstd::stream::Encoder::new(temp.as_file(), 3)?;
        std::io::copy(&mut src, &mut enc)?;
        enc.finish()?;
        let comp_len = temp.as_file().metadata()?.len();
        if comp_len.saturating_mul(10) > orig_len.saturating_mul(9) {
            std::fs::write(&raw_flag, b"")?;
            return Ok(None);
        }
        temp.persist(&packed).map_err(|e| Error::from(e.error))?;
        Ok(Some(packed))
    }
}

pub type YamlCallback = Arc<dyn Fn(&str, &Path) + Send + Sync>;

/// Auto-accept YAML inbox on the host.
pub struct YamlInbox {
    pub players_dir: PathBuf,
    /// Where friends' `.apworld`s are saved (the host's `custom_worlds`); `None` refuses them.
    pub worlds_dir: Option<PathBuf>,
    /// The host's Archipelago folder, where friends' extra data files (e.g. a romhack's .json)
    /// land at the same relative path; `None` refuses them.
    pub extras_root: Option<PathBuf>,
    pub token: Option<String>,
    pub on_received: Option<YamlCallback>,
}

/// Live-updatable state shared between the host supervisor and the iroh protocol handler.
pub struct SharedState {
    inner: RwLock<(Published, Vec<u8>, Vec<u8>)>,
    inbox: Option<YamlInbox>,
    tunnel_target: RwLock<Option<(SocketAddr, Option<String>)>>,
}

impl SharedState {
    pub fn new(published: Published, inbox: Option<YamlInbox>) -> Result<Arc<Self>> {
        let json = serde_json::to_vec(&published.pack)?;
        let gz = crate::pack::encode(&published.pack)?;
        Ok(Arc::new(Self {
            inner: RwLock::new((published, json, gz)),
            inbox,
            tunnel_target: RwLock::new(None),
        }))
    }

    /// Enables or disables TCP forwarding over `iroh` to the host's local Archipelago MultiServer.
    pub fn set_tunnel_target(&self, target: Option<(SocketAddr, Option<String>)>) {
        *self.tunnel_target.write().unwrap() = target;
    }

    /// Atomically replaces the published pack (e.g., immediately after `/cog-swap`).
    pub fn update(&self, published: Published) -> Result<()> {
        let json = serde_json::to_vec(&published.pack)?;
        let gz = crate::pack::encode(&published.pack)?;
        *self.inner.write().unwrap() = (published, json, gz);
        Ok(())
    }

    pub fn current_pack(&self) -> Pack {
        self.inner.read().unwrap().0.pack.clone()
    }
}

fn failure(e: impl std::fmt::Display) -> Error {
    Error::new(
        "peer_unavailable",
        format!("Could not reach the host ({e}). Make sure the host is running `acs host`."),
    )
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

#[derive(Default)]
struct Sent {
    files: AtomicU64,
    bytes: AtomicU64,
}

#[derive(Clone)]
struct Handler(Arc<SharedState>);

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AcsHandler")
    }
}

async fn read_header(recv: &mut iroh::endpoint::RecvStream) -> Result<(String, Vec<u8>)> {
    let mut got = vec![];
    let mut buf = [0u8; 512];
    while !got.contains(&b'\n') && got.len() < 1024 {
        match recv.read(&mut buf).await.map_err(failure)? {
            Some(n) => got.extend_from_slice(&buf[..n]),
            None => break,
        }
    }
    let end = got.iter().position(|b| *b == b'\n').unwrap_or(got.len());
    let rest = got.get(end + 1..).unwrap_or_default().to_vec();
    got.truncate(end);
    Ok((String::from_utf8_lossy(&got).into_owned(), rest))
}

impl Handler {
    async fn answer(
        &self,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
        sent: &Sent,
    ) -> Result<()> {
        let (request, rest) = read_header(&mut recv).await?;
        let mut words = request.split_whitespace();
        let cmd = words.next();

        if let Some(after_cmd) = request.strip_prefix("tunnel") {
            let token = after_cmd.trim();
            return self.handle_tunnel(send, recv, rest, token).await;
        }

        for (prefix, kind) in [
            ("upload_world ", UploadKind::World),
            ("upload_extra ", UploadKind::Extra),
        ] {
            if let Some(after_cmd) = request.strip_prefix(prefix) {
                let mut parts = after_cmd.splitn(3, ' ');
                let token = parts.next().unwrap_or("");
                let size = parts.next().and_then(|s| s.parse::<u64>().ok());
                let filename = parts.next().unwrap_or("").trim();
                return self
                    .handle_upload_file(kind, send, recv, rest, token, filename, size)
                    .await;
            }
        }

        if let Some(after_cmd) = request.strip_prefix("upload_yaml ") {
            let mut parts = after_cmd.splitn(3, ' ');
            let token = parts.next().unwrap_or("");
            let size = parts.next().and_then(|s| s.parse::<u64>().ok());
            let filename = parts.next().unwrap_or("").trim();
            return self
                .handle_upload_yaml(send, recv, rest, token, filename, size)
                .await;
        }

        match (
            cmd,
            words.next(),
            words.next().and_then(|o| o.parse::<u64>().ok()),
        ) {
            (Some("pack"), None, None) => {
                let bytes = self.0.inner.read().unwrap().1.clone();
                send.write_all(&bytes).await.map_err(failure)?;
            }
            (Some("pack.gz"), None, None) => {
                let bytes = self.0.inner.read().unwrap().2.clone();
                send.write_all(&bytes).await.map_err(failure)?;
            }
            (Some("file"), Some(hash), Some(offset)) => {
                let path = self.0.inner.read().unwrap().0.file(hash);
                match path {
                    Some(path) => {
                        let mut file = tokio::fs::File::open(path).await?;
                        file.seek(std::io::SeekFrom::Start(offset)).await?;
                        send.write_all(b"1").await.map_err(failure)?;
                        sent.files.fetch_add(1, Ordering::Relaxed);
                        let mut buf = vec![0u8; 256 << 10];
                        loop {
                            let n = file.read(&mut buf).await?;
                            if n == 0 {
                                break;
                            }
                            send.write_all(&buf[..n]).await.map_err(failure)?;
                            sent.bytes.fetch_add(n as u64, Ordering::Relaxed);
                        }
                    }
                    None => send.write_all(b"0").await.map_err(failure)?,
                }
            }
            (Some("zfile"), Some(hash), Some(offset)) => {
                let published = self.0.inner.read().unwrap().0.clone();
                let hash_owned = hash.to_owned();
                let packed = tokio::task::spawn_blocking(move || published.compressed(&hash_owned))
                    .await
                    .map_err(failure)??;
                match packed {
                    Some(path) => {
                        let mut file = tokio::fs::File::open(path).await?;
                        let total = file.metadata().await?.len();
                        file.seek(std::io::SeekFrom::Start(offset.min(total)))
                            .await?;
                        send.write_all(b"1").await.map_err(failure)?;
                        send.write_all(&total.to_le_bytes())
                            .await
                            .map_err(failure)?;
                        sent.files.fetch_add(1, Ordering::Relaxed);
                        let mut buf = vec![0u8; 256 << 10];
                        loop {
                            let n = file.read(&mut buf).await?;
                            if n == 0 {
                                break;
                            }
                            send.write_all(&buf[..n]).await.map_err(failure)?;
                            sent.bytes.fetch_add(n as u64, Ordering::Relaxed);
                        }
                    }
                    None => send.write_all(b"2").await.map_err(failure)?,
                }
            }
            _ => return Err(Error::new("bad_request", "Unknown P2P request.")),
        }
        send.finish().map_err(failure)?;
        Ok(())
    }

    async fn handle_upload_yaml(
        &self,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
        mut body: Vec<u8>,
        token: &str,
        filename: &str,
        size: Option<u64>,
    ) -> Result<()> {
        let reject = |mut send: iroh::endpoint::SendStream, msg: String| async move {
            let _ = send.write_all(b"0").await;
            let _ = send.write_all(msg.as_bytes()).await;
            let _ = send.finish();
            Ok(())
        };

        let Some(inbox) = &self.0.inbox else {
            return reject(send, "This host is not accepting YAML uploads.".into()).await;
        };
        if let Some(expected) = &inbox.token {
            if token != expected {
                return reject(send, "Invalid room token.".into()).await;
            }
        }
        if files::safe_filename(filename).is_err() {
            return reject(send, format!("Invalid YAML filename: {filename}")).await;
        }
        let lower = files::fold(filename);
        if !(lower.ends_with(".yaml") || lower.ends_with(".yml")) {
            return reject(send, "Only .yaml / .yml files are accepted.".into()).await;
        }
        let Some(expected_size) = size else {
            return reject(send, "Missing YAML size.".into()).await;
        };
        if expected_size == 0 || expected_size > MAX_YAML_BYTES {
            return reject(
                send,
                format!(
                    "YAML size must be between 1 byte and {} KB.",
                    MAX_YAML_BYTES / 1024
                ),
            )
            .await;
        }

        let mut buf = [0u8; 16 << 10];
        while (body.len() as u64) < expected_size {
            match recv.read(&mut buf).await.map_err(failure)? {
                Some(n) => {
                    body.extend_from_slice(&buf[..n]);
                    if (body.len() as u64) > expected_size {
                        return reject(send, "Uploaded YAML exceeded declared size.".into()).await;
                    }
                }
                None => break,
            }
        }
        if body.len() as u64 != expected_size {
            return reject(send, "Incomplete YAML upload.".into()).await;
        }
        // Basic UTF-8 + YAML structure sanity check before writing.
        let text = match std::str::from_utf8(&body) {
            Ok(s) => s,
            Err(_) => return reject(send, "YAML file must be valid UTF-8 text.".into()).await,
        };
        if !text.contains(':') {
            return reject(
                send,
                "File does not look like a valid Archipelago YAML.".into(),
            )
            .await;
        }

        let dest = inbox.players_dir.join(filename);
        files::write_atomic(&dest, &body)?;
        crate::say(
            "yaml_received",
            &format!(
                "Auto-accepted YAML {} ({}) -> {}",
                filename,
                crate::size(expected_size),
                dest.display()
            ),
            serde_json::json!({"file": filename, "size": expected_size, "path": dest}),
        );
        if let Some(cb) = &inbox.on_received {
            cb(filename, &dest);
        }

        let resp = serde_json::json!({"saved": filename, "bytes": expected_size});
        send.write_all(b"1").await.map_err(failure)?;
        send.write_all(&serde_json::to_vec(&resp)?)
            .await
            .map_err(failure)?;
        send.finish().map_err(failure)?;
        Ok(())
    }

    /// Saves a friend's `.apworld` into the host's `custom_worlds` (so their game can be
    /// generated, and the host reshares it with everyone), or an extra data file at the same
    /// relative path in the host's Archipelago folder. Never replaces a host file: if one
    /// already exists there, the host's copy is kept.
    #[allow(clippy::too_many_arguments)]
    async fn handle_upload_file(
        &self,
        kind: UploadKind,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
        mut body: Vec<u8>,
        token: &str,
        filename: &str,
        size: Option<u64>,
    ) -> Result<()> {
        let reject = |mut send: iroh::endpoint::SendStream, msg: String| async move {
            let _ = send.write_all(b"0").await;
            let _ = send.write_all(msg.as_bytes()).await;
            let _ = send.finish();
            Ok(())
        };
        let Some(inbox) = &self.0.inbox else {
            return reject(send, "This host is not accepting uploads.".into()).await;
        };
        let (dir, max) = match kind {
            UploadKind::World => (&inbox.worlds_dir, MAX_WORLD_BYTES),
            UploadKind::Extra => (&inbox.extras_root, MAX_EXTRA_BYTES),
        };
        let Some(dir) = dir else {
            return reject(send, "This host is not accepting these uploads.".into()).await;
        };
        if let Some(expected) = &inbox.token {
            if token != expected {
                return reject(send, "Invalid room token.".into()).await;
            }
        }
        let name_ok = match kind {
            UploadKind::World => {
                files::safe_filename(filename).is_ok()
                    && files::fold(filename).ends_with(".apworld")
            }
            UploadKind::Extra => check_extra_path(filename).is_ok(),
        };
        if !name_ok {
            return reject(send, format!("Refused file: {filename}")).await;
        }
        let Some(expected_size) = size.filter(|s| *s > 0 && *s <= max) else {
            return reject(send, "Invalid file size.".into()).await;
        };
        let mut buf = [0u8; 64 << 10];
        while (body.len() as u64) < expected_size {
            match recv.read(&mut buf).await.map_err(failure)? {
                Some(n) => body.extend_from_slice(&buf[..n]),
                None => break,
            }
            if (body.len() as u64) > expected_size {
                return reject(send, "Upload exceeded declared size.".into()).await;
            }
        }
        if body.len() as u64 != expected_size
            || (kind == UploadKind::World && !body.starts_with(b"PK"))
        {
            return reject(send, "Incomplete or invalid upload.".into()).await;
        }

        let dest = filename.split('/').fold(dir.clone(), |p, c| p.join(c));
        let kept_existing = dest.exists();
        if !kept_existing {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            files::write_atomic(&dest, &body)?;
            crate::say(
                "world_received",
                &format!(
                    "Auto-accepted {} ({}) -> {}",
                    filename,
                    crate::size(expected_size),
                    dest.display()
                ),
                serde_json::json!({"file": filename, "size": expected_size, "path": dest}),
            );
            if let Some(cb) = &inbox.on_received {
                cb(filename, &dest);
            }
        }
        let resp = serde_json::json!({"saved": filename, "kept_existing": kept_existing});
        send.write_all(b"1").await.map_err(failure)?;
        send.write_all(&serde_json::to_vec(&resp)?)
            .await
            .map_err(failure)?;
        send.finish().map_err(failure)?;
        Ok(())
    }

    /// Streams raw TCP traffic between a client's local game client and the host's local MultiServer.
    async fn handle_tunnel(
        &self,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
        initial_bytes: Vec<u8>,
        token: &str,
    ) -> Result<()> {
        let target = self.0.tunnel_target.read().unwrap().clone();
        let Some((addr, expected_token)) = target else {
            let _ = send.write_all(b"0").await;
            let _ = send.finish();
            return Ok(());
        };
        if let Some(expected) = &expected_token {
            if token != expected {
                let _ = send.write_all(b"0").await;
                let _ = send.finish();
                return Ok(());
            }
        }
        let Ok(mut tcp) = tokio::net::TcpStream::connect(addr).await else {
            let _ = send.write_all(b"0").await;
            let _ = send.finish();
            return Ok(());
        };
        let _ = tcp.set_nodelay(true);
        send.write_all(b"1").await.map_err(failure)?;
        if !initial_bytes.is_empty() {
            tcp.write_all(&initial_bytes).await?;
        }

        let (mut tcp_r, mut tcp_w) = tcp.into_split();
        let c2s = async move {
            let _ = tokio::io::copy(&mut recv, &mut tcp_w).await;
            let _ = tcp_w.shutdown().await;
        };
        let s2c = async move {
            let _ = tokio::io::copy(&mut tcp_r, &mut send).await;
            let _ = send.finish();
        };
        tokio::join!(c2s, s2c);
        Ok(())
    }
}

impl ProtocolHandler for Handler {
    async fn accept(&self, connection: Connection) -> std::result::Result<(), AcceptError> {
        let sent = Arc::new(Sent::default());
        let mut streams = tokio::task::JoinSet::new();
        while let Ok((send, recv)) = connection.accept_bi().await {
            let (me, sent) = (self.clone(), sent.clone());
            streams.spawn(async move { me.answer(send, recv, &sent).await });
        }
        while streams.join_next().await.is_some() {}
        let n = sent.files.load(Ordering::Relaxed);
        if n > 0 {
            let bytes = sent.bytes.load(Ordering::Relaxed);
            crate::say(
                "sent",
                &format!("Sent a friend {n} files ({}).", crate::size(bytes)),
                serde_json::json!({"files": n, "bytes": bytes}),
            );
        }
        Ok(())
    }
}

/// Handle to a running background P2P server (supports live pack reloads and clean shutdown).
pub struct PeerServer {
    pub endpoint_id: String,
    pub local_addrs: Vec<SocketAddr>,
    pub state: Arc<SharedState>,
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<Result<()>>>,
}

impl PeerServer {
    pub fn start(
        key: SecretKey,
        state: Arc<SharedState>,
        bind: Option<SocketAddr>,
        port: Option<u16>,
    ) -> Result<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(String, Vec<SocketAddr>)>>();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let state_bg = state.clone();

        let thread = std::thread::spawn(move || -> Result<()> {
            let rt = runtime()?;
            rt.block_on(async move {
                let mut builder = Endpoint::builder(presets::N0).secret_key(key);
                if let Some(addr) = bind {
                    builder = builder
                        .relay_mode(RelayMode::Disabled)
                        .bind_addr(addr)
                        .map_err(failure)?;
                } else if let Some(port) = port {
                    builder = builder
                        .clear_ip_transports()
                        .bind_addr(SocketAddr::from(([0, 0, 0, 0], port)))
                        .map_err(failure)?
                        .bind_addr_with_opts(
                            SocketAddr::from(([0u16; 8], port)),
                            BindOpts::default().set_is_required(false),
                        )
                        .map_err(failure)?;
                }
                let endpoint = match builder.bind().await {
                    Ok(ep) => ep,
                    Err(e) => {
                        let err = match port {
                            Some(p) => Error::new(
                                "port_in_use",
                                format!("Could not listen on UDP port {p} ({e})."),
                            ),
                            None => failure(e),
                        };
                        let _ = ready_tx.send(Err(err.clone()));
                        return Err(err);
                    }
                };
                let id = endpoint.id().to_string();
                let addrs: Vec<SocketAddr> = endpoint.bound_sockets();
                let router = Router::builder(endpoint)
                    .accept(ALPN, Handler(state_bg))
                    .spawn();
                let _ = ready_tx.send(Ok((id, addrs)));
                let _ = stop_rx.await;
                router.shutdown().await.map_err(failure)?;
                Ok(())
            })
        });

        let (endpoint_id, local_addrs) = ready_rx
            .recv()
            .map_err(|_| Error::new("peer_start_failed", "P2P thread exited unexpectedly."))??;

        Ok(Self {
            endpoint_id,
            local_addrs,
            state,
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        })
    }

    pub fn shutdown(mut self) -> Result<()> {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            h.join()
                .map_err(|_| Error::new("peer_shutdown", "P2P thread panicked."))??;
        }
        Ok(())
    }
}

impl Drop for PeerServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

async fn connect(endpoint_id: &str, direct: Option<SocketAddr>) -> Result<(Endpoint, Connection)> {
    let id: EndpointId = endpoint_id
        .trim()
        .parse()
        .map_err(|_| Error::new("invalid_code", "That is not a valid acs room code."))?;
    let mut builder = Endpoint::builder(presets::N0);
    let mut addr = EndpointAddr::new(id);
    if let Some(a) = direct {
        builder = builder.relay_mode(RelayMode::Disabled);
        addr = addr.with_ip_addr(a);
    }
    let endpoint = builder.bind().await.map_err(failure)?;
    let conn = tokio::time::timeout(Duration::from_secs(30), endpoint.connect(addr, ALPN))
        .await
        .map_err(failure)?
        .map_err(failure)?;
    Ok((endpoint, conn))
}

async fn ask(conn: &Connection, request: &str) -> Result<iroh::endpoint::RecvStream> {
    let (mut send, recv) = conn.open_bi().await.map_err(failure)?;
    send.write_all(request.as_bytes()).await.map_err(failure)?;
    send.finish().map_err(failure)?;
    Ok(recv)
}

pub fn fetch_pack(code: &RoomCode, direct: Option<SocketAddr>) -> Result<Pack> {
    runtime()?.block_on(async {
        let (endpoint, conn) = connect(&code.endpoint_id, direct).await?;
        let gz = match ask(&conn, "pack.gz\n").await {
            Ok(mut recv) => recv.read_to_end(64 << 20).await.unwrap_or_default(),
            Err(_) => vec![],
        };
        let bytes = if gz.is_empty() {
            ask(&conn, "pack\n")
                .await?
                .read_to_end(64 << 20)
                .await
                .map_err(failure)?
        } else {
            gz
        };
        conn.close(0u32.into(), b"done");
        endpoint.close().await;
        let pack = crate::pack::decode(&bytes)?;
        pack.validate()?;
        Ok(pack)
    })
}

#[derive(Clone, Debug)]
pub struct Want {
    pub hash: String,
    pub size: u64,
    pub dest: PathBuf,
    pub compress: bool,
}

pub fn fetch_files(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    store: &Store,
    wanted: &[(String, u64)],
) -> Result<()> {
    if wanted.is_empty() {
        return Ok(());
    }
    let wants: Vec<Want> = wanted
        .iter()
        .map(|(hash, size)| Want {
            hash: hash.clone(),
            size: *size,
            dest: store.object(hash),
            compress: true,
        })
        .collect();
    let total: u64 = wants.iter().map(|w| w.size).sum();
    crate::say(
        "from_host",
        &format!(
            "Syncing {} files ({}) from host...",
            wants.len(),
            crate::size(total)
        ),
        serde_json::json!({"files": wants.len(), "bytes": total}),
    );

    runtime()?.block_on(async {
        let (endpoint, conn) = connect(&code.endpoint_id, direct).await?;
        let meter = Arc::new(crate::Meter::new("Syncing from host", total));
        let gate = Arc::new(tokio::sync::Semaphore::new(STREAMS));
        let mut jobs = tokio::task::JoinSet::new();
        let mut order = wants;
        order.sort_by_key(|w| w.size);
        for want in order {
            let (conn, gate, meter) = (conn.clone(), gate.clone(), meter.clone());
            jobs.spawn(async move {
                let _turn = gate.acquire().await;
                let ok = fetch_one(&conn, &want, &meter).await?;
                if !ok {
                    return Err(Error::new(
                        "host_missing_file",
                        format!("Host no longer has file {}.", want.hash),
                    ));
                }
                Ok::<_, Error>(())
            });
        }
        let mut result = Ok(());
        while let Some(done) = jobs.join_next().await {
            if let Err(e) = done.map_err(failure).and_then(|r| r) {
                result = Err(e);
            }
        }
        conn.close(0u32.into(), b"done");
        endpoint.close().await;
        result?;
        meter.finish();
        Ok(())
    })
}

async fn receive(
    recv: &mut iroh::endpoint::RecvStream,
    out: &mut tokio::fs::File,
    mut each: impl FnMut(&[u8]),
) -> Result<()> {
    let mut buf = vec![0u8; 256 << 10];
    loop {
        let want = crate::throttle::chunk(buf.len());
        let n = recv
            .read(&mut buf[..want])
            .await
            .map_err(failure)?
            .unwrap_or(0);
        if n == 0 {
            return Ok(());
        }
        crate::check_cancel()?;
        out.write_all(&buf[..n]).await?;
        each(&buf[..n]);
        tokio::time::sleep(crate::throttle::delay(n)).await;
    }
}

async fn resume(part: &Path, have: u64) -> Result<tokio::fs::File> {
    let mut out = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(part)
        .await?;
    out.set_len(have).await?;
    out.seek(std::io::SeekFrom::Start(have)).await?;
    Ok(out)
}

async fn fetch_packed(conn: &Connection, want: &Want, meter: &crate::Meter) -> Result<bool> {
    let part = want.dest.with_extension("zpart");
    let have = tokio::fs::metadata(&part).await.map_or(0, |m| m.len());
    let mut recv = ask(conn, &format!("zfile {} {have}\n", want.hash)).await?;
    let mut flag = [0u8];
    if recv.read_exact(&mut flag).await.is_err() || flag[0] != b'1' {
        let _ = tokio::fs::remove_file(&part).await;
        return Ok(false);
    }
    let mut total_buf = [0u8; 8];
    if recv.read_exact(&mut total_buf).await.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
        return Ok(false);
    }
    let total = u64::from_le_bytes(total_buf).max(1);
    let have = have.min(total);
    let mut out = resume(&part, have).await?;
    let scale = want.size as f64 / total as f64;
    let (mut got, mut counted) = (have, 0u64);
    receive(&mut recv, &mut out, |b| {
        got += b.len() as u64;
        let now = ((got as f64 * scale) as u64).min(want.size);
        meter.add(now.saturating_sub(counted));
        counted = now;
    })
    .await?;
    out.sync_all().await?;
    drop(out);
    if got != total {
        return Err(failure("compressed transfer interrupted"));
    }
    meter.add(want.size.saturating_sub(counted));

    let (from, dest, hash, size) = (
        part.clone(),
        want.dest.clone(),
        want.hash.clone(),
        want.size,
    );
    let ok = tokio::task::spawn_blocking(move || -> Result<bool> {
        let temp = dest.with_extension("part");
        let mut src = zstd::stream::Decoder::new(std::fs::File::open(&from)?)?;
        let mut w = crate::hash::Writer {
            inner: std::fs::File::create(&temp)?,
            hasher: blake3::Hasher::new(),
        };
        std::io::copy(&mut src, &mut w)?;
        w.inner.sync_all()?;
        let valid = w.hasher.count() == size && w.hasher.finalize().to_hex().as_str() == hash;
        if valid {
            std::fs::rename(&temp, &dest)?;
        } else {
            let _ = std::fs::remove_file(&temp);
        }
        let _ = std::fs::remove_file(&from);
        Ok(valid)
    })
    .await
    .map_err(failure)??;
    if !ok {
        return Err(Error::new(
            "object_mismatch",
            format!("{} arrived damaged; retry sync.", want.hash),
        ));
    }
    Ok(true)
}

async fn fetch_one(conn: &Connection, want: &Want, meter: &crate::Meter) -> Result<bool> {
    crate::check_cancel()?;
    let (hash, size, dest) = (want.hash.as_str(), want.size, want.dest.as_path());
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let part = dest.with_extension("part");
    if want.compress
        && size >= 64 << 10
        && !tokio::fs::try_exists(&part).await.unwrap_or(false)
        && fetch_packed(conn, want, meter).await?
    {
        return Ok(true);
    }

    let mut hasher = blake3::Hasher::new();
    let have = match tokio::fs::read(&part).await {
        Ok(bytes) if (bytes.len() as u64) < size => {
            hasher.update(&bytes);
            bytes.len() as u64
        }
        _ => 0,
    };
    let mut recv = ask(conn, &format!("file {hash} {have}\n")).await?;
    let mut flag = [0u8];
    recv.read_exact(&mut flag).await.map_err(failure)?;
    if flag[0] != b'1' {
        return Ok(false);
    }
    meter.add(have);
    let mut out = resume(&part, have).await?;
    receive(&mut recv, &mut out, |b| {
        hasher.update(b);
        meter.add(b.len() as u64);
    })
    .await?;
    out.sync_all().await?;
    drop(out);
    if hasher.count() != size || hasher.finalize().to_hex().as_str() != hash {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(Error::new(
            "object_mismatch",
            format!("{hash} arrived damaged; retry sync."),
        ));
    }
    tokio::fs::rename(&part, dest).await?;
    Ok(true)
}

/// Uploads a player's `.yaml` directly to the host (streamlined auto-accept).
pub fn upload_yaml(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    yaml_path: &Path,
    remote_name: Option<&str>,
) -> Result<String> {
    let bytes = std::fs::read(yaml_path)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_YAML_BYTES {
        return Err(Error::new(
            "invalid_yaml",
            format!(
                "YAML file must be non-empty and under {} KB.",
                MAX_YAML_BYTES / 1024
            ),
        ));
    }
    let filename = remote_name
        .map(str::to_owned)
        .or_else(|| {
            yaml_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .ok_or_else(|| Error::new("invalid_path", "Could not determine YAML filename."))?;
    files::safe_filename(&filename)?;
    send_upload(code, direct, "upload_yaml", &filename, &bytes)?;
    Ok(filename)
}

/// Sends a friend's `.apworld` to the host, which saves it into its `custom_worlds` (unless it
/// already has a file of that name) and shares it with everyone. Returns `true` if the host
/// already had one and kept its own.
pub fn upload_world(code: &RoomCode, direct: Option<SocketAddr>, path: &Path) -> Result<bool> {
    let bytes = std::fs::read(path)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_WORLD_BYTES {
        return Err(Error::new(
            "invalid_apworld",
            format!("{} is empty or too large.", path.display()),
        ));
    }
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| Error::new("invalid_path", "Could not determine .apworld filename."))?;
    files::safe_filename(&filename)?;
    let reply = send_upload(code, direct, "upload_world", &filename, &bytes)?;
    Ok(serde_json::from_slice::<serde_json::Value>(&reply)
        .ok()
        .and_then(|v| v.get("kept_existing").and_then(|k| k.as_bool()))
        .unwrap_or(false))
}

/// Sends an extra data file (e.g. a romhack's `.json`) to the host, which saves it at `rel`
/// (a `/`-separated path relative to its Archipelago folder) unless it already has that file.
/// Returns `true` if the host kept its existing copy.
pub fn upload_extra(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    path: &Path,
    rel: &str,
) -> Result<bool> {
    check_extra_path(rel)?;
    let bytes = std::fs::read(path)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_EXTRA_BYTES {
        return Err(Error::new(
            "invalid_file",
            format!("{} is empty or larger than 64 MB.", path.display()),
        ));
    }
    let reply = send_upload(code, direct, "upload_extra", rel, &bytes)?;
    Ok(serde_json::from_slice::<serde_json::Value>(&reply)
        .ok()
        .and_then(|v| v.get("kept_existing").and_then(|k| k.as_bool()))
        .unwrap_or(false))
}

/// One `<cmd> <token> <size> <filename>\n<bytes>` request; returns the host's JSON reply.
fn send_upload(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    cmd: &str,
    filename: &str,
    bytes: &[u8],
) -> Result<Vec<u8>> {
    let tok = code.token.as_deref().unwrap_or("-");
    runtime()?.block_on(async {
        let (endpoint, conn) = connect(&code.endpoint_id, direct).await?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(failure)?;
        let header = format!("{cmd} {tok} {} {filename}\n", bytes.len());
        send.write_all(header.as_bytes()).await.map_err(failure)?;
        send.write_all(bytes).await.map_err(failure)?;
        send.finish().map_err(failure)?;

        let reply = recv.read_to_end(64 << 10).await.map_err(failure)?;
        conn.close(0u32.into(), b"done");
        endpoint.close().await;

        if reply.first() == Some(&b'1') {
            Ok(reply[1..].to_vec())
        } else {
            let reason = String::from_utf8_lossy(reply.get(1..).unwrap_or_default()).into_owned();
            Err(Error::new(
                "upload_rejected",
                if reason.is_empty() {
                    format!("Host rejected {filename}.")
                } else {
                    reason
                },
            ))
        }
    })
}

/// Client-side local TCP forwarder: listens on `127.0.0.1:<local_port>` (default 38281) and
/// tunnels every incoming Archipelago game-client/tracker connection over `iroh` to the host's
/// local `MultiServer` — zero port forwarding required!
pub struct PeerTunnel {
    pub local_addr: SocketAddr,
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<Result<()>>>,
}

impl PeerTunnel {
    pub fn start(code: RoomCode, direct: Option<SocketAddr>, preferred_port: u16) -> Result<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<SocketAddr>>();
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

        let thread = std::thread::spawn(move || -> Result<()> {
            let rt = runtime()?;
            rt.block_on(async move {
                let listener = match tokio::net::TcpListener::bind(SocketAddr::from((
                    [127, 0, 0, 1],
                    preferred_port,
                )))
                .await
                {
                    Ok(l) => l,
                    Err(_) => tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
                        .await
                        .map_err(|e| {
                            Error::new(
                                "tunnel_bind_failed",
                                format!("Could not open local tunnel port: {e}"),
                            )
                        })?,
                };
                let local_addr = listener.local_addr()?;

                let (endpoint, initial_conn) = match connect(&code.endpoint_id, direct).await {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.clone()));
                        return Err(e);
                    }
                };
                let _ = ready_tx.send(Ok(local_addr));

                let conn_cell = Arc::new(tokio::sync::Mutex::new(Some(initial_conn)));
                let endpoint = Arc::new(endpoint);
                let token = Arc::new(code.token.unwrap_or_default());
                let endpoint_id = Arc::new(code.endpoint_id);

                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        accepted = listener.accept() => {
                            let Ok((tcp, _peer)) = accepted else {
                                break;
                            };
                            let _ = tcp.set_nodelay(true);
                            let conn_cell = conn_cell.clone();
                            let endpoint = endpoint.clone();
                            let token = token.clone();
                            let endpoint_id = endpoint_id.clone();

                            tokio::spawn(async move {
                                // Open a QUIC bi-stream on the live iroh connection, reconnecting once if dropped.
                                let stream = {
                                    let mut guard = conn_cell.lock().await;
                                    let first = match guard.as_ref() {
                                        Some(c) => c.open_bi().await.ok(),
                                        None => None,
                                    };
                                    match first {
                                        Some(pair) => Some(pair),
                                        None => {
                                            let id: EndpointId = match endpoint_id.parse() {
                                                Ok(id) => id,
                                                Err(_) => return,
                                            };
                                            let mut addr = EndpointAddr::new(id);
                                            if let Some(a) = direct {
                                                addr = addr.with_ip_addr(a);
                                            }
                                            if let Ok(Ok(fresh)) = tokio::time::timeout(
                                                Duration::from_secs(15),
                                                endpoint.connect(addr, ALPN),
                                            )
                                            .await
                                            {
                                                let opened = fresh.open_bi().await.ok();
                                                *guard = Some(fresh);
                                                opened
                                            } else {
                                                *guard = None;
                                                None
                                            }
                                        }
                                    }
                                };

                                let Some((mut send, mut recv)) = stream else {
                                    return;
                                };
                                let hdr = format!("tunnel {token}\n");
                                if send.write_all(hdr.as_bytes()).await.is_err() {
                                    return;
                                }
                                let mut flag = [0u8; 1];
                                if recv.read_exact(&mut flag).await.is_err() || flag[0] != b'1' {
                                    return;
                                }

                                let (mut tcp_r, mut tcp_w) = tcp.into_split();
                                let c2s = async move {
                                    let _ = tokio::io::copy(&mut tcp_r, &mut send).await;
                                    let _ = send.finish();
                                };
                                let s2c = async move {
                                    let _ = tokio::io::copy(&mut recv, &mut tcp_w).await;
                                    let _ = tcp_w.shutdown().await;
                                };
                                tokio::join!(c2s, s2c);
                            });
                        }
                    }
                }

                if let Some(c) = conn_cell.lock().await.take() {
                    c.close(0u32.into(), b"done");
                }
                endpoint.close().await;
                Ok(())
            })
        });

        let local_addr = ready_rx
            .recv()
            .map_err(|_| Error::new("tunnel_failed", "Tunnel thread exited unexpectedly."))??;

        Ok(Self {
            local_addr,
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        })
    }

    pub fn shutdown(mut self) -> Result<()> {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            h.join()
                .map_err(|_| Error::new("tunnel_shutdown", "Tunnel thread panicked."))??;
        }
        Ok(())
    }
}

impl Drop for PeerTunnel {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{Entry, FileKind, RoomInfo, SCHEMA};

    #[test]
    fn loopback_pack_sync_live_reload_and_yaml_upload() {
        let tmp = tempfile::tempdir().unwrap();
        let host_files_dir = tmp.path().join("host_files");
        let players_dir = tmp.path().join("Players");
        let cache_dir = tmp.path().join("cache");
        let client_store_dir = tmp.path().join("store");
        std::fs::create_dir_all(&host_files_dir).unwrap();
        std::fs::create_dir_all(&players_dir).unwrap();

        let small_path = host_files_dir.join("mini.apworld");
        std::fs::write(&small_path, b"mini-apworld-content").unwrap();
        let (small_sz, small_hash) = crate::hash::file(&small_path).unwrap();

        // Compressible >64KB file to exercise the zfile path as well.
        let big_path = host_files_dir.join("big.apworld");
        let big_data = b"archipelago-world-logic-data-".repeat(4000);
        std::fs::write(&big_path, &big_data).unwrap();
        let (big_sz, big_hash) = crate::hash::file(&big_path).unwrap();

        let key = secret(&tmp.path().join("key")).unwrap();
        let token = room_token(&tmp.path().join("token")).unwrap();

        let mut file_map = BTreeMap::new();
        file_map.insert(small_hash.clone(), small_path.clone());
        file_map.insert(big_hash.clone(), big_path.clone());

        let pack_v1 = Pack {
            schema: SCHEMA,
            name: "Test Session".into(),
            host: key.public().to_string(),
            room: RoomInfo {
                server_address: "127.0.0.1:38281".into(),
                has_password: false,
                tunnel_enabled: true,
                epoch: 1,
                seed_name: Some("SEED1".into()),
                active_players: vec![],
            },
            files: vec![
                Entry {
                    path: "custom_worlds/mini.apworld".into(),
                    size: small_sz,
                    hash: small_hash.clone(),
                    kind: FileKind::ApWorld,
                    slot_name: None,
                },
                Entry {
                    path: "custom_worlds/big.apworld".into(),
                    size: big_sz,
                    hash: big_hash.clone(),
                    kind: FileKind::ApWorld,
                    slot_name: None,
                },
            ],
        };

        let published = Published {
            pack: pack_v1.clone(),
            files: file_map.clone(),
            cache_dir: cache_dir.clone(),
        };
        let host_ap = tmp.path().join("HostArchipelago");
        let state = SharedState::new(
            published,
            Some(YamlInbox {
                players_dir: players_dir.clone(),
                worlds_dir: Some(host_ap.join("custom_worlds")),
                extras_root: Some(host_ap.clone()),
                token: Some(token.clone()),
                on_received: None,
            }),
        )
        .unwrap();

        let server = PeerServer::start(
            key,
            state.clone(),
            Some(SocketAddr::from(([127, 0, 0, 1], 0))),
            None,
        )
        .unwrap();
        let direct = server.local_addrs[0];
        let code = RoomCode::parse(&RoomCode::format(&server.endpoint_id, Some(&token))).unwrap();

        // 1. Fetch pack v1
        let got_pack = fetch_pack(&code, Some(direct)).unwrap();
        assert_eq!(got_pack.room.epoch, 1);
        assert_eq!(got_pack.files.len(), 2);

        // 2. Fetch both raw and zstd-compressed files into client store
        let store = Store::open(&client_store_dir).unwrap();
        fetch_files(
            &code,
            Some(direct),
            &store,
            &[(small_hash.clone(), small_sz), (big_hash.clone(), big_sz)],
        )
        .unwrap();
        assert!(store.has(&small_hash, small_sz));
        assert!(store.has(&big_hash, big_sz));

        // 3. Live pack reload (simulating /cog-swap epoch bump)
        let mut pack_v2 = pack_v1;
        pack_v2.room.epoch = 2;
        state
            .update(Published {
                pack: pack_v2,
                files: file_map,
                cache_dir,
            })
            .unwrap();
        let got_v2 = fetch_pack(&code, Some(direct)).unwrap();
        assert_eq!(got_v2.room.epoch, 2);

        // 4. Auto-accept YAML upload (including filenames with spaces) + bad token rejection
        let client_yaml = tmp.path().join("Dave - Factorio.yaml");
        std::fs::write(&client_yaml, "name: Dave\ngame: Factorio\n").unwrap();
        let saved_name = upload_yaml(&code, Some(direct), &client_yaml, None).unwrap();
        assert_eq!(saved_name, "Dave - Factorio.yaml");
        assert_eq!(
            std::fs::read_to_string(players_dir.join("Dave - Factorio.yaml")).unwrap(),
            "name: Dave\ngame: Factorio\n"
        );

        let bad_code = RoomCode {
            endpoint_id: server.endpoint_id.clone(),
            token: Some("wrongtoken".into()),
        };
        assert!(upload_yaml(&bad_code, Some(direct), &client_yaml, None).is_err());

        // 4b. Friend's .apworld and extra data file (e.g. a romhack .json) auto-sync to the host.
        let world = tmp.path().join("sm64hacks.apworld");
        std::fs::write(&world, b"PK\x03\x04 friend world").unwrap();
        assert!(!upload_world(&code, Some(direct), &world).unwrap());
        assert_eq!(
            std::fs::read(host_ap.join("custom_worlds/sm64hacks.apworld")).unwrap(),
            b"PK\x03\x04 friend world"
        );
        let json = tmp.path().join("starRevenge4.9.json");
        std::fs::write(&json, b"{\"Course 1\": {}}").unwrap();
        let rel = "sm64hack_jsons/custom_jsons/starRevenge4.9.json";
        assert!(!upload_extra(&code, Some(direct), &json, rel).unwrap());
        assert_eq!(
            std::fs::read(host_ap.join(rel)).unwrap(),
            b"{\"Course 1\": {}}"
        );
        // The host's existing files are never replaced.
        std::fs::write(&json, b"{}").unwrap();
        assert!(upload_extra(&code, Some(direct), &json, rel).unwrap());
        assert_eq!(
            std::fs::read(host_ap.join(rel)).unwrap(),
            b"{\"Course 1\": {}}"
        );
        // Programs and path tricks are refused, and the token is checked.
        assert!(upload_extra(&code, Some(direct), &json, "custom_worlds/evil.py").is_err());
        assert!(upload_extra(&code, Some(direct), &json, "../escape.json").is_err());
        assert!(send_upload(&code, Some(direct), "upload_extra", "evil.dll", b"x").is_err());
        assert!(!host_ap.join("evil.dll").exists());
        assert!(upload_world(&bad_code, Some(direct), &world).is_err());

        // 5. Bidirectional TCP tunnel over iroh (simulating Archipelago MultiServer!)
        let mock_ap_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mock_ap_addr = mock_ap_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = mock_ap_listener.accept() {
                use std::io::{Read, Write};
                let mut buf = [0u8; 64];
                if let Ok(n) = stream.read(&mut buf) {
                    let _ = stream.write_all(&buf[..n]);
                }
            }
        });
        state.set_tunnel_target(Some((mock_ap_addr, Some(token.clone()))));

        let tunnel = PeerTunnel::start(code, Some(direct), 0).unwrap();
        {
            use std::io::{Read, Write};
            let mut client = std::net::TcpStream::connect(tunnel.local_addr).unwrap();
            client.write_all(b"HELLO_ARCHIPELAGO_WS").unwrap();
            let mut got = [0u8; 20];
            client.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"HELLO_ARCHIPELAGO_WS");
        }
        tunnel.shutdown().unwrap();

        server.shutdown().unwrap();
    }
}
