mod gui;
mod room_ui;
mod update;

use archipelago_cog_swap::{
    ap_env::{self, ApEnv},
    config::{self, Settings},
    deploy::{DeployState, Target},
    desktop,
    engine::EngineRunner,
    host::HostSession,
    managed::{self, Action, Request},
    peer::{self, PeerServer, PeerTunnel, RoomCode, SharedState, YamlInbox},
    server::{ServerConfig, ServerSupervisor},
    size,
    store::Store,
    sync, uploads, Error, Result,
};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, IsTerminal},
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

#[derive(Parser)]
#[command(
    version,
    about = "Archipelago Cog Swap (acs): host-to-client P2P .apworld/patch sync & /cog-swap mid-seed rebalancing."
)]
struct Cli {
    /// Emit machine-readable JSON on stdout and JSON progress lines on stderr.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Configure your Archipelago/MWGG folder, cache store, and optional host Python path.
    Setup {
        #[arg(long)]
        ap_root: Option<PathBuf>,
        #[arg(long)]
        store: Option<PathBuf>,
        #[arg(long)]
        python: Option<PathBuf>,
        #[arg(long)]
        engine_dir: Option<PathBuf>,
        #[arg(long)]
        slot: Option<String>,
        #[arg(long, value_name = "MB_PER_SECOND")]
        speed_limit: Option<f64>,
    },
    /// Host a session: serves .apworld/patch sync over iroh P2P, auto-accepts friend YAMLs,
    /// supervises Archipelago MultiServer, and provides interactive /cog-swap commands.
    Host {
        /// Run continuously with an external MultiServer and this trusted room.py controller.
        #[arg(long, requires_all=["no_server","address"], conflicts_with_all=["trust_uploads","templates"])]
        service: Option<PathBuf>,
        /// Session folder holding Players/, current.archipelago, current.apsave, patches/.
        #[arg(default_value = "acs_session")]
        session: PathBuf,
        /// Friendly session name shown to players.
        #[arg(long, default_value = "Archipelago Session")]
        name: String,
        /// Address players connect their Archipelago game clients to (e.g. my-host.com:38281).
        #[arg(long)]
        address: Option<String>,
        /// Archipelago MultiServer TCP/WebSocket port (default: 38281).
        #[arg(long, default_value_t = 38281)]
        port: u16,
        /// Optional fixed UDP port for iroh P2P (forward on router to avoid relay fallback).
        #[arg(long)]
        p2p_port: Option<u16>,
        /// Optional room password passed to MultiServer.
        #[arg(long)]
        password: Option<String>,
        /// Run P2P file sync + YAML inbox only without launching MultiServer.
        #[arg(long)]
        no_server: bool,
        /// Disable automatic iroh MultiServer tunneling (requires port-forwarding --port instead).
        #[arg(long)]
        no_tunnel: bool,
        /// Include YAML templates from <ap_root>/acs_templates in the synced pack.
        #[arg(long)]
        templates: bool,
        /// Automatically install dependencies from all room-code holders. APWorlds execute Python.
        #[arg(long)]
        trust_uploads: bool,
        /// Bind iroh to a specific local address without relays (for local/LAN testing).
        #[arg(long, hide = true)]
        bind: Option<SocketAddr>,
    },
    /// Generate an initial multiworld seed from <session>/Players/*.yaml.
    Generate {
        #[arg(default_value = "acs_session")]
        session: PathBuf,
        #[arg(long)]
        seed: Option<u64>,
    },
    /// Import a game generated outside acs (AP_*.zip or .archipelago, plus its .apsave) into
    /// <session> so it can be hosted and cog-swapped. The original files are not modified.
    Import {
        /// The AP_*.zip or .archipelago file.
        game: PathBuf,
        #[arg(default_value = "acs_session")]
        session: PathBuf,
        /// Original numeric generator seed, for games without the AP spoiler header.
        #[arg(long)]
        seed: Option<u128>,
        /// The game's .apsave (defaults to the .apsave next to the game file, if any).
        #[arg(long)]
        save: Option<PathBuf>,
    },
    /// Rebalance an existing session (.archipelago + .apsave) against <session>/Players/*.yaml.
    CogSwap {
        #[arg(default_value = "acs_session")]
        session: PathBuf,
        /// Preview rebalance changes and warnings without modifying session files.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        seed: Option<u64>,
    },
    /// Sync .apworld files and slot patches from the host and deploy reversibly.
    #[command(visible_alias = "enable")]
    Join {
        /// Host room code (<endpoint_id>:<token>). Defaults to your last joined code.
        code: Option<String>,
        /// Slot to download player files for. Without a slot only shared files sync.
        #[arg(long)]
        slot: Option<String>,
        /// Keep running and auto-sync whenever the host triggers /cog-swap.
        #[arg(long)]
        watch: bool,
        /// Polling interval in seconds when --watch is enabled.
        #[arg(long, default_value_t = 10)]
        interval: u64,
        /// Local port to expose the iroh MultiServer tunnel on when --watch is active (default: 38281).
        #[arg(long, default_value_t = 38281)]
        tunnel_port: u16,
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// Open a local TCP tunnel (default 127.0.0.1:38281) over iroh to the host's MultiServer.
    Tunnel {
        /// Host room code (defaults to last joined code).
        code: Option<String>,
        /// Local port for your Archipelago game client to connect to.
        #[arg(long, default_value_t = 38281)]
        port: u16,
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// Upload/update your player .yaml to the host over iroh P2P (auto-accepted into Players/).
    PushYaml {
        file: PathBuf,
        /// Host room code (defaults to last joined code).
        code: Option<String>,
        /// Require the matching custom world. It is included automatically when found.
        #[arg(long)]
        with_world: bool,
        /// Skip automatic custom world and game data uploads.
        #[arg(long, conflicts_with = "with_world")]
        yaml_only: bool,
        /// Optional filename override on the host.
        #[arg(long)]
        name: Option<String>,
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// Submit an .apworld or game data file for approval by the host.
    PushFile {
        file: PathBuf,
        /// Host room code (defaults to last joined code).
        code: Option<String>,
        /// Target relative to AP, e.g. sm64hack_jsons/custom_jsons/course.json.
        #[arg(long)]
        path: Option<String>,
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// Review or change a Dedicated room. Generation and preview run on this desktop.
    Room {
        #[arg(value_enum, default_value = "status")]
        action: desktop::Action,
        /// YAML name, pending path, APWorld digest, backup ID or job ID.
        #[arg(default_value = "")]
        value: String,
        #[arg(long)]
        code: Option<String>,
        #[arg(long)]
        revision: Option<u64>,
        #[arg(long, default_value = "")]
        confirm: String,
        #[arg(long)]
        seed: Option<u64>,
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// Manage the configured room using a saved, endpoint-specific administrator credential.
    Manage {
        #[arg(value_enum, default_value = "status")]
        action: Action,
        /// Filename, RAM target in MiB (0 for Automatic), backup ID or admin name.
        #[arg(default_value = "")]
        value: String,
        #[arg(long)]
        confirm: Option<String>,
        #[arg(long)]
        revision: Option<String>,
        #[arg(long, hide = true)]
        peer_address: Option<SocketAddr>,
    },
    /// Unload synced files and restore your Archipelago folder back to its exact original state.
    Disable,
    /// Show configured paths, deploy state, and cached room info.
    Status,
    /// Remove cached BLAKE3 objects not used by the current pack.
    Clean,
    /// Install the latest stable ACS release. Run again to use the new version.
    Update {
        /// Report availability without installing.
        #[arg(long)]
        check: bool,
    },
    /// Open the desktop GUI window.
    Gui,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    archipelago_cog_swap::JSON.store(cli.json, Ordering::Relaxed);

    let command = match cli.command {
        Some(c) => c,
        None => {
            let has_display = cfg!(not(target_os = "linux"))
                || std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
                || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
            if has_display && !cli.json {
                Command::Gui
            } else {
                Command::Status
            }
        }
    };

    if matches!(command, Command::Gui) {
        return match gui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }

    let _ = ctrlc::set_handler(|| {
        archipelago_cog_swap::CANCELLED.store(true, Ordering::Relaxed);
    });

    match run_command(command, !cli.json) {
        Ok(value) => {
            if cli.json {
                println!("{}", serde_json::to_string(&value).unwrap_or_default());
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if cli.json {
                println!("{}", json!({"error": e}));
            } else {
                eprintln!("Error [{}]: {}", e.code, e.message);
            }
            ExitCode::FAILURE
        }
    }
}

fn resolve_ap(settings: &Settings) -> Result<ApEnv> {
    let root = settings
        .ap_root
        .clone()
        .or_else(ap_env::auto_detect)
        .ok_or_else(|| {
            Error::new(
                "setup_required",
                "Could not locate Archipelago folder. Run `acs setup --ap-root <path>`.",
            )
        })?;
    ApEnv::from_root(&root, settings.python.as_deref())
}

fn resolve_engine(settings: &Settings, ap_env: &ApEnv) -> Result<EngineRunner> {
    let py = ap_env.require_python()?.to_path_buf();
    EngineRunner::resolve(py, settings.engine_dir.as_deref())
}

fn resolve_code(code: Option<String>, settings: &Settings) -> Result<RoomCode> {
    let raw = code.or_else(|| settings.last_code.clone()).ok_or_else(|| {
        Error::new(
            "missing_code",
            "No room code given and none remembered. Pass the host's room code.",
        )
    })?;
    RoomCode::parse(&raw)
}

fn run_command(cmd: Command, interactive: bool) -> Result<Value> {
    let mut settings = Settings::load()?;
    archipelago_cog_swap::throttle::set(settings.speed_limit_bytes());

    match cmd {
        Command::Update { check } => {
            let current = env!("CARGO_PKG_VERSION");
            let release = update::check()?;
            let available = release.as_ref().map(|u| u.version.to_string());
            if let Some(update) = release {
                if !check {
                    update.install(false)?;
                }
                if interactive {
                    if check {
                        eprintln!(
                            "ACS v{} is available. Run `acs update` to install.",
                            update.version
                        );
                    } else {
                        eprintln!("Installed ACS v{}. Restart ACS to use it.", update.version);
                    }
                }
            } else if interactive {
                eprintln!("ACS v{current} is up to date.");
            }
            Ok(
                json!({"current": current, "available": available, "installed": !check && available.is_some()}),
            )
        }
        Command::Setup {
            ap_root,
            store,
            python,
            engine_dir,
            slot,
            speed_limit,
        } => {
            let detected = ap_env::auto_detect();
            if let Some(p) = ap_root {
                settings.ap_root = Some(p);
            } else if settings.ap_root.is_none() {
                if let Some(d) = detected {
                    let ans = config::ask(
                        "Archipelago / MWGG folder:",
                        Some(&d.to_string_lossy()),
                        interactive,
                    )?;
                    if !ans.is_empty() {
                        settings.ap_root = Some(PathBuf::from(ans));
                    }
                } else if interactive && io::stdin().is_terminal() {
                    let ans = config::ask("Archipelago / MWGG folder:", None, interactive)?;
                    if !ans.is_empty() {
                        settings.ap_root = Some(PathBuf::from(ans));
                    }
                }
            }
            if let Some(s) = store {
                settings.store = Some(s);
            }
            if let Some(p) = python {
                settings.python = Some(p);
            }
            if let Some(e) = engine_dir {
                settings.engine_dir = Some(e);
            }
            if let Some(sl) = slot {
                settings.slot_name = Some(sl);
            }
            if let Some(lim) = speed_limit {
                settings.speed_limit = Some(lim);
            }
            settings.save()?;
            if interactive {
                eprintln!("Saved settings to {}", config::directory()?.display());
            }
            Ok(json!({"settings": settings}))
        }

        Command::Generate { session, seed } => {
            let ap_env = resolve_ap(&settings)?;
            let engine = resolve_engine(&settings, &ap_env)?;
            let host_session = HostSession::open(&session)?;
            let res = host_session.generate(&ap_env, &engine, seed)?;
            if interactive {
                eprintln!(
                    "Generated seed {:?} (epoch {}) -> {}",
                    res.seed_name, res.epoch, res.multidata
                );
            }
            Ok(json!(res))
        }

        Command::Import {
            game,
            session,
            save,
            seed,
        } => {
            let ap_env = resolve_ap(&settings)?;
            let engine = resolve_engine(&settings, &ap_env)?;
            let host_session = HostSession::open(&session)?;
            let res = host_session.import_game(&ap_env, &engine, &game, save.as_deref(), seed)?;
            if interactive {
                eprintln!(
                    "Imported seed {:?} ({} players) -> {}",
                    res.seed_name,
                    res.players.len(),
                    res.multidata
                );
                for warning in &res.warnings {
                    eprintln!("{warning}");
                }
            }
            Ok(json!(res))
        }

        Command::CogSwap {
            session,
            dry_run,
            seed,
        } => {
            let ap_env = resolve_ap(&settings)?;
            let engine = resolve_engine(&settings, &ap_env)?;
            let host_session = HostSession::open(&session)?;
            let report = host_session.cog_swap(&ap_env, &engine, dry_run, seed)?;
            if interactive {
                print_cog_swap_report(&report);
            }
            Ok(json!(report))
        }

        Command::Room {
            action,
            value,
            code,
            revision,
            confirm,
            seed,
            peer_address,
        } => {
            let room = resolve_code(code, &settings)?;
            let client = peer::dedicated::Client::new(&room, peer_address);
            let result = desktop::run(
                &client,
                &settings,
                desktop::Request {
                    action,
                    value,
                    revision,
                    confirm,
                    seed,
                },
            )?;
            if interactive {
                println!("{}", serde_json::to_string_pretty(&result)?);
            }
            Ok(json!(result))
        }
        Command::Manage {
            action,
            value,
            confirm,
            revision,
            peer_address,
        } => {
            let code = resolve_code(None, &settings)?;
            let key = managed::credential(&code, "")?;
            let req = Request {
                action,
                value,
                revision: revision.unwrap_or_default(),
                confirm: confirm.unwrap_or_default(),
            };
            let state = peer::manage(&code, peer_address, &key, &req)?;
            if interactive {
                println!("{}", serde_json::to_string_pretty(&state)?)
            }
            Ok(json!(state))
        }
        Command::Host {
            service,
            session,
            name,
            address,
            port,
            p2p_port,
            password,
            no_server,
            no_tunnel,
            templates,
            trust_uploads,
            bind,
        } => {
            let ap_env = resolve_ap(&settings)?;
            let engine = resolve_engine(&settings, &ap_env).ok();
            let host_session = HostSession::open(&session)?;
            let managed = service.is_some();
            let _host_lock =
                archipelago_cog_swap::files::Lock::take(&host_session.dir.join(".acs-host.lock"))?;
            let manager = if let Some(path) = service {
                Some(managed::Manager::open(
                    host_session.clone(),
                    ap_env.clone(),
                    resolve_engine(&settings, &ap_env)?,
                    path,
                )?)
            } else {
                None
            };
            let tunnel_enabled = !no_server && !no_tunnel;
            let server_address = address.unwrap_or_else(|| format!("127.0.0.1:{port}"));

            let published = host_session.build_published(
                &ap_env,
                engine.as_ref(),
                &name,
                &server_address,
                password.is_some(),
                tunnel_enabled,
                templates,
            )?;
            let key = host_session.key()?;
            let token = host_session.token()?;
            let inbox = YamlInbox {
                players_dir: host_session.players_dir(),
                ap_root: ap_env.root.clone(),
                trust_uploads,
                token: Some(token.clone()),
                on_received: Some(Arc::new(move |fname, _| {
                    if !trust_uploads
                        && !fname.to_ascii_lowercase().ends_with(".yaml")
                        && !fname.to_ascii_lowercase().ends_with(".yml")
                    {
                        eprintln!("Pending file {fname}. Review with /inbox.");
                    }
                })),
            };
            let shared = SharedState::with_manager(published, Some(inbox), manager)?;
            if tunnel_enabled {
                shared.set_tunnel_target(Some((
                    SocketAddr::from(([127, 0, 0, 1], port)),
                    Some(token.clone()),
                )));
            }
            let peer_server = PeerServer::start(key, shared.clone(), bind, p2p_port)?;
            host_session.watch_progress(&ap_env, engine.as_ref(), &shared, || {});
            if managed {
                eprintln!("ACS room online. Game address {server_address}");
                while !archipelago_cog_swap::CANCELLED.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                }
                peer_server.shutdown()?;
                return Ok(json!({"stopped":true}));
            }
            let room_code = RoomCode::format(&peer_server.endpoint_id, Some(&token));

            eprintln!("========================================================");
            eprintln!("  Archipelago Cog Swap Host Running");
            eprintln!("  Session:   {}", host_session.dir.display());
            if trust_uploads {
                eprintln!("  Automatic installs enabled. Anyone with the room code can supply Python code to Archipelago.");
            }
            eprintln!("  Room Code: {room_code}");
            if tunnel_enabled {
                eprintln!("  AP Server: tunneled over iroh (friends connect to 127.0.0.1:38281 — zero port forwarding!)");
            } else {
                eprintln!("  AP Server: {server_address}");
            }
            eprintln!("  Commands:  /cog-swap [--dry-run] | /roster | /remove <name> | /generate | /sync-refresh | /inbox | /accept <file> | /reject <file> | /quit");
            eprintln!("========================================================");

            let mut supervisor: Option<ServerSupervisor> = None;
            if !no_server && host_session.multidata_path().is_file() {
                let cmd = ap_env.require_server_cmd()?.clone();
                let mut sup = ServerSupervisor::new(
                    ServerConfig {
                        cmd,
                        multidata: host_session.multidata_path(),
                        port,
                        password: password.clone(),
                        bind_host: None,
                    },
                    Some(Arc::new(|line| println!("[AP] {line}"))),
                );
                sup.start()?;
                supervisor = Some(sup);
            } else if !no_server {
                eprintln!(
                    "No current.archipelago yet. Collect YAMLs in {} then run `/generate`.",
                    host_session.players_dir().display()
                );
            }

            // Interactive host command loop (also exits cleanly on Ctrl-C or EOF).
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                if archipelago_cog_swap::CANCELLED.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(raw) = line else { break };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "/quit" || trimmed == "/exit" {
                    break;
                }
                if trimmed == "/code" {
                    eprintln!("Room Code: {room_code}");
                    continue;
                }
                if trimmed == "/roster" {
                    let staged = host_session.list_staged_yamls()?;
                    eprintln!("Staged Players/*.yaml ({}):", staged.len());
                    for s in staged {
                        eprintln!("  - {} ({}) [{}]", s.name, s.game, s.file);
                    }
                    let pack = shared.current_pack();
                    if !pack.room.active_players.is_empty() {
                        eprintln!("Active multiworld (epoch {}):", pack.room.epoch);
                        for p in &pack.room.active_players {
                            eprintln!(
                                "  [{}] {} — {} ({}/{})",
                                p.slot, p.name, p.game, p.checks_done, p.checks_total
                            );
                        }
                    }
                    continue;
                }
                if let Some(target) = trimmed.strip_prefix("/remove ") {
                    match host_session.remove_player(target) {
                        Ok(r) => eprintln!("Moved to Players/_removed/: {}", r.join(", ")),
                        Err(e) => eprintln!("Remove failed: {e}"),
                    }
                    continue;
                }
                if trimmed == "/inbox" {
                    eprintln!("Pending files in .acs-inbox/. Only accept trusted files. Worlds execute code and are shared with players.");
                    for file in uploads::pending(&host_session.players_dir())? {
                        eprintln!("  {file}");
                    }
                    continue;
                }
                let mut refresh = trimmed == "/sync-refresh";
                if let Some(rel) = trimmed
                    .strip_prefix("/accept ")
                    .or_else(|| trimmed.strip_prefix("/reject "))
                {
                    let accept = trimmed.starts_with("/accept ");
                    match uploads::review(&host_session.players_dir(), &ap_env.root, rel, accept) {
                        Ok(()) if accept => {
                            eprintln!("Installed {rel}.");
                            refresh = true;
                        }
                        Ok(()) => {
                            eprintln!("Discarded {rel}.");
                            continue;
                        }
                        Err(e) => {
                            eprintln!("Review failed: {e}");
                            continue;
                        }
                    }
                }
                if refresh {
                    match host_session.build_published(
                        &ap_env,
                        engine.as_ref(),
                        &name,
                        &server_address,
                        password.is_some(),
                        tunnel_enabled,
                        templates,
                    ) {
                        Ok(p) => {
                            shared.update(p)?;
                            eprintln!("Refreshed live P2P sync pack.");
                        }
                        Err(e) => eprintln!("Refresh failed: {e}"),
                    }
                    continue;
                }
                if trimmed == "/generate" {
                    let Some(eng) = &engine else {
                        eprintln!("Python engine not configured; cannot generate.");
                        continue;
                    };
                    if let Some(sup) = supervisor.as_mut() {
                        let _ = sup.graceful_stop(Duration::from_secs(5));
                    }
                    match host_session.generate(&ap_env, eng, None) {
                        Ok(res) => {
                            eprintln!(
                                "Generated seed {:?} ({} players).",
                                res.seed_name,
                                res.players.len()
                            );
                            match host_session.build_published(
                                &ap_env,
                                Some(eng),
                                &name,
                                &server_address,
                                password.is_some(),
                                tunnel_enabled,
                                templates,
                            ) {
                                Ok(p) => shared.update(p)?,
                                Err(e) => eprintln!(
                                    "Generated the world, but publishing files failed. {e}"
                                ),
                            }
                            if !no_server {
                                if let Ok(cmd) = ap_env.require_server_cmd() {
                                    let mut sup = ServerSupervisor::new(
                                        ServerConfig {
                                            cmd: cmd.clone(),
                                            multidata: host_session.multidata_path(),
                                            port,
                                            password: password.clone(),
                                            bind_host: None,
                                        },
                                        Some(Arc::new(|l| println!("[AP] {l}"))),
                                    );
                                    if let Err(e) = sup.start() {
                                        eprintln!("Failed to start MultiServer: {e}");
                                    } else {
                                        supervisor = Some(sup);
                                    }
                                }
                            }
                        }
                        Err(e) => eprintln!("Generation failed: {e}"),
                    }
                    continue;
                }
                if trimmed == "/cog-swap" || trimmed == "/cog-swap --dry-run" {
                    let dry_run = trimmed.contains("--dry-run");
                    let Some(eng) = &engine else {
                        eprintln!("Python engine not configured; cannot run /cog-swap.");
                        continue;
                    };
                    if !dry_run {
                        if let Some(sup) = supervisor.as_mut() {
                            eprintln!("Saving and pausing MultiServer for /cog-swap...");
                            let _ = sup.graceful_stop(Duration::from_secs(5));
                        }
                    }
                    match host_session.cog_swap(&ap_env, eng, dry_run, None) {
                        Ok(report) => {
                            print_cog_swap_report(&report);
                            if !dry_run {
                                match host_session.build_published(
                                    &ap_env,
                                    Some(eng),
                                    &name,
                                    &server_address,
                                    password.is_some(),
                                    tunnel_enabled,
                                    templates,
                                ) {
                                    Ok(p) => {
                                        shared.update(p)?;
                                        eprintln!(
                                        "Published epoch {} over P2P (watching clients will auto-sync).",
                                        report.epoch
                                    );
                                    }
                                    Err(e) => eprintln!(
                                        "Applied the swap, but publishing files failed. {e}"
                                    ),
                                }
                                if let Some(sup) = supervisor.as_mut() {
                                    if let Err(e) = sup.restart_with(&host_session.multidata_path())
                                    {
                                        eprintln!("Failed to restart MultiServer: {e}");
                                    } else {
                                        eprintln!("MultiServer restarted on port {port}.");
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("/cog-swap failed (previous save untouched): {e}");
                            if !dry_run {
                                if let Some(sup) = supervisor.as_mut() {
                                    let _ = sup.start();
                                }
                            }
                        }
                    }
                    continue;
                }

                // Forward any other command straight to Archipelago MultiServer.
                if let Some(sup) = supervisor.as_mut() {
                    if let Err(e) = sup.send_command(trimmed) {
                        eprintln!("Could not send to MultiServer: {e}");
                    }
                } else {
                    eprintln!("MultiServer is not running (unknown command: {trimmed}).");
                }
            }

            if let Some(mut sup) = supervisor {
                eprintln!("Saving and stopping MultiServer...");
                let _ = sup.graceful_stop(Duration::from_secs(5));
            }
            peer_server.shutdown()?;
            Ok(json!({"stopped": true, "room_code": room_code}))
        }

        Command::Join {
            code,
            slot,
            watch,
            interval,
            tunnel_port,
            peer_address,
        } => {
            let room_code = resolve_code(code.clone(), &settings)?;
            if let Some(raw) = code {
                settings.last_code = Some(raw);
                let _ = settings.save();
            }
            let ap_env = resolve_ap(&settings)?;
            let store = Store::open(&settings.resolved_store()?)?;
            let slot_name = slot.or_else(|| settings.slot_name.clone());

            if interactive && slot_name.as_deref().is_none_or(|s| s.trim().is_empty()) {
                eprintln!("Syncing shared worlds and templates. Use --slot <name> to download your player files.");
            }
            let summary = sync::join_and_sync(
                &room_code,
                peer_address,
                &ap_env.root,
                &store,
                slot_name.as_deref(),
            )?;

            if interactive {
                if let (Some(slot), Some(pack)) = (slot_name.as_deref(), store.pack()?) {
                    let files: Vec<_> = sync::select_entries(&pack, Some(slot))
                        .into_iter()
                        .filter(|e| e.kind == archipelago_cog_swap::pack::FileKind::Patch)
                        .collect();
                    if let Some(player) = pack
                        .room
                        .active_players
                        .iter()
                        .find(|p| p.name.eq_ignore_ascii_case(slot.trim()))
                    {
                        let (hint, guide) =
                            archipelago_cog_swap::play::guide(&player.game, !files.is_empty());
                        eprintln!("{} · {}\n{hint}\n{guide}", player.name, player.game);
                    }
                }
            }

            let tunneled = store.pack()?.is_some_and(|p| p.room.tunnel_enabled);
            if interactive && !tunneled {
                eprintln!("Connect your game client to {}", summary.server_address);
            }
            if interactive && tunneled && !watch {
                eprintln!("Use join --watch or acs tunnel to open the game connection.");
            }
            if watch {
                let _tunnel = if tunneled {
                    let t = PeerTunnel::start(room_code.clone(), peer_address, tunnel_port)?;
                    eprintln!(
                        "MultiServer tunnel active. Connect your game client to {}",
                        t.local_addr
                    );
                    Some(t)
                } else {
                    None
                };
                eprintln!(
                    "Watching host every {interval}s for /cog-swap updates (Ctrl-C to stop)..."
                );
                sync::watch(
                    &room_code,
                    peer_address,
                    &ap_env.root,
                    &store,
                    slot_name.as_deref(),
                    Duration::from_secs(interval.max(2)),
                    &archipelago_cog_swap::CANCELLED,
                )?;
            }
            Ok(json!(summary))
        }

        Command::Tunnel {
            code,
            port,
            peer_address,
        } => {
            let room_code = resolve_code(code, &settings)?;
            let tunnel = PeerTunnel::start(room_code, peer_address, port)?;
            let local_port = tunnel.local_addr.port();
            eprintln!(
                "Tunnel open -> connect your Archipelago game client to 127.0.0.1:{local_port} (Ctrl-C to stop)"
            );
            while !archipelago_cog_swap::CANCELLED.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
            }
            tunnel.shutdown()?;
            Ok(json!({"local_port": local_port, "stopped": true}))
        }

        Command::PushFile {
            file,
            code,
            path,
            peer_address,
        } => {
            let code = resolve_code(code, &settings)?;
            let rel = if let Some(path) = path {
                path
            } else if file
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("apworld"))
            {
                file.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            } else {
                uploads::data_path(&resolve_ap(&settings)?.root, &file)?
            };
            let status = peer::upload_file(&code, peer_address, &file, &rel)?;
            if interactive {
                eprintln!("{}", status.message(&rel));
            }
            Ok(
                json!({"uploaded":rel,"pending":status.pending,"kept_existing":status.kept_existing}),
            )
        }
        Command::PushYaml {
            file,
            with_world,
            yaml_only,
            code,
            name,
            peer_address,
        } => {
            let room_code = resolve_code(code, &settings)?;
            let ap = if with_world {
                Some(resolve_ap(&settings)?)
            } else if yaml_only {
                None
            } else {
                resolve_ap(&settings).ok()
            };
            let report = peer::upload_player_files(
                &room_code,
                peer_address,
                &file,
                name.as_deref(),
                ap.as_ref(),
                with_world,
                Default::default(),
            )?;
            if interactive {
                for (name, status) in &report.dependencies {
                    eprintln!("{}", status.message(name));
                }
                for warning in &report.warnings {
                    eprintln!("Warning: {warning}");
                }
                eprintln!("Sent {} for the next roster.", report.uploaded);
            }
            Ok(json!(report))
        }

        Command::Disable => {
            let ap_env = resolve_ap(&settings)?;
            let report = Target::new(ap_env.root).disable()?;
            report.log_files();
            if interactive {
                eprintln!(
                    "Restored Archipelago folder: removed {} synced files, restored {} backups.",
                    report.removed, report.restored
                );
            }
            Ok(json!(report))
        }

        Command::Status => {
            let ap_root = settings.ap_root.clone().or_else(ap_env::auto_detect);
            let deploy_state = ap_root
                .as_ref()
                .map(|r| match Target::new(r.clone()).state() {
                    DeployState::Clean => "clean".to_owned(),
                    DeployState::Interrupted => "interrupted".to_owned(),
                    DeployState::Loaded {
                        pack_name, epoch, ..
                    } => format!("loaded: {pack_name} (epoch {epoch})"),
                });
            let store_path = settings.resolved_store()?;
            let cached_pack = Store::open(&store_path)
                .ok()
                .and_then(|s| s.pack().ok().flatten());
            if interactive {
                eprintln!("Archipelago root: {:?}", ap_root);
                eprintln!("Store folder:     {}", store_path.display());
                eprintln!(
                    "Deploy state:     {}",
                    deploy_state.as_deref().unwrap_or("unconfigured")
                );
                if let Some(p) = &cached_pack {
                    eprintln!(
                        "Last pack:        {} (epoch {}, server {})",
                        p.name, p.room.epoch, p.room.server_address
                    );
                }
            }
            Ok(json!({
                "ap_root": ap_root,
                "store": store_path,
                "deploy_state": deploy_state,
                "last_pack": cached_pack,
            }))
        }

        Command::Clean => {
            let store = Store::open(&settings.resolved_store()?)?;
            let freed = store.clean()?;
            if interactive {
                eprintln!("Freed {} from store cache.", size(freed));
            }
            Ok(json!({"freed_bytes": freed}))
        }

        Command::Gui => unreachable!(),
    }
}

fn print_cog_swap_report(r: &archipelago_cog_swap::engine::CogSwapReport) {
    eprintln!(
        "{} — Epoch {}, Seed {:?}:",
        if r.dry_run {
            "DRY-RUN /cog-swap"
        } else {
            "/cog-swap COMPLETE"
        },
        r.epoch,
        r.seed_name
    );
    eprintln!("  Continuing: {:?}", r.continuing);
    eprintln!("  Swapped:    {:?}", r.swapped);
    eprintln!("  Joining:    {:?}", r.joining);
    eprintln!("  Departing:  {:?}", r.departing);
    eprintln!(
        "  Balance:    {} open locs | +{} filler | -{} filler, -{} traps, -{} useful | {} overflow granted",
        r.open_locations,
        r.filler_added,
        r.filler_trimmed,
        r.traps_trimmed,
        r.useful_trimmed,
        r.overflow_granted
    );
    for w in &r.warnings {
        eprintln!("  WARNING:    {w}");
    }
}
