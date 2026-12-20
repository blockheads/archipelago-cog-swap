//! Plain, functional desktop UI (`eframe`/`egui`) for Archipelago Cog Swap (`acs`).
use crate::update;
use archipelago_cog_swap::{
    ap_env::{self, ApEnv},
    config::{SavedRoom, Settings},
    deploy::{DeployState, Target},
    engine::{CogSwapReport, EngineRunner},
    files::fold,
    host::{self, HostSession, StagedYaml},
    pack::{FileKind, Pack, PlayerSummary},
    peer::{self, PeerServer, PeerTunnel, RoomCode, SharedState, YamlInbox},
    play::{self, Action, PlayerFile},
    server::{ServerConfig, ServerSupervisor},
    store::Store,
    sync, uploads, Error, Result, CANCELLED,
};
use eframe::egui;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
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
    ClientFiles,
    ImportGame,
    Install(PlayerFile),
}

enum UiMsg {
    Updates(Updates),
    Log(String),
    Progress(String, f32),
    PackLoaded(Arc<AtomicBool>, Box<Pack>),
    TunnelReady(Arc<AtomicBool>, PeerTunnel),
    SyncStatus(Arc<AtomicBool>, String),
    PickedFolder(PickKind, PathBuf),
    PickedFiles(PickKind, Vec<PathBuf>),
    YamlUploaded(Box<peer::PlayerUpload>),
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

enum Updates {
    Idle,
    Checking,
    Current,
    Available(update::Update),
    Installing,
    Restarting,
    Failed(String),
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
    updates: Updates,

    // Setup
    ap_root_str: String,
    store_str: String,
    python_str: String,
    engine_str: String,
    speed_limit: f64,

    // Play
    room_code_input: String,
    room_name: String,
    room_open: bool,
    room_panel: crate::room_ui::Panel,
    desktop_panel: crate::room_ui::DesktopPanel,
    slot_str: String,
    auto_dependencies: bool,
    trust_uploads: bool,
    pending_files: Vec<String>,
    loaded_pack: Option<Pack>,
    tunnel: Option<PeerTunnel>,
    watching: bool,
    watch_stop: Arc<AtomicBool>,

    // Host
    session_dir_str: String,
    pack_name_str: String,
    server_port_str: String,
    server_pw_str: String,
    staged_yamls: Vec<StagedYaml>,
    removed_yamls: Vec<StagedYaml>,
    host_pack: Option<Pack>,
    host_slot: String,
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
            .with_inner_size([820.0, 680.0])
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

fn room_label(raw: &str, name: &str) -> String {
    let Ok(code) = RoomCode::parse(raw) else {
        return "New server".into();
    };
    let label = match name.trim() {
        "" if code.dedicated() => "ACS Dedicated",
        "" => "ACS room",
        name => name,
    };
    format!("{label} · {}", &code.endpoint_id[..8])
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let mut settings = Settings::load().unwrap_or_default();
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
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let room_code_input = settings.last_code.clone().unwrap_or_default();
        let room_name = settings
            .saved_rooms
            .iter()
            .find(|r| r.code == room_code_input)
            .map(|r| r.name.clone())
            .unwrap_or_default();
        if RoomCode::parse(&room_code_input).is_ok()
            && !settings
                .saved_rooms
                .iter()
                .any(|r| r.code == room_code_input)
        {
            settings.saved_rooms.push(SavedRoom {
                code: room_code_input.clone(),
                name: String::new(),
                slot: settings.slot_name.clone().unwrap_or_default(),
            });
        }

        let initial_status = match ap_detected.as_ref().map(|r| Target::new(r.clone()).state()) {
            Some(DeployState::Loaded {
                pack_name, epoch, ..
            }) => format!("Disconnected. Last sync · {pack_name} · game {epoch}."),
            Some(DeployState::Interrupted) => {
                "Previous sync was interrupted. Connect again or click Restore.".into()
            }
            Some(DeployState::Clean) => "Disconnected.".into(),
            None => "Choose your Archipelago folder.".into(),
        };

        let default_session = settings
            .session_dir
            .clone()
            .or_else(|| archipelago_cog_swap::config::default_session().ok())
            .unwrap_or_else(|| PathBuf::from("acs_session"));

        let mut app = Self {
            mode: Mode::Play,
            updates: Updates::Idle,
            room_code_input,
            room_name,
            room_open: false,
            room_panel: Default::default(),
            desktop_panel: Default::default(),
            auto_dependencies: true,
            trust_uploads: false,
            pending_files: Vec::new(),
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
            loaded_pack: None,
            tunnel: None,
            watching: false,
            watch_stop: Arc::new(AtomicBool::new(false)),
            session_dir_str: default_session.to_string_lossy().into_owned(),
            pack_name_str: String::new(),
            server_port_str: String::new(),
            server_pw_str: String::new(),
            staged_yamls: vec![],
            removed_yamls: vec![],
            host_pack: None,
            host_slot: String::new(),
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
        };
        if !app.settings.skip_update_check {
            app.run_update(ctx, None);
        }
        app
    }

    fn run_update(&mut self, ctx: &egui::Context, release: Option<update::Update>) {
        self.updates = if release.is_some() {
            Updates::Installing
        } else {
            Updates::Checking
        };
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = match release {
                Some(update) => update.install(true).map(|()| Updates::Restarting),
                None => update::check().map(|release| match release {
                    Some(update) => Updates::Available(update),
                    None => Updates::Current,
                }),
            };
            let state = result.unwrap_or_else(|e| Updates::Failed(e.message));
            let _ = tx.send(UiMsg::Updates(state));
            ctx.request_repaint();
        });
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
                UiMsg::Updates(state) => {
                    if let Updates::Failed(message) = &state {
                        if matches!(self.updates, Updates::Installing) {
                            self.set_err(message);
                        } else {
                            self.push_log(format!("Update check: {message}"));
                        }
                    }
                    self.updates = state;
                }
                UiMsg::Log(l) => self.push_log(l),
                UiMsg::Progress(t, f) => self.progress = (f < 1.0).then_some((t, f)),
                UiMsg::PackLoaded(stop, p) => {
                    if stop.load(Ordering::Relaxed) {
                        continue;
                    }
                    if self
                        .loaded_pack
                        .as_ref()
                        .is_none_or(|old| old.room.epoch != p.room.epoch || old.host != p.host)
                    {
                        self.desktop_panel.refresh();
                    }
                    if self.room_name.trim().is_empty() && !self.is_dedicated() {
                        self.room_name = p.name.clone();
                    }
                    self.loaded_pack = Some(*p);
                    self.remember_room();
                }
                UiMsg::SyncStatus(stop, message) => {
                    if !stop.load(Ordering::Relaxed) {
                        self.set_ok(message);
                    }
                }
                UiMsg::TunnelReady(stop, t) => {
                    if stop.load(Ordering::Relaxed) {
                        continue;
                    }
                    self.push_log(format!("Tunnel open on 127.0.0.1:{}", t.local_addr.port()));
                    self.tunnel = Some(t);
                }
                UiMsg::PickedFolder(kind, dir) => match kind {
                    PickKind::Install(file) => match file.install(&dir) {
                        Ok(msg) => self.set_ok(msg),
                        Err(e) => self.set_err(e.message),
                    },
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
                UiMsg::PickedFiles(kind, paths) => match kind {
                    PickKind::ClientFiles => self.send_files(ctx, paths),
                    PickKind::ImportGame if paths.len() == 1 && self.busy.is_none() => {
                        self.run_host_generate_async(ctx, paths.into_iter().next());
                    }
                    _ => {}
                },
                UiMsg::YamlUploaded(report) => {
                    self.busy = None;
                    self.progress = None;
                    if self.is_dedicated() {
                        self.set_ok(format!(
                            "Submitted {} for the next roster.",
                            report.uploaded
                        ));
                        self.desktop_panel.refresh();
                    } else {
                        self.set_ok(format!("Sent {} to host — syncing...", report.uploaded));
                        self.sync_and_play(ctx);
                    }
                    for (name, status) in &report.dependencies {
                        self.push_log(status.message(name));
                    }
                    for warning in &report.warnings {
                        self.push_log(format!("Warning: {warning}"));
                    }
                }
                UiMsg::Status(m) => self.set_ok(m),
                UiMsg::Error(e) => {
                    if self.busy.as_deref() == Some("Syncing...") {
                        self.watching = false;
                        if !self.is_dedicated() {
                            self.disconnect();
                        }
                    }
                    self.busy = None;
                    self.progress = None;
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
                UiMsg::Done => {
                    self.desktop_panel.refresh();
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

    /// Opens an OS file picker inside a Tokio runtime on a background thread.
    fn pick_files_async(&self, ctx: &egui::Context, kind: PickKind, title: &'static str) {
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
            let importing = matches!(kind, PickKind::ImportGame);
            let picked: Vec<PathBuf> = rt.block_on(async move {
                let dialog = rfd::AsyncFileDialog::new().set_title(title);
                if importing {
                    dialog
                        .add_filter("Archipelago game", &["zip", "archipelago"])
                        .pick_file()
                        .await
                        .into_iter()
                        .map(|h| h.path().to_path_buf())
                        .collect()
                } else {
                    dialog
                        .add_filter(
                            "Player files",
                            &["yaml", "yml", "apworld", "json", "txt", "xml", "csv"],
                        )
                        .pick_files()
                        .await
                        .unwrap_or_default()
                        .iter()
                        .map(|h| h.path().to_path_buf())
                        .collect()
                }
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
        EngineRunner::resolve(py, explicit.as_deref())
    }

    fn refresh_host_roster(&mut self) {
        if let Ok(sess) = HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
            self.pending_files = uploads::pending(&sess.players_dir()).unwrap_or_default();
            self.staged_yamls = sess.list_staged_yamls().unwrap_or_default();
            self.removed_yamls = sess.list_removed_yamls().unwrap_or_default();
            if let Some(rh) = &self.running_host {
                self.host_pack = Some(rh.peer_server.state.current_pack());
            }
        }
    }

    // ---------------- Player Actions ----------------

    fn remember_room(&mut self) {
        let code = self.room_code_input.trim();
        let slot = self.slot_str.trim();
        let name = self.room_name.trim();
        if self.settings.last_code.as_deref() == Some(code)
            && self
                .settings
                .saved_rooms
                .iter()
                .any(|r| r.code == code && r.slot == slot && r.name == name)
        {
            return;
        }
        self.settings.remember_room(SavedRoom {
            code: code.to_owned(),
            name: name.to_owned(),
            slot: slot.to_owned(),
        });
        if let Err(e) = self.settings.save() {
            self.push_log(format!("Could not save this server. {}", e.message));
        }
    }

    fn disconnect(&mut self) {
        self.watch_stop.store(true, Ordering::Relaxed);
        self.tunnel = None;
        self.watching = false;
        self.loaded_pack = None;
        self.room_open = false;
        self.room_panel = Default::default();
        self.desktop_panel = Default::default();
        self.set_ok("Disconnected. Synced files stay in your Archipelago folder.");
    }

    fn connect_room(&mut self, ctx: &egui::Context) {
        let Ok(code) = RoomCode::parse(&self.room_code_input) else {
            self.set_err(
                "Paste an ACS room code here. Use the game address in your Archipelago client.",
            );
            return;
        };
        self.save_settings();
        self.room_open = true;
        self.logs.clear();
        self.set_ok(format!(
            "Connecting to {}…",
            room_label(&self.room_code_input, &self.room_name)
        ));
        if !code.dedicated() {
            self.sync_and_play(ctx);
            self.room_open = self.watching;
        }
    }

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

        let slot = (!self.slot_str.trim().is_empty()).then(|| self.slot_str.trim().to_owned());

        self.watch_stop.store(true, Ordering::Relaxed);
        self.tunnel = None;
        let new_watch_stop = Arc::new(AtomicBool::new(false));
        self.watch_stop = new_watch_stop.clone();
        self.watching = true;

        CANCELLED.store(false, Ordering::Relaxed);
        self.busy = Some("Syncing...".into());
        self.error = None;
        let tx = self.tx.clone();
        let repaint = ctx.clone();

        std::thread::spawn(move || {
            let res = (|| -> Result<(String, u32, String)> {
                let store = Store::open(&store_path)?;
                let sum = sync::join_until_stopped(
                    &code,
                    None,
                    &ap_env.root,
                    &store,
                    slot.as_deref(),
                    &new_watch_stop,
                )?;
                let mut connect_str = sum.server_address.clone();
                if let Some(p) = store.pack()? {
                    let want_tunnel = p.room.tunnel_enabled;
                    let _ = tx.send(UiMsg::PackLoaded(new_watch_stop.clone(), Box::new(p)));
                    if want_tunnel {
                        let tun = PeerTunnel::start(code.clone(), None, 38281)?;
                        connect_str = tun.local_addr.to_string();
                        let _ = tx.send(UiMsg::TunnelReady(new_watch_stop.clone(), tun));
                    }
                }
                Ok((
                    format!(
                        "Sync complete · {} written, {} unchanged · Connect to {connect_str}",
                        sum.deploy.placed, sum.deploy.unchanged
                    ),
                    sum.epoch,
                    connect_str,
                ))
            })();
            match res {
                Ok((msg, initial_epoch, connect_str)) => {
                    if new_watch_stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = tx.send(UiMsg::SyncStatus(new_watch_stop.clone(), msg));
                    let _ = tx.send(UiMsg::Done);
                    repaint.request_repaint();
                    if let Ok(store) = Store::open(&store_path) {
                        let tx_watch = tx.clone();
                        let repaint_watch = repaint.clone();
                        let mut last_epoch = initial_epoch;
                        let stop = new_watch_stop.clone();
                        let _ = sync::watch_with_callback(
                            &code,
                            None,
                            &ap_env.root,
                            &store,
                            slot.as_deref(),
                            Duration::from_secs(4),
                            &new_watch_stop,
                            move |pack, progress_only| {
                                let _ = tx_watch
                                    .send(UiMsg::PackLoaded(stop.clone(), Box::new(pack.clone())));
                                if progress_only {
                                    repaint_watch.request_repaint();
                                    return;
                                }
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
                                let _ = tx_watch.send(UiMsg::SyncStatus(stop.clone(), note));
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

    fn is_dedicated(&self) -> bool {
        RoomCode::parse(self.room_code_input.trim()).is_ok_and(|r| r.dedicated())
    }

    fn ui_slot(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        pack: &Pack,
        host: Option<&HostSession>,
    ) {
        let Ok(ap) = self.resolved_ap_env() else {
            return;
        };
        let slot = if host.is_some() {
            &self.host_slot
        } else {
            &self.slot_str
        };
        let player = pack
            .room
            .active_players
            .iter()
            .find(|p| fold(&p.name) == fold(slot.trim()));
        let game = player.map(|p| p.game.as_str()).unwrap_or_default();
        let dir = host
            .map(HostSession::patches_dir)
            .unwrap_or_else(|| ap.patches.clone());
        let bundle: Vec<_> = sync::select_entries(pack, Some(slot))
            .into_iter()
            .filter(|e| e.kind == FileKind::Patch)
            .filter_map(|e| PlayerFile::new(&dir, e, game))
            .collect();
        let idle = self.busy.is_none();
        if !game.is_empty() || !bundle.is_empty() {
            let (hint, url) = play::guide(game, !bundle.is_empty());
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("{slot} · {game}"));
                ui.hyperlink_to("Setup guide", url);
                if ui.button("Copy slot").clicked() {
                    ctx.copy_text(slot.to_owned());
                }
            });
            ui.label(hint);
        } else if !pack.room.active_players.is_empty() {
            ui.weak("Select your player to see setup instructions and files.");
        }

        let mut launch = None;
        let mut open_launcher = false;
        let complete = bundle.iter().all(|f| f.path.is_file());
        for file in &bundle {
            ui.horizontal_wrapped(|ui| {
                ui.monospace(&file.rel);
                if !file.path.is_file() {ui.weak("Waiting for sync");return;}
                if ui.small_button("Copy path").clicked() {
                    ctx.copy_text(file.path.display().to_string());
                }
                match file.action {
                    Action::Patch => {
                        if ui.add_enabled(idle && complete, egui::Button::new("Launch with patch")).clicked() {
                            launch = Some(file);
                        }
                    }
                    Action::Factorio | Action::CivVI => {
                        let (label, title) = if file.action == Action::Factorio {
                            ("Install mod...", "Choose the Factorio mods folder")
                        } else {
                            ("Back up and install...", "Choose the civilization_archipelago_mod folder")
                        };
                        if ui.add_enabled(idle,egui::Button::new(label)).on_hover_text("Install only trusted mods. Game files outside AP stay installed after Restore.").clicked() {
                            self.pick_folder_async(ctx, PickKind::Install(file.clone()),title);
                        }
                    }
                    Action::External | Action::Data => {}
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(idle, egui::Button::new("Open Archipelago Launcher"))
                .clicked()
            {
                open_launcher = true;
            }
            if ui.button("Game files").clicked() {
                if let Err(e) = ap_env::open_folder(&dir) {
                    self.set_err(e.message);
                }
            }
        });
        if launch.is_some() || open_launcher {
            let patch = launch
                .map(|file| file.launch_path(host.map(|h| h.dir.as_path()), &bundle))
                .transpose();
            match patch.and_then(|p| ap.launch_launcher(p.as_deref())) {
                Ok(()) => self.set_ok("Launched Archipelago."),
                Err(e) => self.set_err(e.message),
            }
        }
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
                Ok(p) => match rh.peer_server.state.update(p) {
                    Ok(()) => {
                        self.host_pack = Some(rh.peer_server.state.current_pack());
                        self.set_ok("Refreshed synced files.");
                    }
                    Err(e) => self.set_err(e.message),
                },
                Err(e) => self.set_err(e.message),
            }
        }
    }

    /// Queue one batch so selecting a YAML and its dependencies together
    /// lets the host review dependencies before seeing the staged YAML.
    fn send_files(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        if !self.room_open {
            self.set_err("Choose a server and click Connect before sending files.");
            return;
        }
        let result = (|| -> Result<_> {
            let code = RoomCode::parse(self.room_code_input.trim())?;
            let ap = self.resolved_ap_env()?;
            let mut jobs = BTreeMap::new();
            let mut yaml = None;
            for path in paths {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".yaml") || lower.ends_with(".yml") {
                    if yaml.is_some() {
                        return Err(Error::new(
                            "multiple_yamls",
                            "Choose one player YAML at a time.",
                        ));
                    }
                    let (player, _) =
                        host::parse_yaml_summary(&std::fs::read_to_string(&path)?, &name);
                    yaml = Some((path, player));
                } else if lower.ends_with(".apworld") {
                    jobs.insert(name, path);
                } else {
                    jobs.insert(uploads::data_path(&ap.root, &path)?, path);
                }
            }
            Ok((code, yaml, jobs, self.auto_dependencies.then_some(ap)))
        })();
        let (code, yaml, jobs, auto) = match result {
            Ok(batch) => batch,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        if let Some((_, player)) = &yaml {
            self.slot_str.clone_from(player);
            self.save_settings();
        }
        self.busy = Some("Sending files...".into());
        self.error = None;
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<UiMsg> {
                if let Some((path, _)) = yaml {
                    let report = peer::upload_player_files(
                        &code,
                        None,
                        &path,
                        None,
                        auto.as_ref(),
                        false,
                        jobs,
                    )?;
                    Ok(UiMsg::YamlUploaded(Box::new(report)))
                } else {
                    if code.dedicated() {
                        archipelago_cog_swap::desktop::submit_files(
                            &peer::dedicated::Client::new(&code, None),
                            &jobs,
                            None,
                        )?;
                        let _ = tx.send(UiMsg::Done);
                        return Ok(UiMsg::Status(
                            "Room dependencies submitted for review.".into(),
                        ));
                    }
                    let mut statuses = vec![];
                    for (name, file) in &jobs {
                        let status = peer::upload_file(&code, None, file, name)?;
                        statuses.push(status.message(name));
                    }
                    let _ = tx.send(UiMsg::Done);
                    Ok(UiMsg::Status(statuses.join(" ")))
                }
            })();
            let _ = tx.send(result.unwrap_or_else(|e| UiMsg::Error(e.message)));
            repaint.request_repaint();
        });
    }

    fn disable_pack(&mut self) {
        self.disconnect();
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.set_err(e.message);
                return;
            }
        };
        match Target::new(ap_env.root).disable() {
            Ok(r) => {
                r.log_files();
                self.set_ok(format!(
                    "Removed {} synced files and restored {} originals.",
                    r.removed, r.restored
                ));
            }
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
            ap_root: ap_env.root.clone(),
            trust_uploads: self.trust_uploads,
            token: Some(token.clone()),
            on_received: Some(Arc::new(move |fname, _| {
                let _ = tx.send(UiMsg::Status(format!("Received {fname} from friend.")));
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
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        session.watch_progress(&ap_env, engine.as_ref(), &peer_server.state, move || {
            let _ = tx.send(UiMsg::RosterChanged);
            repaint.request_repaint();
        });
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
            self.trust_uploads = false;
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

    /// Generates a new world from `Players/`, or with `import` set, imports an existing game
    /// (AP_*.zip / .archipelago + its .apsave) generated outside acs. Restarts the server either way.
    fn run_host_generate_async(&mut self, ctx: &egui::Context, import: Option<PathBuf>) {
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

        self.busy = Some(if import.is_some() {
            "Importing game...".into()
        } else {
            "Generating world...".into()
        });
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
                let gen = match &import {
                    Some(game) => session.import_game(&ap_env, &engine, game, None, None),
                    None => session.generate(&ap_env, &engine, None),
                };
                let gen = gen.inspect_err(|_| {
                    if let Some((_, sup_arc, ..)) = &host_ctx {
                        if let Ok(mut guard) = sup_arc.lock() {
                            if let Some(sup) = guard.as_mut() {
                                let _ = sup.start();
                            }
                        }
                    }
                })?;
                let verb = if import.is_some() {
                    "Imported game"
                } else {
                    "Generated world"
                };
                let mut pack_out = None;
                let mut logs_out = None;
                if let Some((shared, sup_arc, pname, port, pw)) = host_ctx {
                    let addr = format!("127.0.0.1:{port}");
                    let published = session
                        .build_published(
                            &ap_env,
                            Some(&engine),
                            &pname,
                            &addr,
                            pw.is_some(),
                            true,
                            true,
                        )
                        .and_then(|p| shared.update(p));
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
                    published.map_err(|e| {
                        Error::new(
                            "publish_failed",
                            format!("Generated the world but could not refresh player files. {e}"),
                        )
                    })?;
                    pack_out = Some(Box::new(shared.current_pack()));
                }
                Ok((
                    format!(
                        "{verb} ({} players). {}",
                        gen.players.len(),
                        gen.warnings.join(" ")
                    ),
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
            let res: SwapOut = (|| {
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
                                let published = session
                                    .build_published(
                                        &ap_env,
                                        Some(&engine),
                                        &pname,
                                        &addr,
                                        pw.is_some(),
                                        true,
                                        true,
                                    )
                                    .and_then(|p| shared.update(p));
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
                                published.map_err(|e|Error::new("publish_failed",format!("Applied the swap but could not refresh player files. {e}")))?;
                                pack_out = Some(Box::new(shared.current_pack()));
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
            })();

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
        match self.mode {
            Mode::Play => self.send_files(ctx, dropped),
            Mode::Host => self.add_host_yamls(dropped),
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages(ctx);
        if matches!(self.updates, Updates::Restarting) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if matches!(self.updates, Updates::Installing) {
            if ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label("Updating ACS… The app will restart when ready.");
                });
            });
            return;
        }
        self.handle_dropped_files(ctx);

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
                    // Cancel an in-flight sync before switching to Host.
                    if self.busy.as_deref() == Some("Syncing...") {
                        CANCELLED.store(true, Ordering::Relaxed);
                        self.disconnect();
                        self.busy = None;
                        self.progress = None;
                    }
                    self.refresh_host_roster();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.ui_updates(ctx, ui);
                });
            });

            if let Updates::Available(release) = &self.updates {
                let idle = self.busy.is_none() && self.running_host.is_none()
                    && self.tunnel.is_none() && !self.watching;
                let clicked = ui.horizontal_wrapped(|ui| {
                    ui.label(format!("ACS v{} is available.", release.version));
                    let button = ui.add_enabled(idle, egui::Button::new("Update & restart"));
                    if !idle {
                        ui.weak("Finish playing or hosting first.");
                    }
                    button.clicked()
                }).inner;
                if clicked {
                    self.run_update(ctx, Some(release.clone()));
                    return;
                }
            }

            ui.separator();

            egui::ScrollArea::vertical()
                .id_salt(if self.mode == Mode::Play { "play_panel" } else { "host_panel" })
                .max_height((ui.available_height() - 190.0).max(160.0))
                .auto_shrink([false, true])
                .show(ui, |ui| match self.mode {
                    Mode::Play => self.ui_play(ctx, ui),
                    Mode::Host => self.ui_host(ctx, ui),
                });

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
                        "Hosting live. Friends can sync and send player files."
                    } else if self.status == "Disconnected." {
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

            ui.horizontal(|ui| {
                ui.strong(if self.mode == Mode::Play { "Sync log" } else { "Log" });
                if ui.add_enabled(!self.logs.is_empty(), egui::Button::new(if self.copied("log") {"Copied"} else {"Copy log"})).clicked() {
                    let text = self.logs.iter().cloned().collect::<Vec<_>>().join("\n");
                    self.copy_text(ctx, "log", &text);
                }
                if self.mode == Mode::Play && ui.button("Open Archipelago folder").clicked() {
                    if let Err(e) = self.resolved_ap_env().and_then(|ap| ap_env::open_folder(&ap.root)) {
                        self.set_err(e.message);
                    }
                }
            });
            egui::ScrollArea::vertical()
                .id_salt("main_log")
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if self.logs.is_empty() && self.error.is_none() {
                        let hint = match self.mode {
                            Mode::Play => "Connect to see synced files and their full paths here.",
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
    fn ui_updates(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.menu_button("Updates", |ui| {
            let mut enabled = !self.settings.skip_update_check;
            if ui.checkbox(&mut enabled, "Check on startup").changed() {
                self.settings.skip_update_check = !enabled;
                if let Err(e) = self.settings.save() {
                    self.set_err(e.message);
                }
            }
            match &self.updates {
                Updates::Checking => {
                    ui.label("Checking GitHub…");
                }
                Updates::Current => {
                    ui.label("ACS is up to date.");
                }
                Updates::Failed(message) => {
                    ui.label(message);
                }
                _ => {}
            }
            if ui
                .add_enabled(
                    !matches!(self.updates, Updates::Checking),
                    egui::Button::new("Check now"),
                )
                .clicked()
            {
                self.run_update(ctx, None);
            }
        });
    }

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

    fn select_room(&mut self, room: Option<SavedRoom>) {
        let (code, name, slot) = room.map(|r| (r.code, r.name, r.slot)).unwrap_or_default();
        self.room_code_input = code;
        self.room_name = name;
        self.slot_str = slot;
        self.error = None;
        self.status = "Disconnected.".into();
    }

    fn ui_server(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let idle = self.busy.is_none() && !self.desktop_panel.busy() && !self.room_panel.busy();
        let code = self.room_code_input.trim().to_owned();
        let selected = self
            .settings
            .saved_rooms
            .iter()
            .position(|r| r.code == code);
        if self.room_open {
            ui.horizontal_wrapped(|ui| {
                ui.strong(room_label(&code, &self.room_name));
                if ui
                    .add_enabled(idle, egui::Button::new("Disconnect"))
                    .clicked()
                {
                    self.disconnect();
                }
                if self.watching && self.busy.is_none() {
                    ui.weak("Auto-sync on");
                }
            });
            return;
        }
        egui::Grid::new("server_picker").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
            ui.label("Server");
            ui.horizontal(|ui| {
                let mut choice = selected;
                egui::ComboBox::from_id_salt("saved_rooms")
                    .width(255.0)
                    .selected_text(selected.map(|_| room_label(&code, &self.room_name)).unwrap_or("New server".into()))
                    .show_ui(ui, |ui| {
                        for (i, room) in self.settings.saved_rooms.iter().enumerate() {
                            ui.selectable_value(&mut choice, Some(i), room_label(&room.code, &room.name));
                        }
                        ui.selectable_value(&mut choice, None, "New server");
                    });
                if choice != selected {
                    self.select_room(choice.map(|i| self.settings.saved_rooms[i].clone()));
                }
                if ui.button("New server").clicked() {
                    self.select_room(None);
                }
                if selected.is_some() && ui.button("Forget").on_hover_text("Remove the saved server from this PC. Your game stays on the server.").clicked() {
                    self.settings.forget_room(&code);
                    if let Err(e) = self.settings.save() {
                        self.set_err(e.message);
                    } else {
                        self.select_room(None);
                    }
                }
            });
            ui.end_row();
            if selected.is_none() {
                ui.label("Server name");
                ui.add(wide(&mut self.room_name).hint_text("Optional name on this PC").char_limit(48));
                ui.end_row();
            }
            ui.label("Room code");
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 95.0).max(130.0);
                let response = ui.add(egui::TextEdit::singleline(&mut self.room_code_input)
                    .desired_width(w)
                    .password(true)
                    .hint_text("Paste the ACS room code"));
                if response.changed() {
                    if selected.is_some() {
                        self.room_name.clear();
                        self.slot_str.clear();
                    }
                    if let Some(saved) = self.settings.saved_rooms.iter().find(|r| r.code == self.room_code_input.trim()) {
                        self.select_room(Some(saved.clone()));
                    }
                    self.error = None;
                }
                let connect = ui.add_enabled(idle && !self.room_code_input.trim().is_empty(), egui::Button::new("Connect"));
                if connect.clicked() || (idle && response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                    self.connect_room(ctx);
                }
            });
            ui.end_row();
        });
        ui.weak("Choose a saved server or paste its ACS room code. Enter the game address in your game client.");
    }

    fn ui_play(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let idle = self.busy.is_none();
        ui.add_enabled_ui(idle && !self.room_open, |ui| {
            egui::Grid::new("play_inputs")
                .num_columns(2)
                .spacing([8.0, 5.0])
                .show(ui, |ui| self.ui_ap_folder_row(ctx, ui));
        })
        .response
        .on_disabled_hover_text("Disconnect before changing the sync folder.");
        ui.add_space(6.0);
        self.ui_server(ctx, ui);
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if self.room_open {
                if ui
                    .add_enabled(idle, egui::Button::new("Send files..."))
                    .on_hover_text("Send your YAML, custom world and game data together.")
                    .clicked()
                {
                    self.pick_files_async(ctx, PickKind::ClientFiles, "Choose player files");
                }
                if !self.is_dedicated() && idle && ui.button("Sync now").clicked() {
                    self.sync_and_play(ctx);
                }
            }
            let is_loaded = self
                .resolved_ap_env()
                .ok()
                .is_some_and(|e| Target::new(e.root).state() != DeployState::Clean);
            if is_loaded
                && ui
                    .add_enabled(idle, egui::Button::new("Restore"))
                    .on_hover_text("Remove synced files and restore the local originals.")
                    .clicked()
            {
                self.disable_pack();
            }
        });
        if self.room_open {
            ui.checkbox(
                &mut self.auto_dependencies,
                "Auto-send matching .apworld and game data with my YAML",
            )
            .on_hover_text("Sends the matching custom world and a named SM64 Romhack custom JSON when found. Select other data files manually.");
        }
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
                            if ui.add_enabled(idle, egui::Button::new("Save")).clicked() {
                                self.save_settings();
                                if self.room_open && !self.is_dedicated() {
                                    self.sync_and_play(ctx);
                                } else {
                                    self.set_ok("Saved settings.");
                                }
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

        if !self.room_open {
            return;
        }
        if let Ok(code) = RoomCode::parse(self.room_code_input.trim()) {
            if code.dedicated() {
                let mut settings = self.settings.clone();
                if !self.ap_root_str.trim().is_empty() {
                    settings.ap_root = Some(PathBuf::from(self.ap_root_str.trim()));
                }
                let was_connected = self.desktop_panel.connected();
                let play =
                    self.desktop_panel
                        .render(ctx, ui, &code, &settings, &mut self.slot_str, idle);
                if !was_connected && self.desktop_panel.connected() {
                    self.remember_room();
                    self.set_ok(if self.desktop_panel.draft() {
                        "Connected. No game yet. Send player YAMLs and generate a game to start syncing."
                    } else {
                        "Connected. Select a player and click Play to sync files."
                    });
                }
                if play {
                    self.sync_and_play(ctx);
                }
                if let Some(pack) = self.loaded_pack.clone().filter(|p| {
                    p.host == code.endpoint_id
                        && self.watching
                        && self.settings.slot_name.as_ref() == Some(&self.slot_str)
                }) {
                    if let Some(tunnel) = &self.tunnel {
                        let address = tunnel.local_addr.to_string();
                        ui.horizontal_wrapped(|ui| {
                            ui.monospace(&address);
                            if ui.small_button("Copy address").clicked() {
                                ctx.copy_text(address);
                            }
                            ui.weak("Keep ACS open while playing.");
                        });
                    }
                    self.ui_slot(ctx, ui, &pack, None);
                }
                return;
            }
        }
        if let Some(pack) = self.loaded_pack.clone() {
            ui.add_space(6.0);
            let addr = match &self.tunnel {
                Some(t) => format!("127.0.0.1:{}", t.local_addr.port()),
                None => pack.room.server_address.clone(),
            };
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
            });
            if !pack.room.active_players.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.weak(format!("Players (epoch {}):", pack.room.epoch));
                    for p in &pack.room.active_players {
                        let selected = fold(&self.slot_str) == fold(&p.name);
                        let lbl = format!(
                            "{} ({} {}/{})",
                            p.name, p.game, p.checks_done, p.checks_total
                        );
                        if ui
                            .add_enabled(idle, egui::Button::selectable(selected, lbl))
                            .clicked()
                        {
                            self.slot_str.clone_from(&p.name);
                            self.save_settings();
                            if RoomCode::parse(self.room_code_input.trim()).is_ok() {
                                self.sync_and_play(ctx);
                            }
                        }
                    }
                });
            }
            if pack.room.active_players.is_empty() {
                let names = pack
                    .files
                    .iter()
                    .filter_map(|e| e.slot_name.as_deref())
                    .collect::<std::collections::BTreeSet<_>>();
                ui.horizontal_wrapped(|ui| {
                    for name in names {
                        if ui
                            .add_enabled(
                                idle,
                                egui::Button::selectable(self.slot_str == name, name),
                            )
                            .clicked()
                        {
                            self.slot_str = name.to_owned();
                            self.save_settings();
                            if RoomCode::parse(self.room_code_input.trim()).is_ok() {
                                self.sync_and_play(ctx);
                            }
                        }
                    }
                });
            }
            self.ui_slot(ctx, ui, &pack, None);
        }
        self.room_panel.render(ctx, ui, self.room_code_input.trim());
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
        ui.add_enabled(
            !hosting && idle,
            egui::Checkbox::new(
                &mut self.trust_uploads,
                "Automatically install uploads from trusted friends",
            ),
        );
        if self.trust_uploads {
            ui.colored_label(ui.visuals().warn_fg_color, "Anyone with the room code can supply Python code that Archipelago runs. Installed worlds are shared with all players.");
        }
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
                        ui.add(wide(&mut self.engine_str).hint_text("built-in engine"));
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
        if !self.pending_files.is_empty() {
            ui.strong("Files awaiting review");
            ui.label(
                "Only install files you trust. Worlds run Python and are shared with all players.",
            );
            let mut choice = None;
            egui::ScrollArea::vertical()
                .id_salt("inbox")
                .max_height(100.0)
                .show(ui, |ui| {
                    for name in &self.pending_files {
                        ui.horizontal_wrapped(|ui| {
                            if ui.add_enabled(idle, egui::Button::new("Install")).clicked() {
                                choice = Some((name.clone(), true));
                            }
                            if ui.add_enabled(idle, egui::Button::new("Reject")).clicked() {
                                choice = Some((name.clone(), false));
                            }
                            ui.monospace(name);
                        });
                    }
                });
            if ui.button("Inspect files").clicked() {
                let _ = ap_env::open_folder(
                    &PathBuf::from(self.session_dir_str.trim()).join(".acs-inbox"),
                );
            }
            if let Some((name, accept)) = choice {
                let res = self.resolved_ap_env().and_then(|ap| {
                    let session = HostSession::open(&PathBuf::from(self.session_dir_str.trim()))?;
                    uploads::review(&session.players_dir(), &ap.root, &name, accept)
                });
                match res {
                    Ok(()) if accept => {
                        self.set_ok(format!("Installed {name}."));
                        self.resync_files();
                    }
                    Ok(()) => self.set_ok(format!("Discarded {name}.")),
                    Err(e) => self.set_err(e.message),
                }
                self.refresh_host_roster();
            }
        }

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
                    self.run_host_generate_async(ctx, None);
                }
                if ui
                    .add_enabled(idle, egui::Button::new("Import game"))
                    .on_hover_text(
                        "Host a game generated outside acs: pick its AP_*.zip or .archipelago. \
                         Its .apsave next to it keeps everyone's progress. Originals aren't changed.",
                    )
                    .clicked()
                {
                    self.pick_files_async(
                        ctx,
                        PickKind::ImportGame,
                        "Choose an existing game (AP_*.zip or .archipelago)",
                    );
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

        if let Some(rh) = self
            .running_host
            .as_ref()
            .filter(|r| r.session.multidata_path().is_file())
        {
            let session = rh.session.clone();
            let addr = format!("127.0.0.1:{}", rh.port);
            ui.horizontal(|ui| {
                ui.label("Server");
                ui.monospace(&addr);
                if ui
                    .button(if self.copied("host_addr") {
                        "Copied"
                    } else {
                        "Copy"
                    })
                    .clicked()
                {
                    self.copy_text(ctx, "host_addr", &addr);
                }
            });
            if let Some(pack) = self.host_pack.clone() {
                let players = &pack.room.active_players;
                if players.len() == 1 {
                    self.host_slot.clone_from(&players[0].name);
                }
                ui.horizontal_wrapped(|ui| {
                    ui.weak("Play as");
                    for p in players {
                        if ui
                            .selectable_label(p.name == self.host_slot, &p.name)
                            .clicked()
                        {
                            self.host_slot.clone_from(&p.name);
                        }
                    }
                });
                self.ui_slot(ctx, ui, &pack, Some(&session));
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
            super::uploads::data_path(&ap, &jsons.join("starRevenge4.9.json")).unwrap(),
            "sm64hack_jsons/custom_jsons/starRevenge4.9.json"
        );
        assert!(super::uploads::data_path(&ap, &ap.join("evil.py")).is_err());
        assert!(super::uploads::data_path(&ap, &tmp.path().join("outside.json")).is_err());
    }

    #[test]
    fn pick_host_port_respects_custom_and_auto() {
        assert_eq!(super::pick_host_port("40000"), 40000);
        assert_ne!(super::pick_host_port(""), 0);
    }
}
