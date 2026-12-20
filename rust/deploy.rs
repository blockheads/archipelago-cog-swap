//! Crash-safe, journaled reversible deployment of Archipelago `.apworld`s, patches, and templates.
//!
//! Before modifying `<ap_root>`, every operation is written to `<ap_root>/.acs-deploy/journal.json`.
//! `disable` walks the journal backwards to restore the user's exact pre-session Archipelago folder.
//! Re-running `enable` while active performs an atomic in-place update (for `/cog-swap` epoch bumps).
use crate::{
    files::{self, fold},
    pack::{Entry, Pack},
    store::Store,
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

const STATE_DIR: &str = ".acs-deploy";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileAction {
    Installed,
    Updated,
    Unchanged,
    BackedUp,
    Removed,
    Restored,
}

#[derive(Debug, Serialize)]
pub struct FileChange {
    pub action: FileAction,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Directory created by acs (relative to ap_root).
    Dir { path: String },
    /// Pre-existing user file moved into `.acs-deploy/backup/<path>`.
    Backup { path: String },
    /// Synced file placed into `<ap_root>/<path>`.
    Place { path: String, hash: String },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Journal {
    pub pack_name: String,
    pub host: String,
    pub epoch: u32,
    pub ops: Vec<Op>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DeployState {
    Clean,
    Interrupted,
    Loaded {
        pack_name: String,
        host: String,
        epoch: u32,
    },
}

#[derive(Debug, Default, Serialize)]
pub struct DeployReport {
    pub placed: usize,
    pub removed: usize,
    pub backed_up: usize,
    pub restored: usize,
    pub unchanged: usize,
    pub files: Vec<FileChange>,
}

impl DeployReport {
    fn record(&mut self, action: FileAction, path: &Path) {
        match action {
            FileAction::Installed | FileAction::Updated => self.placed += 1,
            FileAction::Unchanged => self.unchanged += 1,
            FileAction::BackedUp => self.backed_up += 1,
            FileAction::Removed => self.removed += 1,
            FileAction::Restored => self.restored += 1,
        }
        self.files.push(FileChange {
            action,
            path: std::path::absolute(path).unwrap_or_else(|_| path.to_owned()),
        });
    }

    pub fn log_files(&self) {
        if self.files.is_empty() {
            return;
        }
        // One log entry per batch keeps large syncs together in the GUI history.
        let lines = self
            .files
            .iter()
            .map(|file| {
                let label = match file.action {
                    FileAction::Installed => "Installed",
                    FileAction::Updated => "Updated",
                    FileAction::Unchanged => "Unchanged",
                    FileAction::BackedUp => "Backed up",
                    FileAction::Removed => "Removed",
                    FileAction::Restored => "Restored",
                };
                format!("{label}  {}", file.path.display())
            })
            .collect::<Vec<_>>();
        crate::say(
            "sync_files",
            &lines.join("\n"),
            serde_json::json!({"files": self.files}),
        );
    }
}

pub struct Target {
    pub ap_root: PathBuf,
}

impl Target {
    pub fn new(ap_root: PathBuf) -> Self {
        Self { ap_root }
    }

    fn state_dir(&self) -> PathBuf {
        self.ap_root.join(STATE_DIR)
    }

    fn journal_path(&self) -> PathBuf {
        self.state_dir().join("journal.json")
    }

    fn loaded_marker(&self) -> PathBuf {
        self.state_dir().join("loaded")
    }

    fn backup_path(&self, rel: &str) -> PathBuf {
        self.state_dir().join("backup").join(rel)
    }

    fn lock(&self) -> Result<files::Lock> {
        files::Lock::take(&self.state_dir().join("lock"))
    }

    pub fn state(&self) -> DeployState {
        let j_path = self.journal_path();
        if !j_path.is_file() {
            return DeployState::Clean;
        }
        if !self.loaded_marker().is_file() {
            return DeployState::Interrupted;
        }
        match files::read_json::<Journal>(&j_path) {
            Ok(j) => DeployState::Loaded {
                pack_name: j.pack_name,
                host: j.host,
                epoch: j.epoch,
            },
            Err(_) => DeployState::Interrupted,
        }
    }

    /// Deploys `entries` from `store` into `<ap_root>` cleanly.
    /// If a pack is already loaded, updates in-place (preserving original user backups!).
    pub fn apply(&self, pack: &Pack, entries: &[&Entry], store: &Store) -> Result<DeployReport> {
        for entry in entries {
            files::checked_join(&self.ap_root, &entry.path)?;
        }
        let _lock = self.lock()?;
        if self.state() == DeployState::Interrupted {
            self.rollback_unlocked()?;
        }

        match self.state() {
            DeployState::Loaded { .. } => self.update_in_place_unlocked(pack, entries, store),
            DeployState::Clean | DeployState::Interrupted => {
                self.fresh_deploy_unlocked(pack, entries, store)
            }
        }
    }

    /// Reverses every journaled operation so `<ap_root>` returns to its exact original state.
    pub fn disable(&self) -> Result<DeployReport> {
        let _lock = self.lock()?;
        self.rollback_unlocked()
    }

    fn fresh_deploy_unlocked(
        &self,
        pack: &Pack,
        entries: &[&Entry],
        store: &Store,
    ) -> Result<DeployReport> {
        let mut ops = vec![];
        let mut created_dirs = BTreeSet::new();
        let mut report = DeployReport::default();

        for e in entries {
            if !store.has(&e.hash, e.size) {
                return Err(Error::new(
                    "missing_object",
                    format!("Object {} ({}) is missing from store.", e.hash, e.path),
                ));
            }
            record_missing_parent_dirs(&self.ap_root, &e.path, &mut created_dirs, &mut ops);
            let dest = self.ap_root.join(&e.path);
            if dest.is_file() {
                ops.push(Op::Backup {
                    path: e.path.clone(),
                });
            }
            ops.push(Op::Place {
                path: e.path.clone(),
                hash: e.hash.clone(),
            });
        }

        let journal = Journal {
            pack_name: pack.name.clone(),
            host: pack.host.clone(),
            epoch: pack.room.epoch,
            ops: ops.clone(),
        };
        files::write_json(&self.journal_path(), &journal)?;

        for op in &ops {
            match op {
                Op::Dir { path } => {
                    fs::create_dir_all(self.ap_root.join(path))?;
                }
                Op::Backup { path } => {
                    let src = self.ap_root.join(path);
                    let dst = self.backup_path(path);
                    if src.is_file() {
                        move_file(&src, &dst)?;
                        report.record(FileAction::BackedUp, &dst);
                    }
                }
                Op::Place { path, hash } => {
                    let dest = self.ap_root.join(path);
                    place_from_store(&store.object(hash), &dest)?;
                    report.record(FileAction::Installed, &dest);
                }
            }
        }

        files::write_atomic(&self.loaded_marker(), pack.name.as_bytes())?;
        Ok(report)
    }

    fn update_in_place_unlocked(
        &self,
        pack: &Pack,
        entries: &[&Entry],
        store: &Store,
    ) -> Result<DeployReport> {
        let old: Journal = files::read_json(&self.journal_path())?;
        let mut report = DeployReport::default();

        // Map previously placed files and track which paths had original user backups.
        let mut old_placed: BTreeMap<String, (String, String)> = BTreeMap::new(); // folded -> (path, hash)
        let mut backed_up: BTreeMap<String, String> = BTreeMap::new(); // folded -> orig path
        let mut dirs: Vec<String> = vec![];
        let mut dir_set: BTreeSet<String> = BTreeSet::new();

        for op in &old.ops {
            match op {
                Op::Dir { path } => {
                    if dir_set.insert(fold(path)) {
                        dirs.push(path.clone());
                    }
                }
                Op::Backup { path } => {
                    backed_up.insert(fold(path), path.clone());
                }
                Op::Place { path, hash } => {
                    old_placed.insert(fold(path), (path.clone(), hash.clone()));
                }
            }
        }

        let mut desired: BTreeMap<String, &Entry> = BTreeMap::new();
        for e in entries {
            if !store.has(&e.hash, e.size) {
                return Err(Error::new(
                    "missing_object",
                    format!("Object {} ({}) is missing from store.", e.hash, e.path),
                ));
            }
            desired.insert(fold(&e.path), *e);
        }

        // Remove loaded marker during in-place update so a crash triggers clean rollback.
        let _ = fs::remove_file(self.loaded_marker());

        // Pre-plan any new dirs, backups, and placements into a crash-safe combined journal
        // BEFORE mutating files on disk so a mid-update crash always rolls back cleanly.
        let mut combined_ops = old.ops.clone();
        let mut new_dirs: Vec<String> = vec![];
        let mut new_backups: Vec<(String, String)> = vec![]; // (folded, path)
        for (folded, e) in &desired {
            if !old_placed.contains_key(folded) {
                let mut extra_dirs = vec![];
                record_missing_parent_dirs(&self.ap_root, &e.path, &mut dir_set, &mut extra_dirs);
                for d in extra_dirs {
                    if let Op::Dir { path } = &d {
                        new_dirs.push(path.clone());
                    }
                    combined_ops.push(d);
                }
                let dest = self.ap_root.join(&e.path);
                if dest.is_file() && !backed_up.contains_key(folded) {
                    new_backups.push((folded.clone(), e.path.clone()));
                    combined_ops.push(Op::Backup {
                        path: e.path.clone(),
                    });
                }
            }
            combined_ops.push(Op::Place {
                path: e.path.clone(),
                hash: e.hash.clone(),
            });
        }
        files::write_json(
            &self.journal_path(),
            &Journal {
                pack_name: pack.name.clone(),
                host: pack.host.clone(),
                epoch: pack.room.epoch,
                ops: combined_ops,
            },
        )?;

        // 1. Remove files no longer in pack (and restore user backup if one existed!).
        for (folded, (old_path, _)) in &old_placed {
            if !desired.contains_key(folded) {
                let target = self.ap_root.join(old_path);
                if target.is_file() {
                    fs::remove_file(&target)?;
                    report.record(FileAction::Removed, &target);
                }
                if let Some(orig) = backed_up.remove(folded) {
                    let bk = self.backup_path(&orig);
                    if bk.is_file() {
                        move_file(&bk, &self.ap_root.join(&orig))?;
                        report.record(FileAction::Restored, &self.ap_root.join(&orig));
                    }
                }
            }
        }

        // 2. Create newly needed dirs & move newly conflicting user files into backup.
        for d in new_dirs {
            fs::create_dir_all(self.ap_root.join(&d))?;
            dirs.push(d);
        }
        for (folded, path) in new_backups {
            let dest = self.ap_root.join(&path);
            if dest.is_file() {
                let backup = self.backup_path(&path);
                move_file(&dest, &backup)?;
                backed_up.insert(folded, path);
                report.record(FileAction::BackedUp, &backup);
            }
        }

        // 3. Place new or changed files.
        let mut final_placed: Vec<Op> = vec![];
        for (folded, e) in &desired {
            if let Some((_, old_hash)) = old_placed.get(folded) {
                if old_hash == &e.hash && self.ap_root.join(&e.path).is_file() {
                    report.record(FileAction::Unchanged, &self.ap_root.join(&e.path));
                    final_placed.push(Op::Place {
                        path: e.path.clone(),
                        hash: e.hash.clone(),
                    });
                    continue;
                }
            }
            let dest = self.ap_root.join(&e.path);
            if let Some(p) = dest.parent() {
                fs::create_dir_all(p)?;
            }
            let action = if dest.is_file() {
                FileAction::Updated
            } else {
                FileAction::Installed
            };
            place_from_store(&store.object(&e.hash), &dest)?;
            report.record(action, &dest);
            final_placed.push(Op::Place {
                path: e.path.clone(),
                hash: e.hash.clone(),
            });
        }

        // Compact journal to canonical order: Dirs -> active Backups -> current Places.
        let mut compact = Vec::with_capacity(dirs.len() + backed_up.len() + final_placed.len());
        for d in dirs {
            compact.push(Op::Dir { path: d });
        }
        for (_, b) in backed_up {
            compact.push(Op::Backup { path: b });
        }
        compact.extend(final_placed);

        let updated = Journal {
            pack_name: pack.name.clone(),
            host: pack.host.clone(),
            epoch: pack.room.epoch,
            ops: compact,
        };
        files::write_json(&self.journal_path(), &updated)?;
        files::write_atomic(&self.loaded_marker(), pack.name.as_bytes())?;
        Ok(report)
    }

    fn rollback_unlocked(&self) -> Result<DeployReport> {
        let j_path = self.journal_path();
        if !j_path.is_file() {
            return Ok(DeployReport::default());
        }
        let journal: Journal = files::read_json(&j_path)?;
        let _ = fs::remove_file(self.loaded_marker());
        let mut report = DeployReport::default();

        for op in journal.ops.iter().rev() {
            match op {
                Op::Place { path, .. } => {
                    let p = self.ap_root.join(path);
                    if p.is_file() {
                        fs::remove_file(&p)?;
                        report.record(FileAction::Removed, &p);
                    }
                }
                Op::Backup { path } => {
                    let bk = self.backup_path(path);
                    if bk.is_file() {
                        move_file(&bk, &self.ap_root.join(path))?;
                        report.record(FileAction::Restored, &self.ap_root.join(path));
                    }
                }
                Op::Dir { path } => {
                    let _ = fs::remove_dir(self.ap_root.join(path));
                }
            }
        }

        let _ = fs::remove_file(&j_path);
        let _ = fs::remove_dir_all(self.state_dir().join("backup"));
        Ok(report)
    }
}

fn record_missing_parent_dirs(
    root: &Path,
    rel: &str,
    seen: &mut BTreeSet<String>,
    ops: &mut Vec<Op>,
) {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() <= 1 {
        return;
    }
    let mut cur = String::new();
    for p in &parts[..parts.len() - 1] {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(p);
        let folded = fold(&cur);
        if !root.join(&cur).exists() && seen.insert(folded) {
            ops.push(Op::Dir { path: cur.clone() });
        }
    }
}

fn move_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    if fs::rename(src, dst).is_err() {
        fs::copy(src, dst)?;
        fs::remove_file(src)?;
    }
    Ok(())
}

fn place_from_store(src: &Path, dst: &Path) -> Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    if dst.exists() {
        fs::remove_file(dst)?;
    }
    // Always copy (never hardlink) so user edits or Archipelago tools never mutate the content store.
    fs::copy(src, dst)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{FileKind, RoomInfo, SCHEMA};

    #[test]
    fn enable_update_and_disable_restores_original_apworlds() {
        let tmp = tempfile::tempdir().unwrap();
        let ap_root = tmp.path().join("Archipelago");
        let cw = ap_root.join("custom_worlds");
        fs::create_dir_all(&cw).unwrap();
        let user_orig = cw.join("hk.apworld");
        fs::write(&user_orig, b"user-old-hk").unwrap();

        let store = Store::open(&tmp.path().join("store")).unwrap();
        let put = |bytes: &[u8]| -> (u64, String) {
            let h = blake3::hash(bytes).to_hex().to_string();
            store.put(&mut &bytes[..], &h).unwrap();
            (bytes.len() as u64, h)
        };
        let (sz1, h1) = put(b"host-hk-v1");
        let (sz2, h2) = put(b"host-stardew-v1");
        let (sz3, h3) = put(b"host-hk-v2");
        let (sz4, h4) = put(b"host-factorio-v1");

        let pack1 = Pack {
            schema: SCHEMA,
            name: "Run".into(),
            host: "H".into(),
            room: RoomInfo {
                server_address: "127.0.0.1:38281".into(),
                has_password: false,
                tunnel_enabled: false,
                epoch: 1,
                seed_name: None,
                active_players: vec![],
            },
            files: vec![
                Entry {
                    path: "custom_worlds/hk.apworld".into(),
                    size: sz1,
                    hash: h1,
                    kind: FileKind::ApWorld,
                    slot_name: None,
                },
                Entry {
                    path: "custom_worlds/stardew.apworld".into(),
                    size: sz2,
                    hash: h2,
                    kind: FileKind::ApWorld,
                    slot_name: None,
                },
            ],
        };

        let target = Target::new(ap_root.clone());
        let refs1: Vec<&Entry> = pack1.files.iter().collect();
        let r1 = target.apply(&pack1, &refs1, &store).unwrap();
        assert_eq!(r1.backed_up, 1);
        assert_eq!(r1.placed, 2);
        assert_eq!(r1.files[0].action, FileAction::BackedUp);
        assert_eq!(
            r1.files[0].path,
            target.backup_path("custom_worlds/hk.apworld")
        );
        assert_eq!(r1.files[1].action, FileAction::Installed);
        assert_eq!(r1.files[1].path, user_orig);
        let repeated = target.apply(&pack1, &refs1, &store).unwrap();
        assert_eq!(repeated.files.len(), 2);
        assert!(repeated
            .files
            .iter()
            .all(|f| f.action == FileAction::Unchanged && f.path.is_absolute()));
        assert_eq!(fs::read(&user_orig).unwrap(), b"host-hk-v1");
        assert_eq!(
            fs::read(cw.join("stardew.apworld")).unwrap(),
            b"host-stardew-v1"
        );

        // In-place update after /cog-swap: hk updated, stardew removed, factorio added.
        let pack2 = Pack {
            room: RoomInfo {
                epoch: 2,
                ..pack1.room.clone()
            },
            files: vec![
                Entry {
                    path: "custom_worlds/hk.apworld".into(),
                    size: sz3,
                    hash: h3,
                    kind: FileKind::ApWorld,
                    slot_name: None,
                },
                Entry {
                    path: "custom_worlds/factorio.apworld".into(),
                    size: sz4,
                    hash: h4,
                    kind: FileKind::ApWorld,
                    slot_name: None,
                },
            ],
            ..pack1
        };
        let refs2: Vec<&Entry> = pack2.files.iter().collect();
        let r2 = target.apply(&pack2, &refs2, &store).unwrap();
        assert_eq!(r2.removed, 1);
        assert_eq!(r2.placed, 2);
        for (action, name) in [
            (FileAction::Removed, "stardew.apworld"),
            (FileAction::Updated, "hk.apworld"),
            (FileAction::Installed, "factorio.apworld"),
        ] {
            assert!(r2
                .files
                .iter()
                .any(|f| f.action == action && f.path == cw.join(name)));
        }
        assert_eq!(fs::read(&user_orig).unwrap(), b"host-hk-v2");
        assert!(!cw.join("stardew.apworld").exists());
        assert_eq!(
            fs::read(cw.join("factorio.apworld")).unwrap(),
            b"host-factorio-v1"
        );

        // Disable restores original user hk.apworld and removes host-added factorio.apworld.
        let rd = target.disable().unwrap();
        assert_eq!(rd.restored, 1);
        assert!(rd
            .files
            .iter()
            .any(|f| f.action == FileAction::Restored && f.path == user_orig));
        assert_eq!(fs::read(&user_orig).unwrap(), b"user-old-hk");
        assert!(!cw.join("factorio.apworld").exists());
        assert_eq!(target.state(), DeployState::Clean);
    }
}
