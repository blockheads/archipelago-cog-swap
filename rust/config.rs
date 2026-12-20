//! User configuration persisted in config dir (`ACS_CONFIG_DIR` overrides for portable/test use).
use crate::{files, Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, IsTerminal, Write},
    path::PathBuf,
};

pub fn directory() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("ACS_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(p);
    }
    dirs::config_dir()
        .map(|d| d.join("archipelago-cog-swap"))
        .ok_or_else(|| Error::new("setup_required", "No user config folder on this system."))
}

pub fn default_store() -> Result<PathBuf> {
    Ok(directory()?.join("store"))
}

pub fn default_session() -> Result<PathBuf> {
    Ok(directory()?.join("session"))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedRoom {
    pub code: String,
    pub name: String,
    #[serde(default)]
    pub slot: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Settings {
    /// Path to any Archipelago or MultiworldGG root installation / checkout.
    pub ap_root: Option<PathBuf>,
    /// BLAKE3 content-addressed object cache directory.
    pub store: Option<PathBuf>,
    /// Optional explicit Python interpreter for the host cog-swap engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python: Option<PathBuf>,
    /// Optional explicit path to the `engine/` directory containing `acs_engine`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_dir: Option<PathBuf>,
    /// Player's preferred slot name (used to highlight/select their patch file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_name: Option<String>,
    /// Last joined room code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_code: Option<String>,
    /// Server choices are private, like the last room code.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub saved_rooms: Vec<SavedRoom>,
    /// Last used host session folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_dir: Option<PathBuf>,
    /// Max download speed in MB/s (0 or absent = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_limit: Option<f64>,
    /// Disable the one background release check at GUI startup.
    #[serde(default)]
    pub skip_update_check: bool,
}

impl Settings {
    pub fn remember_room(&mut self, room: SavedRoom) {
        self.saved_rooms.retain(|r| r.code != room.code);
        self.last_code = Some(room.code.clone());
        self.slot_name = (!room.slot.is_empty()).then(|| room.slot.clone());
        self.saved_rooms.insert(0, room);
    }

    pub fn forget_room(&mut self, code: &str) {
        self.saved_rooms.retain(|r| r.code != code);
        if self.last_code.as_deref() == Some(code) {
            self.last_code = None;
            self.slot_name = None;
        }
    }

    pub fn speed_limit_bytes(&self) -> u64 {
        self.speed_limit
            .filter(|mb| mb.is_finite() && *mb > 0.0)
            .map_or(0, |mb| (mb * 1_000_000.0) as u64)
    }

    pub fn load() -> Result<Self> {
        let raw: serde_json::Value =
            files::read_json(&directory()?.join("settings.json")).unwrap_or_default();
        Ok(Self::from_settings(raw))
    }

    fn from_settings(raw: serde_json::Value) -> Self {
        let legacy = raw.get("skip_update_check").is_none();
        let mut settings: Self = serde_json::from_value(raw).unwrap_or_default();
        // Old GUIs persisted the automatically discovered engine next to the
        // executable. Keeping that default would pin updates to the old engine.
        if legacy
            && settings.engine_dir.as_deref().is_some_and(|path| {
                path.ends_with("engine")
                    && (!path.is_dir()
                        || path
                            .with_file_name(format!("acs{}", std::env::consts::EXE_SUFFIX))
                            .is_file())
            })
        {
            settings.engine_dir = None;
        }
        settings
    }

    pub fn save(&self) -> Result<()> {
        files::write_json(&directory()?.join("settings.json"), self)
    }

    pub fn resolved_store(&self) -> Result<PathBuf> {
        match &self.store {
            Some(p) => Ok(p.clone()),
            None => default_store(),
        }
    }
}

pub fn require(value: &Option<PathBuf>, what: &str) -> Result<PathBuf> {
    value.clone().ok_or_else(|| {
        Error::new(
            "setup_required",
            format!("No {what} configured yet: run `acs setup`."),
        )
    })
}

pub fn ask(question: &str, default: Option<&str>, interactive: bool) -> Result<String> {
    if !interactive || !io::stdin().is_terminal() {
        return Err(Error::new(
            "setup_required",
            format!("{question} Pass it as an argument."),
        ));
    }
    match default {
        Some(d) => eprint!("{question} [Enter: {d}] "),
        None => eprint!("{question} "),
    }
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let line = line.trim().trim_matches('"').to_owned();
    Ok(if line.is_empty() {
        default.unwrap_or_default().to_owned()
    } else {
        line
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_each_rooms_player_and_can_forget_one() {
        let mut settings = Settings::default();
        for (code, slot) in [("one", "A"), ("two", "B"), ("one", "C")] {
            settings.remember_room(SavedRoom {
                code: code.into(),
                name: format!("Room {code}"),
                slot: slot.into(),
            });
        }
        let mut settings = Settings::from_settings(serde_json::to_value(&settings).unwrap());
        assert_eq!(settings.saved_rooms.len(), 2);
        assert_eq!(settings.saved_rooms[0].slot, "C");
        assert_eq!(settings.saved_rooms[1].slot, "B");
        settings.forget_room("one");
        assert!(settings.last_code.is_none() && settings.slot_name.is_none());
        assert_eq!(settings.saved_rooms[0].code, "two");
    }

    #[test]
    fn migrates_old_bundled_engine_but_keeps_explicit_overrides() {
        let folder = tempfile::tempdir().unwrap();
        let engine = folder.path().join("engine");
        let old = serde_json::json!({"engine_dir": engine, "slot_name": "Alice"});
        assert!(Settings::from_settings(old.clone()).engine_dir.is_none());
        std::fs::create_dir(&engine).unwrap();
        assert_eq!(
            Settings::from_settings(old.clone()).engine_dir.as_ref(),
            Some(&engine)
        );
        let exe = folder
            .path()
            .join(format!("acs{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(exe, b"old host").unwrap();
        let migrated = Settings::from_settings(old);
        assert_eq!(migrated.slot_name.as_deref(), Some("Alice"));
        assert!(migrated.engine_dir.is_none());
        assert!(!migrated.skip_update_check);
        let manual = serde_json::json!({"engine_dir": engine, "skip_update_check": true});
        let configured = Settings::from_settings(manual);
        assert_eq!(configured.engine_dir, Some(engine));
        assert!(configured.skip_update_check);
    }
}
