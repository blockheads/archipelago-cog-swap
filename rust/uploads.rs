//! Authenticated friends can stage game dependencies. Only the host can
//! promote them into an AP install, where .apworld files execute Python.
use crate::{files, Error, Result};
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Yaml,
    World,
    Data,
}

impl Kind {
    pub(crate) fn limit(self) -> u64 {
        match self {
            Self::Yaml => 512 << 10,
            Self::World => 128 << 20,
            Self::Data => 16 << 20,
        }
    }

    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Yaml => "upload_yaml",
            Self::World => "upload_world",
            Self::Data => "upload_extra",
        }
    }
}

pub(crate) fn classify(rel: &str) -> Result<Kind> {
    files::relative(rel)?;
    let lower = rel.to_ascii_lowercase();
    let first = lower.split('/').next().unwrap_or_default();
    let ext = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if rel.split('/').any(|s| s.starts_with('.') || s.trim() != s) {
        return Err(Error::new(
            "invalid_path",
            "Hidden or padded paths cannot be uploaded.",
        ));
    }
    match ext {
        "yaml" | "yml" if first == lower => Ok(Kind::Yaml),
        "apworld" if first == lower && lower != "acs_swap.apworld" => Ok(Kind::World),
        "json" | "txt" | "csv" | "xml" if first != lower && !matches!(first,
            "lib" | "data" | "share" | "worlds" | "custom_worlds" | "players" | "logs" |
            "output" | "backups" | "saves" | "acs_templates" | "acs_patches" | "cache" |
            "engine" | "apmw" | "rule_builder" | "venv" | "scripts") => Ok(Kind::Data),
        _ => Err(Error::new("blocked_file", format!(
            "Cannot send {rel}. Choose a player YAML, an .apworld or JSON, TXT, CSV or XML in a game-specific folder."
        ))),
    }
}

/// Require a real Python package. This is structural validation, not a
/// substitute for checking that the author and sender are trusted.
fn validate_world(bytes: &[u8]) -> Result<()> {
    let invalid = || {
        Error::new(
            "invalid_apworld",
            "Expected an APWorld ZIP with a Python package.",
        )
    };
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| invalid())?;
    if zip.len() > 20000 {
        return Err(invalid());
    }
    let mut package = false;
    let mut size = 0u64;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(|_| invalid())?;
        size = size.saturating_add(entry.size());
        if entry.is_symlink() || size > 512 << 20 {
            return Err(invalid());
        }
        let name = entry.name().map_err(|_| invalid())?;
        files::relative(name.trim_end_matches('/'))?;
        if let Some((_, "__init__.py" | "__init__.pyc")) = name.split_once('/') {
            package = true;
        }
    }
    if package {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn validate(kind: Kind, rel: &str, body: &[u8]) -> Result<()> {
    if body.is_empty() || body.len() as u64 > kind.limit() {
        return Err(Error::new(
            "invalid_size",
            format!("Invalid file size for {rel}."),
        ));
    }
    if kind == Kind::World {
        return validate_world(body);
    }
    let text = std::str::from_utf8(body)
        .map_err(|_| Error::new("invalid_file", "Expected UTF-8 text."))?;
    if text.contains('\0') || (kind == Kind::Yaml && !text.contains(':')) {
        return Err(Error::new(
            "invalid_file",
            format!("Invalid text in {rel}."),
        ));
    }
    if rel.to_ascii_lowercase().ends_with(".json") {
        serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))?;
    }
    Ok(())
}

fn inbox(players: &Path) -> Result<PathBuf> {
    Ok(players
        .parent()
        .ok_or_else(|| Error::new("invalid_path", "Missing session folder."))?
        .join(".acs-inbox"))
}

pub(crate) fn receive(players: &Path, rel: &str, body: &[u8]) -> Result<(PathBuf, bool)> {
    let kind = classify(rel)?;
    validate(kind, rel, body)?;
    if kind == Kind::Yaml {
        let dest = files::checked_join(players, rel)?;
        if dest.is_file() {
            let previous = fs::read_to_string(&dest)?;
            let name = |text| crate::host::parse_yaml_summary(text, rel).0;
            if name(&previous) != name(std::str::from_utf8(body).unwrap()) {
                return Err(Error::new(
                    "name_conflict",
                    format!("{rel} belongs to another player. Rename the file."),
                ));
            }
            files::write_atomic(&dest, body)?;
            Ok((dest, false))
        } else {
            let kept = files::write_new(&dest, body)?;
            Ok((dest, kept))
        }
    } else {
        let dest = files::checked_join(&inbox(players)?, rel)?;
        let kept = files::write_new(&dest, body)?;
        Ok((dest, kept))
    }
}

pub fn pending(players: &Path) -> Result<Vec<String>> {
    Ok(files::walk(&inbox(players)?)?
        .into_keys()
        .filter(|r| matches!(classify(r), Ok(Kind::World | Kind::Data)))
        .collect())
}

/// Reviewing a dependency is always a local host action. A different installed
/// file of the same name must be resolved manually, never silently overwritten.
pub fn review(players: &Path, ap_root: &Path, rel: &str, accept: bool) -> Result<()> {
    let kind = classify(rel)?;
    let target = match kind {
        Kind::World => format!("custom_worlds/{rel}"),
        Kind::Data => rel.to_owned(),
        Kind::Yaml => return Err(Error::new("invalid_file", "YAMLs are managed in Players.")),
    };
    let source = files::checked_join(&inbox(players)?, rel)?;
    if accept {
        let dest = files::checked_join(ap_root, &target)?;
        let bytes = fs::read(&source)?;
        validate(kind, rel, &bytes)?;
        files::write_new(&dest, &bytes)?;
    }
    fs::remove_file(source)?;
    Ok(())
}

/// Data paths are relative to AP, so a world finds its resources in the
/// same game-specific directory on both machines.
pub fn data_path(root: &Path, file: &Path) -> Result<String> {
    let path = file.canonicalize()?;
    let rel = path
        .strip_prefix(root.canonicalize()?)
        .map_err(|_| {
            Error::new(
                "invalid_path",
                "Select game data inside your AP folder, or specify --path with push-file.",
            )
        })?
        .iter()
        .map(|c| c.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if classify(&rel)? != Kind::Data {
        return Err(Error::new(
            "invalid_path",
            "Choose a data file in a game-specific folder.",
        ));
    }
    Ok(rel)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn same_filename_cannot_replace_another_players_yaml() {
        let tmp = tempfile::tempdir().unwrap();
        let players = tmp.path().join("Players");
        let first = b"name: Blue Fox\ngame: Civilization VI\n";
        receive(&players, "player.yaml", first).unwrap();
        assert!(receive(&players, "player.yaml", b"name: Steel\ngame: Factorio\n").is_err());
        assert_eq!(fs::read(players.join("player.yaml")).unwrap(), first);
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_redirect_uploads_or_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let players = tmp.path().join("Players");
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let root = tmp.path().join("Archipelago");
        fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("maps")).unwrap();
        receive(&players, "maps/sample.json", b"{}").unwrap();
        assert!(review(&players, &root, "maps/sample.json", true).is_err());
        std::os::unix::fs::symlink(&outside, inbox(&players).unwrap().join("other")).unwrap();
        assert!(receive(&players, "other/sample.json", b"{}").is_err());
        assert!(!outside.join("sample.json").exists());
    }
}
