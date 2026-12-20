use archipelago_cog_swap::{
    engine::EngineRunner,
    files,
    session::{Session, SAVE, WORLD, ZIP},
    Result,
};
use std::{fs, io::Write, path::PathBuf};

#[test]
fn rejects_invalid_entries_and_conflicting_drops() -> Result<()> {
    let mut session = Session::draft()?;
    for data in [
        "server_options:\n  password: private\n  name: Alice\n  game: Game",
        "name: Alice\ngame:\n  Game: 50",
        "game: Game",
    ] {
        assert!(session.propose("host.yaml", data.as_bytes()).is_err());
        assert!(session.manifest.files.is_empty());
    }
    let yaml = b"name: Alice\ngame: Game\n";
    assert!(session.propose("a.yaml", yaml)?);
    assert!(!session.propose("a.yaml", yaml)?);
    assert!(session.propose("a.yaml", b"name: Bob\ngame: Game").is_err());
    let path = session.write()?;
    assert_eq!(Session::open(&path, "")?.roster()?.len(), 1);
    assert!(Session::open(&path, "different").is_err());
    assert!(session.propose("other.yaml", yaml).is_err());
    for name in [
        "../escape",
        "Players/../evil",
        "inputs/custom_worlds/acs_swap.apworld",
        "Players/CON.yaml",
        "credentials.json",
        "patches/rom.sfc",
        "pending/Players/other.yaml",
    ] {
        let mut zip = zip::ZipWriter::new(fs::File::create(&path)?);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("manifest.json", opts).unwrap();
        zip.write_all(&serde_json::to_vec(&Session::draft()?.manifest)?)?;
        zip.start_file(name, opts).unwrap();
        zip.write_all(b"unlisted")?;
        zip.finish().unwrap();
        assert!(Session::open(&path, "").is_err());
    }
    Ok(())
}

#[test]
#[ignore = "requires trusted ACS_SNAPSHOT and ACS_TEST_AP_ROOT"]
fn fresh_trio_on_another_desktop() -> Result<()> {
    let snapshot = PathBuf::from(std::env::var_os("ACS_SNAPSHOT").unwrap());
    let ap = PathBuf::from(std::env::var_os("ACS_TEST_AP_ROOT").unwrap());
    let engine = EngineRunner::resolve("python3".into(), None)?;
    let handoff = tempfile::tempdir()?;
    let mut first = Session::draft()?;
    for (name, file) in files::walk(&snapshot.join("game/Players"))? {
        if !name.contains('/') && name.ends_with(".yaml") {
            first.propose(&name, &fs::read(file)?)?;
        }
    }
    for (name, file) in files::walk(&snapshot.join("acs/ap"))? {
        if let Some(world) = name.strip_prefix("custom_worlds/") {
            first.propose(world, &fs::read(file)?)?;
        } else if name.starts_with("sm64hack_jsons/") {
            first.propose(&name, &fs::read(file)?)?;
        }
    }
    let approved = first.worlds(true).into_values().collect();
    let recovery = first.root().join("private");
    first.prepare(&approved)?;
    first.run(&engine, &ap, "generate", Some(1234), &recovery)?;
    assert!(!files::walk(&recovery)?.is_empty());
    assert_eq!(first.manifest.slots.len(), 3);
    let active = first.manifest.active.clone();
    for name in [WORLD, SAVE, ZIP] {
        fs::copy(first.root().join(name), handoff.path().join(name))?;
    }
    let old = first.root().to_owned();
    drop(first);
    assert!(!old.exists());
    let mut edit = Session::open(&handoff.path().join(ZIP), &active)?;
    edit.propose(
        "new.yaml",
        b"name: Dave\ngame: Simpsons Hit and Run\nSimpsons Hit and Run: {}\n",
    )?;
    let archive = edit.write()?;
    assert_eq!(edit.manifest.active, active);
    let mut second = Session::open(&archive, &active)?;
    fs::write(second.root().join(WORLD), b"mixed world")?;
    assert!(second.prepare(&approved).is_err());
    for name in [WORLD, SAVE] {
        fs::copy(handoff.path().join(name), second.root().join(name))?;
    }
    assert!(second.prepare(&Default::default()).is_err());
    second.prepare(&approved)?;
    let recovery = second.root().join("private");
    let result = second.run(&engine, &ap, "preview", None, &recovery)?;
    assert_eq!(result["joining"], serde_json::json!(["Dave"]));
    let patch = second
        .manifest
        .patch_owners
        .keys()
        .find(|k| k.ends_with(".appxd"))
        .unwrap()
        .clone();
    let file = second.root().join("patches").join(patch);
    let bytes = fs::read(&file)?;
    fs::remove_file(&file)?;
    assert!(second
        .run(&engine, &ap, "preview", None, &recovery)
        .is_err());
    fs::write(&file, &bytes)?;
    second.run(&engine, &ap, "swap", None, &recovery)?;
    assert_eq!(bytes, fs::read(file)?);
    assert_eq!(second.manifest.slots.len(), 4);
    assert!(second
        .manifest
        .files
        .keys()
        .all(|n| !n.starts_with("pending/")));
    Session::open(&second.root().join(ZIP), &second.manifest.active)?;
    Ok(())
}

#[test]
fn dedicated_bootstrap_and_unsafe_archives() -> Result<()> {
    let initial = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vps/draft/session.zip");
    assert!(Session::open(&initial, "")?.roster()?.is_empty());
    let work = tempfile::tempdir()?;
    let path = work.path().join(ZIP);
    let options = zip::write::SimpleFileOptions::default();
    for fault in ["case", "link", "oversize", "wrong_hash"] {
        let mut archive = zip::ZipWriter::new(fs::File::create(&path)?);
        let mut draft = Session::draft()?;
        draft.propose("a.yaml", b"name: Alice\ngame: Game")?;
        archive.start_file("manifest.json", options).unwrap();
        archive.write_all(&serde_json::to_vec(&draft.manifest)?)?;
        let a = "pending/Players/a.yaml";
        if fault == "link" {
            archive.add_symlink(a, "../target", options).unwrap();
        } else {
            archive.start_file(a, options).unwrap();
            match fault {
                "case" => {
                    archive.write_all(b"name: Alice\ngame: Game")?;
                    archive
                        .start_file("pending/Players/A.yaml", options)
                        .unwrap();
                }
                "oversize" => archive.write_all(&vec![b'x'; (512 << 10) + 1])?,
                _ => archive.write_all(b"name: Alice\ngame: Evil")?,
            }
        }
        archive.finish().unwrap();
        assert!(Session::open(&path, "").is_err(), "{fault}");
    }
    Ok(())
}

#[test]
fn only_pending_edits_preserve_the_committed_digest() -> Result<()> {
    use archipelago_cog_swap::{pack::PlayerSummary, session::Digest};
    let mut s = Session::draft()?;
    let root = s.root().to_owned();
    fs::write(root.join(WORLD), b"playable")?;
    s.manifest.world = Some(Digest::file(&root.join(WORLD))?);
    s.manifest.engine = "0.1.0".into();
    s.manifest.ap = vec![0, 6, 8];
    s.manifest.seed_name = "public".into();
    s.manifest.slots.push(PlayerSummary {
        slot: 1,
        name: "Alice".into(),
        game: "Game".into(),
        ..Default::default()
    });
    s.manifest.patch_owners.insert("P1/base.apmc".into(), 1);
    for (name, text) in [
        (
            "session_meta.json",
            r#"{"epoch":1,"seed":123,"seed_name":"public","history":[],"players":{"Alice":{"game":"Game"}}}"#,
        ),
        ("Players/Alice.yaml", "name: Alice\ngame: Game\n"),
        ("inputs/settings.json", r#"{"sm64_auto_update":false}"#),
        ("patches/P1/base.apmc", "original bytes"),
    ] {
        let file = root.join(name);
        files::write_new(&file, text.as_bytes())?;
        s.manifest.files.insert(name.into(), Digest::file(&file)?);
    }
    s.write()?;
    let original = s.manifest.active.clone();
    s.remove("Alice.yaml")?;
    assert!(s.roster()?.is_empty());
    s.undo("pending/remove/Alice.yaml")?;
    assert!(s.propose("Alice.yaml", b"name: Alice\ngame: Changed\n")?);
    let archive = s.write()?;
    assert_eq!(
        Session::open(&archive, &original)?.roster()?["Alice.yaml"].1,
        "Changed"
    );
    let name = "patches/P1/base.apmc";
    fs::write(root.join(name), b"replaced bytes")?;
    s.manifest
        .files
        .insert(name.into(), Digest::file(&root.join(name))?);
    s.write()?;
    assert!(Session::open(&archive, &original).is_err());
    s.manifest.files.remove(name);
    assert!(s.write().is_err());
    Ok(())
}
