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

    /// Follow MultiServer autosaves while this room is being served. Avoid walking
    /// worlds and patches again, and retry if the save was still being written.
    pub fn watch_progress(
        &self,
        ap: &ApEnv,
        engine: Option<&EngineRunner>,
        shared: &std::sync::Arc<peer::SharedState>,
        on_change: impl Fn() + Send + 'static,
    ) {
        let Some(engine) = engine.cloned() else {
            return;
        };
        let session = self.clone();
        let root = ap.root.clone();
        let weak = std::sync::Arc::downgrade(shared);
        std::thread::spawn(move || {
            let save = session.save_path();
            let modified = || fs::metadata(&save).and_then(|m| m.modified()).ok();
            let mut last = None;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(5));
                let Some(shared) = weak.upgrade() else { break };
                let Some(stamp) = modified() else {
                    last = None;
                    continue;
                };
                if last == Some(stamp) {
                    continue;
                }
                let room = shared.current_pack().room;
                if room.active_players.is_empty() || room.epoch != session.current_epoch() {
                    continue;
                }
                let Ok(info) = engine.inspect(Some(&root), &session.multidata_path(), Some(&save))
                else {
                    continue;
                };
                if info.seed_name != room.seed_name
                    || modified() != Some(stamp)
                    || room.epoch != session.current_epoch()
                {
                    continue;
                }
                if let Ok(changed) = shared.update_counts(&room, info.active_players) {
                    last = Some(stamp);
                    if changed {
                        on_change();
                    }
                }
            }
        });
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
                    !p.is_symlink()
                        && p.is_file()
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

        // Resolve by the same AP slot IDs the engine checked during generation.
        // Old engines and file-only hosts may lack this map.
        let mut seed_name = None;
        let mut active_players: Vec<PlayerSummary> = vec![];
        let mut owners = None;
        if let Some(eng) = engine.filter(|_| self.multidata_path().is_file()) {
            let save = self.save_path();
            let info = eng.inspect(
                Some(&ap_env.root),
                &self.multidata_path(),
                save.is_file().then_some(save.as_path()),
            )?;
            seed_name = info.seed_name;
            active_players = info.active_players;
            owners = info.patch_owners;
        }
        let mut patches = vec![];
        let staged = if owners.is_none() {
            self.list_staged_yamls()?
        } else {
            vec![]
        };
        for (rel, path) in files::walk(&self.patches_dir())? {
            if !crate::pack::player_file(&rel) || files::relative(&rel).is_err() {
                continue;
            }
            let name = if let Some(map) = &owners {
                map.get(&rel)
                    .and_then(|id| active_players.iter().find(|p| p.slot == *id))
                    .map(|p| p.name.clone())
            } else {
                legacy_owner(&rel, &path, &active_players, &staged)
            };
            if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
                patches.push((rel, path, name));
            }
        }
        let paths: Vec<_> = patches.iter().map(|(_, p, _)| p.clone()).collect();
        let hashes = cache.many(&paths)?;
        for ((rel, path, name), (size, hash)) in patches.into_iter().zip(hashes) {
            file_map.insert(hash.clone(), path);
            entries.push(Entry {
                path: format!("acs_patches/{rel}"),
                size,
                hash,
                kind: FileKind::Patch,
                slot_name: Some(name),
            });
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
        seed: Option<u128>,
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
            seed,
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

pub(crate) fn yaml_fields(text: &str) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut game = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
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
    (name, game)
}

pub fn parse_yaml_summary(text: &str, fallback_file: &str) -> (String, String) {
    let (name, game) = yaml_fields(text);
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

/// File-only hosts can read APPlayerContainer metadata without Python.
/// Use an explicit slot suffix only for legacy patches without a manifest.
fn legacy_owner(
    rel: &str,
    path: &Path,
    players: &[PlayerSummary],
    staged: &[StagedYaml],
) -> Option<String> {
    use std::io::Read;
    let numeric = crate::pack::filename_slot(rel);
    if let Some(id) = numeric.filter(|_| !players.is_empty()) {
        return players
            .iter()
            .find(|p| p.slot == id)
            .map(|p| p.name.clone());
    }
    let is_mod = rel.to_ascii_lowercase().ends_with(".zip");
    let archive = zip::ZipArchive::new(fs::File::open(path).ok()?);
    if let Ok(mut zip) = archive {
        if let Ok(entry) = zip.by_name("archipelago.json") {
            let manifest: serde_json::Value = serde_json::from_reader(entry.take(65537)).ok()?;
            if let Some(name) = manifest["player_name"].as_str() {
                return Some(name.to_owned());
            }
        }
    } else if is_mod {
        return None;
    }
    if numeric.is_some() {
        let stem = path.file_stem()?.to_str()?;
        if is_mod {
            // AP-<seed>-P<n>-<name>[-DDMonYYYY-hhmmss]_<version>.zip
            let (_, rest) = stem.strip_prefix("AP-")?.split_once("-P")?;
            let (_, label) = rest.split_once('-')?;
            let (label, version) = label.rsplit_once('_')?;
            if !version.split('.').all(|n| n.parse::<u32>().is_ok()) {
                return None;
            }
            let mut parts = label.rsplitn(3, '-');
            if let (Some(time), Some(date), Some(name)) = (parts.next(), parts.next(), parts.next())
            {
                if time.len() == 6
                    && time.bytes().all(|b| b.is_ascii_digit())
                    && date.len() == 9
                    && date.bytes().enumerate().all(|(i, b)| {
                        if (2..5).contains(&i) {
                            b.is_ascii_alphabetic()
                        } else {
                            b.is_ascii_digit()
                        }
                    })
                {
                    return Some(name.to_owned());
                }
            }
            return Some(label.to_owned());
        }
        if let Some(name) = stem.splitn(4, '_').nth(3) {
            return Some(name.to_owned());
        }
    }
    if is_mod {
        return None;
    }
    let (folder, _) = rel.split_once('/')?;
    if path
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .starts_with("ap")
    {
        return Some(folder.to_owned());
    }
    staged
        .iter()
        .find(|p| p.name == folder)
        .map(|p| p.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_only_host_uses_ap_names_without_broadcasting_unowned_files() {
        let tmp = tempfile::tempdir().unwrap();
        let session = HostSession::open(&tmp.path().join("session")).unwrap();
        let patches = session.patches_dir();
        let ap = ApEnv::from_root(tmp.path(), None).unwrap();
        for (name, member) in [
            ("AP-99-P2-Steel_0.6.8.zip", "AP-99-P2-Steel/control.lua"),
            ("AP-99-P4-Sora-20Dec2026-000810_0.6.8.zip", "mod.yml"),
            ("unrelated.zip", "README"),
        ] {
            let mut zip = zip::ZipWriter::new(fs::File::create(patches.join(name)).unwrap());
            zip.start_file(member, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.finish().unwrap();
        }
        fs::write(patches.join("AP_99_P1_Blue_Fox.apcivvi"), b"example").unwrap();
        fs::create_dir(patches.join("misc")).unwrap();
        fs::write(patches.join("misc/unrelated.txt"), b"private").unwrap();
        let pack = session
            .build_published(&ap, None, "room", "127.0.0.1", false, false, false)
            .unwrap()
            .pack;
        assert_eq!(pack.files.len(), 3);
        for name in ["Steel", "Sora", "Blue Fox"] {
            assert_eq!(crate::sync::select_entries(&pack, Some(name)).len(), 1);
        }
        assert!(crate::sync::select_entries(&pack, None).is_empty());
    }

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
