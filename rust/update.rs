//! Only the official standalone executable is installed. It contains the matching engine.
use archipelago_cog_swap::{config, files::Lock, Error, Result};
use reqwest::blocking::{Client, Response};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path, process::Command, time::Duration};

const REPOSITORY: &str = "blockheads/archipelago-cog-swap";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const MAX_BINARY: u64 = 128 * 1024 * 1024;

fn problem(message: impl Into<String>) -> Error {
    Error::new("update_failed", message)
}

fn asset_name() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("acs-linux-x86_64"),
        ("windows", "x86_64") => Ok("acs-windows-x86_64.exe"),
        _ => Err(problem(
            "Updates are available for x86-64 Linux and Windows.",
        )),
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Update {
    pub version: Version,
    size: u64,
    sha256: [u8; 32],
}

impl Release {
    fn select(self, current: &Version, target: &str) -> Result<Option<Update>> {
        if self.draft || self.prerelease {
            return Ok(None);
        }
        let version = self
            .tag_name
            .strip_prefix('v')
            .and_then(|s| Version::parse(s).ok())
            .ok_or_else(|| problem("Unexpected release tag."))?;
        if !version.pre.is_empty() || !version.build.is_empty() || version <= *current {
            return Ok(None);
        }
        let mut matches = self.assets.into_iter().filter(|a| a.name == target);
        let asset = matches
            .next()
            .ok_or_else(|| problem(format!("Release v{version} has no {target}.")))?;
        if matches.next().is_some() || !(1..=MAX_BINARY).contains(&asset.size) {
            return Err(problem("Invalid release asset or file size."));
        }
        let digest = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .ok_or_else(|| problem("The release has no SHA-256 digest."))?;
        let mut sha256 = [0; 32];
        hex::decode_to_slice(digest, &mut sha256)
            .map_err(|_| problem("The release has an invalid SHA-256 digest."))?;
        Ok(Some(Update {
            version,
            size: asset.size,
            sha256,
        }))
    }
}

fn get(url: &str, timeout: u64) -> Result<Response> {
    // Reuse iroh's Rustls provider, including when checking before a tunnel starts.
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .https_only(true)
        .user_agent(concat!("archipelago-cog-swap/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(timeout))
        .build()
        .and_then(|client| client.get(url).send())
        .and_then(Response::error_for_status)
        .map_err(|e| {
            problem(format!(
                "Could not reach the GitHub release. {}",
                e.without_url()
            ))
        })
}

pub fn check() -> Result<Option<Update>> {
    let target = asset_name()?;
    let mut bytes = Vec::new();
    get(
        &format!("https://api.github.com/repos/{REPOSITORY}/releases/latest"),
        12,
    )?
    .take(1024 * 1024)
    .read_to_end(&mut bytes)?;
    let release: Release = serde_json::from_slice(&bytes)?;
    release.select(&Version::parse(CURRENT).unwrap(), target)
}

impl Update {
    fn verify(&self, bytes: &[u8]) -> Result<()> {
        if bytes.len() as u64 != self.size || Sha256::digest(bytes)[..] != self.sha256 {
            return Err(problem("Update download failed its size or SHA-256 check."));
        }
        Ok(())
    }

    pub fn install(&self, restart: bool) -> Result<()> {
        let _lock = Lock::take(&config::directory()?.join("update.lock"))?;
        let exe = std::env::current_exe()?.canonicalize()?;
        let parent = exe
            .parent()
            .ok_or_else(|| problem("Cannot locate the ACS folder."))?;
        let stage = tempfile::Builder::new()
            .prefix(".acs-update-")
            .tempdir_in(parent)
            .map_err(|e| problem(format!("Cannot write to the ACS folder. {e}")))?;
        let name = asset_name()?;
        let candidate = stage.path().join(name);
        let url = format!(
            "https://github.com/{REPOSITORY}/releases/download/v{}/{name}",
            self.version
        );
        let mut bytes = Vec::new();
        get(&url, 120)?
            .take(self.size + 1)
            .read_to_end(&mut bytes)?;
        self.verify(&bytes)?;
        fs::write(&candidate, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))?;
        }
        verify_version(&candidate, &self.version.to_string())?;
        // An older instance must not replace an installation another process just updated.
        verify_version(&exe, CURRENT)?;
        if let Err(error) = replace(&exe, &candidate) {
            // A failed Windows restore must leave the recovery copy available.
            if !exe.exists() && stage.path().join("previous.exe").is_file() {
                let backup = stage.keep().join("previous.exe");
                return Err(problem(format!(
                    "Could not restore ACS. The previous executable is at {}. {error}",
                    backup.display()
                )));
            }
            return Err(error);
        }
        if restart {
            Command::new(&exe).arg("gui").spawn().map_err(|e| {
                problem(format!(
                    "Updated to v{}. Reopen ACS manually. {e}",
                    self.version
                ))
            })?;
        }
        Ok(())
    }
}

fn verify_version(path: &Path, expected: &str) -> Result<()> {
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let output = cmd.arg("--version").output()?;
    if !output.status.success()
        || String::from_utf8_lossy(&output.stdout).trim()
            != format!("{} {expected}", env!("CARGO_PKG_NAME"))
    {
        return Err(problem(format!(
            "Expected ACS v{expected}. The executable failed its version check."
        )));
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace(_exe: &Path, candidate: &Path) -> Result<()> {
    self_replace::self_replace(candidate)?;
    Ok(())
}

#[cfg(windows)]
fn replace(exe: &Path, candidate: &Path) -> Result<()> {
    // Windows moves the running file aside before installing. Keep a recovery
    // copy on the same volume until the new file is in place.
    let backup = candidate.with_file_name("previous.exe");
    fs::copy(exe, &backup)?;
    if let Err(e) = self_replace::self_replace(candidate) {
        if !exe.exists() {
            fs::rename(&backup, exe)?;
        }
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release() -> Release {
        serde_json::from_value(serde_json::json!({
            "tag_name": "v0.2.10", "draft": false, "prerelease": false,
            "assets": [
                {"name":"acs-host-linux-x86_64.tar.gz","size":2,"digest":null},
                {"name":"acs-windows-x86_64.exe","size":1,"digest":format!("sha256:{}", "ab".repeat(32))},
                {"name":"acs-linux-x86_64","size":3,"digest":"sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}
            ]
        })).unwrap()
    }

    fn select(r: Release) -> Result<Option<Update>> {
        r.select(&Version::new(0, 2, 9), "acs-linux-x86_64")
    }

    #[test]
    fn selects_exact_binary_and_requires_verified_bytes() {
        let update = select(release()).unwrap().unwrap();
        assert_eq!(update.version, Version::new(0, 2, 10));
        update.verify(b"abc").unwrap();
        assert!(update.verify(b"ab").is_err());
        assert!(update.verify(b"abd").is_err());
        assert!(update.verify(b"abcd").is_err());
        let windows = release()
            .select(&Version::new(0, 2, 9), "acs-windows-x86_64.exe")
            .unwrap()
            .unwrap();
        assert_eq!(windows.size, 1);
    }

    #[test]
    fn no_downgrades_drafts_or_prereleases() {
        for tag in ["v0.2.8", "v0.2.9", "v0.3.0-rc.1", "v9.0.0+build"] {
            assert!(select(Release {
                tag_name: tag.into(),
                ..release()
            })
            .unwrap()
            .is_none());
        }
        assert!(select(Release {
            draft: true,
            ..release()
        })
        .unwrap()
        .is_none());
        assert!(select(Release {
            prerelease: true,
            ..release()
        })
        .unwrap()
        .is_none());
        assert!(select(Release {
            tag_name: "../invalid".into(),
            ..release()
        })
        .is_err());
    }

    #[test]
    fn rejects_ambiguous_or_incomplete_releases() {
        let mut r = release();
        r.assets.pop();
        assert!(select(r).is_err());
        let mut r = release();
        r.assets.push(release().assets.pop().unwrap());
        assert!(select(r).is_err());
        for digest in [None, Some("sha256:xyz".into()), Some("md5:123".into())] {
            let mut r = release();
            r.assets.last_mut().unwrap().digest = digest;
            assert!(select(r).is_err());
        }
        for size in [0, MAX_BINARY + 1] {
            let mut r = release();
            r.assets.last_mut().unwrap().size = size;
            assert!(select(r).is_err());
        }
    }

    #[test]
    fn replace_disposable_executable() {
        // Exercise the OS-specific replacement from a running copy only.
        let exe = std::env::current_exe().unwrap();
        let name = format!("acs-test-copy{}", std::env::consts::EXE_SUFFIX);
        if exe.file_name().unwrap() == name.as_str() {
            let candidate = exe.with_file_name("test-payload");
            assert_eq!(fs::read(&candidate).unwrap(), b"replacement");
            replace(&exe, &candidate).unwrap();
            return;
        }
        let temp = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
        let copy = temp.path().join(name);
        fs::copy(&exe, &copy).unwrap();
        fs::write(temp.path().join("test-payload"), b"replacement").unwrap();
        let output = Command::new(&copy)
            .args(["--exact", "update::tests::replace_disposable_executable"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read(&copy).unwrap(), b"replacement");
    }
}
