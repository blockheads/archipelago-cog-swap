//! Host-to-client P2P sync & auto-accept YAML upload over `iroh`.
//!
//! Protocol (`ALPN = b"acs/1"`), one bidirectional stream per request:
//! - `pack` / `pack.gz` -> current `Pack` JSON (live-reloadable on `/cog-swap`)
//! - `file <hash> <offset>` -> `1` + raw bytes from offset, or `0`
//! - `zfile <hash> <offset>` -> `1` + u64_le(compressed_size) + zstd bytes, or `2` (use `file`), or `0`
//! - `upload_yaml <token> <size> <filename>\n<yaml bytes>` -> `1` + JSON `{"saved": "..."}` or `0` + error message
//! - upload_world and upload_extra submit token-authenticated dependencies.
//! - Managed rooms require a trailing player token on pack/file reads and
//!   accept `manage <player token> <admin token> <JSON>` for room controls.
//! - `tunnel <token>\n` -> `1` + raw bidirectional TCP tunnel to host's local Archipelago MultiServer, or `0`
use crate::{
    files, managed,
    pack::Pack,
    store::Store,
    uploads::{self, Kind},
    Error, Result,
};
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

#[path = "room_client.rs"]
pub mod dedicated;

const ALPN: &[u8] = b"acs/1";
const STREAMS: usize = 8;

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
        if token
            .as_deref()
            .is_some_and(|t| t.contains(char::is_whitespace) || t.len() > 128)
        {
            return Err(Error::new("invalid_code", "Invalid room token."));
        }
        let _: EndpointId = id_part
            .parse()
            .map_err(|_| Error::new("invalid_code", "That is not a valid acs room code."))?;
        Ok(Self {
            endpoint_id: id_part.to_owned(),
            token,
        })
    }

    pub fn dedicated(&self) -> bool {
        self.token.as_deref().is_some_and(|t| t.starts_with("d1-"))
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

/// Only a host that trusts everyone with the room token should enable automatic installation.
pub struct YamlInbox {
    pub players_dir: PathBuf,
    pub ap_root: PathBuf,
    pub trust_uploads: bool,
    pub token: Option<String>,
    pub on_received: Option<YamlCallback>,
}

/// Live-updatable state shared between the host supervisor and the iroh protocol handler.
pub struct SharedState {
    inner: RwLock<(Published, Vec<u8>, Vec<u8>)>,
    manager: Option<managed::Manager>,
    inbox: Option<YamlInbox>,
    tunnel_target: RwLock<Option<(SocketAddr, Option<String>)>>,
}

impl SharedState {
    pub fn new(published: Published, inbox: Option<YamlInbox>) -> Result<Arc<Self>> {
        Self::with_manager(published, inbox, None)
    }
    pub fn with_manager(
        published: Published,
        inbox: Option<YamlInbox>,
        manager: Option<managed::Manager>,
    ) -> Result<Arc<Self>> {
        if manager.is_some()
            && !inbox.as_ref().is_some_and(|i| {
                !i.trust_uploads && i.token.as_ref().is_some_and(|s| !s.is_empty())
            })
        {
            return Err(Error::new(
                "invalid_config",
                "Managed rooms require a player code and manual approval.",
            ));
        }
        let json = serde_json::to_vec(&published.pack)?;
        let gz = crate::pack::encode(&published.pack)?;
        Ok(Arc::new(Self {
            inner: RwLock::new((published, json, gz)),
            manager,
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

    /// Apply only progress for the room we inspected. A concurrent swap or
    /// file sync must never be reverted by a slow save read.
    pub(crate) fn update_counts(
        &self,
        expected: &crate::pack::RoomInfo,
        players: Vec<crate::pack::PlayerSummary>,
    ) -> Result<bool> {
        self.edit_published(|published| {
            if &published.pack.room != expected
                || !expected.same_slots(&players)
                || expected.active_players == players
            {
                return false;
            }
            published.pack.room.active_players = players;
            true
        })
    }

    /// Publish a newly installed world immediately, without re-reading the session
    /// or replacing a concurrently refreshed roster. Game data stays on the host.
    fn share_world(&self, name: &str, file: &Path) -> Result<()> {
        let (size, hash) = crate::hash::file(file)?;
        let path = format!("custom_worlds/{name}");
        self.edit_published(|published| {
            let entry = crate::pack::Entry {
                path,
                hash: hash.clone(),
                size,
                kind: crate::pack::FileKind::ApWorld,
                slot_name: None,
            };
            let files = &mut published.pack.files;
            if files.contains(&entry) {
                return false;
            }
            let pos = files.partition_point(|e| {
                e.kind == crate::pack::FileKind::ApWorld && e.path < entry.path
            });
            files.insert(pos, entry);
            published.files.insert(hash, file.to_owned());
            true
        })?;
        Ok(())
    }

    fn edit_published(&self, edit: impl FnOnce(&mut Published) -> bool) -> Result<bool> {
        let mut inner = self.inner.write().unwrap();
        let mut published = inner.0.clone();
        if !edit(&mut published) {
            return Ok(false);
        }
        published.pack.validate()?;
        let json = serde_json::to_vec(&published.pack)?;
        let gz = crate::pack::encode(&published.pack)?;
        *inner = (published, json, gz);
        Ok(true)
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
        let (request, rest) = tokio::time::timeout(Duration::from_secs(20), read_header(&mut recv))
            .await
            .map_err(failure)??;
        let authorized = |token: Option<&str>| {
            self.0
                .inbox
                .as_ref()
                .and_then(|i| i.token.as_deref())
                .is_some_and(|key| Some(key) == token)
        };
        if let Some(args) = request.strip_prefix("manage ") {
            let mut fields = args.splitn(3, ' ');
            let mut task = if self.0.manager.is_some() && authorized(fields.next()) {
                let key = fields.next().unwrap_or_default().to_owned();
                let req = fields.next().unwrap_or_default().to_owned();
                let state = self.0.clone();
                tokio::task::spawn_blocking(move || {
                    state
                        .manager
                        .as_ref()
                        .unwrap()
                        .run(&state, &key, serde_json::from_str(&req)?)
                })
            } else {
                tokio::task::spawn_blocking(|| {
                    Err(Error::new(
                        "denied",
                        "Invalid room or administration unavailable.",
                    ))
                })
            };
            let result = loop {
                tokio::select! {
                    reply = &mut task=>break reply.map_err(failure)?,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {
                        // A disconnected client must not interrupt a transaction.
                        send.write_all(b" ").await.map_err(failure)?;
                    }
                }
            };
            send.write_all(&serde_json::to_vec(&result)?)
                .await
                .map_err(failure)?;
            send.finish().map_err(failure)?;
            return Ok(());
        }
        let mut words = request.split_whitespace();
        let cmd = words.next();

        if let Some(after_cmd) = request.strip_prefix("tunnel") {
            let token = after_cmd.trim();
            return self.handle_tunnel(send, recv, rest, token).await;
        }

        if matches!(cmd, Some("upload_yaml" | "upload_world" | "upload_extra")) {
            return self.handle_upload(send, recv, rest, &request).await;
        }

        let pack = matches!(cmd, Some("pack" | "pack.gz"));
        let hash = if pack { None } else { words.next() };
        let offset = if pack {
            None
        } else {
            words.next().and_then(|o| o.parse::<u64>().ok())
        };
        if self.0.manager.is_some() && !authorized(words.next()) {
            send.write_all(if pack { b"denied" } else { b"0" })
                .await
                .map_err(failure)?;
            send.finish().map_err(failure)?;
            return Ok(());
        }
        match (cmd, hash, offset) {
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

    async fn handle_upload(
        &self,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
        mut body: Vec<u8>,
        request: &str,
    ) -> Result<()> {
        let result = async {
            let mut parts = request.splitn(4, ' ');
            let cmd = parts.next().unwrap_or_default();
            let token = parts.next().unwrap_or_default();
            let size = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            let rel = parts.next().unwrap_or_default();
            let inbox = self.0.inbox.as_ref().ok_or_else(|| Error::new(
                "upload_disabled", "This host is not accepting uploads."
            ))?;
            if inbox.token.as_deref().is_some_and(|expected| token != expected) {
                return Err(Error::new("bad_token", "Invalid room token."));
            }
            let kind = uploads::classify(rel)?;
            if kind.command() != cmd || (kind != Kind::Yaml && inbox.token.is_none()) {
                return Err(Error::new("invalid_upload", "Invalid upload type or missing room token."));
            }
            if size == 0 || size > kind.limit() {
                return Err(Error::new("invalid_size", "Invalid upload size."));
            }
            let _permit = match &self.0.manager {
                Some(m) => Some(m.transfers.try_acquire().map_err(|_| {
                    Error::new("busy", "An upload is already in progress. Retry shortly.")
                })?),
                None => None,
            };
            let mut buf = [0u8; 64 << 10];
            while (body.len() as u64) < size {
                let read = tokio::time::timeout(Duration::from_secs(30), recv.read(&mut buf))
                    .await.map_err(failure)?.map_err(failure)?;
                match read {
                    Some(n) => body.extend_from_slice(&buf[..n]),
                    None => break,
                }
            }
            if body.len() as u64 != size {
                return Err(Error::new("invalid_size", "Incomplete or oversized upload."));
            }
            let players = inbox.players_dir.clone();
            let root = inbox.ap_root.clone();
            let trust = inbox.trust_uploads;
            let filename = rel.to_owned();
            let state = self.0.clone();
            let receipt = tokio::task::spawn_blocking(move || {
                if let Some(manager) = &state.manager {
                    return manager.receive(&filename, &body);
                }
                let receipt = uploads::receive(&players, &root, trust, &filename, &body)?;
                if kind == Kind::World && trust && !receipt.pending {
                    state.share_world(&filename, &receipt.path)?;
                }
                Ok::<_, Error>(receipt)
            }).await.map_err(failure)??;
            if !receipt.kept_existing {
                crate::say("file_received", &format!("Received {rel} ({})", crate::size(size)),
                    serde_json::json!({"file":rel, "size":size, "path":receipt.path, "pending":receipt.pending}));
                if let Some(cb) = &inbox.on_received {
                    cb(rel, &receipt.path);
                }
            }
            Ok(serde_json::json!({"saved":rel, "bytes":size, "kept_existing":receipt.kept_existing, "pending":receipt.pending}))
        }.await;
        let reply = match result {
            Ok(json) => format!("1{json}"),
            Err(e) => format!("0{}", e.message),
        };
        send.write_all(reply.as_bytes()).await.map_err(failure)?;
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
            while streams.try_join_next().is_some() {}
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
    connect_protocol(endpoint_id, direct, ALPN).await
}

async fn connect_protocol(
    endpoint_id: &str,
    direct: Option<SocketAddr>,
    alpn: &[u8],
) -> Result<(Endpoint, Connection)> {
    let id: EndpointId = endpoint_id
        .trim()
        .parse()
        .map_err(|_| Error::new("invalid_code", "That is not a valid acs room code."))?;
    let mut builder = Endpoint::builder(presets::N0);
    let mut addr = EndpointAddr::new(id);
    if let Some(a) = direct {
        builder = builder
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup();
        addr = addr.with_ip_addr(a);
    }
    let endpoint = builder.bind().await.map_err(failure)?;
    let conn = tokio::time::timeout(Duration::from_secs(30), endpoint.connect(addr, alpn))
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

pub fn manage(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    key: &str,
    req: &managed::Request,
) -> Result<managed::Status> {
    let token = code
        .token
        .as_deref()
        .ok_or_else(|| Error::new("missing_code", "Use the full player room code."))?;
    let request = format!("manage {token} {key} {}\n", serde_json::to_string(req)?);
    if request.len() > 1024 {
        return Err(Error::new("invalid_action", "Request too long."));
    }
    runtime()?.block_on(async {
        let (endpoint, conn) = connect(&code.endpoint_id, direct).await?;
        let mut recv = ask(&conn, &request).await?;
        let bytes = recv.read_to_end(4 << 20).await.map_err(failure)?;
        conn.close(0u32.into(), b"done");
        endpoint.close().await;
        serde_json::from_slice::<Result<managed::Status>>(&bytes)?
    })
}

pub fn fetch_pack(code: &RoomCode, direct: Option<SocketAddr>) -> Result<Pack> {
    runtime()?.block_on(async {
        let (endpoint, conn) = connect(&code.endpoint_id, direct).await?;
        let gz = match ask(
            &conn,
            &format!("pack.gz {}\n", code.token.as_deref().unwrap_or("-")),
        )
        .await
        {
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
        if bytes == b"denied" {
            return Err(Error::new(
                "bad_token",
                "Invalid player code. Paste the full room code.",
            ));
        }
        let pack = crate::pack::decode(&bytes)?;
        pack.validate()?;
        if pack
            .files
            .iter()
            .any(|e| e.kind == crate::pack::FileKind::GameData)
        {
            return Err(Error::new(
                "invalid_pack",
                "Only verified Dedicated archives can supply game data.",
            ));
        }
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
            let token = code.token.clone().unwrap_or_else(|| "-".into());
            jobs.spawn(async move {
                let _turn = gate.acquire().await;
                let ok = fetch_one(&conn, &want, &meter, &token).await?;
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

async fn fetch_packed(
    conn: &Connection,
    want: &Want,
    meter: &crate::Meter,
    token: &str,
) -> Result<bool> {
    let part = want.dest.with_extension("zpart");
    let have = tokio::fs::metadata(&part).await.map_or(0, |m| m.len());
    let mut recv = ask(conn, &format!("zfile {} {have} {token}\n", want.hash)).await?;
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

async fn fetch_one(
    conn: &Connection,
    want: &Want,
    meter: &crate::Meter,
    token: &str,
) -> Result<bool> {
    crate::check_cancel()?;
    let (hash, size, dest) = (want.hash.as_str(), want.size, want.dest.as_path());
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let part = dest.with_extension("part");
    if want.compress
        && size >= 64 << 10
        && !tokio::fs::try_exists(&part).await.unwrap_or(false)
        && fetch_packed(conn, want, meter, token).await?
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
    let mut recv = ask(conn, &format!("file {hash} {have} {token}\n")).await?;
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
    Ok(upload_player_files(
        code,
        direct,
        yaml_path,
        remote_name,
        None,
        false,
        BTreeMap::new(),
    )?
    .uploaded)
}

#[derive(Debug, Serialize)]
pub struct PlayerUpload {
    pub uploaded: String,
    pub world: Option<PathBuf>,
    pub dependencies: BTreeMap<String, UploadStatus>,
    pub warnings: Vec<String>,
}

/// Resolve dependencies before staging the YAML. Older hosts may only accept
/// YAMLs, so failures with optional, inferred files produce a visible warning.
pub fn upload_player_files(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    yaml_path: &Path,
    remote_name: Option<&str>,
    auto: Option<&crate::ap_env::ApEnv>,
    require_world: bool,
    selected: BTreeMap<String, PathBuf>,
) -> Result<PlayerUpload> {
    if !yaml_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"))
    {
        return Err(Error::new("invalid_yaml", "Choose a .yaml or .yml file."));
    }
    let bytes = std::fs::read(yaml_path)?;
    if bytes.is_empty() || bytes.len() as u64 > Kind::Yaml.limit() {
        return Err(Error::new(
            "invalid_yaml",
            format!(
                "YAML file must be non-empty and under {} KB.",
                Kind::Yaml.limit() / 1024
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
    if uploads::classify(&filename)? != Kind::Yaml {
        return Err(Error::new("invalid_yaml", "Use a .yaml or .yml filename."));
    }
    let mut report = PlayerUpload {
        uploaded: filename,
        world: None,
        dependencies: BTreeMap::new(),
        warnings: vec![],
    };
    if code.dedicated() {
        let mut dependencies = selected;
        if let Some(ap) = auto {
            let yaml = std::str::from_utf8(&bytes)
                .map_err(|_| Error::new("invalid_yaml", "Expected UTF-8."))?;
            let game = crate::host::parse_yaml_summary(yaml, &report.uploaded).1;
            for (name, path) in uploads::matching_dependencies(ap, &game, yaml) {
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("apworld"))
                {
                    report.world = Some(path.clone());
                }
                dependencies.entry(name).or_insert(path);
            }
        }
        if require_world && report.world.is_none() {
            return Err(Error::new(
                "missing_world",
                "No matching APWorld. Select the file explicitly.",
            ));
        }
        report.dependencies = crate::desktop::submit_files(
            &dedicated::Client::new(code, direct),
            &dependencies,
            Some((&report.uploaded, &bytes)),
        )?;
        return Ok(report);
    }
    if let Some(ap) = auto {
        let yaml = std::str::from_utf8(&bytes)
            .map_err(|_| Error::new("invalid_yaml", "Expected a UTF-8 player YAML."))?;
        let game = crate::host::parse_yaml_summary(yaml, &report.uploaded).1;
        let jobs = uploads::matching_dependencies(ap, &game, yaml);
        if require_world
            && !jobs
                .keys()
                .any(|name| matches!(uploads::classify(name), Ok(Kind::World)))
        {
            return Err(Error::new("missing_world", format!("No unique matching custom world for {game}. Select it explicitly with push-file.")));
        }
        for (name, file) in jobs {
            if selected.contains_key(&name) {
                continue;
            }
            let world = uploads::classify(&name)? == Kind::World;
            let status = if world && world_is_published(code, direct, &name, &file) {
                Ok(UploadStatus {
                    kept_existing: true,
                    pending: false,
                })
            } else {
                upload_file(code, direct, &file, &name)
            };
            match status {
                Ok(status) => {
                    if world {
                        report.world = Some(file);
                    }
                    report.dependencies.insert(name, status);
                }
                Err(e) if !world || !require_world => report
                    .warnings
                    .push(format!("Could not auto-sync {name}. {e}")),
                Err(e) => return Err(e),
            }
        }
    }
    for (name, file) in selected {
        let status = upload_file(code, direct, &file, &name)?;
        report.dependencies.insert(name, status);
    }
    send_upload(code, direct, "upload_yaml", &report.uploaded, &bytes)?;
    Ok(report)
}

/// A previous sync may have installed this very world on the player machine.
fn world_is_published(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    name: &str,
    path: &Path,
) -> bool {
    let Ok(pack) = fetch_pack(code, direct) else {
        return false;
    };
    let rel = format!("custom_worlds/{name}");
    pack.files.iter().any(|e| {
        e.kind == crate::pack::FileKind::ApWorld
            && e.path == rel
            && crate::hash::file(path).is_ok_and(|(size, hash)| e.size == size && e.hash == hash)
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UploadStatus {
    pub kept_existing: bool,
    pub pending: bool,
}

impl UploadStatus {
    pub fn message(&self, rel: &str) -> String {
        if self.pending {
            format!("{rel} is awaiting host approval.")
        } else if self.kept_existing {
            format!("{rel} is already installed on the host.")
        } else {
            format!("Installed {rel} on the host.")
        }
    }
}

/// Submit an .apworld or a game data file, respecting the host's installation policy.
pub fn upload_file(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    path: &Path,
    rel: &str,
) -> Result<UploadStatus> {
    let kind = uploads::classify(rel)?;
    let size = std::fs::metadata(path)?.len();
    let extension_matches = path
        .extension()
        .zip(Path::new(rel).extension())
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    if !extension_matches || kind == Kind::Yaml || size == 0 || size > kind.limit() {
        return Err(Error::new(
            "invalid_file",
            format!("Invalid dependency or file size for {rel}."),
        ));
    }
    if code.dedicated() {
        let mut result = crate::desktop::submit_files(
            &dedicated::Client::new(code, direct),
            &BTreeMap::from([(rel.to_owned(), path.to_owned())]),
            None,
        )?;
        return Ok(result.remove(rel).unwrap());
    }
    let reply = send_upload(code, direct, kind.command(), rel, &std::fs::read(path)?)?;
    Ok(serde_json::from_slice(&reply)?)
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

                let alpn: &[u8] = if code.dedicated() {
                    b"acs/dedicated/game/1"
                } else {
                    ALPN
                };
                let (endpoint, initial_conn) =
                    match connect_protocol(&code.endpoint_id, direct, alpn).await {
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
                                                endpoint.connect(addr, alpn),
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
                active_players: vec![crate::pack::PlayerSummary {
                    slot: 1,
                    name: "Blue Fox".into(),
                    game: "Factorio".into(),
                    checks_done: 0,
                    checks_total: 10,
                }],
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
                ap_root: host_ap.clone(),
                trust_uploads: false,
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

        // An autosave refresh reaches the watcher without deploying files.
        store.set_pack(&got_pack).unwrap();
        let mut roster = got_pack.room.active_players.clone();
        roster[0].checks_done = 2;
        assert!(state.update_counts(&got_pack.room, roster.clone()).unwrap());
        let stop = std::sync::atomic::AtomicBool::new(false);
        let client_ap = tmp.path().join("client-ap");
        crate::sync::watch_with_callback(
            &code,
            Some(direct),
            &client_ap,
            &store,
            None,
            Duration::from_secs(1),
            &stop,
            |pack, progress_only| {
                assert!(progress_only);
                assert_eq!(pack.room.active_players, roster);
                stop.store(true, Ordering::Relaxed);
            },
        )
        .unwrap();
        assert!(!client_ap.exists());
        let progress = store.pack().unwrap().unwrap();
        assert_eq!(progress.room.active_players, roster);
        roster[0].name = "Another player".into();
        assert!(!state.update_counts(&progress.room, roster).unwrap());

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
        assert!(!progress.same_deployment(&got_v2));
        assert!(!state
            .update_counts(&progress.room, got_v2.room.active_players)
            .unwrap());
        assert_eq!(state.current_pack().room.epoch, 2);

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

        // 4b. Only the host can activate a received package.
        let world = tmp.path().join("sm64hacks.apworld");
        let mut z = zip::ZipWriter::new(std::fs::File::create(&world).unwrap());
        z.start_file(
            "sm64hacks/__init__.py",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        z.finish().unwrap();
        let w = "sm64hacks.apworld";
        assert!(upload_file(&bad_code, Some(direct), &world, w).is_err());
        assert!(send_upload(&code, Some(direct), "upload_world", w, b"PK\x03\x04 junk").is_err());
        let sent = upload_file(&code, Some(direct), &world, w).unwrap();
        assert!(sent.pending && !sent.kept_existing);
        assert!(
            upload_file(&code, Some(direct), &world, w)
                .unwrap()
                .kept_existing
        );
        assert!(!host_ap.join("custom_worlds").exists());
        assert_eq!(uploads::pending(&players_dir).unwrap(), vec![w]);
        uploads::review(&players_dir, &host_ap, w, true).unwrap();
        assert_eq!(
            std::fs::read(host_ap.join("custom_worlds").join(w)).unwrap(),
            std::fs::read(&world).unwrap()
        );
        let same = upload_file(&code, Some(direct), &world, w).unwrap();
        assert!(same.kept_existing && !same.pending);
        assert!(uploads::pending(&players_dir).unwrap().is_empty());
        let json = tmp.path().join("starRevenge4.9.json");
        let rel = "sm64hack_jsons/custom_jsons/starRevenge4.9.json";
        std::fs::write(&json, b"{}").unwrap();
        assert!(
            upload_file(&code, Some(direct), &json, rel)
                .unwrap()
                .pending
        );
        assert!(!host_ap.join(rel).exists());
        uploads::review(&players_dir, &host_ap, rel, true).unwrap();
        assert_eq!(std::fs::read(host_ap.join(rel)).unwrap(), b"{}");
        std::fs::write(&json, b"[]").unwrap();
        upload_file(&code, Some(direct), &json, rel).unwrap();
        assert!(uploads::review(&players_dir, &host_ap, rel, true).is_err());
        assert_eq!(std::fs::read(host_ap.join(rel)).unwrap(), b"{}");
        uploads::review(&players_dir, &host_ap, rel, false).unwrap();
        assert!(uploads::pending(&players_dir).unwrap().is_empty());
        for name in [
            "custom_worlds/evil.py",
            "../escape.json",
            "host.yaml",
            "manifest.json",
            "mods/game.sfc",
            "game/save.apsave",
            "lib/file.json",
        ] {
            assert!(send_upload(&code, Some(direct), "upload_extra", name, b"{}").is_err());
        }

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
