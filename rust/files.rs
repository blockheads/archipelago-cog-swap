//! Safe path handling, atomic JSON/file writes, directory walks, and folder locks.
use crate::{check_cancel, Error, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

pub fn fold(s: &str) -> String {
    s.to_lowercase()
}

/// Validates a cross-platform safe relative path: `/`-separated, no traversal, no reserved Windows names.
pub fn relative(s: &str) -> Result<()> {
    let bad = s.is_empty()
        || s.len() > 2048
        || s.split('/').any(|p| {
            let stem = fold(p.split('.').next().unwrap_or_default());
            p.is_empty()
                || p == "."
                || p == ".."
                || p.ends_with(['.', ' '])
                || p.chars()
                    .any(|c| c.is_control() || "\\:<>\"|?*".contains(c))
                || ["con", "prn", "aux", "nul"].contains(&stem.as_str())
                || (stem.len() == 4
                    && (stem.starts_with("com") || stem.starts_with("lpt"))
                    && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        });
    if bad {
        return Err(Error::new("invalid_path", format!("Unsafe path: {s:?}")));
    }
    Ok(())
}

/// Validates a single filename (no directory separators, traversal, or reserved characters).
pub fn safe_filename(name: &str) -> Result<()> {
    if name.contains('/') || name.contains('\\') {
        return Err(Error::new(
            "invalid_path",
            format!("Filename must not contain path separators: {name:?}"),
        ));
    }
    relative(name)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let read = || -> Result<T> { Ok(serde_json::from_slice(&fs::read(path)?)?) };
    read().map_err(|e| Error::new(&e.code, format!("{}: {}", short(path), e.message)))
}

fn short(path: &Path) -> String {
    let mut last: Vec<_> = path
        .iter()
        .rev()
        .take(2)
        .map(|c| c.to_string_lossy())
        .collect();
    last.reverse();
    last.join("/")
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

/// Do not follow a local link when resolving a peer-controlled path.
pub fn checked_join(root: &Path, rel: &str) -> Result<PathBuf> {
    relative(rel)?;
    let mut path = root.to_owned();
    for part in rel.split('/') {
        if path.is_symlink() {
            return Err(Error::new(
                "invalid_path",
                format!("Symlink in path: {rel}"),
            ));
        }
        path.push(part);
    }
    if path.is_symlink() {
        return Err(Error::new(
            "invalid_path",
            format!("Symlink in path: {rel}"),
        ));
    }
    Ok(path)
}

/// Atomically create a file. Identical retries succeed without replacing it.
pub fn write_new(path: &Path, bytes: &[u8]) -> Result<bool> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::new("invalid_path", "No parent folder."))?;
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    match temp.persist_noclobber(path) {
        Ok(_) => Ok(false),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !path.is_symlink()
                && path.is_file()
                && fs::metadata(path)?.len() == bytes.len() as u64
                && fs::read(path)? == bytes
            {
                Ok(true)
            } else {
                Err(Error::new(
                    "file_conflict",
                    format!("A different file already exists at {}.", path.display()),
                ))
            }
        }
        Err(e) => Err(e.error.into()),
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::new("invalid_path", "No parent folder."))?;
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| Error::from(e.error))?;
    Ok(())
}

pub fn walk(root: &Path) -> Result<BTreeMap<String, PathBuf>> {
    fn go(dir: &Path, rel: &str, out: &mut BTreeMap<String, PathBuf>) -> Result<()> {
        check_cancel()?;
        for e in fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let meta = e.file_type()?;
            if meta.is_dir() {
                go(&e.path(), &path, out)?;
            } else if meta.is_file() {
                out.insert(path, e.path());
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    if root.is_dir() && !root.is_symlink() {
        go(root, "", &mut out)?;
    }
    Ok(out)
}

pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // A concurrent process spawn can keep a duplicate open until exec.
        // Release the deployment lock when this guard leaves scope.
        let _ = self.0.unlock();
    }
}

impl Lock {
    pub fn take(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let f = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        f.try_lock()
            .map_err(|_| Error::new("busy", "Another acs command is using this folder."))?;
        Ok(Self(f))
    }
}

pub fn separate(a: &Path, b: &Path) -> Result<()> {
    if a.starts_with(b) || b.starts_with(a) {
        return Err(Error::new(
            "overlapping_paths",
            "The Archipelago folder and store folder must not be inside one another.",
        ));
    }
    Ok(())
}

pub fn root(path: &Path) -> Result<PathBuf> {
    path.canonicalize().map_err(|e| {
        Error::new(
            "missing_path",
            format!("Cannot open {}: {e}.", path.display()),
        )
    })
}

pub fn same_drive(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(a), fs::metadata(b)) {
            (Ok(x), Ok(y)) => x.dev() == y.dev(),
            _ => true,
        }
    }
    #[cfg(not(unix))]
    {
        a.components().next() == b.components().next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn lock_releases_even_if_a_child_still_has_the_descriptor() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("lock");
        let lock = Lock::take(&path).unwrap();
        let _inherited = lock.0.try_clone().unwrap();
        assert!(Lock::take(&path).is_err());
        drop(lock);
        Lock::take(&path).unwrap();
    }

    #[test]
    fn rejects_unsafe_paths() {
        assert!(relative("../secret.apworld").is_err());
        assert!(relative("/abs/path").is_err());
        assert!(relative("a\\b").is_err());
        assert!(relative("CON.yaml").is_err());
        assert!(safe_filename("a/b.yaml").is_err());
        assert!(safe_filename("alice.yaml").is_ok());
        assert!(relative("custom_worlds/hollow_knight.apworld").is_ok());
    }

    #[test]
    fn atomic_json_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/data.json");
        write_json(&p, &vec!["a", "b"]).unwrap();
        let got: Vec<String> = read_json(&p).unwrap();
        assert_eq!(got, vec!["a", "b"]);
    }
}
