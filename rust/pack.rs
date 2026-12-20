//! Archipelago session pack manifest: custom `.apworld`s, generated per-slot patch files,
//! optional YAML templates, and live room metadata (server address, epoch, active players).
use crate::{files, Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const SCHEMA: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerSummary {
    pub slot: u32,
    pub name: String,
    pub game: String,
    pub checks_done: u32,
    pub checks_total: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomInfo {
    /// Address players connect their Archipelago game clients to (e.g. `my-host.com:38281`).
    pub server_address: String,
    pub has_password: bool,
    /// When true, the host tunnels Archipelago MultiServer traffic over iroh (zero port forwarding;
    /// clients connect locally to `127.0.0.1:<port>` opened by `acs`).
    #[serde(default)]
    pub tunnel_enabled: bool,
    /// Monotonically incremented on every `/cog-swap` so clients detect and auto-sync changes.
    pub epoch: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_name: Option<String>,
    #[serde(default)]
    pub active_players: Vec<PlayerSummary>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    /// Deployed into `<ap_root>/custom_worlds/<name>.apworld`.
    ApWorld,
    /// Portable, approved game-specific resources from a Dedicated archive.
    GameData,
    /// Generated per-slot patch/container file deployed into `<ap_root>/acs_patches/...`.
    Patch,
    /// Optional YAML template synced into `<ap_root>/acs_templates/...`.
    Template,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative target path under `<ap_root>` (e.g. `custom_worlds/foo.apworld` or `acs_patches/Alice/AP_...`).
    pub path: String,
    pub size: u64,
    pub hash: String,
    pub kind: FileKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pack {
    pub schema: u32,
    pub name: String,
    /// Host's iroh EndpointId.
    pub host: String,
    pub room: RoomInfo,
    pub files: Vec<Entry>,
}

/// Keep in sync with the engine's player_file_candidate. A patch entry is
/// always data for one slot, never an arbitrary file from the generator.
pub fn player_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    if lower.split('/').any(|part| part.starts_with('.'))
        || lower.split(['/', '_', '.', ' ', '-']).any(|s| {
            matches!(
                s,
                "spoiler" | "spoilers" | "log" | "logs" | "multidata" | "datapackage"
            )
        })
    {
        return false;
    }
    let name = lower.rsplit('/').next().unwrap_or_default();
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if matches!(
        stem,
        "host" | "application" | "archipelago" | "session_meta" | "requirements"
    ) {
        return false;
    }
    match ext {
        "zip" | "txt" | "json" | "yaml" | "yml" | "xml" | "csv" | "dat" => true,
        "apworld" | "apsave" | "apk" | "app" | "apks" | "apng" | "appx" | "aplib"
        | "application" | "appinstaller" | "applescript" | "appimage" | "appxbundle" => false,
        _ => {
            ext.starts_with("ap")
                && ext.len() > 2
                && ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }
    }
}

/// Compatibility for pre-manifest hosts, including AP-<seed>-P<n>-<name> ZIPs.
pub fn filename_slot(path: &str) -> Option<u32> {
    let name = path.rsplit('/').next()?;
    let suffix = if let Some(ap) = name.strip_prefix("AP_") {
        ap.split_once("_P")?.1
    } else if let Some(ap) = name.strip_prefix("AP-") {
        ap.split_once("-P")?.1
    } else {
        name.strip_prefix('P')?
    };
    suffix
        .split(['_', '-', '.'])
        .next()?
        .parse()
        .ok()
        .filter(|n| *n > 0)
}

pub fn encode(pack: &Pack) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
    gz.write_all(&serde_json::to_vec(pack)?)?;
    Ok(gz.finish()?)
}

pub fn decode(bytes: &[u8]) -> Result<Pack> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        use std::io::Read;
        let mut json = vec![];
        flate2::read::GzDecoder::new(bytes)
            .take(64 << 20)
            .read_to_end(&mut json)?;
        return Ok(serde_json::from_slice(&json)?);
    }
    Ok(serde_json::from_slice(bytes)?)
}

impl RoomInfo {
    pub(crate) fn same_slots(&self, players: &[PlayerSummary]) -> bool {
        self.active_players.len() == players.len()
            && self
                .active_players
                .iter()
                .zip(players)
                .all(|(a, b)| a.slot == b.slot && a.name == b.name && a.game == b.game)
    }
}

impl Pack {
    /// An autosave can change the check counters without changing what to install.
    pub(crate) fn same_deployment(&self, other: &Pack) -> bool {
        if self.schema != other.schema
            || self.name != other.name
            || self.host != other.host
            || self.files != other.files
            || !self.room.same_slots(&other.room.active_players)
        {
            return false;
        }
        let mut room = self.room.clone();
        room.active_players.clone_from(&other.room.active_players);
        room == other.room
    }

    /// Strictly validates every entry so a host pack can only write whitelisted Archipelago paths.
    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(Error::new("invalid_pack", m));
        if self.schema != SCHEMA {
            return bad(format!(
                "This pack uses unsupported schema {} (expected {SCHEMA}).",
                self.schema
            ));
        }
        let mut seen = BTreeSet::new();
        for e in &self.files {
            files::relative(&e.path)?;
            if e.hash.len() != 64 || !e.hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return bad(format!("Invalid BLAKE3 hash for {}.", e.path));
            }
            let folded = files::fold(&e.path);
            if !seen.insert(folded.clone()) {
                return bad(format!("{} is listed twice.", e.path));
            }
            // Reject executables and anything outside whitelisted Archipelago sync roots.
            let forbidden_ext = [
                ".exe", ".dll", ".so", ".dylib", ".bat", ".cmd", ".ps1", ".sh",
            ];
            if forbidden_ext.iter().any(|ext| folded.ends_with(ext)) {
                return bad(format!("Executable file not allowed in pack: {}", e.path));
            }
            match e.kind {
                FileKind::ApWorld => {
                    if !folded.starts_with("custom_worlds/") || !folded.ends_with(".apworld") {
                        return bad(format!(
                            "ApWorld entry must live in custom_worlds/*.apworld: {}",
                            e.path
                        ));
                    }
                    // No nested subdirectories inside custom_worlds for single .apworld files.
                    if e.path.matches('/').count() != 1 {
                        return bad(format!(
                            "ApWorld must be directly under custom_worlds/: {}",
                            e.path
                        ));
                    }
                }
                FileKind::GameData => {
                    if !matches!(
                        crate::uploads::classify(&e.path),
                        Ok(crate::uploads::Kind::Data)
                    ) {
                        return bad(format!("Invalid game data path {}", e.path));
                    }
                }
                FileKind::Patch => {
                    if !e.path.strip_prefix("acs_patches/").is_some_and(player_file) {
                        return bad(format!(
                            "Invalid player file under acs_patches/: {}",
                            e.path
                        ));
                    }
                }
                FileKind::Template => {
                    if !folded.starts_with("acs_templates/")
                        || !(folded.ends_with(".yaml") || folded.ends_with(".yml"))
                    {
                        return bad(format!(
                            "Template entry must live under acs_templates/*.yaml: {}",
                            e.path
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|e| e.size).sum()
    }
}

/// A player name as Archipelago writes it into output filenames (`AP_<seed>_P<n>_<name>.<ext>`):
/// characters invalid in filenames dropped, spaces turned into `_`; case-folded for comparison.
/// "John Mon" and the `John_Mon` in `AP_..._P1_John_Mon.appxd` give the same key.
pub fn slot_file_key(name: &str) -> String {
    let safe: String = name
        .trim()
        .chars()
        .filter(|c| !"<>:\"/\\|?*".contains(*c))
        .map(|c| if c == ' ' { '_' } else { c })
        .collect();
    crate::files::fold(&safe)
}

/// Legacy packs without a roster may use the entire filename suffix as a
/// slot label. Only strip known world/version suffixes, never "Bob_2" for "Bob".
pub fn patch_is_for_slot(entry_slot: &str, wanted: &str) -> bool {
    let (have, want) = (slot_file_key(entry_slot), slot_file_key(wanted));
    if want.is_empty() {
        return false;
    }
    have == want
        || have
            .strip_prefix(&format!("{want}_shar_"))
            .is_some_and(|version| {
                version.contains('.') && version.split('.').all(|n| n.parse::<u32>().is_ok())
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_pack() -> Pack {
        Pack {
            schema: SCHEMA,
            name: "Friday Multiworld".into(),
            host: "hostid".into(),
            room: RoomInfo {
                server_address: "example.com:38281".into(),
                has_password: false,
                tunnel_enabled: false,
                epoch: 1,
                seed_name: Some("123456".into()),
                active_players: vec![],
            },
            files: vec![
                Entry {
                    path: "custom_worlds/hollow_knight.apworld".into(),
                    size: 100,
                    hash: "a".repeat(64),
                    kind: FileKind::ApWorld,
                    slot_name: None,
                },
                Entry {
                    path: "acs_patches/Alice/AP_123_P1.apz3".into(),
                    size: 50,
                    hash: "b".repeat(64),
                    kind: FileKind::Patch,
                    slot_name: Some("Alice".into()),
                },
            ],
        }
    }

    #[test]
    fn validates_and_roundtrips_gzip() {
        let p = valid_pack();
        p.validate().unwrap();
        let bytes = encode(&p).unwrap();
        let decoded = decode(&bytes).unwrap();
        assert_eq!(p, decoded);
    }

    #[test]
    fn rejects_non_whitelisted_paths_and_executables() {
        let mut p = valid_pack();
        p.files[0].path = "custom_worlds/evil.exe".into();
        assert!(p.validate().is_err());

        let mut p2 = valid_pack();
        p2.files[0].path = "../escape.apworld".into();
        assert!(p2.validate().is_err());
    }
}
