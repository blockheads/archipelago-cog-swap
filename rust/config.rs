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
    /// Last used host session folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_dir: Option<PathBuf>,
    /// Max download speed in MB/s (0 or absent = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_limit: Option<f64>,
}

impl Settings {
    pub fn speed_limit_bytes(&self) -> u64 {
        self.speed_limit
            .filter(|mb| mb.is_finite() && *mb > 0.0)
            .map_or(0, |mb| (mb * 1_000_000.0) as u64)
    }

    pub fn load() -> Result<Self> {
        Ok(files::read_json(&directory()?.join("settings.json")).unwrap_or_default())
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
