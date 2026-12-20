//! Code-holder actions for ACS Dedicated. Permissions to run APWorld code
//! and preview receipts live on this desktop, scoped to the room identity.
use crate::{
    ap_env::{self, ApEnv},
    config::{self, Settings},
    engine::EngineRunner,
    files,
    peer::{
        dedicated::{Client, Reservation, Status},
        UploadStatus,
    },
    session::{Session, SAVE, WORLD, ZIP},
    Error, Result,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Action {
    #[default]
    Status,
    Approve,
    Remove,
    Undo,
    Preview,
    Swap,
    Generate,
    Backup,
    Restore,
    Lookup,
    Reset,
}

#[derive(Default)]
pub struct Request {
    pub action: Action,
    pub revision: Option<u64>,
    pub confirm: String,
    pub value: String,
    pub seed: Option<u64>,
}

#[derive(Serialize, Default)]
pub struct Review {
    #[serde(flatten)]
    pub state: Status,
    pub roster: BTreeMap<String, (String, String)>,
    pub slots: Vec<crate::pack::PlayerSummary>,
    pub pending: BTreeMap<String, String>,
    pub worlds: BTreeMap<String, String>,
    pub approved: BTreeSet<String>,
    pub preview: Option<Value>,
    pub receipt: Option<Value>,
    pub problem: Option<String>,
}

fn stale() -> Error {
    Error::new(
        "stale",
        "The room changed. Refresh and review the new revision.",
    )
}

fn directory(client: &Client) -> Result<PathBuf> {
    files::safe_filename(&client.room.endpoint_id)?;
    let dir = config::directory()?
        .join("rooms")
        .join(&client.room.endpoint_id);
    let mut options = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut options, 0o700);
    options.recursive(true).create(&dir)?;
    Ok(dir)
}

pub fn approvals(client: &Client) -> Result<BTreeSet<String>> {
    Ok(files::read_json(&directory(client)?.join("trusted.json")).unwrap_or_default())
}

fn check_status(state: &Status, session: &Session) -> Result<()> {
    if session.manifest.seed_name != state.seed
        || session.manifest.world.is_some() != (state.version > 0)
    {
        return Err(Error::new(
            "invalid_session",
            "Room and session.zip disagree. Review the backups.",
        ));
    }
    Ok(())
}

/// Cache only the latest verified archive. A pending edit is invisible to
/// ordinary play until the server's game version changes.
pub fn fetch(client: &Client, state: &Status) -> Result<Session> {
    let dir = directory(client)?;
    let cache = dir.join(format!("session-{}.zip", state.revision));
    if let Ok(session) = Session::open(&cache, &state.active) {
        check_status(state, &session)?;
        return Ok(session);
    }
    let temp = tempfile::tempdir_in(&dir)?;
    let path = temp.path().join(ZIP);
    client.download(state.revision, None, ZIP, &path)?;
    let session = Session::open(&path, &state.active)?;
    check_status(state, &session)?;
    // Use a single atomic cache filename per revision so concurrent refreshes
    // cannot pair one revision's archive with another revision's metadata.
    if let Ok(_lock) = files::Lock::take(&dir.join("cache.lock")) {
        fs::rename(path, &cache)?;
        for entry in fs::read_dir(&dir)? {
            let file = entry?;
            let name = file.file_name();
            if name
                .to_str()
                .and_then(|s| s.strip_prefix("session-"))
                .and_then(|s| s.strip_suffix(".zip"))
                .and_then(|n| n.parse::<u64>().ok())
                .is_some_and(|rev| rev < state.revision)
            {
                let _ = fs::remove_file(file.path());
            }
        }
    }
    Ok(session)
}

fn upload_edit(client: &Client, state: &Status, session: &mut Session) -> Result<()> {
    let path = session.write()?;
    if session.manifest.active != state.active {
        return Err(stale());
    }
    client.upload(state.revision, None, ZIP, &path)
}

fn submit<F, T>(client: &Client, mut apply: F) -> Result<T>
where
    F: FnMut(&mut Session) -> Result<(bool, T)>,
{
    for _ in 0..4 {
        let state = client.status()?;
        let mut s = match fetch(client, &state) {
            Err(e) if e.code == "stale" => continue,
            other => other?,
        };
        let (changed, reply) = apply(&mut s)?;
        if !changed {
            return Ok(reply);
        }
        match upload_edit(client, &state, &mut s) {
            Err(e) if e.code == "stale" => continue,
            result => {
                result?;
                return Ok(reply);
            }
        }
    }
    Err(stale())
}

pub fn submit_files(
    client: &Client,
    items: &BTreeMap<String, PathBuf>,
    yaml: Option<(&str, &[u8])>,
) -> Result<BTreeMap<String, UploadStatus>> {
    submit(client, |s| {
        let mut changed = false;
        let mut statuses = BTreeMap::new();
        for (name, path) in items {
            let kind = crate::uploads::classify(name)?;
            if kind == crate::uploads::Kind::Yaml
                || path.metadata()?.len() > kind.limit()
                || !path
                    .extension()
                    .zip(Path::new(name).extension())
                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                return Err(Error::new(
                    "invalid_file",
                    format!("Invalid dependency {name}."),
                ));
            }
            let added = s.propose(name, &fs::read(path)?)?;
            changed |= added;
            statuses.insert(
                name.clone(),
                UploadStatus {
                    kept_existing: !added,
                    pending: added,
                },
            );
        }
        if let Some((name, data)) = yaml {
            changed |= s.propose(name, data)?;
        }
        Ok((changed, statuses))
    })
}

fn review(client: &Client, state: Status) -> Result<Review> {
    let mut r = Review {
        state,
        approved: approvals(client)?,
        ..Default::default()
    };
    let s = match fetch(client, &r.state) {
        Ok(s) => s,
        Err(e) if e.code == "stale" => return Err(e),
        Err(e) => {
            r.problem = Some(e.message);
            return Ok(r);
        }
    };
    r.roster = s.roster()?;
    r.worlds = s.worlds(true);
    r.pending = s
        .manifest
        .files
        .iter()
        .filter(|(k, _)| k.starts_with("pending/"))
        .map(|(k, d)| (k.clone(), d.hash.clone()))
        .collect();
    r.slots = s.manifest.slots;
    if let Ok((rev, report)) =
        files::read_json::<(u64, Value)>(&directory(client)?.join("preview.json"))
    {
        if rev == r.state.revision {
            r.preview = Some(report);
        }
    }
    Ok(r)
}

/// Only this desktop can authorize a new executable digest. A server-side
/// roster approval never implies local consent to install an APWorld.
pub fn run(client: &Client, settings: &Settings, req: Request) -> Result<Review> {
    let dir = directory(client)?;
    if req.action == Action::Lookup {
        let job = if req.value.is_empty() {
            files::read_json(&dir.join("last-job.json"))?
        } else {
            req.value
        };
        let receipt = client.call(json!({"op":"lookup","job":job}))?;
        let mut result = review(client, client.status()?)?;
        result.receipt = Some(receipt);
        return Ok(result);
    }
    let state = client.status()?;
    if req.action == Action::Status {
        return review(client, state);
    }
    let rev = state.revision;
    if Some(rev) != req.revision {
        return Err(stale());
    }
    let mut receipt = None;
    match req.action {
        Action::Backup => {
            receipt = Some(client.call(json!({"op":"backup","revision":rev}))?);
        }
        Action::Reset => {
            if req.confirm != "RESET" {
                return Err(Error::new(
                    "confirm",
                    "Type RESET to discard pending changes.",
                ));
            }
            match fetch(client, &state) {
                Ok(mut s) => {
                    // A restored trio can itself contain pending changes. Only
                    // Desktop can remove those from the otherwise opaque ZIP.
                    s.manifest
                        .files
                        .retain(|path, _| !path.starts_with("pending/"));
                    upload_edit(client, &state, &mut s)?;
                }
                Err(e)
                    if matches!(
                        e.code.as_str(),
                        "stale" | "peer_unavailable" | "cancelled" | "disk_full"
                    ) =>
                {
                    return Err(e);
                }
                Err(_) => {
                    // The latest proposal cannot be decoded. Fall back to
                    // the last committed ZIP without opening it on Dedicated.
                    client.call(json!({"op":"reset","revision":rev,"confirm":req.confirm}))?;
                }
            }
        }
        Action::Restore => {
            receipt = Some(transact(client, &state, &req, |_| Ok(None))?);
        }
        Action::Remove | Action::Undo | Action::Approve => {
            let mut s = fetch(client, &state)?;
            if req.action == Action::Approve {
                if req.confirm != "TRUST" || !s.worlds(true).values().any(|h| h == &req.value) {
                    return Err(Error::new(
                        "invalid_approval",
                        "Review the digest and type TRUST to authorize this APWorld on this desktop.",
                    ));
                }
                let mut approved = approvals(client)?;
                approved.insert(req.value);
                files::write_json(&dir.join("trusted.json"), &approved)?;
            } else {
                if req.action == Action::Remove {
                    s.remove(&req.value)?;
                } else {
                    s.undo(&req.value)?;
                }
                upload_edit(client, &state, &mut s)?;
            }
        }
        Action::Generate | Action::Preview | Action::Swap => {
            let generate = req.action == Action::Generate;
            if !generate && state.version == 0 {
                return Err(Error::new("no_game", "Generate a game first."));
            }
            if generate && state.version > 0 && req.confirm != "NEW" {
                return Err(Error::new("confirm", "Type NEW to replace this game."));
            }
            let preview = dir.join("preview.json");
            if req.action == Action::Swap
                && (req.confirm != "SWAP"
                    || files::read_json::<(u64, Value)>(&preview).ok().map(|p| p.0) != Some(rev))
            {
                return Err(Error::new(
                    "preview_required",
                    "Preview the current roster locally and type SWAP.",
                ));
            }
            let root = settings
                .ap_root
                .clone()
                .or_else(ap_env::auto_detect)
                .ok_or_else(|| {
                    Error::new("setup_required", "Choose your Archipelago installation.")
                })?;
            let ap = ApEnv::from_root(&root, settings.python.as_deref())?;
            let engine =
                EngineRunner::resolve(ap.require_python()?.into(), settings.engine_dir.as_deref())?;
            let mut session = fetch(client, &state)?;
            if state.version > 0 {
                client.download(rev, None, WORLD, &session.root().join(WORLD))?;
                if !generate {
                    client.download(rev, None, SAVE, &session.root().join(SAVE))?;
                }
            }
            session.prepare(&approvals(client)?)?;
            let raw = dir.join("recovery");
            if generate {
                session.run(&engine, &ap.root, "generate", req.seed, &raw)?;
            } else {
                // Rerun preflight even with a matching review. The user's AP
                // installation or free space may have changed since preview.
                if preview.exists() {
                    fs::remove_file(&preview)?;
                }
                let report = session.run(&engine, &ap.root, "preview", None, &raw)?;
                if req.action == Action::Preview {
                    let now = client.status()?;
                    if now.revision != rev {
                        return Err(stale());
                    }
                    files::write_json(&preview, &(rev, report))?;
                    return review(client, now);
                }
            }
            receipt = Some(transact(client, &state, &req, |job| {
                if !generate {
                    let hash =
                        client.download(rev, Some(&job.id), SAVE, &session.root().join(SAVE))?;
                    if job.final_digest.as_ref() != Some(&hash) {
                        return Err(stale());
                    }
                    session.run(&engine, &ap.root, "swap", None, &raw)?;
                }
                Ok(Some(session))
            })?);
        }
        _ => unreachable!(),
    }
    let mut result = review(client, client.status()?)?;
    result.receipt = receipt;
    Ok(result)
}

fn transact(
    client: &Client,
    state: &Status,
    request: &Request,
    prepare: impl FnOnce(&Reservation) -> Result<Option<Session>>,
) -> Result<Value> {
    let rev = state.revision;
    let kind = match request.action {
        Action::Swap => "swap",
        Action::Generate => "generate",
        Action::Restore => "restore",
        _ => unreachable!(),
    };
    crate::check_cancel()?;
    let reserved = client.call(json!({"op":"reserve","revision":rev,"kind":kind,
        "confirm":request.confirm,"backup":request.value}))?;
    let job: Reservation = serde_json::from_value(reserved)?;
    let id = &job.id;
    let result = (|| {
        files::write_json(&directory(client)?.join("last-job.json"), id)?;
        crate::say(
            "reserved",
            &format!(
                "Dedicated job {id} reserved until Unix time {}.",
                job.deadline
            ),
            json!({"job":id, "deadline":job.deadline}),
        );
        let mut commit = json!({"op":"commit","revision":rev,"job":id,"final":job.final_digest});
        if let Some(session) = prepare(&job)? {
            for name in [WORLD, SAVE, ZIP] {
                client.upload(rev, Some(id), name, &session.root().join(name))?;
            }
            commit["seed"] = json!(session.manifest.seed_name);
            commit["active"] = json!(session.manifest.active);
        }
        crate::check_cancel()?;
        client.call(commit)
    })();
    match result {
        Ok(receipt) => Ok(receipt),
        Err(error) => {
            // Never replay commit. The pointer may already have changed even
            // if the transport failed before the acknowledgement arrived.
            match client.call(json!({"op":"lookup","job":id})) {
                Ok(r) if r["status"] == "committed" => Ok(r),
                Ok(r) if r["status"] == "unknown" => Err(error),
                _ => {
                    if client
                        .call(json!({"op":"abort","revision":rev,"job":id}))
                        .is_err()
                    {
                        return Err(Error::new(
                            "unknown_result",
                            format!("Check job {id} with room lookup before retrying. {error}"),
                        ));
                    }
                    Err(error)
                }
            }
        }
    }
}
