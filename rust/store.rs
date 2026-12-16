//! Content-addressed BLAKE3 object store for synced Archipelago files.
use crate::{files, hash, pack::Pack, Error, Result};
use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub struct Store {
    pub root: PathBuf,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        Ok(Self {
            root: files::root(root)?,
        })
    }

    pub fn object(&self, hash: &str) -> PathBuf {
        let prefix = hash.get(..2).unwrap_or("00");
        self.root.join("objects").join(prefix).join(hash)
    }

    pub fn has(&self, hash: &str, size: u64) -> bool {
        fs::metadata(self.object(hash)).is_ok_and(|m| m.is_file() && m.len() == size)
    }

    pub fn put(&self, reader: &mut dyn Read, hash: &str) -> Result<()> {
        let dest = self.object(hash);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = tempfile::NamedTempFile::new_in(dest.parent().unwrap())?;
        let mut out = hash::Writer {
            inner: temp.as_file(),
            hasher: blake3::Hasher::new(),
        };
        std::io::copy(reader, &mut out)?;
        if out.hasher.finalize().to_hex().as_str() != hash {
            return Err(Error::new(
                "object_mismatch",
                format!("A file meant to be {hash} arrived with different bytes."),
            ));
        }
        temp.persist(&dest).map_err(|e| Error::from(e.error))?;
        Ok(())
    }

    pub fn take(&self, path: &Path, hash: &str) -> Result<()> {
        let dest = self.object(hash);
        if dest.is_file() {
            return Ok(());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::hard_link(path, &dest).is_err() {
            self.put(&mut fs::File::open(path)?, hash)?;
        }
        Ok(())
    }

    pub fn pack(&self) -> Result<Option<Pack>> {
        let p = self.root.join("pack.json");
        if !p.is_file() {
            return Ok(None);
        }
        let pack: Pack = files::read_json(&p)?;
        pack.validate()?;
        Ok(Some(pack))
    }

    pub fn set_pack(&self, pack: &Pack) -> Result<()> {
        files::write_json(&self.root.join("pack.json"), pack)
    }

    pub fn hashes(&self) -> hash::Cache {
        hash::Cache::open(&self.root.join("hashes.json"))
    }

    /// Removes cached objects not referenced by the current pack; returns bytes freed.
    pub fn clean(&self) -> Result<u64> {
        let keep: BTreeSet<String> = self
            .pack()?
            .into_iter()
            .flat_map(|p| p.files.into_iter().map(|e| e.hash))
            .collect();
        let mut freed = 0u64;
        for (_, path) in files::walk(&self.root.join("objects"))? {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if !keep.contains(&name) {
                freed += fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let _ = fs::remove_file(&path);
            }
        }
        Ok(freed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_verifies_blake3_and_clean_removes_unreferenced() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let data = b"hello apworld";
        let hash = blake3::hash(data).to_hex().to_string();
        store.put(&mut &data[..], &hash).unwrap();
        assert!(store.has(&hash, data.len() as u64));
        assert!(store.put(&mut &b"corrupt"[..], &hash).is_err());
        let freed = store.clean().unwrap();
        assert_eq!(freed, data.len() as u64);
        assert!(!store.has(&hash, data.len() as u64));
    }
}
