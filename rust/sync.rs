//! Client-side sync workflow: check what differs, auto-fetch missing files, deploy reversibly,
//! and optionally watch for `/cog-swap` epoch bumps.
use crate::{
    deploy::{DeployReport, Target},
    files::fold,
    pack::{Entry, FileKind, Pack},
    peer::{self, RoomCode},
    store::Store,
    Result,
};
use serde::Serialize;
use std::{
    net::SocketAddr,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[derive(Debug, Serialize)]
pub struct SyncSummary {
    pub pack_name: String,
    pub server_address: String,
    pub epoch: u32,
    pub downloaded_files: usize,
    pub downloaded_bytes: u64,
    pub deploy: DeployReport,
}

/// Filters pack entries relevant to this client:
/// - Always includes all `ApWorld` and `Template` entries.
/// - Includes `Patch` entries matching `slot_name` (or all patches if `slot_name` is unset).
pub fn select_entries<'a>(pack: &'a Pack, slot_name: Option<&str>) -> Vec<&'a Entry> {
    let wanted_slot = slot_name.map(fold);
    pack.files
        .iter()
        .filter(|e| match e.kind {
            FileKind::ApWorld | FileKind::Template => true,
            FileKind::Patch => match (&wanted_slot, &e.slot_name) {
                (Some(w), Some(s)) => fold(s) == *w,
                _ => true,
            },
        })
        .collect()
}

/// Fetches the host's current pack, downloads any missing hashes into `store`, and deploys into `ap_root`.
pub fn join_and_sync(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    ap_root: &Path,
    store: &Store,
    slot_name: Option<&str>,
) -> Result<SyncSummary> {
    let pack = peer::fetch_pack(code, direct)?;
    apply_fetched_pack(code, direct, &pack, ap_root, store, slot_name)
}

pub fn apply_fetched_pack(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    pack: &Pack,
    ap_root: &Path,
    store: &Store,
    slot_name: Option<&str>,
) -> Result<SyncSummary> {
    let selected = select_entries(pack, slot_name);
    let mut missing: Vec<(String, u64)> = vec![];
    for e in &selected {
        if !store.has(&e.hash, e.size) && !missing.iter().any(|(h, _)| h == &e.hash) {
            missing.push((e.hash.clone(), e.size));
        }
    }
    let downloaded_files = missing.len();
    let downloaded_bytes: u64 = missing.iter().map(|(_, s)| *s).sum();

    if !missing.is_empty() {
        peer::fetch_files(code, direct, store, &missing)?;
    }
    store.set_pack(pack)?;

    let target = Target::new(ap_root.to_path_buf());
    let deploy = target.apply(pack, &selected, store)?;

    crate::say(
        "synced",
        &format!(
            "Synced '{}' (epoch {}) -> {} placed, {} unchanged. Connect your client to: {}",
            pack.name, pack.room.epoch, deploy.placed, deploy.unchanged, pack.room.server_address
        ),
        serde_json::json!({
            "pack": pack.name,
            "epoch": pack.room.epoch,
            "server": pack.room.server_address,
        }),
    );

    Ok(SyncSummary {
        pack_name: pack.name.clone(),
        server_address: pack.room.server_address.clone(),
        epoch: pack.room.epoch,
        downloaded_files,
        downloaded_bytes,
        deploy,
    })
}

/// Polls the host periodically and automatically re-syncs whenever the host publishes new
/// files (initial world generation, updated `.apworld`s/patches, or `/cog-swap` epoch bumps).
pub fn watch(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    ap_root: &Path,
    store: &Store,
    slot_name: Option<&str>,
    interval: Duration,
    stop: &AtomicBool,
) -> Result<()> {
    watch_with_callback(
        code,
        direct,
        ap_root,
        store,
        slot_name,
        interval,
        stop,
        |_| {},
    )
}

/// Same as [`watch`], invoking `on_synced` whenever a new pack revision is applied.
#[allow(clippy::too_many_arguments)]
pub fn watch_with_callback<F: FnMut(&Pack)>(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    ap_root: &Path,
    store: &Store,
    slot_name: Option<&str>,
    interval: Duration,
    stop: &AtomicBool,
    mut on_synced: F,
) -> Result<()> {
    let mut last_fp = store.pack().ok().flatten().map(|p| pack_fingerprint(&p));

    while !stop.load(Ordering::Relaxed) {
        match peer::fetch_pack(code, direct) {
            Ok(pack) => {
                let fp = pack_fingerprint(&pack);
                if last_fp.as_deref() != Some(fp.as_str()) {
                    crate::say(
                        "epoch_changed",
                        &format!(
                            "Host updated session (epoch {}) — auto-syncing...",
                            pack.room.epoch
                        ),
                        serde_json::json!({"epoch": pack.room.epoch}),
                    );
                    if let Err(e) =
                        apply_fetched_pack(code, direct, &pack, ap_root, store, slot_name)
                    {
                        crate::say(
                            "sync_error",
                            &format!("Auto-sync failed: {e}"),
                            serde_json::json!({"error": e.message}),
                        );
                    } else {
                        last_fp = Some(fp);
                        on_synced(&pack);
                    }
                }
            }
            Err(e) => {
                crate::say(
                    "watch_wait",
                    &format!("Waiting for host ({})...", e.message),
                    serde_json::json!({}),
                );
            }
        }
        let steps = (interval.as_millis() / 200).max(1);
        for _ in 0..steps {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Ok(())
}

fn pack_fingerprint(pack: &Pack) -> String {
    let bytes = serde_json::to_vec(pack).unwrap_or_default();
    blake3::hash(&bytes).to_hex().to_string()
}
