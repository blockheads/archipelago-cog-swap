//! Generic Archipelago / MultiworldGG installation discovery and path resolution.
use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// How to launch Archipelago's `MultiServer`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerCommand {
    /// Frozen binary (e.g., `ArchipelagoServer.exe`, `MultiworldGGServer.exe`, `ArchipelagoServer`).
    Binary(PathBuf),
    /// Source checkout run via Python (`<python> <ap_root>/MultiServer.py`).
    PythonScript { python: PathBuf, script: PathBuf },
}

/// Resolved directories and entrypoints for any Archipelago-compatible installation.
#[derive(Clone, Debug)]
pub struct ApEnv {
    pub root: PathBuf,
    pub custom_worlds: PathBuf,
    pub players: PathBuf,
    pub output: PathBuf,
    pub patches: PathBuf,
    pub templates: PathBuf,
    pub python: Option<PathBuf>,
    pub server_cmd: Option<ServerCommand>,
}

impl ApEnv {
    /// Resolves standard Archipelago paths inside `root`, honoring `host.yaml` overrides where present.
    pub fn from_root(root: &Path, explicit_python: Option<&Path>) -> Result<Self> {
        if !root.is_dir() {
            return Err(Error::new(
                "invalid_ap_root",
                format!("Archipelago folder does not exist: {}", root.display()),
            ));
        }
        let root = crate::files::root(root)?;
        let mut players_rel = PathBuf::from("Players");
        let mut output_rel = PathBuf::from("output");

        let host_yaml = root.join("host.yaml");
        if let Ok(text) = std::fs::read_to_string(&host_yaml) {
            if let Some(p) = parse_host_yaml_field(&text, "player_files_path") {
                players_rel = PathBuf::from(p);
            }
            if let Some(o) = parse_host_yaml_field(&text, "output_path") {
                output_rel = PathBuf::from(o);
            }
        }

        let players = if players_rel.is_absolute() {
            players_rel
        } else {
            root.join(players_rel)
        };
        let output = if output_rel.is_absolute() {
            output_rel
        } else {
            root.join(output_rel)
        };

        let custom_worlds = root.join("custom_worlds");
        let patches = root.join("acs_patches");
        let templates = root.join("acs_templates");

        let python = explicit_python
            .map(PathBuf::from)
            .or_else(|| detect_python(&root));

        let server_cmd = detect_server_command(&root, python.as_deref());

        Ok(Self {
            root,
            custom_worlds,
            players,
            output,
            patches,
            templates,
            python,
            server_cmd,
        })
    }

    pub fn require_python(&self) -> Result<&Path> {
        self.python.as_deref().ok_or_else(|| {
            Error::new(
                "missing_python",
                "No Python interpreter found for the cog-swap engine. Set one with `acs setup --python <path>`.",
            )
        })
    }

    pub fn require_server_cmd(&self) -> Result<&ServerCommand> {
        self.server_cmd.as_ref().ok_or_else(|| {
            Error::new(
                "missing_multiserver",
                format!(
                    "No Archipelago MultiServer binary or MultiServer.py found in {}.",
                    self.root.display()
                ),
            )
        })
    }

    /// Launches the user's Archipelago / MultiworldGG Launcher directly from `ap_root`.
    /// When `patch_file` is provided (e.g. an `.apmc` or `.apbp`), it is passed to the launcher
    /// so Archipelago opens the right client and loads/patches it automatically.
    pub fn launch_launcher(&self, patch_file: Option<&Path>) -> Result<()> {
        let binaries = [
            "ArchipelagoLauncher.exe",
            "ArchipelagoLauncher",
            "MultiworldGGLauncher.exe",
            "MultiworldGGLauncher",
            "ArchipelagoLauncherDebug.exe",
        ];
        for b in binaries {
            let p = self.root.join(b);
            if p.is_file() {
                let mut cmd = std::process::Command::new(&p);
                if let Some(patch) = patch_file {
                    cmd.arg(patch);
                }
                cmd.current_dir(&self.root).spawn().map_err(|e| {
                    Error::new(
                        "launch_failed",
                        format!("Could not start {}: {e}", p.display()),
                    )
                })?;
                return Ok(());
            }
        }
        let script = self.root.join("Launcher.py");
        if script.is_file() {
            let py = self.require_python()?;
            let mut cmd = std::process::Command::new(py);
            cmd.arg(&script);
            if let Some(patch) = patch_file {
                cmd.arg(patch);
            }
            cmd.current_dir(&self.root).spawn().map_err(|e| {
                Error::new("launch_failed", format!("Could not start Launcher.py: {e}"))
            })?;
            return Ok(());
        }
        Err(Error::new(
            "missing_launcher",
            format!(
                "No Archipelago Launcher executable or Launcher.py found in {}.",
                self.root.display()
            ),
        ))
    }
}

/// Opens a folder in the OS file manager (Explorer / Finder / xdg-open).
pub fn open_folder(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(target_os = "windows")]
    let status = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let status = std::process::Command::new("xdg-open").arg(path).spawn();
    status.map_err(|e| Error::new("open_failed", format!("Could not open folder: {e}")))?;
    Ok(())
}

/// Attempts to locate an Archipelago or MultiworldGG installation automatically.
pub fn auto_detect() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![];
    if let Some(env_path) = std::env::var_os("ARCHIPELAGO_ROOT").map(PathBuf::from) {
        candidates.push(env_path);
    }
    #[cfg(target_os = "windows")]
    {
        candidates.push(PathBuf::from(r"C:\ProgramData\Archipelago"));
        candidates.push(PathBuf::from(r"C:\Program Files\Archipelago"));
        candidates.push(PathBuf::from(r"C:\ProgramData\MultiworldGG"));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join("Archipelago"));
        candidates.push(home.join("MultiworldGG"));
        candidates.push(home.join(".local/share/Archipelago"));
        candidates.push(home.join("Games/Archipelago"));
    }
    candidates.into_iter().find(|p| looks_like_ap_root(p))
}

pub fn looks_like_ap_root(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    dir.join("MultiServer.py").is_file()
        || dir.join("ArchipelagoServer.exe").is_file()
        || dir.join("ArchipelagoServer").is_file()
        || dir.join("MultiworldGGServer.exe").is_file()
        || dir.join("MultiworldGGServer").is_file()
        || dir.join("ArchipelagoLauncher.exe").is_file()
        || dir.join("ArchipelagoLauncher").is_file()
        || dir.join("MultiworldGGLauncher.exe").is_file()
        || dir.join("MultiworldGGLauncher").is_file()
        || dir.join("custom_worlds").is_dir()
}

fn detect_python(ap_root: &Path) -> Option<PathBuf> {
    let local_candidates = [
        ap_root.join(".venv/bin/python"),
        ap_root.join(".venv/bin/python3"),
        ap_root.join("venv/bin/python"),
        ap_root.join("venv/bin/python3"),
        ap_root.join(".venv/Scripts/python.exe"),
        ap_root.join("venv/Scripts/python.exe"),
    ];
    for c in local_candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    for name in ["python3", "python"] {
        if let Ok(out) = std::process::Command::new(name).arg("--version").output() {
            if out.status.success() {
                return Some(PathBuf::from(name));
            }
        }
    }
    None
}

fn detect_server_command(ap_root: &Path, python: Option<&Path>) -> Option<ServerCommand> {
    let binaries = [
        "ArchipelagoServer.exe",
        "ArchipelagoServer",
        "MultiworldGGServer.exe",
        "MultiworldGGServer",
    ];
    for b in binaries {
        let p = ap_root.join(b);
        if p.is_file() {
            return Some(ServerCommand::Binary(p));
        }
    }
    let script = ap_root.join("MultiServer.py");
    if script.is_file() {
        let py = python.map(PathBuf::from)?;
        return Some(ServerCommand::PythonScript { python: py, script });
    }
    None
}

/// Lightweight parser for top-level / nested scalar fields in Archipelago's `host.yaml`.
fn parse_host_yaml_field(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if let Some((k, rest)) = trimmed.split_once(':') {
            if k.trim() == key {
                let val = rest
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                if !val.is_empty() && val != "null" && val != "~" {
                    return Some(val.to_owned());
                }
            }
        }
    }
    None
}

/// Locates the `engine/` directory containing `acs_engine`.
pub fn find_engine_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![];
    if let Some(p) = explicit {
        candidates.push(p.to_path_buf());
    }
    if let Some(env_p) = std::env::var_os("ACS_ENGINE_DIR").map(PathBuf::from) {
        candidates.push(env_p);
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("engine"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("engine"));
            if let Some(up) = dir.parent() {
                candidates.push(up.join("engine"));
                if let Some(up2) = up.parent() {
                    candidates.push(up2.join("engine"));
                }
            }
        }
    }
    for c in candidates {
        if c.join("acs_engine/__main__.py").is_file() {
            return crate::files::root(&c);
        }
    }
    Err(Error::new(
        "missing_engine",
        "Could not locate the `engine/acs_engine` Python package. Pass `--engine-dir` or set `ACS_ENGINE_DIR`.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_source_checkout_and_host_yaml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("MultiServer.py"), "# mock").unwrap();
        std::fs::write(
            dir.path().join("host.yaml"),
            "general_options:\n  output_path: \"custom_out\"\n  player_files_path: 'MyPlayers'\n",
        )
        .unwrap();
        let env = ApEnv::from_root(dir.path(), Some(Path::new("python3"))).unwrap();
        assert!(env.output.ends_with("custom_out"));
        assert!(env.players.ends_with("MyPlayers"));
        assert!(matches!(
            env.server_cmd,
            Some(ServerCommand::PythonScript { .. })
        ));
    }
}
