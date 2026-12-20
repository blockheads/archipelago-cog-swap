//! The portable session is interpreted only by Desktop. The announced active
//! digest covers routing, versions and every active byte, independently of ZIP
//! compression, entry order and changes under pending/.
use crate::{
    engine::{EngineRunner, InspectResult},
    files, hash,
    pack::{self, PlayerSummary},
    uploads::{self, Kind},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};

pub const WORLD: &str = "current.archipelago";
pub const SAVE: &str = "current.apsave";
pub const ZIP: &str = "session.zip";
const META: &str = "session_meta.json";
const SETTINGS: &str = "inputs/settings.json";
const ENGINE: &str = "0.1.0";
const FORMAT: u32 = 1;
const MAX_ENTRIES: usize = 10_000;
const MAX_EXPANDED: u64 = 2 << 30;
const MAX_MANIFEST: u64 = 8 << 20;
pub const MAX_ZIP: u64 = 1 << 30;
type Roster = BTreeMap<String, (String, String)>;

fn invalid(msg: impl std::fmt::Display) -> Error {
    Error::new(
        "invalid_session",
        format!("{msg}. Check the room backup before proceeding."),
    )
}

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Digest {
    pub size: u64,
    pub hash: String,
}

impl Digest {
    pub fn file(path: &Path) -> Result<Self> {
        let (size, hash) = hash::file(path)?;
        Ok(Self { size, hash })
    }
}

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub engine: String,
    pub ap: Vec<u32>,
    pub seed_name: String,
    pub world: Option<Digest>,
    pub slots: Vec<PlayerSummary>,
    pub patch_owners: BTreeMap<String, u32>,
    pub files: BTreeMap<String, Digest>,
    pub active: String,
}

impl Manifest {
    fn content_digest(&self) -> Result<String> {
        let mut content = self.clone();
        content.active.clear();
        content.files.retain(|k, _| !k.starts_with("pending/"));
        if content.world.is_none() {
            if !content.files.is_empty()
                || !content.slots.is_empty()
                || !content.seed_name.is_empty()
                || !content.patch_owners.is_empty()
                || !content.ap.is_empty()
                || !content.engine.is_empty()
            {
                return Err(invalid("A draft cannot contain active files"));
            }
            return Ok(String::new());
        }
        Ok(blake3::hash(&serde_json::to_vec(&content)?)
            .to_hex()
            .to_string())
    }

    fn verify(&self, expected: &str, root: &Path) -> Result<()> {
        if self.format != FORMAT
            || self.active != expected
            || self.active != self.content_digest()?
        {
            return Err(invalid(
                "Unsupported package format or active content mismatch",
            ));
        }
        if self.world.is_none() {
            return Ok(());
        }
        if self.ap.len() != 3
            || self.engine.is_empty()
            || self.seed_name.is_empty()
            || self.slots.is_empty()
            || !self.files.contains_key(META)
            || !self.files.contains_key(SETTINGS)
        {
            return Err(invalid("Incomplete active session"));
        }
        let settings: serde_json::Value = files::read_json(&root.join(SETTINGS))?;
        if settings != serde_json::json!({"sm64_auto_update":false}) {
            return Err(invalid("Unsupported portable generation settings"));
        }
        let mut slots = BTreeSet::new();
        let mut names = BTreeSet::new();
        let meta: serde_json::Value = files::read_json(&root.join(META))?;
        if meta["seed"].as_u64().is_none()
            || meta["epoch"].as_u64().is_none()
            || !meta["history"].is_array()
            || meta["seed_name"] != self.seed_name
            || meta["players"].as_object().map(|p| p.len()) != Some(self.slots.len())
        {
            return Err(invalid("Missing original seed or incompatible metadata"));
        }
        for p in &self.slots {
            if p.slot == 0
                || !slots.insert(p.slot)
                || !names.insert(&p.name)
                || p.name.is_empty()
                || p.game.is_empty()
                || meta["players"][&p.name]["game"] != p.game
            {
                return Err(invalid("Invalid active roster"));
            }
        }
        for (path, slot) in &self.patch_owners {
            if !slots.contains(slot)
                || !self.files.contains_key(&format!("patches/{path}"))
                || pack::filename_slot(path).is_some_and(|s| s != *slot)
            {
                return Err(invalid(format!("Missing or misassigned patch {path}")));
            }
        }
        if self
            .files
            .keys()
            .filter(|n| n.starts_with("patches/"))
            .count()
            != self.patch_owners.len()
            || self
                .files
                .keys()
                .filter(|n| n.starts_with("Players/"))
                .count()
                != names.len()
        {
            return Err(invalid("Incomplete YAML or patch assignments"));
        }
        Ok(())
    }
}

fn input_kind(path: &str) -> Result<Kind> {
    if let Some(name) = path.strip_prefix("custom_worlds/") {
        if uploads::classify(name)? == Kind::World {
            return Ok(Kind::World);
        }
    } else if uploads::classify(path)? == Kind::Data {
        return Ok(Kind::Data);
    }
    Err(invalid(format!("Invalid generation dependency {path}")))
}

fn limit(name: &str) -> Result<u64> {
    files::relative(name)?;
    let path = name.strip_prefix("pending/").unwrap_or(name);
    if let Some(file) = path.strip_prefix("Players/") {
        if uploads::classify(file)? == Kind::Yaml {
            return Ok(Kind::Yaml.limit());
        }
    } else if name == SETTINGS {
        return Ok(1024);
    } else if let Some(input) = path.strip_prefix("inputs/") {
        return Ok(input_kind(input)?.limit());
    } else if let Some(file) = name.strip_prefix("pending/remove/") {
        if uploads::classify(file)? == Kind::Yaml {
            return Ok(1);
        }
    } else if name == META || name == "manifest.json" {
        return Ok(MAX_MANIFEST);
    } else if name.strip_prefix("patches/").is_some_and(pack::player_file) {
        return Ok(512 << 20);
    }
    Err(invalid(format!("Unexpected archive entry {name}")))
}

fn check_entries(entries: &BTreeMap<String, Digest>) -> Result<u64> {
    let mut total = 0;
    let mut seen = BTreeSet::new();
    if entries.len() >= MAX_ENTRIES {
        return Err(invalid("Too many files"));
    }
    for (name, file) in entries {
        if !seen.insert(files::fold(name)) || file.size > limit(name)? {
            return Err(invalid(format!("Duplicate or oversized entry {name}")));
        }
        total += file.size;
    }
    if total > MAX_EXPANDED {
        return Err(invalid("Session too large"));
    }
    Ok(total)
}

pub struct Session {
    dir: TempDir,
    pub manifest: Manifest,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JobResult {
    pub report: serde_json::Value,
    pub inspection: Option<InspectResult>,
}

impl Session {
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn draft() -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        Ok(Self {
            dir: builder.prefix("acs-session-").tempdir()?,
            manifest: Manifest {
                format: FORMAT,
                ..Default::default()
            },
        })
    }

    pub fn open(path: &Path, expected: &str) -> Result<Self> {
        if path.metadata()?.len() > MAX_ZIP {
            return Err(invalid("Oversized session.zip"));
        }
        let mut zip = ZipArchive::new(File::open(path)?).map_err(invalid)?;
        if zip.len() > MAX_ENTRIES || zip.has_duplicate_names() {
            return Err(invalid("Duplicate or excessive ZIP entries"));
        }
        zip.validate_header_consistency().map_err(invalid)?;
        let mut session = Self::draft()?;
        let root = session.dir.path();
        let mut seen = BTreeSet::new();
        let mut total = 0;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i).map_err(invalid)?;
            let name = std::str::from_utf8(entry.name_raw())
                .map_err(invalid)?
                .to_owned();
            let size = entry.size();
            if entry.is_dir()
                || entry.is_symlink()
                || entry.encrypted()
                || !matches!(entry.unix_mode().unwrap_or(0) & 0o170000, 0 | 0o100000)
                || !seen.insert(files::fold(&name))
                || size > limit(&name)?
            {
                return Err(invalid(format!("Invalid ZIP entry {name}")));
            }
            total += size;
            if total > MAX_EXPANDED + MAX_MANIFEST {
                return Err(invalid("Session too large"));
            }
            if fs2::available_space(root)? < size + (8 << 20) {
                return Err(Error::new(
                    "disk_full",
                    "Not enough space to extract the session.",
                ));
            }
            let dest = files::checked_join(root, &name)?;
            fs::create_dir_all(dest.parent().unwrap())?;
            let mut out = hash::Writer {
                inner: File::create_new(&dest)?,
                hasher: blake3::Hasher::new(),
            };
            if io::copy(&mut (&mut entry).take(size + 1), &mut out)? != size {
                return Err(invalid("ZIP entry size mismatch"));
            }
            if name != "manifest.json" {
                session.manifest.files.insert(
                    name,
                    Digest {
                        size,
                        hash: out.hasher.finalize().to_hex().to_string(),
                    },
                );
            }
        }
        let manifest: Manifest = files::read_json(&session.root().join("manifest.json"))?;
        if manifest.files != session.manifest.files {
            return Err(invalid("Missing file or entry digest mismatch"));
        }
        check_entries(&manifest.files)?;
        manifest.verify(expected, session.root())?;
        session.manifest = manifest;
        session.roster()?;
        Ok(session)
    }

    pub fn write(&mut self) -> Result<PathBuf> {
        check_entries(&self.manifest.files)?;
        self.manifest.active = self.manifest.content_digest()?;
        self.manifest.verify(&self.manifest.active, self.root())?;
        self.roster()?;
        let manifest = serde_json::to_vec(&self.manifest)?;
        if manifest.len() as u64 > MAX_MANIFEST {
            return Err(invalid("Manifest too large"));
        }
        let path = self.root().join(ZIP);
        let mut zip = ZipWriter::new(File::create(&path)?);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("manifest.json", opts).map_err(invalid)?;
        zip.write_all(&manifest)?;
        for (name, digest) in &self.manifest.files {
            let path = files::checked_join(self.root(), name)?;
            zip.start_file(name, opts).map_err(invalid)?;
            let mut out = hash::Writer {
                inner: &mut zip,
                hasher: blake3::Hasher::new(),
            };
            if io::copy(&mut File::open(path)?, &mut out)? != digest.size
                || out.hasher.finalize().to_hex().as_str() != digest.hash
            {
                return Err(invalid(format!("File changed while packaging {name}")));
            }
        }
        if zip.finish().map_err(invalid)?.metadata()?.len() > MAX_ZIP {
            return Err(invalid("Compressed session too large"));
        }
        Ok(path)
    }

    /// Pending YAMLs replace by filename. A different simultaneous proposal
    /// must first be explicitly discarded, including aliases for the same slot.
    pub fn propose(&mut self, name: &str, data: &[u8]) -> Result<bool> {
        let kind = uploads::classify(name)?;
        uploads::validate(kind, name, data)?;
        let path = match kind {
            Kind::Yaml => {
                // A host configuration is also YAML. Require player fields before
                // sharing any bytes. The engine verifies the full document locally.
                let text = std::str::from_utf8(data).map_err(|_| invalid("Expected UTF-8 YAML"))?;
                let (player, game) = crate::host::yaml_fields(text);
                if player.is_none() || game.is_none() {
                    return Err(Error::new(
                        "invalid_player",
                        format!(
                            "Choose a player YAML with a top-level name and game. Check {name}."
                        ),
                    ));
                }
                format!("Players/{name}")
            }
            Kind::World => format!("inputs/custom_worlds/{name}"),
            Kind::Data => format!("inputs/{name}"),
        };
        let pending = format!("pending/{path}");
        let digest = Digest {
            size: data.len() as u64,
            hash: blake3::hash(data).to_hex().to_string(),
        };
        if self.manifest.files.get(&pending) == Some(&digest) {
            return Ok(false);
        }
        if self.manifest.files.contains_key(&pending)
            || self
                .manifest
                .files
                .contains_key(&format!("pending/remove/{name}"))
        {
            return Err(Error::new(
                "conflict",
                format!(
                    "A different change to {name} is pending. Review and undo it before replacing."
                ),
            ));
        }
        if self.manifest.files.get(&path) == Some(&digest) {
            return Ok(false);
        }
        files::write_new(&files::checked_join(self.root(), &pending)?, data)?;
        self.manifest.files.insert(pending.clone(), digest);
        if let Err(e) = self.roster() {
            self.undo(&pending)?;
            return Err(e);
        }
        Ok(true)
    }

    pub fn remove(&mut self, name: &str) -> Result<()> {
        if uploads::classify(name)? != Kind::Yaml
            || !self.manifest.files.contains_key(&format!("Players/{name}"))
            || self
                .manifest
                .files
                .contains_key(&format!("pending/Players/{name}"))
        {
            return Err(invalid("Choose an active YAML without a pending change"));
        }
        let marker = format!("pending/remove/{name}");
        let path = self.root().join(&marker);
        files::write_new(&path, b"-")?;
        self.manifest.files.insert(marker, Digest::file(&path)?);
        Ok(())
    }

    pub fn undo(&mut self, path: &str) -> Result<()> {
        if !path.starts_with("pending/") || self.manifest.files.remove(path).is_none() {
            return Err(invalid("Choose a pending change to undo"));
        }
        fs::remove_file(files::checked_join(self.root(), path)?)?;
        Ok(())
    }

    pub fn roster(&self) -> Result<Roster> {
        let mut roster = BTreeMap::new();
        let mut names = BTreeSet::new();
        let mut paths = BTreeMap::new();
        for path in self.manifest.files.keys() {
            let target = path.strip_prefix("pending/").unwrap_or(path);
            if paths
                .insert(files::fold(target), target)
                .is_some_and(|other| other != target)
            {
                return Err(invalid("Pending and active filenames differ only in case"));
            }
            if let Some(name) = path.strip_prefix("pending/remove/") {
                if !self.manifest.files.contains_key(&format!("Players/{name}"))
                    || self
                        .manifest
                        .files
                        .contains_key(&format!("pending/Players/{name}"))
                {
                    return Err(invalid("Conflicting removal"));
                }
            }
            let Some(file) = path
                .strip_prefix("Players/")
                .or_else(|| path.strip_prefix("pending/Players/"))
            else {
                continue;
            };
            if self
                .manifest
                .files
                .contains_key(&format!("pending/remove/{file}"))
                || (path.starts_with("Players/")
                    && self.manifest.files.contains_key(&format!("pending/{path}")))
            {
                continue;
            }
            let yaml = fs::read_to_string(self.root().join(path))?;
            let summary = crate::host::parse_yaml_summary(&yaml, file);
            if !names.insert(summary.0.clone()) {
                return Err(Error::new(
                    "conflict",
                    format!(
                        "Two YAMLs propose changes to {}. Review the roster.",
                        summary.0
                    ),
                ));
            }
            roster.insert(file.to_owned(), summary);
        }
        Ok(roster)
    }

    pub fn verify_world(&self) -> Result<()> {
        if let Some(world) = &self.manifest.world {
            if &Digest::file(&self.root().join(WORLD))? != world {
                return Err(invalid("World and session.zip do not match"));
            }
        }
        Ok(())
    }

    pub fn worlds(&self, pending: bool) -> BTreeMap<String, String> {
        self.manifest
            .files
            .iter()
            .filter(|(path, _)| {
                path.starts_with("inputs/custom_worlds/")
                    || (pending && path.starts_with("pending/inputs/custom_worlds/"))
            })
            .map(|(path, file)| (path.clone(), file.hash.clone()))
            .collect()
    }

    /// Materialize the reviewed changes in a private, throw-away directory.
    /// Never repackage this directory as a pending-only edit.
    pub fn prepare(&self, approved: &BTreeSet<String>) -> Result<()> {
        self.verify_world()?;
        self.require_consent(approved, true)?;
        let root = self.root();
        let required = check_entries(&self.manifest.files)? * 2 + (64 << 20);
        if fs2::available_space(root)? < required {
            return Err(Error::new(
                "disk_full",
                format!("Free at least {} for generation.", crate::size(required)),
            ));
        }
        let roster = self.roster()?;
        if roster.is_empty() {
            return Err(invalid("No players proposed"));
        }
        files::write_json(&root.join("review.json"), &roster)?;
        for name in self
            .manifest
            .files
            .keys()
            .filter_map(|p| p.strip_prefix("pending/"))
        {
            if let Some(file) = name.strip_prefix("remove/") {
                fs::remove_file(root.join("Players").join(file))?;
            } else {
                let dest = files::checked_join(root, name)?;
                fs::create_dir_all(dest.parent().unwrap())?;
                fs::copy(root.join("pending").join(name), dest)?;
            }
        }
        for (name, path) in files::walk(&root.join("inputs"))? {
            if name != "settings.json" {
                uploads::validate(input_kind(&name)?, &name, &fs::read(path)?)?;
            }
        }
        files::write_json(
            &root.join(SETTINGS),
            &serde_json::json!({"sm64_auto_update":false}),
        )?;
        Ok(())
    }

    pub fn require_consent(&self, approved: &BTreeSet<String>, pending: bool) -> Result<()> {
        for (name, digest) in self.worlds(pending) {
            if !approved.contains(&digest) {
                return Err(Error::new(
                    "consent_required",
                    format!("Review {name} before using this APWorld. BLAKE3 {digest}"),
                ));
            }
        }
        Ok(())
    }

    pub fn run(
        &mut self,
        engine: &EngineRunner,
        ap: &Path,
        action: &str,
        seed: Option<u64>,
        recovery: &Path,
    ) -> Result<serde_json::Value> {
        let version: serde_json::Value = files::read_json(&ap.join("manifest.json"))
            .map_err(|_| invalid("Choose an Archipelago install with a versioned manifest.json"))?;
        let ap_version: Vec<u32> = serde_json::from_value(version["version"].clone())?;
        if ap_version.len() != 3
            || (action != "generate"
                && (ap_version != self.manifest.ap || self.manifest.engine != ENGINE))
        {
            return Err(invalid(format!(
                "This swap requires AP {:?} and ACS engine {}",
                self.manifest.ap, self.manifest.engine
            )));
        }
        self.verify_world()?;
        fs::create_dir_all(recovery)?;
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let raw = builder.prefix("generation-").tempdir_in(recovery)?.keep();
        let root = self.root();
        let (ap_s, root_s, raw_s) = (
            ap.to_string_lossy(),
            root.to_string_lossy(),
            raw.to_string_lossy(),
        );
        let mut args = vec![
            "desktop",
            action,
            "--ap-root",
            &ap_s,
            "--workspace",
            &root_s,
            "--engine",
            ENGINE,
            "--recovery",
            &raw_s,
        ];
        let seed = seed.map(|s| s.to_string());
        if let Some(ref s) = seed {
            args.extend(["--seed", s]);
        }
        let job: JobResult = engine.run(&args)?;
        if action == "preview" {
            return Ok(job.report);
        }
        let info = job
            .inspection
            .ok_or_else(|| invalid("Missing generated roster"))?;
        let mut manifest = Manifest {
            format: FORMAT,
            ap: ap_version,
            engine: ENGINE.into(),
            seed_name: info.seed_name.unwrap_or_default(),
            slots: info.active_players,
            patch_owners: info.patch_owners.unwrap_or_default(),
            world: Some(Digest::file(&root.join(WORLD))?),
            ..Default::default()
        };
        for folder in ["Players", "inputs", "patches"] {
            for (name, path) in files::walk(&root.join(folder))? {
                if folder == "patches" && !manifest.patch_owners.contains_key(&name) {
                    continue;
                }
                manifest
                    .files
                    .insert(format!("{folder}/{name}"), Digest::file(&path)?);
            }
        }
        manifest
            .files
            .insert(META.into(), Digest::file(&root.join(META))?);
        self.manifest = manifest;
        self.write()?;
        Ok(job.report)
    }
}
