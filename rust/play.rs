//! Decide how to use a slot's delivered files. In particular, sending a game
//! ZIP to the AP launcher can start a MultiServer instead of a client.
use crate::{files, pack::Entry, Error, Result};
use std::{
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Patch,
    Factorio,
    CivVI,
    External,
    Data,
}

pub fn action(game: &str, path: &str) -> Action {
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, s)| s).unwrap_or_default();
    match ext {
        "zip" if game == "Factorio" => Action::Factorio,
        "apcivvi" => Action::CivVI,
        "zip" | "apmq" | "aptww" => Action::External,
        _ if ext.starts_with("ap") && crate::pack::player_file(path) => Action::Patch,
        _ => Action::Data,
    }
}

pub fn guide(game: &str, has_files: bool) -> (&'static str, &'static str) {
    const SETUP: &str = "https://archipelago.gg/tutorial/";
    match game {
        "Factorio" => ("Install the intact seed ZIP in Factorio’s mods folder. Enable only this seed, then configure the standalone server and Factorio Client.", "https://archipelago.gg/tutorial/Factorio/setup_en"),
        "Civilization VI" => ("Install the base Civ VI AP mod on Windows with both expansions. Choose civilization_archipelago_mod below to back up and update its five seed files. Start Civ VI and its AP client.", "https://archipelago.gg/tutorial/Civilization%20VI/setup_en"),
        "Kingdom Hearts" => ("Give this ZIP and the extracted KH1 data folder to mod_generator.exe. Import the resulting mod ZIP in OpenKH Mod Manager.", "https://github.com/ArchipelagoMW/Archipelago/blob/main/worlds/kh1/docs/kh1_en.md"),
        "Kingdom Hearts 2" => ("In OpenKH Mod Manager, choose + and install this seed ZIP as a mod archive. Give it highest priority, then launch the game and KH2 client.", "https://archipelago.gg/tutorial/Kingdom%20Hearts%202/setup_en"),
        "The Wind Waker" => ("Use the TWW AP Randomizer with the .aptww and your own ISO. Open the generated ISO in Dolphin, then connect the TWW client.", "https://archipelago.gg/tutorial/The%20Wind%20Waker/setup_en"),
        "Final Fantasy Mystic Quest" => ("Use your own ROM and the .apmq in the FFMQ randomizer. Open the result in your emulator and connect through SNI Client.", "https://archipelago.gg/tutorial/Final%20Fantasy%20Mystic%20Quest/setup_en"),
        "Minecraft" => ("Open your .apmc with the matching Minecraft client or server integration. Join its modded server from Minecraft.", SETUP),
        "Hollow Knight" => ("Install the Archipelago mod for Hollow Knight. Enter the server address and slot name in the mod’s connection menu.", "https://archipelago.gg/tutorial/Hollow%20Knight/setup_en"),
        "Stardew Valley" => ("Install SMAPI and the Stardew Archipelago mod. Start the game through SMAPI and enter the server and slot in the mod.", "https://archipelago.gg/tutorial/Stardew%20Valley/setup_en"),
        "Yu-Gi-Oh! Forbidden Memories" => ("Load your local disc in BizHawk and connect BizHawk Client with this slot.", SETUP),
        "Pokemon XD" | "Pokémon XD" | "Pokemon XD Gale of Darkness" => ("Use your own game image for the patch and run the result in Dolphin.", SETUP),
        "The Simpsons Hit & Run" | "Simpsons Hit and Run" => ("Install Lucas’ Mod Launcher and the game’s Archipelago integration before opening the patch.", SETUP),
        _ if has_files => ("Keep companion files with the patch. Supply any required base ROM, disc or game install locally.", SETUP),
        _ => ("Start your game’s client or mod and enter the server address and your slot name.", SETUP),
    }
}

#[derive(Clone)]
pub struct PlayerFile {
    pub path: PathBuf,
    pub rel: String,
    pub action: Action,
    hash: String,
}

impl PlayerFile {
    pub fn new(dir: &Path, entry: &Entry, game: &str) -> Option<Self> {
        let rel = entry.path.strip_prefix("acs_patches/")?;
        Some(Self {
            path: dir.join(rel),
            rel: rel.to_owned(),
            action: action(game, rel),
            hash: entry.hash.clone(),
        })
    }

    fn verified(&self) -> Result<Vec<u8>> {
        let bytes = fs::read(&self.path)?;
        if blake3::hash(&bytes).to_hex().as_str() != self.hash {
            return Err(Error::new(
                "changed_patch",
                "The file has changed. Sync again before using it.",
            ));
        }
        Ok(bytes)
    }

    /// Keep ROMs, local saves and other outputs out of the published tree.
    pub fn launch_path(&self, host_session: Option<&Path>, bundle: &[Self]) -> Result<PathBuf> {
        if self.action != Action::Patch {
            return Err(Error::new(
                "invalid_patch",
                "This file needs a separate installation step.",
            ));
        }
        if let Some(session) = host_session {
            let dest = |file: &Self| {
                files::checked_join(session, &format!("play/{}/{}", &self.hash[..16], file.rel))
            };
            for file in bundle {
                files::write_new(&dest(file)?, &file.verified()?)?;
            }
            dest(self)
        } else {
            self.verified()?;
            Ok(self.path.clone())
        }
    }

    /// The user explicitly chooses a mod directory. Never extract arbitrary
    /// paths, start a downloaded tool or silently replace a Factorio mod.
    pub fn install(&self, dir: &Path) -> Result<String> {
        let bytes = self.verified()?;
        let bad = || {
            Error::new(
                "invalid_mod",
                "Unexpected mod contents or destination. Check the setup guide.",
            )
        };
        let mut zip = zip::ZipArchive::new(Cursor::new(&bytes)).map_err(|_| bad())?;
        match self.action {
            Action::Factorio => {
                let name = self
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(bad)?;
                let stem = self
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(bad)?;
                if !dir
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("mods"))
                    || zip.by_name(&format!("{stem}/info.json")).is_err()
                    || zip.by_name(&format!("{stem}/control.lua")).is_err()
                {
                    return Err(bad());
                }
                files::write_new(&files::checked_join(dir, name)?, &bytes)?;
                Ok(format!("Installed {name} in {}.", dir.display()))
            }
            Action::CivVI => {
                const FILES: [&str; 5] = [
                    "NewItems.xml",
                    "InitOptions.lua",
                    "GoodyHutOverride.sql",
                    "UpdateExistingBoosts.sql",
                    "archipelago.json",
                ];
                if !dir
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("civilization_archipelago_mod"))
                    || zip.len() != FILES.len()
                {
                    return Err(bad());
                }
                // Validate the complete set before touching any game files.
                let mut changes = Vec::new();
                for name in FILES {
                    let entry = zip.by_name(name).map_err(|_| bad())?;
                    if entry.is_symlink() || entry.is_dir() || entry.size() > 16 << 20 {
                        return Err(bad());
                    }
                    let mut data = vec![];
                    entry.take((16 << 20) + 1).read_to_end(&mut data)?;
                    if data.len() > 16 << 20 {
                        return Err(bad());
                    }
                    let path = files::checked_join(dir, name)?;
                    let original = if path.exists() {
                        Some(fs::read(&path)?)
                    } else {
                        None
                    };
                    if original.as_deref() != Some(data.as_slice()) {
                        changes.push((path, data, original));
                    }
                }
                if changes.is_empty() {
                    return Ok("Civilization VI already has this patch.".into());
                }
                let backup = tempfile::Builder::new()
                    .prefix("acs-civ-backup-")
                    .tempdir_in(dir.parent().ok_or_else(bad)?)?;
                for (path, _, old) in &changes {
                    if let Some(old) = old {
                        fs::write(backup.path().join(path.file_name().unwrap()), old)?;
                    }
                }
                let backup = backup.keep();
                for (i, (path, data, _)) in changes.iter().enumerate() {
                    if let Err(e) = files::write_atomic(path, data) {
                        for (prev, _, old) in &changes[..i] {
                            if let Some(old) = old {
                                let _ = files::write_atomic(prev, old);
                            } else {
                                let _ = fs::remove_file(prev);
                            }
                        }
                        return Err(Error::new(
                            "install_failed",
                            format!("{e}. Backup at {}.", backup.display()),
                        ));
                    }
                }
                Ok(format!(
                    "Installed Civilization VI patch. Backup at {}.",
                    backup.display()
                ))
            }
            _ => Err(bad()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    fn fixture(root: &Path, name: &str, game: &str, contents: &[&str]) -> PlayerFile {
        let path = root.join(name);
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        for entry in contents {
            zip.start_file(*entry, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"seed").unwrap();
        }
        zip.finish().unwrap();
        let hash = crate::hash::file(&path).unwrap().1;
        PlayerFile {
            path,
            rel: name.into(),
            hash,
            action: action(game, name),
        }
    }

    #[test]
    fn launch_only_patches_and_copy_the_host_bundle() {
        for name in ["seed.apmc", "seed.apz5", "seed.apsm", "seed.apbp"] {
            assert_eq!(action("", name), Action::Patch);
        }
        for name in [
            "a.json",
            "slot/instructions.txt",
            "a.yaml",
            "program.application",
        ] {
            assert_eq!(action("", name), Action::Data);
        }
        for game in ["Kingdom Hearts", "Kingdom Hearts 2", ""] {
            assert_eq!(action(game, "seed.zip"), Action::External);
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let patch = fixture(root, "p.apz3", "", &["rom"]);
        let data = fixture(root, "instructions.txt", "", &[]);
        let files = [patch.clone(), data.clone()];
        assert!(data.launch_path(None, &files).is_err());
        let launched = patch.launch_path(Some(root), &files).unwrap();
        assert!(launched.starts_with(root.join("play")));
        assert!(launched.with_file_name("instructions.txt").is_file());
        fs::write(&patch.path, b"changed").unwrap();
        assert!(patch.launch_path(None, &files).is_err());
    }

    #[test]
    fn factorio_installs_intact_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let file = fixture(
            root,
            "AP-99-P2-Steel.zip",
            "Factorio",
            &["AP-99-P2-Steel/info.json", "AP-99-P2-Steel/control.lua"],
        );
        let mods = root.join("mods");
        fs::create_dir(&mods).unwrap();
        assert!(file.install(root).is_err());
        file.install(&mods).unwrap();
        let dest = mods.join(&file.rel);
        assert_eq!(fs::read(&dest).unwrap(), fs::read(&file.path).unwrap());
        fs::write(&dest, b"other").unwrap();
        assert!(file.install(&mods).is_err());
        assert_eq!(fs::read(dest).unwrap(), b"other");
    }

    #[test]
    fn civ_installer_validates_all_members_and_backs_up_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("civilization_archipelago_mod");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("InitOptions.lua"), b"previous").unwrap();
        let names = [
            "NewItems.xml",
            "InitOptions.lua",
            "GoodyHutOverride.sql",
            "UpdateExistingBoosts.sql",
            "archipelago.json",
        ];
        let mut bad = names;
        bad[4] = "../other.lua";
        let invalid = fixture(root, "bad.apcivvi", "Civilization VI", &bad);
        assert!(invalid.install(&dir).is_err());
        assert!(!root.join("other.lua").exists());
        assert!(!dir.join(names[0]).exists());
        let good = fixture(root, "blue.apcivvi", "Civilization VI", &names);
        good.install(&dir).unwrap();
        let backup = fs::read_dir(root)
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("acs-civ-backup-")
            })
            .unwrap();
        assert_eq!(
            fs::read(backup.path().join("InitOptions.lua")).unwrap(),
            b"previous"
        );
        for name in names {
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"seed");
        }
    }
}
