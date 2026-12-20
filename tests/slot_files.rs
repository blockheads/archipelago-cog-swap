//! Exercise the embedded Python resolver, Rust publisher and client selection together.
use archipelago_cog_swap::{
    ap_env::ApEnv,
    engine::EngineRunner,
    host::HostSession,
    peer::{PeerServer, RoomCode, SharedState},
    store::Store,
    sync::{join_and_sync, select_entries},
};
use std::{fs, net::SocketAddr, process::Command};

#[test]
fn blue_fox_gets_only_their_patch_and_nested_text() {
    let tmp = tempfile::tempdir().unwrap();
    let session = HostSession::open(&tmp.path().join("session")).unwrap();
    let root = tmp.path().join("host");
    fs::create_dir_all(root.join("custom_worlds")).unwrap();
    let ap = ApEnv::from_root(&root, None).unwrap();
    let engine = EngineRunner::resolve(ap.require_python().unwrap().into(), None).unwrap();
    let code = r#"
from pathlib import Path
import json, zipfile
from acs_engine.ap_loader import FallbackNetworkSlot
from acs_engine.state import save_multidata
slots = {1: ('Blue Fox','Civilization VI'), 2: ('Steel','Factorio'),
         3: ('Hearts','Kingdom Hearts'), 4: ('Sora','Kingdom Hearts 2')}
save_multidata(Path('current.archipelago'), {
  'slot_info': {i: FallbackNetworkSlot(*s) for i,s in slots.items()},
  'seed_name':'99', 'connect_names':{s[0]:(0,i) for i,s in slots.items()},
  'locations':{i:{} for i in slots},'slot_data':{},'precollected_items':{}
})
files = ['AP_99_P1_Blue_Fox.apcivvi','AP-99-P2-Steel_0.6.8.zip','AP-99-P3-Hearts_0.6.8.zip',
         'AP-99-P4-Sora-20Dec2026-000810_0.6.8.zip']
for i,name in enumerate(files,1):
    with zipfile.ZipFile(Path('patches') / name, 'w') as z:
        z.writestr('archipelago.json',json.dumps({'player':i,'player_name':slots[i][0],'game':slots[i][1]}))
"#;
    let output = Command::new(&engine.python)
        .env("PYTHONPATH", &engine.engine_dir)
        .current_dir(&session.dir)
        .args(["-c", code])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::create_dir_all(session.patches_dir().join("P1/data")).unwrap();
    fs::write(session.patches_dir().join("P1/data/hints.txt"), b"hello").unwrap();
    for name in [
        "P1/spoiler.txt",
        "P1/game.sfc",
        "P1/tool.exe",
        "unrelated.zip",
    ] {
        fs::write(session.patches_dir().join(name), b"private").unwrap();
    }
    let published = session
        .build_published(
            &ap,
            Some(&engine),
            "Room",
            "127.0.0.1:38281",
            false,
            false,
            false,
        )
        .unwrap();
    let pack = &published.pack;
    assert_eq!(pack.files.len(), 5);
    assert!(select_entries(pack, None).is_empty());
    assert!(select_entries(pack, Some("Blue")).is_empty());
    assert_eq!(select_entries(pack, Some("blue fox")).len(), 2);
    for name in ["Sora", "Steel", "Hearts"] {
        let selected = select_entries(pack, Some(name));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].slot_name.as_deref(), Some(name));
        assert!(selected[0].path.ends_with(".zip"));
    }
    // Consumers of packs from older hosts also understand numeric slots.
    let mut older = pack.clone();
    for entry in &mut older.files {
        if entry.path.ends_with(".zip") {
            entry.slot_name = None;
        }
        if entry.path.ends_with(".apcivvi") {
            entry.slot_name = Some("Blue_Fox".into());
        }
    }
    assert_eq!(select_entries(&older, Some("Blue Fox")).len(), 2);
    assert_eq!(select_entries(&older, Some("Steel")).len(), 1);
    let state = SharedState::new(published, None).unwrap();
    let peer = PeerServer::start(
        session.key().unwrap(),
        state,
        Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        None,
    )
    .unwrap();
    let room = RoomCode::parse(&session.room_code().unwrap()).unwrap();
    let client = tmp.path().join("client");
    fs::create_dir(&client).unwrap();
    let store = Store::open(&tmp.path().join("cache")).unwrap();
    let join = |slot| {
        join_and_sync(
            &room,
            Some(peer.local_addrs[0]),
            &client,
            &store,
            Some(slot),
        )
        .unwrap()
    };
    let patch_dir = client.join("acs_patches");
    assert_eq!(join("Blue Fox").downloaded_files, 2);
    assert!(patch_dir.join("AP_99_P1_Blue_Fox.apcivvi").is_file());
    assert_eq!(
        fs::read(patch_dir.join("P1/data/hints.txt")).unwrap(),
        b"hello"
    );
    assert_eq!(join("Steel").downloaded_files, 1);
    assert!(patch_dir.join("AP-99-P2-Steel_0.6.8.zip").is_file());
    assert!(!patch_dir.join("P1/data/hints.txt").exists());
    assert!(!patch_dir.join("AP_99_P1_Blue_Fox.apcivvi").exists());
}

#[test]
#[ignore = "set ACS_TEST_AP_ROOT to an Archipelago installation with the official worlds"]
fn official_game_containers_install_and_new_zip_slots_can_join() {
    use archipelago_cog_swap::play::{Action, PlayerFile};
    let tmp = tempfile::tempdir().unwrap();
    let root = std::path::PathBuf::from(std::env::var_os("ACS_TEST_AP_ROOT").unwrap());
    let ap = ApEnv::from_root(&root, None).unwrap();
    let engine = EngineRunner::resolve(ap.require_python().unwrap().into(), None).unwrap();
    for (i, (name, game, action)) in [
        ("Blue Fox", "Civilization VI", Action::CivVI),
        ("Steel", "Factorio", Action::Factorio),
        ("Hearts", "Kingdom Hearts", Action::External),
        ("Sora", "Kingdom Hearts 2", Action::External),
    ]
    .into_iter()
    .enumerate()
    {
        let session = HostSession::open(&tmp.path().join(name)).unwrap();
        let yaml = session.players_dir().join("1.yaml");
        fs::write(&yaml, "name: Alice\ngame: Yacht Dice\nYacht Dice: {}\n").unwrap();
        session
            .generate(&ap, &engine, Some(13500 + i as u64))
            .unwrap();
        fs::write(
            session.players_dir().join("2.yaml"),
            format!("name: {name}\ngame: {game}\n{game}: {{}}\n"),
        )
        .unwrap();
        let report = session.cog_swap(&ap, &engine, false, None).unwrap();
        assert_eq!(report.joining, [name]);
        let pack = session
            .build_published(
                &ap,
                Some(&engine),
                "Run",
                "127.0.0.1:38281",
                false,
                false,
                false,
            )
            .unwrap()
            .pack;
        let files: Vec<_> = select_entries(&pack, Some(name))
            .into_iter()
            .filter_map(|e| PlayerFile::new(&session.patches_dir(), e, game))
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].action, action);
        let folder = match action {
            Action::CivVI => "civilization_archipelago_mod",
            Action::Factorio => "mods",
            Action::External => continue,
            _ => unreachable!(),
        };
        let dest = tmp.path().join(folder);
        fs::create_dir(&dest).unwrap();
        files[0].install(&dest).unwrap();
        assert_eq!(
            fs::read_dir(dest).unwrap().count(),
            if action == Action::CivVI { 5 } else { 1 }
        );
    }
}
