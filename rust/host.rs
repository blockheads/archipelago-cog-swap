//! Host session management: Players/ roster, `.apworld`/patch pack building, and `/cog-swap` orchestration.
use crate::{
    ap_env::ApEnv,
    engine::{CogSwapReport, EngineRunner, GenerateResult},
    files, hash,
    pack::{Entry, FileKind, Pack, PlayerSummary, RoomInfo, SCHEMA},
    peer::{self, Published, RoomCode},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StagedYaml {
    pub file: String,
    pub path: PathBuf,
    pub name: String,
    pub game: String,
}

#[derive(Clone, Debug)]
pub struct HostSession {
    pub dir: PathBuf,
}

impl HostSession {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let root = files::root(dir)?;
        fs::create_dir_all(root.join("Players"))?;
        fs::create_dir_all(root.join("patches"))?;
        fs::create_dir_all(root.join("cache"))?;
        Ok(Self { dir: root })
    }

    pub fn players_dir(&self) -> PathBuf {
        self.dir.join("Players")
    }

    pub fn removed_dir(&self) -> PathBuf {
        self.players_dir().join("_removed")
    }

    pub fn patches_dir(&self) -> PathBuf {
        self.dir.join("patches")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.dir.join("cache")
    }

    pub fn multidata_path(&self) -> PathBuf {
        self.dir.join("current.archipelago")
    }

    pub fn save_path(&self) -> PathBuf {
        self.dir.join("current.apsave")
    }

    pub fn meta_path(&self) -> PathBuf {
        self.dir.join("session_meta.json")
    }

    pub fn key(&self) -> Result<iroh::SecretKey> {
        peer::secret(&self.dir.join("key"))
    }

    pub fn token(&self) -> Result<String> {
        peer::room_token(&self.dir.join("token"))
    }

    pub fn room_code(&self) -> Result<String> {
        let id = self.key()?.public().to_string();
        let tok = self.token()?;
        Ok(RoomCode::format(&id, Some(&tok)))
    }

    pub fn current_epoch(&self) -> u32 {
        #[derive(Deserialize)]
        struct Meta {
            epoch: Option<u32>,
        }
        files::read_json::<Meta>(&self.meta_path())
            .ok()
            .and_then(|m| m.epoch)
            .unwrap_or(1)
    }

    /// Lists all staged `.yaml`/`.yml` files in `Players/` with parsed player name & game.
    pub fn list_staged_yamls(&self) -> Result<Vec<StagedYaml>> {
        list_yamls_in(&self.players_dir())
    }

    /// Moves a player's YAML out of `Players/` into `Players/_removed/` (non-destructive).
    pub fn remove_player(&self, query: &str) -> Result<Vec<String>> {
        let q = files::fold(query.trim());
        if q.is_empty() {
            return Err(Error::new(
                "invalid_player",
                "Provide a player name or YAML filename.",
            ));
        }
        let staged = self.list_staged_yamls()?;
        let matches: Vec<StagedYaml> = staged
            .into_iter()
            .filter(|s| files::fold(&s.name) == q || files::fold(&s.file) == q)
            .collect();
        if matches.is_empty() {
            return Err(Error::new(
                "player_not_found",
                format!("No staged YAML matching '{query}' in Players/."),
            ));
        }
        fs::create_dir_all(self.removed_dir())?;
        let mut removed = vec![];
        for m in matches {
            let dst = self.removed_dir().join(&m.file);
            if fs::rename(&m.path, &dst).is_err() {
                fs::copy(&m.path, &dst)?;
                fs::remove_file(&m.path)?;
            }
            removed.push(format!("{} ({})", m.name, m.file));
        }
        Ok(removed)
    }

    /// Lists YAMLs previously moved into `Players/_removed/` so the host can Undo removal.
    pub fn list_removed_yamls(&self) -> Result<Vec<StagedYaml>> {
        list_yamls_in(&self.removed_dir())
    }

    /// Moves a YAML back from `Players/_removed/` into `Players/`.
    pub fn restore_player(&self, query: &str) -> Result<Vec<String>> {
        let q = files::fold(query.trim());
        let matches: Vec<StagedYaml> = self
            .list_removed_yamls()?
            .into_iter()
            .filter(|s| files::fold(&s.name) == q || files::fold(&s.file) == q)
            .collect();
        if matches.is_empty() {
            return Err(Error::new(
                "player_not_found",
                format!("No removed YAML matching '{query}'."),
            ));
        }
        fs::create_dir_all(self.players_dir())?;
        let mut restored = vec![];
        for m in matches {
            let dst = self.players_dir().join(&m.file);
            if fs::rename(&m.path, &dst).is_err() {
                fs::copy(&m.path, &dst)?;
                fs::remove_file(&m.path)?;
            }
            restored.push(format!("{} ({})", m.name, m.file));
        }
        Ok(restored)
    }

    /// Copies a local YAML file into `Players/` (used by Host drag-and-drop / Add YAML button).
    pub fn add_yaml_file(&self, src: &Path) -> Result<String> {
        let fname = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| Error::new("invalid_path", "Invalid YAML file path."))?;
        files::safe_filename(&fname)?;
        let low = files::fold(&fname);
        if !(low.ends_with(".yaml") || low.ends_with(".yml")) {
            return Err(Error::new(
                "invalid_yaml",
                "Only .yaml / .yml files can be added.",
            ));
        }
        let bytes = fs::read(src)?;
        let dst = self.players_dir().join(&fname);
        files::write_atomic(&dst, &bytes)?;
        Ok(fname)
    }

    /// Builds a `Published` pack snapshot from `<ap_root>/custom_worlds/*.apworld`,
    /// `<session>/patches/*`, and optional `<ap_root>/acs_templates/*.yaml`.
    #[allow(clippy::too_many_arguments)]
    pub fn build_published(
        &self,
        ap_env: &ApEnv,
        engine: Option<&EngineRunner>,
        pack_name: &str,
        server_address: &str,
        has_password: bool,
        tunnel_enabled: bool,
        include_templates: bool,
    ) -> Result<Published> {
        let host_id = self.key()?.public().to_string();
        let mut cache = hash::Cache::open(&self.cache_dir().join("hashes.json"));
        let mut entries: Vec<Entry> = vec![];
        let mut file_map: BTreeMap<String, PathBuf> = BTreeMap::new();

        // 1. Custom .apworld files from <ap_root>/custom_worlds/
        if ap_env.custom_worlds.is_dir() {
            let mut worlds: Vec<PathBuf> = fs::read_dir(&ap_env.custom_worlds)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("apworld"))
                })
                .collect();
            worlds.sort();
            let hashes = cache.many(&worlds)?;
            for (path, (size, h)) in worlds.into_iter().zip(hashes) {
                let fname = path.file_name().unwrap().to_string_lossy().into_owned();
                file_map.insert(h.clone(), path);
                entries.push(Entry {
                    path: format!("custom_worlds/{fname}"),
                    size,
                    hash: h,
                    kind: FileKind::ApWorld,
                    slot_name: None,
                });
            }
        }

        // 2. Generated per-slot patch files from <session>/patches/
        let patch_files = files::walk(&self.patches_dir())?;
        if !patch_files.is_empty() {
            let rels: Vec<String> = patch_files.keys().cloned().collect();
            let paths: Vec<PathBuf> = patch_files.values().cloned().collect();
            let hashes = cache.many(&paths)?;
            for ((rel, path), (size, h)) in rels.into_iter().zip(paths).zip(hashes) {
                let slot_name = infer_slot_from_patch_path(&rel);
                file_map.insert(h.clone(), path);
                entries.push(Entry {
                    path: format!("acs_patches/{rel}"),
                    size,
                    hash: h,
                    kind: FileKind::Patch,
                    slot_name,
                });
            }
        }

        // 3. Optional YAML templates
        if include_templates && ap_env.templates.is_dir() {
            let tpl_files = files::walk(&ap_env.templates)?;
            let mut rels = vec![];
            let mut paths = vec![];
            for (rel, path) in tpl_files {
                let low = files::fold(&rel);
                if low.ends_with(".yaml") || low.ends_with(".yml") {
                    rels.push(rel);
                    paths.push(path);
                }
            }
            let hashes = cache.many(&paths)?;
            for ((rel, path), (size, h)) in rels.into_iter().zip(paths).zip(hashes) {
                file_map.insert(h.clone(), path);
                entries.push(Entry {
                    path: format!("acs_templates/{rel}"),
                    size,
                    hash: h,
                    kind: FileKind::Template,
                    slot_name: None,
                });
            }
        }

        // 4. Inspect current.archipelago + current.apsave (if present) for live player/check stats.
        let mut seed_name = None;
        let mut active_players: Vec<PlayerSummary> = vec![];
        if self.multidata_path().is_file() {
            if let Some(eng) = engine {
                let save_opt = self.save_path().is_file().then(|| self.save_path());
                if let Ok(info) = eng.inspect(
                    Some(&ap_env.root),
                    &self.multidata_path(),
                    save_opt.as_deref(),
                ) {
                    seed_name = info.seed_name;
                    active_players = info.active_players;
                }
            }
        }

        let pack = Pack {
            schema: SCHEMA,
            name: pack_name.to_owned(),
            host: host_id,
            room: RoomInfo {
                server_address: server_address.to_owned(),
                has_password,
                tunnel_enabled,
                epoch: self.current_epoch(),
                seed_name,
                active_players,
            },
            files: entries,
        };
        pack.validate()?;

        Ok(Published {
            pack,
            files: file_map,
            cache_dir: self.cache_dir(),
        })
    }

    pub fn generate(
        &self,
        ap_env: &ApEnv,
        engine: &EngineRunner,
        seed: Option<u64>,
    ) -> Result<GenerateResult> {
        engine.generate(
            &ap_env.root,
            &self.players_dir(),
            &self.dir,
            &self.meta_path(),
            seed,
        )
    }

    /// Imports a game generated outside acs (`AP_*.zip` or `.archipelago`, plus its `.apsave`)
    /// as this session's current world. The original files are only read. Player YAMLs are
    /// looked up in `Players/`, next to the game file, and in the Archipelago Players folder.
    pub fn import_game(
        &self,
        ap_env: &ApEnv,
        engine: &EngineRunner,
        game: &Path,
        save: Option<&Path>,
    ) -> Result<GenerateResult> {
        let mut yaml_dirs = vec![];
        if let Some(parent) = game.parent() {
            yaml_dirs.push(parent.to_path_buf());
            yaml_dirs.push(parent.join("Players"));
            yaml_dirs.push(parent.join("players"));
        }
        yaml_dirs.push(ap_env.players.clone());
        engine.import_game(
            game,
            save,
            &yaml_dirs,
            &self.players_dir(),
            &self.dir,
            &self.meta_path(),
        )
    }

    pub fn cog_swap(
        &self,
        ap_env: &ApEnv,
        engine: &EngineRunner,
        dry_run: bool,
        seed: Option<u64>,
    ) -> Result<CogSwapReport> {
        let md = self.multidata_path();
        if !md.is_file() {
            return Err(Error::new(
                "missing_multidata",
                format!(
                    "No current.archipelago found in {}. Run `acs generate` (or `acs import <game>`) first.",
                    self.dir.display()
                ),
            ));
        }
        let save = self.save_path().is_file().then(|| self.save_path());
        engine.cog_swap(
            &ap_env.root,
            &md,
            save.as_deref(),
            &self.players_dir(),
            &self.dir,
            &self.meta_path(),
            dry_run,
            seed,
        )
    }
}

fn list_yamls_in(dir: &Path) -> Result<Vec<StagedYaml>> {
    let mut out = vec![];
    if !dir.is_dir() {
        return Ok(out);
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.is_file()
                && p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml")
                })
        })
        .collect();
    entries.sort();

    for path in entries {
        let file = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let text = fs::read_to_string(&path).unwrap_or_default();
        let (name, game) = parse_yaml_summary(&text, &file);
        out.push(StagedYaml {
            file,
            path,
            name,
            game,
        });
    }
    Ok(out)
}

pub fn parse_yaml_summary(text: &str, fallback_file: &str) -> (String, String) {
    let mut name = None;
    let mut game = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Only inspect top-level keys (unindented)
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let val = v
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if k.trim() == "name" && !val.is_empty() && name.is_none() {
                name = Some(val.to_owned());
            } else if k.trim() == "game" && !val.is_empty() && game.is_none() {
                game = Some(val.to_owned());
            }
        }
    }
    let stem = Path::new(fallback_file)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    (
        name.unwrap_or(stem),
        game.unwrap_or_else(|| "(weighted/unspecified)".into()),
    )
}

fn infer_slot_from_patch_path(rel: &str) -> Option<String> {
    // If stored as `<SlotName>/file.ap...`, use the folder name.
    if let Some((dir, _)) = rel.split_once('/') {
        if !dir.is_empty() {
            return Some(dir.to_owned());
        }
    }
    // Otherwise check standard AP naming `AP_<seed>_P<num>_<PlayerName>.<ext>`
    let stem = Path::new(rel).file_stem()?.to_str()?;
    let parts: Vec<&str> = stem.splitn(4, '_').collect();
    if parts.len() == 4 && parts[0] == "AP" && parts[2].starts_with('P') {
        return Some(parts[3].to_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_yamls_remove_and_publish_pack() {
        let tmp = tempfile::tempdir().unwrap();
        let ap_root = tmp.path().join("Archipelago");
        fs::create_dir_all(ap_root.join("custom_worlds")).unwrap();
        fs::write(ap_root.join("custom_worlds/hk.apworld"), b"hk-bytes").unwrap();

        let session = HostSession::open(&tmp.path().join("session")).unwrap();
        fs::write(
            session.players_dir().join("alice.yaml"),
            "name: Alice\ngame: Hollow Knight\n",
        )
        .unwrap();
        fs::write(
            session.players_dir().join("bob.yaml"),
            "name: Bob\ngame: Stardew Valley\n",
        )
        .unwrap();
        fs::write(
            session.patches_dir().join("AP_123_P1_Alice.apz3"),
            b"patch-bytes",
        )
        .unwrap();

        let staged = session.list_staged_yamls().unwrap();
        assert_eq!(staged.len(), 2);
        assert_eq!(staged[0].name, "Alice");
        assert_eq!(staged[0].game, "Hollow Knight");

        let removed = session.remove_player("Bob").unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(session.list_staged_yamls().unwrap().len(), 1);
        assert!(session.removed_dir().join("bob.yaml").is_file());

        let ap_env = ApEnv::from_root(&ap_root, None).unwrap();
        let pub_pack = session
            .build_published(
                &ap_env,
                None,
                "Test Run",
                "127.0.0.1:38281",
                false,
                true,
                false,
            )
            .unwrap();
        assert_eq!(pub_pack.pack.files.len(), 2);
        assert_eq!(pub_pack.pack.files[1].slot_name.as_deref(), Some("Alice"));
    }
}
