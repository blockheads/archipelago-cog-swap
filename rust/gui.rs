//! Plain, functional desktop UI (`eframe`/`egui`) for Archipelago Cog Swap (`acs`).
use archipelago_cog_swap::{
    ap_env::{self, ApEnv},
    config::Settings,
    deploy::{DeployState, Target},
    engine::{CogSwapReport, EngineRunner},
    files::fold,
    host::{self, HostSession, StagedYaml},
    pack::{FileKind, Pack, PlayerSummary},
    peer::{self, PeerServer, PeerTunnel, RoomCode, SharedState, YamlInbox},
    server::{ServerConfig, ServerSupervisor},
    store::Store,
    sync, Error, Result, CANCELLED,
};
use eframe::egui;
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Play,
    Host,
}

type LogHandle = Arc<Mutex<VecDeque<String>>>;

enum PickKind {
    ApFolder,
    StoreFolder,
    SessionFolder,
    ClientYaml,
}

enum UiMsg {
    /// A friend's .apworld landed in custom_worlds: reshare files with everyone.
    WorldsChanged,
    Log(String),
    Progress(String, f32),
    PackLoaded(Box<Pack>),
    TunnelReady(PeerTunnel),
    PickedFolder(PickKind, PathBuf),
    PickedFiles(PickKind, Vec<PathBuf>),
    YamlUploaded(String),
    Status(String),
    Error(String),
    HostSwapDone {
        report: Box<CogSwapReport>,
        pack: Option<Box<Pack>>,
        restarted_logs: Option<LogHandle>,
    },
    HostGenerateDone {
        msg: String,
        pack: Option<Box<Pack>>,
        restarted_logs: Option<LogHandle>,
    },
    RosterChanged,
    Done,
}

struct RunningHost {
    session: HostSession,
    room_code: String,
    peer_server: PeerServer,
    supervisor: Arc<Mutex<Option<ServerSupervisor>>>,
    server_logs: Option<LogHandle>,
    pack_name: String,
    port: u16,
    password: Option<String>,
}

struct App {
    mode: Mode,
    settings: Settings,

    // Setup
    ap_root_str: String,
    store_str: String,
    python_str: String,
    engine_str: String,
    speed_limit: f64,

    // Play
    room_code_input: String,
    slot_str: String,
    loaded_pack: Option<Pack>,
    tunnel: Option<PeerTunnel>,
    watching: bool,
    watch_stop: Arc<AtomicBool>,
    last_synced_code: Option<String>,

    // Host
    session_dir_str: String,
    pack_name_str: String,
    server_port_str: String,
    server_pw_str: String,
    staged_yamls: Vec<StagedYaml>,
    removed_yamls: Vec<StagedYaml>,
    host_pack: Option<Pack>,
    console_input: String,
    running_host: Option<RunningHost>,

    // Runtime feedback
    busy: Option<String>,
    progress: Option<(String, f32)>,
    status: String,
    error: Option<String>,
    copied_until: Option<(String, Instant)>,
    logs: VecDeque<String>,
    tx: mpsc::Sender<UiMsg>,
    rx: mpsc::Receiver<UiMsg>,
}

/// X11 (XWayland on Wayland desktops) wherever DISPLAY is present; pure Wayland only without it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn prefers_x11(display: bool, wayland: bool) -> bool {
    display || !wayland
}

pub fn run() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([660.0, 620.0])
            .with_drag_and_drop(true)
            .with_title(concat!("Archipelago Cog Swap ", env!("CARGO_PKG_VERSION"))),
        ..Default::default()
    };

    #[cfg(target_os = "linux")]
    let options = {
        let mut options = options;
        let set = |v: &str| std::env::var_os(v).is_some_and(|v| !v.is_empty());
        if prefers_x11(set("DISPLAY"), set("WAYLAND_DISPLAY")) {
            options.event_loop_builder = Some(Box::new(|b| {
                winit::platform::x11::EventLoopBuilderExtX11::with_x11(b);
            }));
        }
        options
    };

    eframe::run_native(
        "Archipelago Cog Swap",
        options,
        Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx)))),
    )
    .map_err(|e| Error::new("gui_error", format!("Could not open window ({e}).")))
}

fn wide(text: &mut String) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).desired_width(f32::INFINITY)
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let settings = Settings::load().unwrap_or_default();
        let (tx, rx) = mpsc::channel();

        let log_tx = tx.clone();
        let log_ctx = ctx.clone();
        archipelago_cog_swap::set_event_sink(move |line| {
            let _ = log_tx.send(UiMsg::Log(line.to_owned()));
            log_ctx.request_repaint();
        });
        let prog_tx = tx.clone();
        let prog_ctx = ctx.clone();
        archipelago_cog_swap::set_progress_sink(move |label, frac| {
            let _ = prog_tx.send(UiMsg::Progress(label.to_owned(), frac));
            prog_ctx.request_repaint();
        });

        let ap_detected = settings.ap_root.clone().or_else(ap_env::auto_detect);
        let ap_root_str = ap_detected
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let store_str = settings
            .resolved_store()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let engine_str = settings
            .engine_dir
            .clone()
            .or_else(|| ap_env::find_engine_dir(None).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let loaded_pack = settings
            .resolved_store()
            .ok()
            .and_then(|p| Store::open(&p).ok())
            .and_then(|s| s.pack().ok().flatten());

        let initial_status = match ap_detected.as_ref().map(|r| Target::new(r.clone()).state()) {
            Some(DeployState::Loaded {
                pack_name, epoch, ..
            }) => format!("Synced: {pack_name} (epoch {epoch})."),
            Some(DeployState::Interrupted) => {
                "Previous sync was interrupted; click Sync or Restore.".into()
            }
            Some(DeployState::Clean) => "Not synced.".into(),
            None => "Set your Archipelago folder under Setup.".into(),
        };

        let default_session = settings
            .session_dir
            .clone()
            .or_else(|| archipelago_cog_swap::config::default_session().ok())
            .unwrap_or_else(|| PathBuf::from("acs_session"));

        Self {
            mode: Mode::Play,
            room_code_input: settings.last_code.clone().unwrap_or_default(),
            slot_str: settings.slot_name.clone().unwrap_or_default(),
            python_str: settings
                .python
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            speed_limit: settings.speed_limit.unwrap_or(0.0),
            ap_root_str,
            store_str,
            engine_str,
            settings,
            loaded_pack,
            tunnel: None,
            watching: false,
            watch_stop: Arc::new(AtomicBool::new(false)),
            last_synced_code: None,
            session_dir_str: default_session.to_string_lossy().into_owned(),
            pack_name_str: String::new(),
            server_port_str: String::new(),
            server_pw_str: String::new(),
            staged_yamls: vec![],
            removed_yamls: vec![],
            host_pack: None,
            console_input: String::new(),
            running_host: None,
            busy: None,
            progress: None,
            status: initial_status,
            error: None,
            copied_until: None,
            logs: VecDeque::with_capacity(200),
            tx,
            rx,
        }
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        if self.logs.len() >= 200 {
            self.logs.pop_front();
        }
        self.logs.push_back(msg.into());
    }

    fn set_ok(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        self.error = None;
        self.status = s.clone();
        self.push_log(s);
    }

    fn set_err(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        self.error = Some(s.clone());
        self.push_log(format!("error: {s}"));
    }

    fn copy_text(&mut self, ctx: &egui::Context, key: &str, text: &str) {
        ctx.copy_text(text.to_owned());
        self.copied_until = Some((key.to_owned(), Instant::now() + Duration::from_secs(2)));
    }

    fn copied(&self, key: &str) -> bool {
        self.copied_until
            .as_ref()
            .is_some_and(|(k, until)| k == key && Instant::now() < *until)
    }

    fn drain_messages(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                UiMsg::Log(l) => self.push_log(l),
                UiMsg::Progress(t, f) => self.progress = Some((t, f)),
                UiMsg::PackLoaded(p) => self.loaded_pack = Some(*p),
                UiMsg::TunnelReady(t) => {
                    self.push_log(format!("Tunnel open on localhost:{}", t.local_addr.port()));
                    self.tunnel = Some(t);
                }
                UiMsg::PickedFolder(kind, dir) => match kind {
                    PickKind::ApFolder => {
                        self.ap_root_str = dir.to_string_lossy().into_owned();
                        self.save_settings();
                    }
                    PickKind::StoreFolder => {
                        self.store_str = dir.to_string_lossy().into_owned();
                        self.save_settings();
                    }
                    PickKind::SessionFolder => {
                        self.session_dir_str = dir.to_string_lossy().into_owned();
                        self.save_settings();
                        self.refresh_host_roster();
                    }
                    _ => {}
                },
                UiMsg::PickedFiles(kind, paths) => {
                    if let PickKind::ClientYaml = kind {
                        if let Some(first) = paths.into_iter().next() {
                            self.upload_yaml_file(ctx, first);
                        }
                    }
                }
                UiMsg::YamlUploaded(name) => {
                    self.busy = None;
                    self.progress = None;
                    self.set_ok(format!("Sent {name} to host — syncing..."));
                    self.sync_and_play(ctx);
                }
                UiMsg::Status(m) => self.set_ok(m),
                UiMsg::Error(e) => {
                    self.busy = None;
                    self.progress = None;
                    self.watching = false;
                    self.set_err(e);
                }
                UiMsg::HostSwapDone {
                    report,
                    pack,
                    restarted_logs,
                } => {
                    self.busy = None;
                    self.progress = None;
                    if let Some(p) = pack {
                        self.host_pack = Some(*p);
                    }
                    if let (Some(logs), Some(rh)) = (restarted_logs, self.running_host.as_mut()) {
                        rh.server_logs = Some(logs);
                    }
                    for w in &report.warnings {
                        self.push_log(format!("warning: {w}"));
                    }
                    self.set_ok(format!(
                        "{} (epoch {}): {} continuing, {} joined, {} swapped, {} left.",
                        if report.dry_run {
                            "Dry-run ok"
                        } else {
                            "Cog-Swap done"
                        },
                        report.epoch,
                        report.continuing.len(),
                        report.joining.len(),
                        report.swapped.len(),
                        report.departing.len(),
                    ));
                    self.refresh_host_roster();
                }
                UiMsg::HostGenerateDone {
                    msg,
                    pack,
                    restarted_logs,
                } => {
                    self.busy = None;
                    self.progress = None;
                    if let Some(p) = pack {
                        self.host_pack = Some(*p);
                    }
                    if let (Some(logs), Some(rh)) = (restarted_logs, self.running_host.as_mut()) {
                        rh.server_logs = Some(logs);
                    }
                    self.set_ok(msg);
                    self.refresh_host_roster();
                }
                UiMsg::RosterChanged => self.refresh_host_roster(),
                UiMsg::WorldsChanged => self.resync_files(),
                UiMsg::Done => {
                    self.busy = None;
                    self.progress = None;
                }
            }
        }
    }

    /// Opens an OS folder picker inside a Tokio runtime on a background thread (required for
    /// Linux `xdg-portal` / `zbus`, and keeps the UI responsive on all platforms).
    fn pick_folder_async(&self, ctx: &egui::Context, kind: PickKind, title: &'static str) {
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                let _ = tx.send(UiMsg::Error("Could not start dialog runtime.".into()));
                repaint.request_repaint();
                return;
            };
            let picked = rt.block_on(async move {
                rfd::AsyncFileDialog::new()
                    .set_title(title)
                    .pick_folder()
                    .await
                    .map(|h| h.path().to_path_buf())
            });
            if let Some(dir) = picked {
                let _ = tx.send(UiMsg::PickedFolder(kind, dir));
                repaint.request_repaint();
            }
        });
    }

    /// Opens an OS YAML file picker inside a Tokio runtime on a background thread.
    fn pick_yaml_async(&self, ctx: &egui::Context, kind: PickKind, title: &'static str) {
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                let _ = tx.send(UiMsg::Error("Could not start dialog runtime.".into()));
                repaint.request_repaint();
                return;
            };
            let picked: Vec<PathBuf> = rt.block_on(async move {
                rfd::AsyncFileDialog::new()
                    .set_title(title)
                    .add_filter("Archipelago YAML", &["yaml", "yml"])
                    .pick_file()
                    .await
                    .map(|h| vec![h.path().to_path_buf()])
                    .unwrap_or_default()
            });
            if !picked.is_empty() {
                let _ = tx.send(UiMsg::PickedFiles(kind, picked));
                repaint.request_repaint();
            }
        });
    }

    fn save_settings(&mut self) {
        self.settings.ap_root =
            (!self.ap_root_str.trim().is_empty()).then(|| PathBuf::from(self.ap_root_str.trim()));
        self.settings.store =
            (!self.store_str.trim().is_empty()).then(|| PathBuf::from(self.store_str.trim()));
        self.settings.python =
            (!self.python_str.trim().is_empty()).then(|| PathBuf::from(self.python_str.trim()));
        self.settings.engine_dir =
            (!self.engine_str.trim().is_empty()).then(|| PathBuf::from(self.engine_str.trim()));
        self.settings.slot_name =
            (!self.slot_str.trim().is_empty()).then(|| self.slot_str.trim().to_owned());
        self.settings.session_dir = (!self.session_dir_str.trim().is_empty())
            .then(|| PathBuf::from(self.session_dir_str.trim()));
        self.settings.speed_limit = (self.speed_limit > 0.0).then_some(self.speed_limit);
        archipelago_cog_swap::throttle::set(self.settings.speed_limit_bytes());
        let _ = self.settings.save();
    }

    fn resolved_ap_env(&self) -> Result<ApEnv> {
        let root = if self.ap_root_str.trim().is_empty() {
            ap_env::auto_detect().ok_or_else(|| {
                Error::new(
                    "setup_required",
                    "Set your Archipelago folder under Setup first.",
                )
            })?
        } else {
            PathBuf::from(self.ap_root_str.trim())
        };
        let py =
            (!self.python_str.trim().is_empty()).then(|| PathBuf::from(self.python_str.trim()));
        ApEnv::from_root(&root, py.as_deref())
    }

    fn resolved_engine(&self, ap_env: &ApEnv) -> Result<EngineRunner> {
        let py = ap_env.require_python()?.to_path_buf();
        let explicit =
            (!self.engine_str.trim().is_empty()).then(|| PathBuf::from(self.engine_str.trim()));
        let dir = ap_env::find_engine_dir(explicit.as_deref())?;
        Ok(EngineRunner::new(py, dir))
    }

    fn refresh_host_roster(&mut self) {
        if let Ok(sess) = HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
            self.staged_yamls = sess.list_staged_yamls().unwrap_or_default();
            self.removed_yamls = sess.list_removed_yamls().unwrap_or_default();
            if let Some(rh) = &self.running_host {
                self.host_pack = Some(rh.peer_server.state.current_pack());
            }
        }
    }

    // ---------------- Player Actions ----------------

    fn sync_and_play(&mut self, ctx: &egui::Context) {
        self.save_settings();
        let code_str = self.room_code_input.trim().to_owned();
        let code = match RoomCode::parse(&code_str) {
            Ok(c) => c,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let store_path = match self.settings.resolved_store() {
            Ok(p) => p,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };

        self.settings.last_code = Some(code_str.clone());
        self.last_synced_code = Some(code_str);
        let _ = self.settings.save();
        let slot = (!self.slot_str.trim().is_empty()).then(|| self.slot_str.trim().to_owned());

        self.watch_stop.store(true, Ordering::Relaxed);
        self.tunnel = None;
        let new_watch_stop = Arc::new(AtomicBool::new(false));
        self.watch_stop = new_watch_stop.clone();
        self.watching = true;

        CANCELLED.store(false, Ordering::Relaxed);
        self.busy = Some("Syncing...".into());
        self.error = None;
        self.logs.clear();
        let tx = self.tx.clone();
        let repaint = ctx.clone();

        std::thread::spawn(move || {
            let res = (|| -> Result<(String, u32, String)> {
                let store = Store::open(&store_path)?;
                let sum = sync::join_and_sync(&code, None, &ap_env.root, &store, slot.as_deref())?;
                let mut connect_str = sum.server_address.clone();
                if let Some(p) = store.pack()? {
                    let want_tunnel = p.room.tunnel_enabled;
                    let _ = tx.send(UiMsg::PackLoaded(Box::new(p)));
                    if want_tunnel {
                        if let Ok(tun) = PeerTunnel::start(code.clone(), None, 38281) {
                            connect_str = format!("localhost:{}", tun.local_addr.port());
                            let _ = tx.send(UiMsg::TunnelReady(tun));
                        }
                    }
                }
                Ok((
                    format!(
                        "Synced '{}' (epoch {}). Connect to {connect_str}.",
                        sum.pack_name, sum.epoch
                    ),
                    sum.epoch,
                    connect_str,
                ))
            })();
            match res {
                Ok((msg, initial_epoch, connect_str)) => {
                    let _ = tx.send(UiMsg::Status(msg));
                    let _ = tx.send(UiMsg::Done);
                    repaint.request_repaint();
                    if let Ok(store) = Store::open(&store_path) {
                        let tx_watch = tx.clone();
                        let repaint_watch = repaint.clone();
                        let mut last_epoch = initial_epoch;
                        let _ = sync::watch_with_callback(
                            &code,
                            None,
                            &ap_env.root,
                            &store,
                            slot.as_deref(),
                            Duration::from_secs(4),
                            &new_watch_stop,
                            move |pack| {
                                let _ = tx_watch.send(UiMsg::PackLoaded(Box::new(pack.clone())));
                                let note = if pack.room.epoch > last_epoch {
                                    last_epoch = pack.room.epoch;
                                    format!(
                                        "Cog-Swap done (epoch {}) — reconnect your game client to {connect_str}.",
                                        pack.room.epoch
                                    )
                                } else {
                                    format!(
                                        "World updated ('{}', epoch {}) — ready on {connect_str}.",
                                        pack.name, pack.room.epoch
                                    )
                                };
                                let _ = tx_watch.send(UiMsg::Status(note));
                                repaint_watch.request_repaint();
                            },
                        );
                    }
                }
                Err(e) => {
                    if !new_watch_stop.load(Ordering::Relaxed) {
                        let _ = tx.send(UiMsg::Error(e.message));
                        repaint.request_repaint();
                    }
                }
            }
        });
    }

    fn maybe_auto_sync(&mut self, ctx: &egui::Context) {
        if self.mode != Mode::Play || self.busy.is_some() {
            return;
        }
        let trimmed = self.room_code_input.trim();
        if trimmed.is_empty() || self.last_synced_code.as_deref() == Some(trimmed) {
            return;
        }
        if RoomCode::parse(trimmed).is_ok() && self.resolved_ap_env().is_ok() {
            self.sync_and_play(ctx);
        }
    }

    /// Finds the synced patch file (e.g. `.apmc`, `.apz5`, `.apbp`) for the player's slot.
    fn synced_patch_for_slot(&self) -> Option<PathBuf> {
        let ap_env = self.resolved_ap_env().ok()?;
        let pack = self.loaded_pack.as_ref()?;
        let patches: Vec<(&Option<String>, PathBuf)> = pack
            .files
            .iter()
            .filter(|e| e.kind == FileKind::Patch)
            .map(|e| (&e.slot_name, ap_env.root.join(&e.path)))
            .filter(|(_, p)| p.is_file())
            .collect();
        if patches.is_empty() {
            return None;
        }
        let wanted = self.slot_str.trim();
        if !wanted.is_empty() {
            if let Some((_, p)) = patches
                .iter()
                .find(|(s, _)| s.as_deref().is_some_and(|n| fold(n) == fold(wanted)))
            {
                return Some(p.clone());
            }
        }
        if patches.len() == 1 {
            return Some(patches[0].1.clone());
        }
        None
    }

    /// Republishes the host's synced files (e.g. after a friend's .apworld arrived).
    fn resync_files(&mut self) {
        if let (Ok(ap_env), Some(rh)) = (self.resolved_ap_env(), self.running_host.as_ref()) {
            let eng = self.resolved_engine(&ap_env).ok();
            let addr = format!("127.0.0.1:{}", rh.port);
            match rh.session.build_published(
                &ap_env,
                eng.as_ref(),
                &rh.pack_name,
                &addr,
                rh.password.is_some(),
                true,
                true,
            ) {
                Ok(p) => {
                    let _ = rh.peer_server.state.update(p);
                    self.set_ok("Refreshed synced files.");
                }
                Err(e) => self.set_err(e.message),
            }
        }
    }

    fn upload_yaml_file(&mut self, ctx: &egui::Context, path: PathBuf) {
        let code = match RoomCode::parse(self.room_code_input.trim()) {
            Ok(c) => c,
            Err(_) => {
                self.set_err("Paste the host's room code first.");
                return;
            }
        };
        if !path.is_file() {
            self.set_err(format!("File not found: {}", path.display()));
            return;
        }
        // Auto-fill Slot name from the dropped/selected .yaml file, and find the .apworld for
        // its game (if it's a custom world) so the host gets it too.
        let custom_worlds = self.resolved_ap_env().ok().map(|e| e.custom_worlds);
        let mut world: Option<PathBuf> = None;
        if let Ok(text) = std::fs::read_to_string(&path) {
            let fname = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let (player_name, game) = host::parse_yaml_summary(&text, &fname);
            world = custom_worlds
                .as_deref()
                .and_then(|cw| ap_env::find_apworld_for_game(cw, &game));
            if !player_name.is_empty() {
                self.slot_str = player_name;
                self.save_settings();
            }
        }
        self.watch_stop.store(true, Ordering::Relaxed);
        CANCELLED.store(true, Ordering::Relaxed);
        self.watching = false;
        self.busy = Some("Sending YAML...".into());
        self.error = None;
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            match peer::upload_yaml(&code, None, &path, None) {
                Ok(mut name) => {
                    if let Some(w) = &world {
                        let wname = w.file_name().unwrap_or_default().to_string_lossy();
                        match peer::upload_world(&code, None, w) {
                            Ok(false) => name = format!("{name} and {wname}"),
                            Ok(true) => {}
                            Err(e) => {
                                let _ = tx.send(UiMsg::Log(format!("Could not send {wname}: {e}")));
                            }
                        }
                    }
                    let _ = tx.send(UiMsg::YamlUploaded(name));
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(e.message));
                }
            }
            repaint.request_repaint();
        });
    }

    /// Sends dropped non-YAML files to the host: an `.apworld` goes into its `custom_worlds`;
    /// any other data file (e.g. a romhack's `.json`) must be inside this player's Archipelago
    /// folder and lands at the same relative path in the host's.
    fn send_extra_files(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        let code = match RoomCode::parse(self.room_code_input.trim()) {
            Ok(c) => c,
            Err(_) => {
                self.set_err("Paste the host's room code first.");
                return;
            }
        };
        let ap_root = match self.resolved_ap_env() {
            Ok(e) => e.root,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let mut jobs: Vec<(PathBuf, Option<String>)> = vec![];
        for p in paths {
            let is_world = p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("apworld"));
            if is_world {
                jobs.push((p, None));
                continue;
            }
            match extra_rel_path(&ap_root, &p) {
                Ok(rel) => jobs.push((p, Some(rel))),
                Err(msg) => {
                    self.set_err(msg);
                    return;
                }
            }
        }
        self.busy = Some("Sending files...".into());
        self.error = None;
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let mut sent = vec![];
            for (path, rel) in jobs {
                let shown = rel.clone().unwrap_or_else(|| {
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
                let res = match &rel {
                    Some(r) => peer::upload_extra(&code, None, &path, r),
                    None => peer::upload_world(&code, None, &path),
                };
                match res {
                    Ok(false) => sent.push(shown),
                    Ok(true) => sent.push(format!("{shown} (host already had it)")),
                    Err(e) => {
                        let _ = tx.send(UiMsg::Error(format!(
                            "Could not send {shown}: {}",
                            e.message
                        )));
                        repaint.request_repaint();
                        return;
                    }
                }
            }
            let _ = tx.send(UiMsg::Done);
            let _ = tx.send(UiMsg::Status(format!("Sent to host: {}", sent.join(", "))));
            repaint.request_repaint();
        });
    }

    fn disable_pack(&mut self) {
        self.watch_stop.store(true, Ordering::Relaxed);
        self.watching = false;
        self.tunnel = None;
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        match Target::new(ap_env.root).disable() {
            Ok(r) => self.set_ok(format!(
                "Restored: removed {} synced files, restored {} original files.",
                r.removed, r.restored
            )),
            Err(e) => self.set_err(e.message),
        }
    }

    // ---------------- Host Actions ----------------

    fn start_host(&mut self, ctx: &egui::Context) {
        CANCELLED.store(false, Ordering::Relaxed);
        self.save_settings();
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let session = match HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let engine = self.resolved_engine(&ap_env).ok();
        let port = pick_host_port(&self.server_port_str);
        let server_address = format!("127.0.0.1:{port}");
        let pack_name = self.resolved_pack_name();
        let password =
            (!self.server_pw_str.trim().is_empty()).then(|| self.server_pw_str.trim().to_owned());

        let published = match session.build_published(
            &ap_env,
            engine.as_ref(),
            &pack_name,
            &server_address,
            password.is_some(),
            true,
            true,
        ) {
            Ok(p) => p,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let key = match session.key() {
            Ok(k) => k,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let token = match session.token() {
            Ok(t) => t,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };

        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let inbox = YamlInbox {
            players_dir: session.players_dir(),
            worlds_dir: Some(ap_env.custom_worlds.clone()),
            extras_root: Some(ap_env.root.clone()),
            token: Some(token.clone()),
            on_received: Some(Arc::new(move |fname, _| {
                let _ = tx.send(UiMsg::Status(format!("Received {fname} from friend.")));
                if fname.to_ascii_lowercase().ends_with(".apworld") {
                    let _ = tx.send(UiMsg::WorldsChanged);
                }
                let _ = tx.send(UiMsg::RosterChanged);
                repaint.request_repaint();
            })),
        };
        let shared = match SharedState::new(published.clone(), Some(inbox)) {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        shared.set_tunnel_target(Some((
            std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Some(token.clone()),
        )));
        let peer_server = match PeerServer::start(key, shared, None, None) {
            Ok(p) => p,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let room_code = RoomCode::format(&peer_server.endpoint_id, Some(&token));

        let mut supervisor_opt = None;
        let mut server_logs = None;
        if session.multidata_path().is_file() {
            if let Ok(cmd) = ap_env.require_server_cmd() {
                let mut sup = ServerSupervisor::new(
                    ServerConfig {
                        cmd: cmd.clone(),
                        multidata: session.multidata_path(),
                        port,
                        password: password.clone(),
                        bind_host: None,
                    },
                    None,
                );
                if let Err(e) = sup.start() {
                    self.push_log(format!("MultiServer did not start: {e}"));
                } else {
                    server_logs = Some(sup.logs_handle());
                    supervisor_opt = Some(sup);
                }
            }
        }

        self.host_pack = Some(published.pack);
        self.running_host = Some(RunningHost {
            session,
            room_code,
            peer_server,
            supervisor: Arc::new(Mutex::new(supervisor_opt)),
            server_logs,
            pack_name,
            port,
            password,
        });
        self.refresh_host_roster();
        self.set_ok("Hosting started.");
    }

    fn resolved_pack_name(&self) -> String {
        let custom = self.pack_name_str.trim();
        if !custom.is_empty() {
            return custom.to_owned();
        }
        PathBuf::from(self.session_dir_str.trim())
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Archipelago")
            .to_owned()
    }

    fn stop_host(&mut self) {
        if let Some(rh) = self.running_host.take() {
            if let Ok(mut guard) = rh.supervisor.lock() {
                if let Some(mut sup) = guard.take() {
                    let _ = sup.graceful_stop(Duration::from_secs(5));
                }
            }
            let _ = rh.peer_server.shutdown();
            self.set_ok("Stopped hosting.");
        }
    }

    fn add_host_yamls(&mut self, paths: Vec<PathBuf>) {
        let session = match HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let mut added = vec![];
        for p in paths {
            match session.add_yaml_file(&p) {
                Ok(name) => added.push(name),
                Err(e) => self.set_err(e.message),
            }
        }
        if !added.is_empty() {
            self.refresh_host_roster();
            self.set_ok(format!("Added: {}", added.join(", ")));
        }
    }

    fn run_host_generate_async(&mut self, ctx: &egui::Context) {
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let engine = match self.resolved_engine(&ap_env) {
            Ok(e) => e,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let session = match HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };

        let host_ctx = self.running_host.as_ref().map(|rh| {
            (
                rh.peer_server.state.clone(),
                rh.supervisor.clone(),
                rh.pack_name.clone(),
                rh.port,
                rh.password.clone(),
            )
        });

        self.busy = Some("Generating world...".into());
        self.error = None;
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            type GenOut = Result<(String, Option<Box<Pack>>, Option<LogHandle>)>;
            let res: GenOut = (|| {
                if let Some((_, sup_arc, ..)) = &host_ctx {
                    if let Ok(mut guard) = sup_arc.lock() {
                        if let Some(sup) = guard.as_mut() {
                            let _ = sup.graceful_stop(Duration::from_secs(5));
                        }
                    }
                }
                let gen = session.generate(&ap_env, &engine, None)?;
                let mut pack_out = None;
                let mut logs_out = None;
                if let Some((shared, sup_arc, pname, port, pw)) = host_ctx {
                    let addr = format!("127.0.0.1:{port}");
                    if let Ok(pub_new) = session.build_published(
                        &ap_env,
                        Some(&engine),
                        &pname,
                        &addr,
                        pw.is_some(),
                        true,
                        true,
                    ) {
                        pack_out = Some(Box::new(pub_new.pack.clone()));
                        let _ = shared.update(pub_new);
                    }
                    if let Ok(cmd) = ap_env.require_server_cmd() {
                        let mut sup = ServerSupervisor::new(
                            ServerConfig {
                                cmd: cmd.clone(),
                                multidata: session.multidata_path(),
                                port,
                                password: pw,
                                bind_host: None,
                            },
                            None,
                        );
                        if sup.start().is_ok() {
                            logs_out = Some(sup.logs_handle());
                            if let Ok(mut guard) = sup_arc.lock() {
                                *guard = Some(sup);
                            }
                        }
                    }
                }
                Ok((
                    format!("Generated world ({} players).", gen.players.len()),
                    pack_out,
                    logs_out,
                ))
            })();
            match res {
                Ok((msg, pack, restarted_logs)) => {
                    let _ = tx.send(UiMsg::HostGenerateDone {
                        msg,
                        pack,
                        restarted_logs,
                    });
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(e.message));
                }
            }
            repaint.request_repaint();
        });
    }

    fn run_host_cog_swap_async(&mut self, ctx: &egui::Context, dry_run: bool) {
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let engine = match self.resolved_engine(&ap_env) {
            Ok(e) => e,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        let session = match HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
            Ok(s) => s,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };

        let host_ctx = self.running_host.as_ref().map(|rh| {
            (
                rh.peer_server.state.clone(),
                rh.supervisor.clone(),
                rh.pack_name.clone(),
                rh.port,
                rh.password.clone(),
            )
        });

        self.busy = Some(if dry_run {
            "Running dry-run...".into()
        } else {
            "Running Cog-Swap...".into()
        });
        self.error = None;

        let tx = self.tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            type SwapOut = Result<(Box<CogSwapReport>, Option<Box<Pack>>, Option<LogHandle>)>;
            let res: SwapOut = {
                if !dry_run {
                    if let Some((_, sup_arc, ..)) = &host_ctx {
                        if let Ok(mut guard) = sup_arc.lock() {
                            if let Some(sup) = guard.as_mut() {
                                let _ = sup.graceful_stop(Duration::from_secs(5));
                            }
                        }
                    }
                }
                let swap_res = session.cog_swap(&ap_env, &engine, dry_run, None);
                match swap_res {
                    Ok(report) => {
                        let mut pack_out = None;
                        let mut logs_out = None;
                        if !dry_run {
                            if let Some((shared, sup_arc, pname, port, pw)) = host_ctx {
                                let addr = format!("127.0.0.1:{port}");
                                if let Ok(pub_new) = session.build_published(
                                    &ap_env,
                                    Some(&engine),
                                    &pname,
                                    &addr,
                                    pw.is_some(),
                                    true,
                                    true,
                                ) {
                                    pack_out = Some(Box::new(pub_new.pack.clone()));
                                    let _ = shared.update(pub_new);
                                }
                                if let Ok(mut guard) = sup_arc.lock() {
                                    if let Some(sup) = guard.as_mut() {
                                        let _ = sup.restart_with(&session.multidata_path());
                                    } else if let Ok(cmd) = ap_env.require_server_cmd() {
                                        let mut sup = ServerSupervisor::new(
                                            ServerConfig {
                                                cmd: cmd.clone(),
                                                multidata: session.multidata_path(),
                                                port,
                                                password: pw,
                                                bind_host: None,
                                            },
                                            None,
                                        );
                                        if sup.start().is_ok() {
                                            logs_out = Some(sup.logs_handle());
                                            *guard = Some(sup);
                                        }
                                    }
                                }
                            }
                        }
                        Ok((Box::new(report), pack_out, logs_out))
                    }
                    Err(e) => {
                        if !dry_run {
                            if let Some((_, sup_arc, ..)) = &host_ctx {
                                if let Ok(mut guard) = sup_arc.lock() {
                                    if let Some(sup) = guard.as_mut() {
                                        let _ = sup.start();
                                    }
                                }
                            }
                        }
                        Err(e)
                    }
                }
            };

            match res {
                Ok((report, pack, restarted_logs)) => {
                    let _ = tx.send(UiMsg::HostSwapDone {
                        report,
                        pack,
                        restarted_logs,
                    });
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(e.message));
                }
            }
            repaint.request_repaint();
        });
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        let (yamls, others): (Vec<PathBuf>, Vec<PathBuf>) = dropped.into_iter().partition(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"))
        });
        if !others.is_empty() {
            match self.mode {
                Mode::Play => self.send_extra_files(ctx, others),
                Mode::Host => self.set_err(
                    "Only .yaml files can be dropped here. Put other files in your Archipelago folder.",
                ),
            }
        }
        if yamls.is_empty() {
            return;
        }
        match self.mode {
            Mode::Play => {
                if let Some(first) = yamls.into_iter().next() {
                    self.upload_yaml_file(ctx, first);
                }
            }
            Mode::Host => self.add_host_yamls(yamls),
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages(ctx);
        self.handle_dropped_files(ctx);
        self.maybe_auto_sync(ctx);

        if self.busy.is_some()
            || self.watching
            || self.running_host.is_some()
            || self.copied_until.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            // Simple header row
            ui.horizontal(|ui| {
                ui.heading("Archipelago Cog Swap");
                ui.weak(concat!("v", env!("CARGO_PKG_VERSION")));
                ui.separator();
                ui.selectable_value(&mut self.mode, Mode::Play, "Play");
                if ui
                    .selectable_value(&mut self.mode, Mode::Host, "Host")
                    .clicked()
                {
                    // Never let an in-flight Play auto-sync block switching to Host.
                    if self.busy.as_deref() == Some("Syncing...") {
                        CANCELLED.store(true, Ordering::Relaxed);
                        self.watch_stop.store(true, Ordering::Relaxed);
                        self.watching = false;
                        self.busy = None;
                        self.progress = None;
                    }
                    self.refresh_host_roster();
                }
            });

            ui.separator();

            match self.mode {
                Mode::Play => self.ui_play(ctx, ui),
                Mode::Host => self.ui_host(ctx, ui),
            }

            if let Some(text) = &self.busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(text);
                    if ui.button("Cancel").clicked() {
                        CANCELLED.store(true, Ordering::Relaxed);
                    }
                });
            }
            if let Some((text, frac)) = &self.progress {
                ui.add(egui::ProgressBar::new(*frac).text(text));
            }

            ui.add_space(4.0);
            let shown_status = match self.mode {
                Mode::Play => self.status.as_str(),
                Mode::Host => {
                    if self.running_host.is_some() {
                        "Hosting live — friends can sync and send .yaml files."
                    } else if self.status == "Not synced." {
                        "Not hosting yet."
                    } else {
                        self.status.as_str()
                    }
                }
            };
            ui.label(shown_status);
            if let Some(err) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, err);
            }
            ui.separator();

            // Plain log at the bottom (just like SkyrimModSync)
            egui::ScrollArea::vertical()
                .id_salt("main_log")
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if self.logs.is_empty() && self.error.is_none() {
                        let hint = match self.mode {
                            Mode::Play => "Paste your host's room code or drop your .yaml file onto this window — files sync automatically.",
                            Mode::Host => "Click Start hosting to get a room code, drop your own .yaml if you're playing, then click Generate world.",
                        };
                        ui.weak(hint);
                    }
                    for line in &self.logs {
                        ui.monospace(line);
                    }
                });
        });
    }
}

impl App {
    fn ui_ap_folder_row(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.label("Archipelago folder");
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 108.0).max(120.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.ap_root_str)
                    .desired_width(w)
                    .hint_text("folder containing custom_worlds"),
            );
            if ui.button("Browse").clicked() {
                self.pick_folder_async(
                    ctx,
                    PickKind::ApFolder,
                    "Choose Archipelago / MultiworldGG Folder",
                );
            }
            if ui.button("Auto").clicked() {
                if let Some(p) = ap_env::auto_detect() {
                    self.ap_root_str = p.to_string_lossy().into_owned();
                    self.save_settings();
                } else {
                    self.set_err("Could not find Archipelago folder.");
                }
            }
        });
        ui.end_row();
    }

    fn ui_play(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let idle = self.busy.is_none();

        egui::Grid::new("play_inputs")
            .num_columns(2)
            .spacing([8.0, 5.0])
            .show(ui, |ui| {
                self.ui_ap_folder_row(ctx, ui);
                ui.label("Room code");
                ui.add(wide(&mut self.room_code_input).hint_text("paste the host's room code"));
                ui.end_row();
            });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let has_code = RoomCode::parse(self.room_code_input.trim()).is_ok();
            let can_send_yaml = has_code && (idle || self.busy.as_deref() == Some("Syncing..."));
            if ui
                .add_enabled(can_send_yaml, egui::Button::new("Send .yaml..."))
                .on_hover_text("Pick a .yaml file (or drag & drop one anywhere onto this window).")
                .clicked()
            {
                self.pick_yaml_async(ctx, PickKind::ClientYaml, "Choose Your Player YAML");
            }

            if has_code && !self.watching && idle && ui.button("Reconnect").clicked() {
                self.sync_and_play(ctx);
            }

            let is_loaded = self
                .resolved_ap_env()
                .ok()
                .is_some_and(|e| Target::new(e.root).state() != DeployState::Clean);
            if ui
                .add_enabled(idle && is_loaded, egui::Button::new("Restore"))
                .clicked()
            {
                self.disable_pack();
            }

            if self.watching {
                ui.weak("auto-sync on (drop .yaml to send)");
            } else if has_code {
                ui.weak("drop .yaml anywhere to send & sync");
            }
        });

        ui.add_space(4.0);
        egui::CollapsingHeader::new("Advanced")
            .id_salt("play_advanced")
            .default_open(false)
            .show(ui, |ui| {
                egui::Grid::new("play_advanced_grid")
                    .num_columns(2)
                    .spacing([8.0, 5.0])
                    .show(ui, |ui| {
                        ui.label("Slot name");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.slot_str)
                                    .desired_width(180.0)
                                    .hint_text("auto-filled from .yaml"),
                            );
                            ui.label("Speed limit");
                            ui.add(
                                egui::DragValue::new(&mut self.speed_limit)
                                    .range(0.0..=1000.0)
                                    .speed(0.5)
                                    .suffix(" MB/s"),
                            );
                            if ui.button("Save").clicked() {
                                self.save_settings();
                                self.set_ok("Saved settings.");
                            }
                        });
                        ui.end_row();
                        ui.label("Cache folder");
                        ui.horizontal(|ui| {
                            let w = (ui.available_width() - 64.0).max(120.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.store_str).desired_width(w),
                            );
                            if ui.button("Browse").clicked() {
                                self.pick_folder_async(
                                    ctx,
                                    PickKind::StoreFolder,
                                    "Choose Cache Folder",
                                );
                            }
                        });
                        ui.end_row();
                    });
            });

        if let Some(pack) = self.loaded_pack.clone() {
            ui.add_space(6.0);
            let addr = match &self.tunnel {
                Some(t) => format!("localhost:{}", t.local_addr.port()),
                None => pack.room.server_address.clone(),
            };
            let synced_patch = self.synced_patch_for_slot();
            ui.horizontal(|ui| {
                ui.label("Server:");
                ui.monospace(&addr);
                if self.tunnel.is_some() {
                    ui.weak("(tunneled)");
                }
                let copy_lbl = if self.copied("addr") {
                    "Copied"
                } else {
                    "Copy"
                };
                if ui.button(copy_lbl).clicked() {
                    self.copy_text(ctx, "addr", &addr);
                }
                let launch_resp = ui.button("Launch Archipelago");
                let launch_resp = if let Some(p) = &synced_patch {
                    let fname = p.file_name().unwrap_or_default().to_string_lossy();
                    launch_resp.on_hover_text(format!("Opens {fname} directly in Archipelago."))
                } else {
                    launch_resp
                };
                if launch_resp.clicked() {
                    match self
                        .resolved_ap_env()
                        .and_then(|e| e.launch_launcher(synced_patch.as_deref()))
                    {
                        Ok(()) => {
                            if let Some(p) = &synced_patch {
                                let fname = p.file_name().unwrap_or_default().to_string_lossy();
                                self.set_ok(format!("Launched Archipelago with {fname}."));
                            } else {
                                self.set_ok("Launched Archipelago.");
                            }
                        }
                        Err(e) => self.set_err(e.message),
                    }
                }
                if ui.button("Patches").clicked() {
                    if let Ok(e) = self.resolved_ap_env() {
                        let _ = ap_env::open_folder(&e.patches);
                    }
                }
            });
            if let Some(p) = &synced_patch {
                let fname = p.file_name().unwrap_or_default().to_string_lossy();
                ui.weak(format!("Patch ready: {fname} (opens on Launch)"));
            }

            if !pack.room.active_players.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.weak(format!("Players (epoch {}):", pack.room.epoch));
                    for p in &pack.room.active_players {
                        let selected = fold(&self.slot_str) == fold(&p.name);
                        let lbl = format!(
                            "{} ({} {}/{})",
                            p.name, p.game, p.checks_done, p.checks_total
                        );
                        if ui.selectable_label(selected, lbl).clicked() {
                            self.slot_str = p.name.clone();
                            self.save_settings();
                            if self.watching && idle {
                                self.sync_and_play(ctx);
                            }
                        }
                    }
                });
            }
        }
    }

    fn ui_host(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let idle = self.busy.is_none();
        let live_code = self.running_host.as_ref().map(|rh| rh.room_code.clone());
        let hosting = live_code.is_some();

        egui::Grid::new("host_fields")
            .num_columns(2)
            .spacing([8.0, 5.0])
            .show(ui, |ui| {
                self.ui_ap_folder_row(ctx, ui);
                ui.label("Session folder");
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 64.0).max(120.0);
                    ui.add_enabled(
                        !hosting,
                        egui::TextEdit::singleline(&mut self.session_dir_str).desired_width(w),
                    );
                    if ui
                        .add_enabled(!hosting, egui::Button::new("Browse"))
                        .clicked()
                    {
                        self.pick_folder_async(
                            ctx,
                            PickKind::SessionFolder,
                            "Choose Session Folder",
                        );
                    }
                });
                ui.end_row();
            });

        ui.add_space(4.0);
        if let Some(code) = live_code {
            let mut stop = false;
            ui.horizontal(|ui| {
                if ui.button("Stop hosting").clicked() {
                    stop = true;
                }
                let lbl = if self.copied("code") {
                    "Copied"
                } else {
                    "Copy room code"
                };
                if ui.button(lbl).clicked() {
                    self.copy_text(ctx, "code", &code);
                }
                ui.add(
                    egui::TextEdit::singleline(&mut code.clone())
                        .desired_width(f32::INFINITY)
                        .interactive(false),
                );
            });
            if stop {
                self.stop_host();
                return;
            }
        } else {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(idle, egui::Button::new("Start hosting"))
                    .clicked()
                {
                    self.start_host(ctx);
                }
                if ui.button("Save settings").clicked() {
                    self.save_settings();
                    self.set_ok("Saved settings.");
                }
            });
        }

        ui.add_space(4.0);
        egui::CollapsingHeader::new("Advanced")
            .default_open(false)
            .show(ui, |ui| {
                egui::Grid::new("host_advanced")
                    .num_columns(2)
                    .spacing([8.0, 5.0])
                    .show(ui, |ui| {
                        ui.label("Room name");
                        ui.add_enabled(
                            !hosting,
                            wide(&mut self.pack_name_str).hint_text("auto (session folder name)"),
                        );
                        ui.end_row();
                        ui.label("Port / password");
                        ui.horizontal(|ui| {
                            ui.add_enabled(
                                !hosting,
                                egui::TextEdit::singleline(&mut self.server_port_str)
                                    .desired_width(100.0)
                                    .hint_text("auto (38281)"),
                            );
                            ui.add_enabled(
                                !hosting,
                                egui::TextEdit::singleline(&mut self.server_pw_str)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("password (optional)"),
                            );
                        });
                        ui.end_row();
                        ui.label("Python");
                        ui.add(wide(&mut self.python_str).hint_text("auto-detected"));
                        ui.end_row();
                        ui.label("Engine folder");
                        ui.add(wide(&mut self.engine_str).hint_text("auto-detected"));
                        ui.end_row();
                    });
            });

        ui.add_space(6.0);

        let has_seed = PathBuf::from(self.session_dir_str.trim())
            .join("current.archipelago")
            .is_file();
        let active_map: BTreeMap<String, PlayerSummary> = self
            .host_pack
            .as_ref()
            .map(|p| {
                p.room
                    .active_players
                    .iter()
                    .map(|pl| (fold(&pl.name), pl.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let staged_map: BTreeMap<String, StagedYaml> = self
            .staged_yamls
            .iter()
            .map(|s| (fold(&s.name), s.clone()))
            .collect();

        ui.horizontal(|ui| {
            ui.strong(format!("Players ({})", self.staged_yamls.len()));
            ui.weak("Drop your .yaml here — friends' .yamls appear automatically");
        });

        let mut to_remove: Option<String> = None;
        let mut to_restore: Option<String> = None;

        egui::ScrollArea::vertical()
            .id_salt("host_roster")
            .max_height(140.0)
            .show(ui, |ui| {
                if self.staged_yamls.is_empty() && active_map.is_empty() {
                    ui.weak("No player YAMLs yet.");
                } else {
                    egui::Grid::new("host_roster_grid")
                        .num_columns(4)
                        .striped(true)
                        .spacing([14.0, 4.0])
                        .show(ui, |ui| {
                            for s in &self.staged_yamls {
                                let key = fold(&s.name);
                                let note = match active_map.get(&key) {
                                    None if has_seed => "joining".to_owned(),
                                    Some(a) if a.game != s.game => format!("swap from {}", a.game),
                                    Some(a) => format!("{}/{}", a.checks_done, a.checks_total),
                                    None => "ready".to_owned(),
                                };
                                ui.label(&s.name);
                                ui.label(&s.game);
                                ui.weak(note);
                                if ui.small_button("Remove").clicked() {
                                    to_remove = Some(s.name.clone());
                                }
                                ui.end_row();
                            }
                            for (k, a) in &active_map {
                                if !staged_map.contains_key(k) {
                                    ui.weak(&a.name);
                                    ui.weak(&a.game);
                                    ui.weak("leaving");
                                    if self.removed_yamls.iter().any(|r| fold(&r.name) == *k) {
                                        if ui.small_button("Undo").clicked() {
                                            to_restore = Some(a.name.clone());
                                        }
                                    } else {
                                        ui.label("");
                                    }
                                    ui.end_row();
                                }
                            }
                        });
                }
            });

        if let Some(name) = to_remove {
            if let Ok(sess) = HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
                match sess.remove_player(&name) {
                    Ok(_) => self.set_ok(format!("Marked {name} for removal.")),
                    Err(e) => self.set_err(e.message),
                }
            }
            self.refresh_host_roster();
        }
        if let Some(name) = to_restore {
            if let Ok(sess) = HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
                match sess.restore_player(&name) {
                    Ok(_) => self.set_ok(format!("Restored {name}.")),
                    Err(e) => self.set_err(e.message),
                }
            }
            self.refresh_host_roster();
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let has_players = !self.staged_yamls.is_empty();
            if !has_seed {
                if ui
                    .add_enabled(idle && has_players, egui::Button::new("Generate world"))
                    .clicked()
                {
                    self.run_host_generate_async(ctx);
                }
            } else {
                if ui
                    .add_enabled(idle && has_players, egui::Button::new("Cog-Swap"))
                    .clicked()
                {
                    self.run_host_cog_swap_async(ctx, false);
                }
                if ui
                    .add_enabled(idle && has_players, egui::Button::new("Dry-run"))
                    .clicked()
                {
                    self.run_host_cog_swap_async(ctx, true);
                }
            }
            if self.running_host.is_some()
                && ui
                    .add_enabled(idle, egui::Button::new("Resync files"))
                    .clicked()
            {
                self.resync_files();
            }
        });

        if let Some(rh) = self.running_host.as_ref() {
            let has_world = rh.session.multidata_path().is_file();
            if has_world {
                let host_addr = format!("localhost:{}", rh.port);
                let patches_dir = rh.session.patches_dir();
                let single_patch: Option<PathBuf> = std::fs::read_dir(&patches_dir)
                    .ok()
                    .map(|rd| {
                        rd.filter_map(|e| e.ok().map(|e| e.path()))
                            .filter(|p| p.is_file())
                            .collect::<Vec<_>>()
                    })
                    .and_then(|mut v| if v.len() == 1 { v.pop() } else { None });
                let mut copy_host_addr = false;
                let mut launch_host = false;
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Server:");
                    ui.monospace(&host_addr);
                    let copy_lbl = if self.copied("host_addr") {
                        "Copied"
                    } else {
                        "Copy"
                    };
                    if ui.button(copy_lbl).clicked() {
                        copy_host_addr = true;
                    }
                    let launch_resp = ui.button("Launch Archipelago");
                    let launch_resp = if let Some(p) = &single_patch {
                        let fname = p.file_name().unwrap_or_default().to_string_lossy();
                        launch_resp.on_hover_text(format!("Opens {fname} directly in Archipelago."))
                    } else {
                        launch_resp
                    };
                    if launch_resp.clicked() {
                        launch_host = true;
                    }
                    if ui.button("Patches").clicked() {
                        let _ = ap_env::open_folder(&patches_dir);
                    }
                });
                if copy_host_addr {
                    self.copy_text(ctx, "host_addr", &host_addr);
                }
                if launch_host {
                    match self
                        .resolved_ap_env()
                        .and_then(|e| e.launch_launcher(single_patch.as_deref()))
                    {
                        Ok(()) => {
                            if let Some(p) = &single_patch {
                                let fname = p.file_name().unwrap_or_default().to_string_lossy();
                                self.set_ok(format!("Launched Archipelago with {fname}."));
                            } else {
                                self.set_ok("Launched Archipelago.");
                            }
                        }
                        Err(e) => self.set_err(e.message),
                    }
                }
            }
        }

        if let Some(rh) = self.running_host.as_ref() {
            if let Some(log_arc) = &rh.server_logs {
                ui.separator();
                ui.strong("MultiServer console");
                egui::ScrollArea::vertical()
                    .id_salt("ms_console")
                    .max_height(100.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if let Ok(q) = log_arc.lock() {
                            for line in q.iter() {
                                ui.monospace(line);
                            }
                        }
                    });
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.console_input)
                            .desired_width((ui.available_width() - 60.0).max(120.0))
                            .hint_text("/players, /send, /hint..."),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (enter || ui.button("Send").clicked())
                        && !self.console_input.trim().is_empty()
                    {
                        let cmd = self.console_input.trim().to_owned();
                        self.console_input.clear();
                        if let Ok(mut guard) = rh.supervisor.lock() {
                            if let Some(sup) = guard.as_mut() {
                                let _ = sup.send_command(&cmd);
                            }
                        }
                    }
                });
            }
        }
    }
}

/// Picks a local port for `MultiServer`: uses `custom` if specified, otherwise prefers
/// Archipelago's default `38281` and falls back to any free local port if `38281` is busy.
/// The `/`-separated path of `file` inside the Archipelago folder `ap_root`, which is where the
/// host will put its copy. Files elsewhere can't be placed meaningfully, so they're refused.
fn extra_rel_path(ap_root: &Path, file: &Path) -> std::result::Result<String, String> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let root = ap_root
        .canonicalize()
        .unwrap_or_else(|_| ap_root.to_path_buf());
    let full = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let rel = full.strip_prefix(&root).map_err(|_| {
        format!(
            "{name} isn't inside your Archipelago folder. Put it where your game expects it \
             (e.g. sm64hack_jsons/custom_jsons for SM64 Romhack), then drop it from there."
        )
    })?;
    let rel = rel
        .iter()
        .map(|c| c.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    peer::check_extra_path(&rel).map_err(|e| e.message)?;
    Ok(rel)
}

fn pick_host_port(custom: &str) -> u16 {
    if let Ok(p) = custom.trim().parse::<u16>() {
        if p != 0 {
            return p;
        }
    }
    if std::net::TcpListener::bind(("127.0.0.1", 38281)).is_ok() {
        return 38281;
    }
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(38281)
}

#[cfg(test)]
mod tests {
    #[test]
    fn x11_preferred_when_display_present() {
        assert!(super::prefers_x11(true, true));
        assert!(super::prefers_x11(true, false));
        assert!(!super::prefers_x11(false, true));
    }

    #[test]
    fn extra_files_must_be_data_inside_archipelago_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let ap = tmp.path().join("Archipelago");
        let jsons = ap.join("sm64hack_jsons/custom_jsons");
        std::fs::create_dir_all(&jsons).unwrap();
        std::fs::write(jsons.join("starRevenge4.9.json"), "{}").unwrap();
        std::fs::write(ap.join("evil.py"), "").unwrap();
        std::fs::write(tmp.path().join("outside.json"), "{}").unwrap();
        assert_eq!(
            super::extra_rel_path(&ap, &jsons.join("starRevenge4.9.json")).unwrap(),
            "sm64hack_jsons/custom_jsons/starRevenge4.9.json"
        );
        assert!(super::extra_rel_path(&ap, &ap.join("evil.py")).is_err());
        assert!(super::extra_rel_path(&ap, &tmp.path().join("outside.json"))
            .unwrap_err()
            .contains("isn't inside your Archipelago folder"));
    }

    #[test]
    fn pick_host_port_respects_custom_and_auto() {
        assert_eq!(super::pick_host_port("40000"), 40000);
        assert_ne!(super::pick_host_port(""), 0);
    }
}
