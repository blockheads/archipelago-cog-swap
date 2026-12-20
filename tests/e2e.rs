//! End-to-end integration test driving the compiled `acs` CLI binary across host & client folders.
use archipelago_cog_swap::{
    ap_env::ApEnv,
    host::HostSession,
    peer::{PeerServer, RoomCode, SharedState, YamlInbox},
};
use serde_json::Value;
use std::{fs, net::SocketAddr, process::Command};

fn acs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_acs")
}

#[test]
fn e2e_cli_setup_join_push_yaml_status_and_disable() {
    let tmp = tempfile::tempdir().unwrap();

    // Host Archipelago folder + session with a custom .apworld and per-slot patch
    let host_ap = tmp.path().join("host_ap");
    fs::create_dir_all(host_ap.join("custom_worlds")).unwrap();
    fs::write(
        host_ap.join("custom_worlds/my_game.apworld"),
        b"host-apworld-v1",
    )
    .unwrap();

    let session_dir = tmp.path().join("session");
    let session = HostSession::open(&session_dir).unwrap();
    fs::write(
        session.patches_dir().join("AP_777_P1_Alice.apz3"),
        b"alice-patch-v1",
    )
    .unwrap();
    fs::write(
        session.patches_dir().join("AP_777_P2_Bob.apz3"),
        b"bob-patch-v1",
    )
    .unwrap();

    let host_env = ApEnv::from_root(&host_ap, None).unwrap();
    let published = session
        .build_published(
            &host_env,
            None,
            "E2E Multiworld",
            "127.0.0.1:38281",
            false,
            false,
            false,
        )
        .unwrap();
    let token = session.token().unwrap();
    let shared = SharedState::new(
        published,
        Some(YamlInbox {
            players_dir: session.players_dir(),
            ap_root: host_ap.clone(),
            trust_uploads: false,
            token: Some(token.clone()),
            on_received: None,
        }),
    )
    .unwrap();
    let peer_server = PeerServer::start(
        session.key().unwrap(),
        shared,
        Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        None,
    )
    .unwrap();
    let direct_addr = peer_server.local_addrs[0].to_string();
    let room_code = RoomCode::format(&peer_server.endpoint_id, Some(&token));

    // Client Archipelago folder with a pre-existing conflicting .apworld that MUST survive disable!
    let client_ap = tmp.path().join("client_ap");
    let client_cfg = tmp.path().join("client_cfg");
    let client_store = tmp.path().join("client_store");
    fs::create_dir_all(client_ap.join("custom_worlds")).unwrap();
    fs::write(
        client_ap.join("custom_worlds/my_game.apworld"),
        b"client-original-apworld",
    )
    .unwrap();

    let run_cli = |args: &[&str]| -> Value {
        let out = Command::new(acs_bin())
            .env("ACS_CONFIG_DIR", &client_cfg)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "acs {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. Setup client
    run_cli(&[
        "setup",
        "--ap-root",
        client_ap.to_str().unwrap(),
        "--store",
        client_store.to_str().unwrap(),
        "--slot",
        "Alice",
    ]);

    // 2. Join & sync (should pull my_game.apworld + ONLY Alice's patch, not Bob's!)
    let joined = run_cli(&["join", &room_code, "--peer-address", &direct_addr]);
    assert_eq!(joined["pack_name"], "E2E Multiworld");
    assert_eq!(joined["epoch"], 1);
    let destinations = joined["deploy"]["files"].as_array().unwrap();
    assert!(destinations.iter().any(|file| file["action"] == "installed"
        && std::path::Path::new(file["path"].as_str().unwrap())
            .ends_with("acs_patches/AP_777_P1_Alice.apz3")));
    assert!(destinations.iter().all(|file| {
        let path = file["path"].as_str().unwrap();
        std::path::Path::new(path).is_absolute() && !path.contains("P2_Bob")
    }));
    assert_eq!(
        fs::read(client_ap.join("custom_worlds/my_game.apworld")).unwrap(),
        b"host-apworld-v1"
    );
    assert!(client_ap.join("acs_patches/AP_777_P1_Alice.apz3").is_file());
    assert!(!client_ap.join("acs_patches/AP_777_P2_Bob.apz3").exists());

    // The watch loop must observe the Ctrl-C handler already registered by main.
    #[cfg(unix)]
    {
        use std::{
            io::{BufRead, BufReader},
            process::Stdio,
            time::{Duration, Instant},
        };
        let mut watcher = Command::new(acs_bin())
            .env("ACS_CONFIG_DIR", &client_cfg)
            .args(["join", "--watch", "--peer-address", &direct_addr])
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(watcher.stderr.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap().contains("Watching host")));
        let signal = Command::new("kill")
            .args(["-INT", &watcher.id().to_string()])
            .status();
        let start = Instant::now();
        while watcher.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(5) {
                let _ = watcher.kill();
                let _ = watcher.wait();
                panic!("acs join --watch did not stop on Ctrl-C");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(signal.unwrap().success());
        assert!(watcher.wait().unwrap().success());
    }

    // 3. Push YAML from client to host (auto-accepted into host's Players/)
    let alice_yaml = tmp.path().join("alice.yaml");
    fs::write(&alice_yaml, "name: Alice\ngame: Hollow Knight\n").unwrap();
    let pushed = run_cli(&[
        "push-yaml",
        alice_yaml.to_str().unwrap(),
        "--peer-address",
        &direct_addr,
    ]);
    assert_eq!(pushed["uploaded"], "alice.yaml");
    assert!(session.players_dir().join("alice.yaml").is_file());

    // 3b. A matching custom world goes with the YAML unless the player opts out.
    let package = client_ap.join("custom_worlds/local.apworld");
    let mut zip = zip::ZipWriter::new(fs::File::create(&package).unwrap());
    zip.start_file(
        "local/__init__.py",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    std::io::Write::write_all(&mut zip, b"game = 'Hollow Knight'").unwrap();
    zip.finish().unwrap();
    let only = run_cli(&[
        "push-yaml",
        alice_yaml.to_str().unwrap(),
        "--yaml-only",
        "--peer-address",
        &direct_addr,
    ]);
    assert!(only["world"].is_null());
    assert!(!session.dir.join(".acs-inbox/local.apworld").exists());
    let sent = run_cli(&[
        "push-yaml",
        alice_yaml.to_str().unwrap(),
        "--peer-address",
        &direct_addr,
    ]);
    assert_eq!(sent["dependencies"]["local.apworld"]["pending"], true);
    let required = run_cli(&[
        "push-yaml",
        alice_yaml.to_str().unwrap(),
        "--with-world",
        "--peer-address",
        &direct_addr,
    ]);
    assert_eq!(
        required["dependencies"]["local.apworld"]["kept_existing"],
        true
    );
    assert_eq!(
        sent["world"],
        package.canonicalize().unwrap().to_str().unwrap()
    );
    assert!(session.dir.join(".acs-inbox/local.apworld").is_file());
    assert!(!host_ap.join("custom_worlds/local.apworld").exists());

    // 3c. Upload a dependency from outside AP with an explicit game data path.
    let json = tmp.path().join("course.json");
    fs::write(&json, b"{}").unwrap();
    let rel = "sm64hack_jsons/custom_jsons/course.json";
    let uploaded = run_cli(&[
        "push-file",
        json.to_str().unwrap(),
        "--path",
        rel,
        "--peer-address",
        &direct_addr,
    ]);
    assert_eq!(uploaded["pending"], true);
    assert!(session.dir.join(".acs-inbox").join(rel).is_file());
    assert!(!host_ap.join(rel).exists());
    archipelago_cog_swap::uploads::review(&session.players_dir(), &host_ap, rel, true).unwrap();
    assert!(host_ap.join(rel).is_file());

    // 4. Simulate host /cog-swap epoch bump: my_game.apworld updates, new_world.apworld added,
    //    Alice's patch updates, and host republishes live over iroh!
    fs::write(
        host_ap.join("custom_worlds/my_game.apworld"),
        b"host-apworld-v2",
    )
    .unwrap();
    fs::write(
        host_ap.join("custom_worlds/new_world.apworld"),
        b"dave-world-v1",
    )
    .unwrap();
    fs::write(
        session.patches_dir().join("AP_777_P1_Alice.apz3"),
        b"alice-patch-v2",
    )
    .unwrap();
    fs::write(session.meta_path(), r#"{"epoch": 2}"#).unwrap();
    let published_v2 = session
        .build_published(
            &host_env,
            None,
            "E2E Multiworld",
            "127.0.0.1:38281",
            false,
            false,
            false,
        )
        .unwrap();
    peer_server.state.update(published_v2).unwrap();

    // Client re-runs `acs join` (in-place update, preserving original user backup!)
    let rejoined = run_cli(&["join", "--peer-address", &direct_addr]);
    assert_eq!(rejoined["epoch"], 2);
    assert!(rejoined["deploy"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|file| file["action"] == "updated"
            && file["path"].as_str().unwrap().ends_with("my_game.apworld")));
    assert_eq!(
        fs::read(client_ap.join("custom_worlds/my_game.apworld")).unwrap(),
        b"host-apworld-v2"
    );
    assert_eq!(
        fs::read(client_ap.join("custom_worlds/new_world.apworld")).unwrap(),
        b"dave-world-v1"
    );
    assert_eq!(
        fs::read(client_ap.join("acs_patches/AP_777_P1_Alice.apz3")).unwrap(),
        b"alice-patch-v2"
    );

    // 5. Status reflects loaded epoch 2 state
    let st = run_cli(&["status"]);
    assert!(st["deploy_state"].as_str().unwrap().contains("epoch 2"));

    // 6. Disable restores original client .apworld bit-for-bit and removes synced files
    let dis = run_cli(&["disable"]);
    assert_eq!(dis["restored"], 1);
    assert_eq!(
        fs::read(client_ap.join("custom_worlds/my_game.apworld")).unwrap(),
        b"client-original-apworld"
    );
    assert!(!client_ap.join("custom_worlds/new_world.apworld").exists());
    assert!(!client_ap.join("acs_patches/AP_777_P1_Alice.apz3").exists());

    peer_server.shutdown().unwrap();
}

#[test]
fn trusted_uploads_sync_only_matching_dependencies_and_reshare_world() {
    use archipelago_cog_swap::{peer, uploads};
    let tmp = tempfile::tempdir().unwrap();
    let host = tmp.path().join("host");
    let client = tmp.path().join("client");
    fs::create_dir_all(&host).unwrap();
    fs::create_dir_all(client.join("custom_worlds")).unwrap();
    let session = HostSession::open(&tmp.path().join("room")).unwrap();
    let ap = ApEnv::from_root(&host, None).unwrap();
    let client_ap = ApEnv::from_root(&client, None).unwrap();
    let published = session
        .build_published(&ap, None, "Trusted", "127.0.0.1:38281", false, false, false)
        .unwrap();
    let token = session.token().unwrap();
    let shared = SharedState::new(
        published,
        Some(YamlInbox {
            players_dir: session.players_dir(),
            ap_root: host.clone(),
            trust_uploads: true,
            token: Some(token.clone()),
            on_received: None,
        }),
    )
    .unwrap();
    let server = PeerServer::start(
        session.key().unwrap(),
        shared,
        Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        None,
    )
    .unwrap();
    let addr = Some(server.local_addrs[0]);
    let code = RoomCode {
        endpoint_id: server.endpoint_id.clone(),
        token: Some(token),
    };
    let yaml = tmp.path().join("Blue Fox.yaml");
    let text =
        "name: Blue Fox\ngame: SM64 Romhack\nSM64 Romhack:\n  json_file: 'Course' # no extension\n";
    fs::write(&yaml, text).unwrap();
    let world = "custom_worlds/sm64hacks.apworld";
    let mut zip = zip::ZipWriter::new(fs::File::create(client.join(world)).unwrap());
    zip.start_file(
        "sm64hacks/__init__.py",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    std::io::Write::write_all(&mut zip, b"game = 'SM64 Romhack'").unwrap();
    zip.finish().unwrap();
    let data = "sm64hack_jsons/custom_jsons/local/course.json";
    let other = "sm64hack_jsons/custom_jsons/other.json";
    fs::create_dir_all(client.join(data).parent().unwrap()).unwrap();
    fs::write(client.join(data), b"{}").unwrap();
    fs::write(client.join(other), b"[]").unwrap();

    let bad = RoomCode {
        token: None,
        ..code.clone()
    };
    assert!(peer::upload_file(&bad, addr, &client.join(world), "sm64hacks.apworld").is_err());
    assert!(!host.join(world).exists());
    let send = || {
        peer::upload_player_files(
            &code,
            addr,
            &yaml,
            None,
            Some(&client_ap),
            false,
            Default::default(),
        )
        .unwrap()
    };
    let report = send();
    assert!(report.warnings.is_empty());
    assert_eq!(report.dependencies.len(), 2);
    assert!(report
        .dependencies
        .values()
        .all(|s| !s.pending && !s.kept_existing));
    assert!(uploads::pending(&session.players_dir()).unwrap().is_empty());
    assert_eq!(
        fs::read(host.join(world)).unwrap(),
        fs::read(client.join(world)).unwrap()
    );
    assert_eq!(fs::read(host.join(data)).unwrap(), b"{}");
    assert!(!host.join(other).exists());
    let got = peer::fetch_pack(&code, addr).unwrap();
    assert_eq!(got.files.len(), 1);
    assert_eq!(got.files[0].path, world);
    assert_eq!(got.room.epoch, 1);
    assert!(send()
        .dependencies
        .values()
        .all(|s| s.kept_existing && !s.pending));
    fs::write(client.join(data), b"[]").unwrap();
    assert_eq!(send().warnings.len(), 1);
    assert_eq!(fs::read(host.join(data)).unwrap(), b"{}");
    server.shutdown().unwrap();
}

#[cfg(unix)]
#[test]
fn managed_room_enforces_read_access_roles_and_current_preview() {
    use archipelago_cog_swap::{
        engine::EngineRunner,
        managed::{Action, Manager, Request},
        peer,
        store::Store,
    };
    let tmp = tempfile::tempdir().unwrap();
    let session = HostSession::open(&tmp.path().join("game")).unwrap();
    let root = tmp.path().join("ap");
    fs::create_dir_all(root.join("custom_worlds")).unwrap();
    fs::write(root.join("custom_worlds/large.apworld"), vec![42; 90_000]).unwrap();
    let owner = "b".repeat(64);
    fs::write(
        session.dir.join("access.json"),
        serde_json::to_vec(&serde_json::json!({"owner":owner})).unwrap(),
    )
    .unwrap();
    let script = tmp.path().join("controller.py");
    fs::write(
        &script,
        "import sys\nassert sys.argv[1] in ['recover','preview']\nprint('ok')",
    )
    .unwrap();
    let ap = ApEnv::from_root(&root, None).unwrap();
    let pack = session
        .build_published(&ap, None, "test", "127.0.0.1:38281", false, false, false)
        .unwrap();
    let wanted = vec![(pack.pack.files[0].hash.clone(), 90_000)];
    let token = session.token().unwrap();
    let manager = Manager::open(
        session.clone(),
        ap,
        EngineRunner::new("python3".into(), tmp.path().into()),
        script,
    )
    .unwrap();
    let shared = SharedState::with_manager(
        pack,
        Some(YamlInbox {
            players_dir: session.players_dir(),
            ap_root: root,
            trust_uploads: false,
            token: Some(token.clone()),
            on_received: None,
        }),
        Some(manager),
    )
    .unwrap();
    let srv = PeerServer::start(
        session.key().unwrap(),
        shared,
        Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        None,
    )
    .unwrap();
    let addr = Some(srv.local_addrs[0]);
    let code = RoomCode {
        endpoint_id: srv.endpoint_id.clone(),
        token: Some(token),
    };
    let bad = RoomCode {
        token: None,
        ..code.clone()
    };
    let store = Store::open(&tmp.path().join("store")).unwrap();
    assert!(peer::fetch_pack(&bad, addr).is_err());
    assert!(peer::fetch_files(&bad, addr, &store, &wanted).is_err());
    assert!(!store.has(&wanted[0].0, 90_000));
    peer::fetch_files(&code, addr, &store, &wanted).unwrap();
    assert!(store.has(&wanted[0].0, 90_000));
    let send = |key: &str, action: Action, rev: &str, val: &str| {
        peer::manage(
            &code,
            addr,
            key,
            &Request {
                action,
                value: val.into(),
                revision: rev.into(),
                confirm: "SWAP".into(),
            },
        )
    };
    assert!(send("invalid", Action::Status, "", "").is_err());
    let status = send(&owner, Action::Status, "", "").unwrap();
    let rev = &status.revision;
    let admin = send(&owner, Action::Grant, rev, "Alex")
        .unwrap()
        .invitation
        .unwrap();
    let key = admin.rsplit(':').next().unwrap();
    assert!(send(key, Action::Memory, rev, "128").is_err());
    assert!(send(&owner, Action::Memory, rev, "-1").is_err());
    assert_eq!(send(&owner, Action::Memory, rev, "0").unwrap().memory, 0);
    assert_eq!(
        send(&owner, Action::Memory, rev, "384").unwrap().memory,
        384
    );
    assert!(send(key, Action::Swap, rev, "").is_err());
    assert!(send(key, Action::Preview, rev, "").unwrap().ready);
    let yaml = tmp.path().join("a.yaml");
    fs::write(&yaml, "name: A\ngame: B\n").unwrap();
    peer::upload_yaml(&code, addr, &yaml, None).unwrap();
    assert!(send(key, Action::Swap, rev, "").is_err());
    fs::write(&yaml, "name: A\ngame: C\n").unwrap();
    assert!(peer::upload_yaml(&code, addr, &yaml, None).is_err());
    let state = send(key, Action::Status, "", "").unwrap();
    assert!(!state.ready);
    assert!(!state.owner);
    let state = send(key, Action::Remove, &state.revision, "a.yaml").unwrap();
    assert!(state.players.is_empty());
    let state = send(key, Action::Undo, &state.revision, "a.yaml").unwrap();
    assert_eq!(state.players.len(), 1);
    send(&owner, Action::Revoke, &state.revision, "Alex").unwrap();
    assert!(send(key, Action::Status, "", "").is_err());
    srv.shutdown().unwrap();
}
