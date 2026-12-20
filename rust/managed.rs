//! Managed rooms use the normal player credential plus a separate, endpoint-bound
//! owner or administrator credential. All state changes share a single writer.
use crate::{
    ap_env::ApEnv,
    config,
    engine::EngineRunner,
    files,
    host::HostSession,
    peer::{RoomCode, SharedState},
    uploads, Error, Result,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::PathBuf, process::Command, sync::Mutex};

pub const TARGETS: [u32; 8] = [0, 128, 192, 256, 384, 512, 768, 1024];
pub fn memory_label(mib: u32) -> String {
    if mib == 0 {
        "Automatic".into()
    } else {
        format!("{mib} MiB")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Status,
    Preview,
    Swap,
    Remove,
    Undo,
    Accept,
    Reject,
    Generate,
    Backup,
    Restore,
    Memory,
    Grant,
    Revoke,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub action: Action,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub confirm: String,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Status {
    pub owner: bool,
    pub players: Vec<(String, String)>,
    pub removed: Vec<String>,
    pub pending: Vec<(String, String)>,
    pub backups: Vec<String>,
    pub admins: Vec<String>,
    pub revision: String,
    pub ready: bool,
    pub memory: u32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invitation: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Credentials {
    owner: String,
    #[serde(default)]
    admins: BTreeMap<String, String>,
}

fn valid(secret: &str) -> bool {
    secret.len() == 64 && secret.bytes().all(|c| c.is_ascii_hexdigit())
}

fn denied() -> Error {
    Error::new(
        "denied",
        "This action requires a valid administrator or owner code for this room.",
    )
}

impl Credentials {
    fn authorize(&self, key: &str, action: Action) -> Result<bool> {
        if !valid(key) {
            return Err(denied());
        }
        if key == self.owner {
            return Ok(true);
        }
        if matches!(
            action,
            Action::Status | Action::Preview | Action::Swap | Action::Remove | Action::Undo
        ) && self.admins.values().any(|v| v == key)
        {
            return Ok(false);
        }
        Err(denied())
    }
}

pub fn credential_file(room: &RoomCode) -> Result<PathBuf> {
    files::safe_filename(&room.endpoint_id)?;
    Ok(config::directory()?
        .join("rooms")
        .join(format!("{}.key", room.endpoint_id)))
}
pub fn credential(room: &RoomCode, provided: &str) -> Result<String> {
    let stored;
    let code = if provided.trim().is_empty() {
        stored = fs::read_to_string(credential_file(room)?).map_err(|_| denied())?;
        stored.trim()
    } else {
        provided.trim()
    };
    code.strip_prefix(&format!("acs-admin:{}:", room.endpoint_id))
        .filter(|v| valid(v))
        .map(str::to_owned)
        .ok_or_else(denied)
}

pub struct Manager {
    session: HostSession,
    ap: ApEnv,
    engine: EngineRunner,
    script: PathBuf,
    pub(crate) writer: Mutex<Option<String>>,
    pub(crate) transfers: tokio::sync::Semaphore,
}
impl Manager {
    pub fn open(
        session: HostSession,
        ap: ApEnv,
        engine: EngineRunner,
        script: PathBuf,
    ) -> Result<Self> {
        let manager = Self {
            session,
            ap,
            engine,
            script: script.canonicalize()?,
            writer: Mutex::new(None),
            transfers: tokio::sync::Semaphore::new(1),
        };
        let access: Credentials = files::read_json(&manager.access())?;
        if !valid(&access.owner) {
            return Err(denied());
        }
        manager.job("recover", "")?;
        Ok(manager)
    }
    fn access(&self) -> PathBuf {
        self.session.dir.join("access.json")
    }
    fn job(&self, action: &str, value: &str) -> Result<String> {
        let out = Command::new(&self.engine.python)
            .arg(&self.script)
            .arg(action)
            .arg(&self.session.dir)
            .arg(value)
            .output()?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(Error::new(
                "job_failed",
                err.trim().chars().take(2400).collect::<String>(),
            ))
        }
    }
    pub(crate) fn lock(&self) -> Result<std::sync::MutexGuard<'_, Option<String>>> {
        self.writer.try_lock().map_err(|_| {
            Error::new(
                "busy",
                "Another room operation is in progress. Try again shortly.",
            )
        })
    }
    pub(crate) fn receive(&self, filename: &str, body: &[u8]) -> Result<uploads::Receipt> {
        let mut preview = self.lock()?;
        let players = self.session.players_dir();
        let yaml = uploads::classify(filename)? == uploads::Kind::Yaml;
        let target = if yaml {
            players.clone()
        } else {
            self.session.dir.join(".acs-inbox")
        };
        let dest = files::checked_join(&target, filename)?;
        // A shared player token does not prove ownership of a named slot.
        if yaml && dest.exists() {
            if fs::read(&dest)? != body {
                return Err(Error::new("conflict","A different YAML has this filename. Ask an admin to remove the old entry first."));
            }
            return Ok(uploads::Receipt {
                path: dest,
                kept_existing: true,
                pending: false,
            });
        }
        if !dest.exists() {
            let all = files::walk(&target)?;
            let used = all
                .values()
                .try_fold(0u64, |n, p| p.metadata().map(|m| n + m.len()))?;
            if all.len() >= 256 || used + body.len() as u64 > (512 << 20) {
                return Err(Error::new(
                    "full",
                    "Upload queue is full. Ask the owner to review pending files.",
                ));
            }
        }
        let receipt = uploads::receive(&players, &self.ap.root, false, filename, body)?;
        if !receipt.kept_existing {
            *preview = None;
        }
        Ok(receipt)
    }
    fn status(
        &self,
        access: &Credentials,
        owner: bool,
        preview: &Option<String>,
    ) -> Result<Status> {
        let mut hasher = blake3::Hasher::new();
        let mut include = |name: &str, path: &std::path::Path| -> Result<String> {
            let (_, hash) = crate::hash::file(path)?;
            hasher
                .update(name.as_bytes())
                .update(&[0])
                .update(hash.as_bytes());
            Ok(hash)
        };
        for p in [self.session.multidata_path(), self.session.meta_path()] {
            if p.is_file() {
                include("game", &p)?;
            }
        }
        let mut status = Status {
            owner,
            ..Default::default()
        };
        for p in self.session.list_staged_yamls()? {
            include(&p.file, &p.path)?;
            status
                .players
                .push((p.file, format!("{} · {}", p.name, p.game)));
        }
        for p in self.session.list_removed_yamls()? {
            include(&format!("removed/{}", p.file), &p.path)?;
            status.removed.push(p.file);
        }
        for name in uploads::pending(&self.session.players_dir())? {
            let path = files::checked_join(&self.session.dir.join(".acs-inbox"), &name)?;
            let hash = include(&format!("inbox/{name}"), &path)?;
            if owner {
                status.pending.push((name, hash));
            }
        }
        let memory = self.session.dir.join("memory.json");
        if memory.is_file() {
            status.memory = files::read_json(&memory)?;
        }
        let backups = self.session.dir.join("backups");
        if owner {
            status.admins = access.admins.keys().cloned().collect();
            if backups.is_dir() {
                for entry in fs::read_dir(backups)? {
                    let p = entry?.path();
                    let name = p.file_name().unwrap().to_string_lossy();
                    if !name.starts_with('.')
                        && !p.is_symlink()
                        && p.join("current.archipelago").is_file()
                        && p.join("Players").is_dir()
                    {
                        status.backups.push(name.into_owned());
                    }
                }
                status.backups.sort_by(|a, b| b.cmp(a));
            }
        }
        status.revision = hasher.finalize().to_hex().to_string();
        status.ready = preview.as_ref() == Some(&status.revision);
        Ok(status)
    }
    pub(crate) fn run(&self, shared: &SharedState, key: &str, req: Request) -> Result<Status> {
        let mut preview = self.lock()?;
        let mut access: Credentials = files::read_json(&self.access())?;
        let owner = access.authorize(key, req.action)?;
        let before = self.status(&access, owner, &preview)?;
        if req.action == Action::Status {
            return Ok(before);
        }
        if req.revision != before.revision {
            return Err(Error::new(
                "stale",
                "The room changed. Refresh, review the roster and try again.",
            ));
        }
        let name = req.value.as_str();
        let invalid = || {
            Error::new(
                "invalid_action",
                "Choose a current entry and confirm the action.",
            )
        };
        let mut refresh = false;
        let mut invitation = None;
        let mut msg = String::new();
        match req.action {
            Action::Status => unreachable!(),
            Action::Preview => {
                *preview = None;
                msg = self.job("preview", "")?;
                *preview = Some(before.revision);
            }
            Action::Swap | Action::Generate | Action::Restore => {
                let action = match req.action {
                    Action::Swap if before.ready && req.confirm == "SWAP" => "swap",
                    Action::Generate if req.confirm == "NEW" => "generate",
                    Action::Restore
                        if req.confirm == "RESTORE" && before.backups.contains(&req.value) =>
                    {
                        "restore"
                    }
                    _ => return Err(invalid()),
                };
                *preview = None;
                msg = self.job(action, name)?;
                refresh = true;
            }
            Action::Backup => msg = self.job("backup", "")?,
            Action::Memory => {
                let mib = name
                    .parse::<u32>()
                    .ok()
                    .filter(|m| TARGETS.contains(m))
                    .ok_or_else(invalid)?;
                files::write_json(&self.session.dir.join("memory.json"), &mib)?;
                msg = format!(
                    "Next job RAM target set to {}. Paging is enabled.",
                    memory_label(mib)
                );
            }
            Action::Remove | Action::Undo => {
                let remove = req.action == Action::Remove;
                files::safe_filename(name)?;
                if !matches!(uploads::classify(name)?, uploads::Kind::Yaml) {
                    return Err(invalid());
                }
                let live = self.session.players_dir().join(name);
                let old = self.session.removed_dir().join(name);
                let (src, mut dest) = if remove { (live, old) } else { (old, live) };
                if src.is_symlink() || !src.is_file() {
                    return Err(invalid());
                }
                if dest.exists() && remove {
                    // Keep older removals even when a replacement used the same filename.
                    dest = (1..=1000)
                        .map(|i| self.session.removed_dir().join(format!("{i}-{name}")))
                        .find(|p| !p.exists())
                        .ok_or_else(invalid)?;
                }
                if dest.exists() {
                    return Err(Error::new(
                        "exists",
                        "Remove the active YAML before restoring this version.",
                    ));
                }
                fs::create_dir_all(self.session.removed_dir())?;
                fs::rename(src, dest)?;
                *preview = None;
            }
            Action::Accept | Action::Reject => {
                let accept = req.action == Action::Accept;
                if !before.pending.iter().any(|p| p.0 == name)
                    || (accept && req.confirm != "INSTALL")
                {
                    return Err(invalid());
                }
                uploads::review(&self.session.players_dir(), &self.ap.root, name, accept)?;
                *preview = None;
                refresh = accept;
            }
            Action::Grant => {
                if name.is_empty()
                    || name.len() > 48
                    || !name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || " -_".contains(c))
                    || access.admins.contains_key(name)
                {
                    return Err(invalid());
                }
                let mut token = [0u8; 32];
                getrandom::fill(&mut token)
                    .map_err(|_| Error::new("io_error", "Random source unavailable."))?;
                let token = hex::encode(token);
                invitation = Some(format!("acs-admin:{}:{token}", shared.current_pack().host));
                access.admins.insert(name.into(), token);
                files::write_json(&self.access(), &access)?;
            }
            Action::Revoke => {
                access.admins.remove(name).ok_or_else(invalid)?;
                files::write_json(&self.access(), &access)?;
            }
        }
        if refresh {
            let pack = shared.current_pack();
            let published = self.session.build_published(
                &self.ap,
                Some(&self.engine),
                &pack.name,
                &pack.room.server_address,
                pack.room.has_password,
                false,
                false,
            )?;
            shared.update(published)?;
        }
        let mut after = self.status(&access, owner, &preview)?;
        after.message = msg;
        after.invitation = invitation;
        Ok(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grants_are_separate_revocable_and_bound_to_endpoint() {
        let admin = "a".repeat(64);
        let mut c = Credentials {
            owner: "b".repeat(64),
            admins: BTreeMap::from([("friend".to_owned(), admin.clone())]),
        };
        assert!(!c.authorize(&admin, Action::Swap).unwrap());
        for op in [
            Action::Generate,
            Action::Restore,
            Action::Memory,
            Action::Grant,
            Action::Accept,
        ] {
            assert!(c.authorize(&admin, op).is_err());
            assert!(c.authorize(&c.owner, op).unwrap());
        }
        c.admins.clear();
        assert!(c.authorize(&admin, Action::Status).is_err());
        let room = RoomCode {
            endpoint_id: "test".into(),
            token: None,
        };
        assert!(credential(&room, &format!("acs-admin:wrong:{admin}")).is_err());
    }
}
