//! Dedicated has a separate ALPN. Never fall through to a local host's
//! unauthenticated pack or file routes. Frames are one JSON line plus bytes.
use super::{connect_protocol, failure, RoomCode};
use crate::{
    session::{MAX_ZIP, SAVE, WORLD, ZIP},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, path::Path, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Status {
    pub revision: u64,
    pub version: u32,
    pub active: String,
    pub seed: String,
    pub address: String,
    #[serde(default)]
    pub tunnel_enabled: bool,
    pub draft: bool,
    pub busy: bool,
    pub backups: Vec<String>,
}

#[derive(Deserialize)]
pub struct Reservation {
    pub id: String,
    pub deadline: u64,
    #[serde(default, rename = "final")]
    pub final_digest: Option<String>,
}

#[derive(Clone)]
pub struct Client {
    pub room: RoomCode,
    direct: Option<SocketAddr>,
}

fn limit(name: &str) -> Result<u64> {
    match name {
        ZIP => Ok(MAX_ZIP),
        WORLD | SAVE => Ok(512 << 20),
        _ => Err(Error::new("invalid_file", "Unknown room file.")),
    }
}

#[derive(Deserialize)]
struct Transfer {
    size: u64,
    sha256: String,
}

impl Client {
    pub fn new(room: &RoomCode, direct: Option<SocketAddr>) -> Self {
        Self {
            room: room.clone(),
            direct,
        }
    }

    pub fn status(&self) -> Result<Status> {
        Ok(serde_json::from_value(self.call(json!({"op":"status"}))?)?)
    }

    pub fn version(&self) -> Result<u32> {
        let reply = self.call(json!({"op":"version"}))?;
        Ok(serde_json::from_value(reply["version"].clone())?)
    }

    pub fn call(&self, req: Value) -> Result<Value> {
        self.exchange(req, None, None)
    }

    pub fn download(
        &self,
        revision: u64,
        job: Option<&str>,
        name: &str,
        dest: &Path,
    ) -> Result<String> {
        let mut req = json!({"op":"read","revision":revision,"name":name});
        if let Some(id) = job {
            req["job"] = json!(id);
        }
        let reply = self.exchange(req, None, Some(dest))?;
        Ok(serde_json::from_value::<Transfer>(reply)?.sha256)
    }

    pub fn upload(&self, revision: u64, job: Option<&str>, name: &str, path: &Path) -> Result<()> {
        let mut file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        if size == 0 || size > limit(name)? {
            return Err(Error::new(
                "invalid_size",
                format!("Invalid size for {name}."),
            ));
        }
        let mut hasher = Sha256::new();
        let mut buf = vec![0; 256 << 10];
        loop {
            let n = std::io::Read::read(&mut file, &mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        self.exchange(json!({"op":if job.is_some() {"stage"} else {"edit"},
            "revision":revision,"job":job,"name":name,"size":size,"sha256":hex::encode(hasher.finalize())
        }),Some(path),None)?;
        Ok(())
    }

    fn exchange(
        &self,
        mut req: Value,
        upload: Option<&Path>,
        download: Option<&Path>,
    ) -> Result<Value> {
        if !self.room.dedicated() {
            return Err(Error::new(
                "invalid_code",
                "Use the full Dedicated room code.",
            ));
        }
        req["token"] = json!(self.room.token);
        let mut header = serde_json::to_vec(&req)?;
        if header.len() >= 8192 {
            return Err(Error::new("invalid_request", "Request too large."));
        }
        header.push(b'\n');
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let (endpoint, conn) =
                connect_protocol(&self.room.endpoint_id, self.direct, b"acs/dedicated/1").await?;
            let (mut send, recv) = conn.open_bi().await.map_err(failure)?;
            send.write_all(&header).await.map_err(failure)?;
            // Drop the send stream on cancellation so Dedicated sees an
            // incomplete upload immediately, even while waiting for its reply.
            let sending = async move {
                if let Some(path) = upload {
                    let mut file = tokio::fs::File::open(path).await?;
                    let meter = crate::Meter::new("Uploading", file.metadata().await?.len());
                    let mut buf = vec![0; 256 << 10];
                    loop {
                        crate::check_cancel()?;
                        let n = file.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }
                        send.write_all(&buf[..n]).await.map_err(failure)?;
                        meter.add(n as u64);
                    }
                    meter.finish();
                }
                send.finish().map_err(failure)
            };
            let receiving = async {
                let mut reader = BufReader::new(recv);
                let reply: Value = loop {
                    let mut line = Vec::new();
                    let n = tokio::time::timeout(
                        Duration::from_secs(60),
                        (&mut reader).take(1 << 20).read_until(b'\n', &mut line),
                    )
                    .await
                    .map_err(failure)??;
                    if n == 0 || line.last() != Some(&b'\n') {
                        return Err(failure("missing room reply"));
                    }
                    if n > 1 {
                        break serde_json::from_slice(&line)?;
                    }
                };
                if let Some(error) = reply.get("error") {
                    return Err(serde_json::from_value(error.clone())?);
                }
                let result = reply
                    .get("ok")
                    .ok_or_else(|| failure("invalid room reply"))?;
                if let Some(dest) = download {
                    let stamp: Transfer = serde_json::from_value(result.clone())?;
                    if stamp.size == 0
                        || stamp.size > limit(req["name"].as_str().unwrap_or_default())?
                    {
                        return Err(Error::new("invalid_size", "Invalid room transfer length."));
                    }
                    let folder = dest.parent().unwrap();
                    if fs2::available_space(folder)? < stamp.size + (8 << 20) {
                        return Err(Error::new(
                            "disk_full",
                            "Not enough space for the room download.",
                        ));
                    }
                    let tmp = tempfile::NamedTempFile::new_in(folder)?;
                    let mut file = tokio::fs::File::from_std(tmp.reopen()?);
                    let mut hash = Sha256::new();
                    let mut remaining = stamp.size;
                    let meter = crate::Meter::new("Downloading", stamp.size);
                    let mut buf = vec![0; 256 << 10];
                    loop {
                        crate::check_cancel()?;
                        let max = crate::throttle::chunk(buf.len());
                        let n = tokio::time::timeout(
                            Duration::from_secs(60),
                            reader.read(&mut buf[..max]),
                        )
                        .await
                        .map_err(failure)??;
                        if n == 0 {
                            break;
                        }
                        remaining = remaining
                            .checked_sub(n as u64)
                            .ok_or_else(|| failure("excess room data"))?;
                        hash.update(&buf[..n]);
                        file.write_all(&buf[..n]).await?;
                        meter.add(n as u64);
                        let wait = crate::throttle::delay(n);
                        if !wait.is_zero() {
                            tokio::time::sleep(wait).await;
                        }
                    }
                    if remaining != 0 || hex::encode(hash.finalize()) != stamp.sha256 {
                        return Err(Error::new(
                            "corrupt",
                            "Room transfer length or digest mismatch.",
                        ));
                    }
                    file.sync_all().await?;
                    drop(file);
                    tmp.persist(dest).map_err(|e| Error::from(e.error))?;
                    meter.finish();
                }
                Ok(result.clone())
            };
            let (sent, result) = tokio::join!(sending, receiving);
            conn.close(0u32.into(), b"done");
            endpoint.close().await;
            let result = result?;
            sent?;
            Ok(result)
        })
    }
}
