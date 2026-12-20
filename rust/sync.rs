//! Client-side sync workflow: check what differs, auto-fetch missing files, deploy reversibly,
//! and optionally watch for `/cog-swap` epoch bumps.
use crate::{
    deploy::{DeployReport, Target},
    files::fold,
    pack::{patch_is_for_slot, Entry, FileKind, Pack},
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

/// Before a slot is selected only shared worlds and templates are deployed.
/// A legacy host may have published sanitized names or unlabelled ZIPs.
pub fn select_entries<'a>(pack: &'a Pack, slot_name: Option<&str>) -> Vec<&'a Entry> {
    let wanted = slot_name.map(str::trim).filter(|s| !s.is_empty()).map(fold);
    let roster = &pack.room.active_players;
    let canonical = wanted.as_ref().and_then(|w| {
        let mut matches = roster.iter().filter(|p| fold(&p.name) == *w);
        let first = matches.next()?;
        if matches.next().is_some() {
            // A case-sensitive room may have both Alice and ALICE.
            roster
                .iter()
                .find(|p| Some(p.name.as_str()) == slot_name.map(str::trim))
        } else {
            Some(first)
        }
    });
    pack.files
        .iter()
        .filter(|e| {
            if e.kind != FileKind::Patch {
                return true;
            }
            let Some(wanted) = &wanted else {
                return false;
            };
            if !roster.is_empty() {
                let Some(player) = canonical else {
                    return false;
                };
                if let Some(id) = crate::pack::filename_slot(&e.path) {
                    return player.slot == id;
                }
                return e.slot_name.as_deref() == Some(player.name.as_str());
            }
            e.slot_name
                .as_deref()
                .is_some_and(|name| patch_is_for_slot(name, wanted))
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
        |_, _| {},
    )
}

/// Same as [`watch`]. The callback flag is true for progress-only refreshes.
#[allow(clippy::too_many_arguments)]
pub fn watch_with_callback<F: FnMut(&Pack, bool)>(
    code: &RoomCode,
    direct: Option<SocketAddr>,
    ap_root: &Path,
    store: &Store,
    slot_name: Option<&str>,
    interval: Duration,
    stop: &AtomicBool,
    mut on_synced: F,
) -> Result<()> {
    let mut last = store.pack().ok().flatten();

    while !stop.load(Ordering::Relaxed) {
        match peer::fetch_pack(code, direct) {
            // The user can stop watching or switch rooms during a network request.
            _ if stop.load(Ordering::Relaxed) => break,
            Ok(pack) => {
                if last.as_ref() != Some(&pack) {
                    let progress_only = last.as_ref().is_some_and(|old| old.same_deployment(&pack));
                    let result = if progress_only {
                        store.set_pack(&pack)
                    } else {
                        crate::say(
                            "epoch_changed",
                            &format!(
                                "Host updated session (epoch {}) — auto-syncing...",
                                pack.room.epoch
                            ),
                            serde_json::json!({"epoch": pack.room.epoch}),
                        );
                        apply_fetched_pack(code, direct, &pack, ap_root, store, slot_name)
                            .map(|_| ())
                    };
                    if let Err(e) = result {
                        crate::say(
                            "sync_error",
                            &format!("Auto-sync failed: {e}"),
                            serde_json::json!({"error": e.message}),
                        );
                    } else {
                        on_synced(&pack, progress_only);
                        last = Some(pack);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{slot_file_key, RoomInfo, SCHEMA};

    #[test]
    fn patch_for_player_with_space_in_name_is_selected() {
        let entry = |path: &str, slot: Option<&str>, kind| Entry {
            path: path.into(),
            size: 1,
            hash: "0".repeat(64),
            kind,
            slot_name: slot.map(str::to_owned),
        };
        let pack = Pack {
            schema: SCHEMA,
            name: "t".into(),
            host: "h".into(),
            room: RoomInfo::default(),
            files: vec![
                entry("custom_worlds/x.apworld", None, FileKind::ApWorld),
                entry(
                    "acs_patches/AP_636_P1_John_Mon.appxd",
                    Some("John_Mon"),
                    FileKind::Patch,
                ),
                entry(
                    "acs_patches/AP_636_P2_Bob.apmc",
                    Some("Bob"),
                    FileKind::Patch,
                ),
                entry(
                    "acs_patches/AP_636_P3_bighass_SHAR_0.6.8.apshar",
                    Some("bighass_SHAR_0.6.8"),
                    FileKind::Patch,
                ),
            ],
        };
        let picked: Vec<&str> = select_entries(&pack, Some("John Mon"))
            .iter()
            .map(|e| e.path.as_str())
            .collect();
        assert_eq!(
            picked,
            [
                "custom_worlds/x.apworld",
                "acs_patches/AP_636_P1_John_Mon.appxd"
            ]
        );
        assert_eq!(slot_file_key("Who? Me"), slot_file_key("Who_Me"));
        // A world-specific suffix after the player name still matches that player only.
        let picked: Vec<&str> = select_entries(&pack, Some("bighass"))
            .iter()
            .filter(|e| e.kind == FileKind::Patch)
            .map(|e| e.path.as_str())
            .collect();
        assert_eq!(picked, ["acs_patches/AP_636_P3_bighass_SHAR_0.6.8.apshar"]);
        assert!(!patch_is_for_slot("bighass_SHAR_0.6.8", "big"));
        assert!(!patch_is_for_slot("Bob_2", "Bob"));
        assert!(!patch_is_for_slot("John_Mon", "John"));
    }
}
