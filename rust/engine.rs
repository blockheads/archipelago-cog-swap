//! Subprocess JSON IPC bridge between the Rust `acs` host and the Python `acs_engine`.
use crate::{pack::PlayerSummary, Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InspectResult {
    pub seed_name: Option<String>,
    pub player_count: usize,
    pub active_players: Vec<PlayerSummary>,
    #[serde(default)]
    pub patch_owners: Option<std::collections::BTreeMap<String, u32>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GeneratedPatch {
    pub file: String,
    pub path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GeneratedPlayer {
    pub name: String,
    pub game: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GenerateResult {
    pub epoch: u32,
    pub seed_name: Option<String>,
    pub multidata: String,
    pub save: String,
    #[serde(default)]
    pub patches: Vec<GeneratedPatch>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub players: Vec<GeneratedPlayer>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CogSwapReport {
    pub dry_run: bool,
    pub epoch: u32,
    pub seed_name: Option<String>,
    pub continuing: Vec<String>,
    pub swapped: Vec<String>,
    pub joining: Vec<String>,
    pub departing: Vec<String>,
    pub open_locations: usize,
    pub filler_added: usize,
    pub filler_trimmed: usize,
    pub traps_trimmed: usize,
    pub useful_trimmed: usize,
    pub overflow_granted: usize,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub multidata: Option<String>,
    #[serde(default)]
    pub save: Option<String>,
    #[serde(default)]
    pub backup_dir: Option<String>,
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    error: Option<String>,
    #[serde(rename = "type")]
    err_type: Option<String>,
}

#[derive(Clone, Debug)]
pub struct EngineRunner {
    pub python: PathBuf,
    pub engine_dir: PathBuf,
    // The GUI can clone a runner for a background job. Keep its files until
    // the last subprocess has finished.
    _bundle: Option<Arc<tempfile::TempDir>>,
}

impl EngineRunner {
    pub fn new(python: PathBuf, engine_dir: PathBuf) -> Self {
        Self {
            python,
            engine_dir,
            _bundle: None,
        }
    }

    pub fn resolve(python: PathBuf, custom: Option<&Path>) -> Result<Self> {
        if let Some(path) = custom
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("ACS_ENGINE_DIR").map(PathBuf::from))
        {
            if !path.join("acs_engine/__main__.py").is_file() {
                return Err(Error::new("missing_engine", "The selected engine folder has no acs_engine package. Clear the override to use the built-in engine."));
            }
            return Ok(Self::new(python, crate::files::root(&path)?));
        }
        Self::bundled(python)
    }

    fn bundled(python: PathBuf) -> Result<Self> {
        let dir = tempfile::Builder::new().prefix("acs-engine-").tempdir()?;
        let package = dir.path().join("acs_engine");
        fs::create_dir(&package)?;
        macro_rules! unpack {
            ($($file:literal),+) => {
                $(fs::write(package.join($file), include_bytes!(concat!("../engine/acs_engine/", $file)))?;)+
            };
        }
        unpack!(
            "__init__.py",
            "__main__.py",
            "ap_loader.py",
            "artifacts.py",
            "desktop.py",
            "generation.py",
            "rebalance.py",
            "state.py",
            "swap_world.py"
        );
        Ok(Self {
            python,
            engine_dir: dir.path().to_path_buf(),
            _bundle: Some(Arc::new(dir)),
        })
    }

    pub(crate) fn run<T: serde::de::DeserializeOwned>(&self, args: &[&str]) -> Result<T> {
        let mut cmd = Command::new(&self.python);
        cmd.arg("-m").arg("acs_engine").args(args);

        let py_path = match std::env::var_os("PYTHONPATH") {
            Some(existing) if !existing.is_empty() => {
                let mut paths = vec![self.engine_dir.clone()];
                paths.extend(std::env::split_paths(&existing));
                std::env::join_paths(paths).map_err(|e| Error::new("env_error", e.to_string()))?
            }
            _ => self.engine_dir.as_os_str().to_os_string(),
        };
        cmd.env("PYTHONPATH", py_path).env("PYTHONSAFEPATH", "1");

        let output = cmd.output().map_err(|e| {
            Error::new(
                "engine_exec_failed",
                format!("Failed to launch {}: {e}", self.python.display()),
            )
        })?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        // Archipelago worlds occasionally print log lines before our final JSON envelope line.
        let json_line = stdout
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))
            .unwrap_or(stdout.trim());

        if json_line.is_empty() {
            return Err(Error::new(
                "engine_failed",
                format!(
                    "acs_engine exited with {} and no output.\n{}",
                    output.status,
                    stderr.trim()
                ),
            ));
        }

        let env: Envelope<T> = serde_json::from_str(json_line).map_err(|e| {
            Error::new(
                "engine_bad_json",
                format!(
                    "Could not parse acs_engine output ({e}).\nstdout: {}\nstderr: {}",
                    stdout.trim(),
                    stderr.trim()
                ),
            )
        })?;

        if env.ok {
            env.result
                .ok_or_else(|| Error::new("engine_bad_json", "Missing result in engine response."))
        } else {
            let kind = env.err_type.unwrap_or_else(|| "EngineError".into());
            let msg = env.error.unwrap_or_else(|| "Unknown engine error.".into());
            Err(Error::new("engine_error", format!("{kind}: {msg}")))
        }
    }

    pub fn inspect(
        &self,
        ap_root: Option<&Path>,
        multidata: &Path,
        save: Option<&Path>,
    ) -> Result<InspectResult> {
        let md_s = multidata.to_string_lossy();
        let ap_s = ap_root.map(|p| p.to_string_lossy().into_owned());
        let sv_s = save.map(|p| p.to_string_lossy().into_owned());
        let mut args: Vec<&str> = vec!["inspect", "--multidata", &md_s];
        if let Some(a) = &ap_s {
            args.extend(["--ap-root", a.as_str()]);
        }
        if let Some(s) = &sv_s {
            args.extend(["--save", s.as_str()]);
        }
        self.run(&args)
    }

    pub fn generate(
        &self,
        ap_root: &Path,
        players_dir: &Path,
        out_dir: &Path,
        meta: &Path,
        seed: Option<u64>,
    ) -> Result<GenerateResult> {
        let ap_s = ap_root.to_string_lossy();
        let pl_s = players_dir.to_string_lossy();
        let out_s = out_dir.to_string_lossy();
        let meta_s = meta.to_string_lossy();
        let seed_s = seed.map(|s| s.to_string());
        let mut args: Vec<&str> = vec![
            "generate",
            "--ap-root",
            &ap_s,
            "--players-dir",
            &pl_s,
            "--out-dir",
            &out_s,
            "--meta",
            &meta_s,
        ];
        if let Some(sd) = &seed_s {
            args.extend(["--seed", sd.as_str()]);
        }
        self.run(&args)
    }

    /// Copies a multiworld generated outside acs (and its `.apsave`) into the session.
    #[allow(clippy::too_many_arguments)]
    pub fn import_game(
        &self,
        game: &Path,
        save: Option<&Path>,
        seed: Option<u128>,
        yaml_dirs: &[PathBuf],
        players_dir: &Path,
        out_dir: &Path,
        meta: &Path,
    ) -> Result<GenerateResult> {
        let game_s = game.to_string_lossy();
        let sv_s = save.map(|p| p.to_string_lossy().into_owned());
        let pl_s = players_dir.to_string_lossy();
        let out_s = out_dir.to_string_lossy();
        let meta_s = meta.to_string_lossy();
        let dirs: Vec<String> = yaml_dirs
            .iter()
            .map(|d| d.to_string_lossy().into_owned())
            .collect();
        let mut args: Vec<&str> = vec![
            "import",
            "--game",
            &game_s,
            "--players-dir",
            &pl_s,
            "--out-dir",
            &out_s,
            "--meta",
            &meta_s,
        ];
        if let Some(s) = &sv_s {
            args.extend(["--save", s.as_str()]);
        }
        let seed_s = seed.map(|n| n.to_string());
        if let Some(seed) = seed_s.as_deref() {
            args.extend(["--seed", seed]);
        }
        for d in &dirs {
            args.extend(["--yaml-dir", d.as_str()]);
        }
        self.run(&args)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn cog_swap(
        &self,
        ap_root: &Path,
        multidata: &Path,
        save: Option<&Path>,
        players_dir: &Path,
        out_dir: &Path,
        meta: &Path,
        dry_run: bool,
        seed: Option<u64>,
    ) -> Result<CogSwapReport> {
        let ap_s = ap_root.to_string_lossy();
        let md_s = multidata.to_string_lossy();
        let sv_s = save.map(|p| p.to_string_lossy().into_owned());
        let pl_s = players_dir.to_string_lossy();
        let out_s = out_dir.to_string_lossy();
        let meta_s = meta.to_string_lossy();
        let seed_s = seed.map(|s| s.to_string());

        let mut args: Vec<&str> = vec![
            "cog-swap",
            "--ap-root",
            &ap_s,
            "--multidata",
            &md_s,
            "--players-dir",
            &pl_s,
            "--out-dir",
            &out_s,
            "--meta",
            &meta_s,
        ];
        if let Some(s) = &sv_s {
            args.extend(["--save", s.as_str()]);
        }
        if dry_run {
            args.push("--dry-run");
        }
        if let Some(sd) = &seed_s {
            args.extend(["--seed", sd.as_str()]);
        }
        self.run(&args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_python() -> &'static str {
        for cand in ["python3", "python"] {
            if Command::new(cand)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return cand;
            }
        }
        "python3"
    }

    #[test]
    fn built_in_engine_matches_source_and_lives_as_long_as_the_runner() {
        let runner = EngineRunner::bundled(PathBuf::from(test_python())).unwrap();
        let dir = runner.engine_dir.clone();
        let clone = runner.clone();
        drop(runner);
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("engine/acs_engine");
        for entry in fs::read_dir(source).unwrap() {
            let file = entry.unwrap();
            if file.path().extension().is_some_and(|ext| ext == "py") {
                assert_eq!(
                    fs::read(file.path()).unwrap(),
                    fs::read(dir.join("acs_engine").join(file.file_name())).unwrap()
                );
            }
        }
        drop(clone);
        assert!(!dir.exists());
    }

    #[test]
    fn rust_python_ipc_inspect_roundtrip() {
        let py = test_python();
        let engine_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("engine");
        let tmp = tempfile::tempdir().unwrap();
        let md_path = tmp.path().join("test.archipelago");

        // Create a valid .archipelago using our Python helper, then inspect it via EngineRunner.
        let status = Command::new(py)
            .env("PYTHONPATH", &engine_dir)
            .arg("-c")
            .arg(format!(
                "from pathlib import Path; \
                 from acs_engine.ap_loader import FallbackNetworkSlot; \
                 from acs_engine.state import save_multidata; \
                 save_multidata(Path({:?}), {{'seed_name':'IPC_TEST','slot_info':{{1:FallbackNetworkSlot('Alice','Hollow Knight')}},'connect_names':{{'Alice':(0,1)}},'locations':{{1:{{1:(1,1,1),2:(2,1,0)}}}},'slot_data':{{1:{{}}}},'precollected_items':{{1:[]}}}})",
                md_path.to_string_lossy()
            ))
            .status()
            .unwrap();
        assert!(status.success());

        let runner = EngineRunner::new(PathBuf::from(py), engine_dir);
        let res = runner.inspect(None, &md_path, None).unwrap();
        assert_eq!(res.seed_name.as_deref(), Some("IPC_TEST"));
        assert_eq!(res.player_count, 1);
        assert_eq!(res.active_players[0].name, "Alice");
        assert_eq!(res.active_players[0].checks_total, 2);

        let embedded = EngineRunner::bundled(PathBuf::from(py)).unwrap();
        let result = embedded.inspect(None, &md_path, None).unwrap();
        assert_eq!(result.seed_name, res.seed_name);
    }
}
