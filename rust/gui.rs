//! Dead-simple desktop UI (`eframe`/`egui`) for Archipelago Cog Swap (`acs`).
//!
//! Designed so non-technical friends just paste a room code and click "Sync & Play" (or drag-and-drop
//! their `.yaml`), and hosts manage their roster visually with one-click "Cog-Swap".
use archipelago_cog_swap::{
    ap_env::{self, ApEnv},
    config::Settings,
    deploy::{DeployState, Target},
    engine::{CogSwapReport, EngineRunner},
    files::fold,
    host::{HostSession, StagedYaml},
    pack::{Pack, PlayerSummary},
    peer::{self, PeerServer, PeerTunnel, RoomCode, SharedState, YamlInbox},
    server::{ServerConfig, ServerSupervisor},
    store::Store,
    sync, Error, Result, CANCELLED,
};
use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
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

enum UiMsg {
    Log(String),
    Progress(String, f32),
    PackLoaded(Box<Pack>),
    TunnelReady(PeerTunnel),
    BannerOk(String),
    BannerErr(String),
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
    server_logs: Option<Arc<Mutex<VecDeque<String>>>>,
    pack_name: String,
    server_address: String,
    port: u16,
    password: Option<String>,
    no_server: bool,
    tunnel_enabled: bool,
}

struct App {
    mode: Mode,
    settings: Settings,

    // Setup drawer (auto-collapsed once Archipelago folder is found!)
    show_setup: bool,
    ap_root_str: String,
    store_str: String,
    python_str: String,
    engine_str: String,
    speed_limit: f64,

    // Play view
    room_code_input: String,
    slot_str: String,
    loaded_pack: Option<Pack>,
    tunnel: Option<PeerTunnel>,
    watching: bool,
    watch_stop: Arc<AtomicBool>,

    // Host view
    session_dir_str: String,
    pack_name_str: String,
    server_addr_str: String,
    server_port_str: String,
    server_pw_str: String,
    no_server: bool,
    use_tunnel: bool,
    staged_yamls: Vec<StagedYaml>,
    removed_yamls: Vec<StagedYaml>,
    host_pack: Option<Pack>,
    console_input: String,
    running_host: Option<RunningHost>,

    // Feedback & background state
    busy_label: Option<String>,
    progress: Option<(String, f32)>,
    banner: Option<(bool, String)>, // (is_ok, message)
    copied_until: Option<(String, Instant)>,
    show_logs: bool,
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
            .with_inner_size([720.0, 680.0])
            .with_min_inner_size([560.0, 480.0])
            .with_drag_and_drop(true)
            .with_title(concat!("Archipelago Cog Swap v", env!("CARGO_PKG_VERSION"))),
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
        Box::new(|cc| {
            configure_style(&cc.egui_ctx);
            Ok(Box::new(App::new(&cc.egui_ctx)))
        }),
    )
    .map_err(|e| Error::new("gui_error", format!("Could not open window ({e}).")))
}

fn configure_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);
    visuals.panel_fill = Color32::from_rgb(20, 22, 28);
    visuals.extreme_bg_color = Color32::from_rgb(14, 16, 21);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 7.0);
    ctx.set_style(style);
}

fn card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(Color32::from_rgb(28, 31, 40))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(48, 53, 68)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(14))
}

fn primary_btn(label: &str, fill: Color32) -> egui::Button<'_> {
    egui::Button::new(
        RichText::new(label)
            .strong()
            .size(15.0)
            .color(Color32::WHITE),
    )
    .fill(fill)
    .min_size(Vec2::new(130.0, 36.0))
}

fn badge(ui: &mut egui::Ui, text: &str, bg: Color32) {
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .strong()
                    .size(11.0)
                    .color(Color32::WHITE),
            );
        });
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
        let show_setup = ap_detected.is_none();
        let ap_root_str = ap_detected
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

        let default_session = std::env::current_dir()
            .map(|d| d.join("acs_session"))
            .unwrap_or_else(|_| PathBuf::from("acs_session"));

        let mut app = Self {
            mode: Mode::Play,
            show_setup,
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
            session_dir_str: default_session.to_string_lossy().into_owned(),
            pack_name_str: "Our Archipelago".into(),
            server_addr_str: "127.0.0.1:38281".into(),
            server_port_str: "38281".into(),
            server_pw_str: String::new(),
            no_server: false,
            use_tunnel: true,
            staged_yamls: vec![],
            removed_yamls: vec![],
            host_pack: None,
            console_input: String::new(),
            running_host: None,
            busy_label: None,
            progress: None,
            banner: None,
            copied_until: None,
            show_logs: false,
            logs: VecDeque::with_capacity(200),
            tx,
            rx,
        };
        app.refresh_host_roster();
        app
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        if self.logs.len() >= 250 {
            self.logs.pop_front();
        }
        self.logs.push_back(msg.into());
    }

    fn set_ok(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        self.push_log(&s);
        self.banner = Some((true, s));
    }

    fn set_err(&mut self, msg: impl Into<String>) {
        let s = msg.into();
        self.push_log(format!("ERROR: {s}"));
        self.banner = Some((false, s));
    }

    fn copy_with_feedback(&mut self, ctx: &egui::Context, key: &str, text: &str) {
        ctx.copy_text(text.to_owned());
        self.copied_until = Some((key.to_owned(), Instant::now() + Duration::from_secs(2)));
    }

    fn is_copied(&self, key: &str) -> bool {
        self.copied_until
            .as_ref()
            .is_some_and(|(k, until)| k == key && Instant::now() < *until)
    }

    fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                UiMsg::Log(l) => self.push_log(l),
                UiMsg::Progress(t, f) => self.progress = Some((t, f)),
                UiMsg::PackLoaded(p) => self.loaded_pack = Some(*p),
                UiMsg::TunnelReady(t) => {
                    self.push_log(format!(
                        "Direct iroh tunnel active on localhost:{} (no port forwarding needed!)",
                        t.local_addr.port()
                    ));
                    self.tunnel = Some(t);
                }
                UiMsg::BannerOk(m) => self.set_ok(m),
                UiMsg::BannerErr(e) => {
                    self.busy_label = None;
                    self.progress = None;
                    self.set_err(e);
                }
                UiMsg::HostSwapDone {
                    report,
                    pack,
                    restarted_logs,
                } => {
                    self.busy_label = None;
                    self.progress = None;
                    if let Some(p) = pack {
                        self.host_pack = Some(*p);
                    }
                    if let (Some(logs), Some(rh)) = (restarted_logs, self.running_host.as_mut()) {
                        rh.server_logs = Some(logs);
                    }
                    let summary = format!(
                        "{} (Epoch {}): {} continuing, {} joined, {} swapped, {} left.",
                        if report.dry_run {
                            "Preview OK"
                        } else {
                            "Cog-Swap Live!"
                        },
                        report.epoch,
                        report.continuing.len(),
                        report.joining.len(),
                        report.swapped.len(),
                        report.departing.len(),
                    );
                    for w in report.warnings {
                        self.push_log(format!("WARNING: {w}"));
                    }
                    self.set_ok(summary);
                    self.refresh_host_roster();
                }
                UiMsg::HostGenerateDone {
                    msg,
                    pack,
                    restarted_logs,
                } => {
                    self.busy_label = None;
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
                    self.busy_label = None;
                    self.progress = None;
                }
            }
        }
    }

    fn save_settings_quiet(&mut self) {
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
        self.settings.speed_limit = (self.speed_limit > 0.0).then_some(self.speed_limit);
        archipelago_cog_swap::throttle::set(self.settings.speed_limit_bytes());
        let _ = self.settings.save();
    }

    fn resolved_ap_env(&self) -> Result<ApEnv> {
        let root = if self.ap_root_str.trim().is_empty() {
            ap_env::auto_detect().ok_or_else(|| {
                Error::new(
                    "setup_required",
                    "Pick your Archipelago folder first (click Setup at the top right).",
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
            } else if let Ok(ap_env) = self.resolved_ap_env() {
                let engine = self.resolved_engine(&ap_env).ok();
                if let Ok(pub_pack) = sess.build_published(
                    &ap_env,
                    engine.as_ref(),
                    self.pack_name_str.trim(),
                    self.server_addr_str.trim(),
                    !self.server_pw_str.trim().is_empty(),
                    !self.no_server && self.use_tunnel,
                    false,
                ) {
                    self.host_pack = Some(pub_pack.pack);
                }
            }
        }
    }

    // ---------------- Player Actions ----------------

    fn sync_and_play(&mut self, ctx: &egui::Context) {
        self.save_settings_quiet();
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
                self.show_setup = true;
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

        self.settings.last_code = Some(code_str);
        let _ = self.settings.save();
        let slot = (!self.slot_str.trim().is_empty()).then(|| self.slot_str.trim().to_owned());

        // Stop any previous watcher & tunnel before starting a fresh sync + auto-watch + auto-tunnel.
        self.watch_stop.store(true, Ordering::Relaxed);
        self.tunnel = None;
        let new_watch_stop = Arc::new(AtomicBool::new(false));
        self.watch_stop = new_watch_stop.clone();
        self.watching = true;

        CANCELLED.store(false, Ordering::Relaxed);
        self.busy_label = Some("Syncing files & opening tunnel to host...".into());
        self.banner = None;
        let tx = self.tx.clone();
        let repaint = ctx.clone();

        std::thread::spawn(move || {
            let res = (|| -> Result<String> {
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
                Ok(format!(
                    "Ready! Synced '{}' (Epoch {}) — connect to {connect_str}",
                    sum.pack_name, sum.epoch
                ))
            })();
            match res {
                Ok(msg) => {
                    let _ = tx.send(UiMsg::BannerOk(msg));
                    let _ = tx.send(UiMsg::Done);
                    repaint.request_repaint();
                    // Automatically keep watching in the background for /cog-swap updates!
                    if let Ok(store) = Store::open(&store_path) {
                        let _ = sync::watch(
                            &code,
                            None,
                            &ap_env.root,
                            &store,
                            slot.as_deref(),
                            Duration::from_secs(10),
                            &new_watch_stop,
                        );
                    }
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::BannerErr(e.message));
                    repaint.request_repaint();
                }
            }
        });
    }

    fn upload_yaml_file(&mut self, ctx: &egui::Context, path: PathBuf) {
        let code = match RoomCode::parse(self.room_code_input.trim()) {
            Ok(c) => c,
            Err(_) => {
                self.set_err("Paste the host's Room Code first so I know where to send your YAML.");
                return;
            }
        };
        if !path.is_file() {
            self.set_err(format!("File not found: {}", path.display()));
            return;
        }
        self.busy_label = Some("Sending your YAML to host...".into());
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            match peer::upload_yaml(&code, None, &path, None) {
                Ok(name) => {
                    let _ = tx.send(UiMsg::BannerOk(format!(
                        "Sent {name} to host! Tell your host to click Cog-Swap."
                    )));
                    let _ = tx.send(UiMsg::Done);
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::BannerErr(e.message));
                }
            }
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
                "Restored your original Archipelago ({} synced files removed, {} original files put back).",
                r.removed, r.restored
            )),
            Err(e) => self.set_err(e.message),
        }
    }

    // ---------------- Host Actions ----------------

    fn start_host(&mut self, ctx: &egui::Context) {
        self.save_settings_quiet();
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.show_setup = true;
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
        let port = self.server_port_str.trim().parse::<u16>().unwrap_or(38281);
        let password =
            (!self.server_pw_str.trim().is_empty()).then(|| self.server_pw_str.trim().to_owned());

        let tunnel_enabled = !self.no_server && self.use_tunnel;
        let published = match session.build_published(
            &ap_env,
            engine.as_ref(),
            self.pack_name_str.trim(),
            self.server_addr_str.trim(),
            password.is_some(),
            tunnel_enabled,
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
            token: Some(token.clone()),
            on_received: Some(Arc::new(move |fname, _| {
                let _ = tx.send(UiMsg::BannerOk(format!(
                    "Friend submitted {fname} — ready to Cog-Swap!"
                )));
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
        if tunnel_enabled {
            shared.set_tunnel_target(Some((
                std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                Some(token.clone()),
            )));
        }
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
        if !self.no_server && session.multidata_path().is_file() {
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
                    self.push_log(format!("MultiServer note: {e}"));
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
            pack_name: self.pack_name_str.trim().to_owned(),
            server_address: self.server_addr_str.trim().to_owned(),
            port,
            password,
            no_server: self.no_server,
            tunnel_enabled,
        });
        self.refresh_host_roster();
        self.set_ok("Host is live! Copy the Room Code and send it to your friends.");
    }

    fn stop_host(&mut self) {
        if let Some(rh) = self.running_host.take() {
            if let Ok(mut guard) = rh.supervisor.lock() {
                if let Some(mut sup) = guard.take() {
                    let _ = sup.graceful_stop(Duration::from_secs(5));
                }
            }
            let _ = rh.peer_server.shutdown();
            self.set_ok("Stopped hosting (progress saved).");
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
            self.set_ok(format!("Added {} to roster!", added.join(", ")));
        }
    }

    fn run_host_generate_async(&mut self, ctx: &egui::Context) {
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.show_setup = true;
                self.set_err(e.message);
                return;
            }
        };
        let engine = match self.resolved_engine(&ap_env) {
            Ok(e) => e,
            Err(e) => {
                self.show_setup = true;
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
                rh.server_address.clone(),
                rh.port,
                rh.password.clone(),
                rh.no_server,
                rh.tunnel_enabled,
            )
        });

        self.busy_label = Some("Generating Archipelago multiworld...".into());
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
                if let Some((shared, sup_arc, pname, addr, port, pw, no_srv, tun_en)) = host_ctx {
                    if let Ok(pub_new) = session.build_published(
                        &ap_env,
                        Some(&engine),
                        &pname,
                        &addr,
                        pw.is_some(),
                        tun_en,
                        true,
                    ) {
                        pack_out = Some(Box::new(pub_new.pack.clone()));
                        let _ = shared.update(pub_new);
                    }
                    if !no_srv {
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
                }
                Ok((
                    format!(
                        "World generated with {} players! Ready to play.",
                        gen.players.len()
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
                    let _ = tx.send(UiMsg::BannerErr(e.message));
                }
            }
            repaint.request_repaint();
        });
    }

    fn run_host_cog_swap_async(&mut self, ctx: &egui::Context, dry_run: bool) {
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.show_setup = true;
                self.set_err(e.message);
                return;
            }
        };
        let engine = match self.resolved_engine(&ap_env) {
            Ok(e) => e,
            Err(e) => {
                self.show_setup = true;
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
                rh.server_address.clone(),
                rh.port,
                rh.password.clone(),
                rh.no_server,
                rh.tunnel_enabled,
            )
        });

        self.busy_label = Some(if dry_run {
            "Previewing Cog-Swap rebalance...".into()
        } else {
            "Saving server & running Cog-Swap rebalance...".into()
        });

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
                            if let Some((shared, sup_arc, pname, addr, port, pw, no_srv, tun_en)) =
                                host_ctx
                            {
                                if let Ok(pub_new) = session.build_published(
                                    &ap_env,
                                    Some(&engine),
                                    &pname,
                                    &addr,
                                    pw.is_some(),
                                    tun_en,
                                    true,
                                ) {
                                    pack_out = Some(Box::new(pub_new.pack.clone()));
                                    let _ = shared.update(pub_new);
                                }
                                if !no_srv {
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
                        }
                        Ok((Box::new(report), pack_out, logs_out))
                    }
                    Err(e) => {
                        // Rollback safety: restart previous MultiServer untouched if cog-swap errored.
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
                    let _ = tx.send(UiMsg::BannerErr(e.message));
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
        let yamls: Vec<PathBuf> = dropped
            .into_iter()
            .filter(|p| {
                p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml")
                })
            })
            .collect();
        if yamls.is_empty() {
            self.set_err("Drop a .yaml file (Archipelago player config).");
            return;
        }
        match self.mode {
            Mode::Play => {
                if let Some(first) = yamls.into_iter().next() {
                    self.upload_yaml_file(ctx, first);
                }
            }
            Mode::Host => {
                self.add_host_yamls(yamls);
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages();
        self.handle_dropped_files(ctx);

        if self.busy_label.is_some()
            || self.watching
            || self.running_host.is_some()
            || self.copied_until.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        // Top Navigation Bar
        egui::TopBottomPanel::top("header")
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(15, 17, 23))
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Archipelago Cog Swap")
                            .strong()
                            .size(18.0)
                            .color(Color32::WHITE),
                    );
                    ui.add_space(12.0);

                    let play_active = self.mode == Mode::Play;
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Play").strong().size(14.0))
                                .fill(if play_active {
                                    Color32::from_rgb(46, 125, 86)
                                } else {
                                    Color32::from_rgb(35, 39, 50)
                                })
                                .min_size(Vec2::new(78.0, 30.0)),
                        )
                        .clicked()
                    {
                        self.mode = Mode::Play;
                    }
                    let host_active = self.mode == Mode::Host;
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Host").strong().size(14.0))
                                .fill(if host_active {
                                    Color32::from_rgb(56, 102, 196)
                                } else {
                                    Color32::from_rgb(35, 39, 50)
                                })
                                .min_size(Vec2::new(78.0, 30.0)),
                        )
                        .clicked()
                    {
                        self.mode = Mode::Host;
                        self.refresh_host_roster();
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let ap_ok = !self.ap_root_str.trim().is_empty();
                        let setup_lbl = if ap_ok {
                            "Setup ✓"
                        } else {
                            "Setup (Required!)"
                        };
                        let setup_btn = egui::Button::new(RichText::new(setup_lbl).size(13.0))
                            .fill(if !ap_ok {
                                Color32::from_rgb(180, 110, 20)
                            } else if self.show_setup {
                                Color32::from_rgb(55, 62, 78)
                            } else {
                                Color32::from_rgb(32, 36, 46)
                            });
                        if ui.add(setup_btn).clicked() {
                            self.show_setup = !self.show_setup;
                        }
                    });
                });
            });

        // Main Scrollable Content
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(20, 22, 28))
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // Optional Setup Drawer (auto-hidden when Archipelago is found)
                    if self.show_setup {
                        self.ui_setup_drawer(ui);
                        ui.add_space(10.0);
                    }

                    // Active Banner (Success / Error)
                    if let Some((is_ok, msg)) = self.banner.clone() {
                        let (bg, border) = if is_ok {
                            (
                                Color32::from_rgb(24, 58, 42),
                                Color32::from_rgb(46, 145, 95),
                            )
                        } else {
                            (
                                Color32::from_rgb(72, 28, 32),
                                Color32::from_rgb(195, 68, 76),
                            )
                        };
                        egui::Frame::NONE
                            .fill(bg)
                            .stroke(Stroke::new(1.0_f32, border))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(&msg).color(Color32::WHITE));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.small_button("✕").clicked() {
                                                self.banner = None;
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(10.0);
                    }

                    // Busy Spinner / Progress Bar
                    if let Some(label) = &self.busy_label {
                        card_frame().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new(label).strong());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Cancel").clicked() {
                                            CANCELLED.store(true, Ordering::Relaxed);
                                        }
                                    },
                                );
                            });
                            if let Some((p_text, frac)) = &self.progress {
                                ui.add(egui::ProgressBar::new(*frac).text(p_text.clone()));
                            }
                        });
                        ui.add_space(10.0);
                    }

                    match self.mode {
                        Mode::Play => self.ui_play(ctx, ui),
                        Mode::Host => self.ui_host(ctx, ui),
                    }

                    ui.add_space(10.0);
                    // Collapsible Activity Log (stayed out of the way unless expanded)
                    egui::CollapsingHeader::new(format!("Activity Log ({})", self.logs.len()))
                        .default_open(self.show_logs)
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("activity_log")
                                .max_height(130.0)
                                .stick_to_bottom(true)
                                .show(ui, |ui| {
                                    for line in &self.logs {
                                        ui.monospace(line);
                                    }
                                });
                        });
                });
            });

        // Full-window Drag-and-Drop Overlay
        if !ctx.input(|i| i.raw.hovered_files.is_empty()) {
            let text = match self.mode {
                Mode::Play => "Drop your .yaml file to send it straight to the host",
                Mode::Host => "Drop .yaml file(s) to add player(s) to the roster",
            };
            let screen = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("drop_overlay"),
            ));
            painter.rect_filled(
                screen,
                0.0,
                Color32::from_rgba_unmultiplied(15, 25, 45, 210),
            );
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(22.0),
                Color32::WHITE,
            );
        }
    }
}

impl App {
    fn ui_setup_drawer(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Archipelago Folder Setup").strong().size(15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Hide").clicked() {
                        self.show_setup = false;
                    }
                });
            });
            ui.label(
                RichText::new(
                    "Point this at your Archipelago or MultiworldGG install folder (the one with custom_worlds/).",
                )
                .weak()
                .size(12.5),
            );
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.ap_root_str)
                        .desired_width(ui.available_width() - 180.0)
                        .hint_text("/path/to/Archipelago"),
                );
                if ui.button("Browse...").clicked() {
                    if let Some(folder) = rfd::FileDialog::new()
                        .set_title("Choose Archipelago / MultiworldGG Folder")
                        .pick_folder()
                    {
                        self.ap_root_str = folder.to_string_lossy().into_owned();
                        self.save_settings_quiet();
                    }
                }
                if ui.button("Auto-Detect").clicked() {
                    if let Some(p) = ap_env::auto_detect() {
                        self.ap_root_str = p.to_string_lossy().into_owned();
                        self.save_settings_quiet();
                        self.set_ok(format!("Found Archipelago at {}", p.display()));
                    } else {
                        self.set_err("Could not auto-detect Archipelago — click Browse to pick it.");
                    }
                }
            });

            egui::CollapsingHeader::new("Advanced (Host Python / Cache / Speed Limit)")
                .default_open(false)
                .show(ui, |ui| {
                    egui::Grid::new("adv_setup")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Cache Store:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.store_str)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.end_row();
                            ui.label("Python (Host only):");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.python_str)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("auto-detected from Archipelago venv"),
                            );
                            ui.end_row();
                            ui.label("Engine Dir (Host only):");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.engine_str)
                                    .desired_width(f32::INFINITY),
                            );
                            ui.end_row();
                            ui.label("Speed Limit:");
                            ui.add(
                                egui::DragValue::new(&mut self.speed_limit)
                                    .range(0.0..=1000.0)
                                    .speed(0.5)
                                    .suffix(" MB/s (0 = unlimited)"),
                            );
                            ui.end_row();
                        });
                });

            if ui.button("Save Setup").clicked() {
                self.save_settings_quiet();
                self.show_setup = false;
                self.set_ok("Settings saved.");
            }
        });
    }

    fn ui_play(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let idle = self.busy_label.is_none();

        // Card 1: Join a Host
        card_frame().show(ui, |ui| {
            ui.label(RichText::new("1. Join Your Host").strong().size(16.0));
            ui.label(
                RichText::new(
                    "Paste the Room Code your host sent you and hit Sync & Play. Everything updates automatically when the host runs Cog-Swap.",
                )
                .weak()
                .size(12.5),
            );
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                ui.label("Room Code:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.room_code_input)
                        .desired_width(ui.available_width() - 10.0)
                        .hint_text("paste room code here..."),
                );
            });

            ui.horizontal(|ui| {
                ui.label("Your Slot Name (optional):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.slot_str)
                        .desired_width(220.0)
                        .hint_text("e.g. Alice (for your patch file)"),
                );
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let has_code = !self.room_code_input.trim().is_empty();
                if ui
                    .add_enabled(
                        idle && has_code,
                        primary_btn("Sync & Play", Color32::from_rgb(40, 140, 88)),
                    )
                    .clicked()
                {
                    self.sync_and_play(ctx);
                }

                let is_loaded = self
                    .resolved_ap_env()
                    .ok()
                    .is_some_and(|e| Target::new(e.root).state() != DeployState::Clean);

                if is_loaded
                    && ui
                        .add_enabled(
                            idle,
                            egui::Button::new("Restore My Archipelago")
                                .min_size(Vec2::new(0.0, 36.0)),
                        )
                        .on_hover_text(
                            "Turns off synced .apworlds and restores your original Archipelago folder.",
                        )
                        .clicked()
                {
                    self.disable_pack();
                }

                if self.watching {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        badge(ui, "AUTO-SYNC ON", Color32::from_rgb(40, 130, 85));
                    });
                }
            });
        });

        ui.add_space(10.0);

        // Card 2: Ready to Play (shown once synced!)
        if let Some(pack) = self.loaded_pack.clone() {
            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("2. Ready to Play — {}", pack.name))
                            .strong()
                            .size(16.0),
                    );
                    badge(
                        ui,
                        &format!("EPOCH {}", pack.room.epoch),
                        Color32::from_rgb(56, 102, 196),
                    );
                });
                ui.add_space(4.0);

                // Prominent Server Address + 1-click Copy + Launch Archipelago!
                let effective_addr = match &self.tunnel {
                    Some(t) => format!("localhost:{}", t.local_addr.port()),
                    None => pack.room.server_address.clone(),
                };
                egui::Frame::NONE
                    .fill(Color32::from_rgb(20, 23, 30))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Connect to:").weak());
                            ui.label(
                                RichText::new(&effective_addr)
                                    .strong()
                                    .monospace()
                                    .size(15.0)
                                    .color(Color32::from_rgb(130, 220, 170)),
                            );
                            if self.tunnel.is_some() {
                                badge(ui, "TUNNELED ✓", Color32::from_rgb(40, 140, 88));
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button("Launch Archipelago").clicked() {
                                        match self
                                            .resolved_ap_env()
                                            .and_then(|e| e.launch_launcher())
                                        {
                                            Ok(()) => self.set_ok("Launched Archipelago!"),
                                            Err(e) => self.set_err(e.message),
                                        }
                                    }
                                    let copy_lbl = if self.is_copied("server_addr") {
                                        "Copied ✓"
                                    } else {
                                        "Copy Address"
                                    };
                                    if ui.button(copy_lbl).clicked() {
                                        self.copy_with_feedback(
                                            ctx,
                                            "server_addr",
                                            &effective_addr,
                                        );
                                    }
                                    if ui.button("Open Patches").clicked() {
                                        if let Ok(e) = self.resolved_ap_env() {
                                            let _ = ap_env::open_folder(&e.patches);
                                        }
                                    }
                                },
                            );
                        });
                    });

                if !pack.room.active_players.is_empty() {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(
                            "Players in this Multiworld (click your name to select your slot):",
                        )
                        .weak()
                        .size(12.0),
                    );
                    for p in &pack.room.active_players {
                        ui.horizontal(|ui| {
                            let selected = fold(&self.slot_str) == fold(&p.name);
                            if ui
                                .selectable_label(selected, RichText::new(&p.name).strong())
                                .clicked()
                            {
                                self.slot_str = p.name.clone();
                                self.save_settings_quiet();
                            }
                            ui.weak("—");
                            ui.label(&p.game);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let frac = if p.checks_total == 0 {
                                        0.0
                                    } else {
                                        p.checks_done as f32 / p.checks_total as f32
                                    };
                                    ui.add(
                                        egui::ProgressBar::new(frac)
                                            .desired_width(140.0)
                                            .text(format!("{}/{}", p.checks_done, p.checks_total)),
                                    );
                                },
                            );
                        });
                    }
                }
            });
            ui.add_space(10.0);
        }

        // Card 3: Send / Swap YAML (Drop Zone + Native File Picker)
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("Joining Late or Switching Games?")
                            .strong()
                            .size(15.0),
                    );
                    ui.label(
                        RichText::new(
                            "Drag & drop your .yaml file anywhere onto this window, or click Pick .yaml File to send it straight to the host.",
                        )
                        .weak()
                        .size(12.5),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            idle && !self.room_code_input.trim().is_empty(),
                            egui::Button::new(RichText::new("Pick .yaml File...").strong())
                                .min_size(Vec2::new(140.0, 34.0)),
                        )
                        .clicked()
                    {
                        if let Some(file) = rfd::FileDialog::new()
                            .set_title("Choose Your Archipelago Player YAML")
                            .add_filter("Archipelago YAML", &["yaml", "yml"])
                            .pick_file()
                        {
                            self.upload_yaml_file(ctx, file);
                        }
                    }
                });
            });
        });
    }

    fn ui_host(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let idle = self.busy_label.is_none();
        let is_hosting = self.running_host.is_some();

        // Card 1: Start / Live Room Code Banner
        card_frame().show(ui, |ui| {
            let live_info = self
                .running_host
                .as_ref()
                .map(|rh| (rh.room_code.clone(), rh.pack_name.clone()));
            if let Some((code, live_name)) = live_info {
                let mut stop_clicked = false;
                ui.horizontal(|ui| {
                    badge(ui, "HOST LIVE", Color32::from_rgb(40, 145, 88));
                    ui.label(RichText::new(&live_name).strong().size(16.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new("Stop Hosting")
                                    .fill(Color32::from_rgb(130, 46, 52)),
                            )
                            .clicked()
                        {
                            stop_clicked = true;
                        }
                    });
                });
                if stop_clicked {
                    self.stop_host();
                    return;
                }
                ui.add_space(6.0);
                egui::Frame::NONE
                    .fill(Color32::from_rgb(20, 23, 30))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Room Code:").weak());
                            ui.label(
                                RichText::new(&code)
                                    .monospace()
                                    .size(12.5)
                                    .color(Color32::from_rgb(130, 195, 255)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let lbl = if self.is_copied("room_code") {
                                        "Copied ✓"
                                    } else {
                                        "Copy Code for Friends"
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(RichText::new(lbl).strong())
                                                .fill(Color32::from_rgb(56, 102, 196)),
                                        )
                                        .clicked()
                                    {
                                        self.copy_with_feedback(ctx, "room_code", &code);
                                    }
                                },
                            );
                        });
                    });
            } else {
                ui.label(RichText::new("1. Start Your Host Room").strong().size(16.0));
                ui.label(
                    RichText::new(
                        "Zero port-forwarding: friends paste one Room Code to auto-sync .apworlds and connect straight to your MultiServer over iroh.",
                    )
                    .weak()
                    .size(12.5),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Room Name:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.pack_name_str).desired_width(260.0),
                    );
                    ui.checkbox(&mut self.use_tunnel, "Auto-tunnel (no port forwarding)");
                });
                egui::CollapsingHeader::new("Advanced (Session Folder, Direct IP, Port & Password)")
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::Grid::new("host_adv")
                            .num_columns(2)
                            .spacing([10.0, 6.0])
                            .show(ui, |ui| {
                                ui.label("Direct Address (if tunnel off):");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.server_addr_str)
                                        .desired_width(280.0)
                                        .hint_text("your-ip-or-domain:38281"),
                                );
                                ui.end_row();
                                ui.label("Session Folder:");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.session_dir_str)
                                            .desired_width(300.0),
                                    );
                                    if ui.button("Browse...").clicked() {
                                        if let Some(d) = rfd::FileDialog::new().pick_folder() {
                                            self.session_dir_str =
                                                d.to_string_lossy().into_owned();
                                            self.refresh_host_roster();
                                        }
                                    }
                                });
                                ui.end_row();
                                ui.label("Port / Password:");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.server_port_str)
                                            .desired_width(70.0),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.server_pw_str)
                                            .desired_width(150.0)
                                            .hint_text("optional password"),
                                    );
                                    ui.checkbox(&mut self.no_server, "Sync only (no MultiServer)");
                                });
                                ui.end_row();
                            });
                    });
                ui.add_space(6.0);
                if ui
                    .add_enabled(
                        idle,
                        primary_btn("Start Hosting", Color32::from_rgb(40, 140, 88)),
                    )
                    .clicked()
                {
                    self.start_host(ctx);
                }
            }
        });

        ui.add_space(10.0);

        // Card 2: Visual Player Roster + Cog-Swap Controls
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

        let mut joining_n = 0usize;
        let mut swapping_n = 0usize;
        let mut leaving_n = 0usize;
        for (k, s) in &staged_map {
            match active_map.get(k) {
                None if has_seed => joining_n += 1,
                Some(a) if a.game != s.game => swapping_n += 1,
                _ => {}
            }
        }
        for k in active_map.keys() {
            if !staged_map.contains_key(k) {
                leaving_n += 1;
            }
        }

        let mut to_remove: Option<String> = None;
        let mut to_restore: Option<String> = None;

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("2. Players ({})", self.staged_yamls.len()))
                        .strong()
                        .size(16.0),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("+ Add .yaml...").clicked() {
                        if let Some(files) = rfd::FileDialog::new()
                            .set_title("Add Player YAML File(s)")
                            .add_filter("Archipelago YAML", &["yaml", "yml"])
                            .pick_files()
                        {
                            self.add_host_yamls(files);
                        }
                    }
                    if ui.button("Refresh").clicked() {
                        self.refresh_host_roster();
                    }
                });
            });
            ui.label(
                RichText::new(
                    "Drag & drop .yaml files here, or have friends send theirs from the Play tab. Remove or add players, then hit Cog-Swap.",
                )
                .weak()
                .size(12.0),
            );
            ui.add_space(6.0);

            if self.staged_yamls.is_empty() && active_map.is_empty() {
                ui.label(RichText::new("No players yet — drag .yaml files onto this window or click '+ Add .yaml...'").weak().italics());
            } else {
                // Show all staged players with status badges
                for s in &self.staged_yamls {
                    let key = fold(&s.name);
                    ui.horizontal(|ui| {
                        match active_map.get(&key) {
                            None if has_seed => {
                                badge(ui, "JOINING", Color32::from_rgb(38, 145, 92));
                            }
                            Some(a) if a.game != s.game => {
                                badge(ui, "SWAPPING", Color32::from_rgb(195, 130, 30));
                            }
                            Some(_) => {
                                badge(ui, "ACTIVE", Color32::from_rgb(56, 102, 196));
                            }
                            None => {
                                badge(ui, "READY", Color32::from_rgb(80, 88, 108));
                            }
                        }
                        ui.label(RichText::new(&s.name).strong());
                        ui.weak("—");
                        if let Some(a) = active_map.get(&key) {
                            if a.game != s.game {
                                ui.label(format!("{} -> {}", a.game, s.game));
                            } else {
                                ui.label(&s.game);
                            }
                        } else {
                            ui.label(&s.game);
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Remove").clicked() {
                                to_remove = Some(s.name.clone());
                            }
                            if let Some(a) = active_map.get(&key) {
                                if a.game == s.game && a.checks_total > 0 {
                                    ui.add(
                                        egui::ProgressBar::new(
                                            a.checks_done as f32 / a.checks_total as f32,
                                        )
                                        .desired_width(110.0)
                                        .text(format!("{}/{}", a.checks_done, a.checks_total)),
                                    );
                                }
                            }
                        });
                    });
                }

                // Show active players removed from Players/ (about to depart on Cog-Swap) with 1-click Undo!
                for (k, a) in &active_map {
                    if !staged_map.contains_key(k) {
                        ui.horizontal(|ui| {
                            badge(ui, "LEAVING", Color32::from_rgb(175, 55, 62));
                            ui.label(RichText::new(&a.name).strikethrough());
                            ui.weak("—");
                            ui.label(RichText::new(&a.game).weak());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let can_undo = self
                                        .removed_yamls
                                        .iter()
                                        .any(|r| fold(&r.name) == *k);
                                    if can_undo && ui.small_button("Undo").clicked() {
                                        to_restore = Some(a.name.clone());
                                    }
                                },
                            );
                        });
                    }
                }
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if !has_seed {
                    if ui
                        .add_enabled(
                            idle && !self.staged_yamls.is_empty(),
                            primary_btn(
                                "Generate World & Play",
                                Color32::from_rgb(40, 140, 88),
                            ),
                        )
                        .clicked()
                    {
                        self.run_host_generate_async(ctx);
                    }
                } else {
                    let changes = joining_n + swapping_n + leaving_n;
                    let swap_lbl = if changes > 0 {
                        format!("Cog-Swap ({changes} pending change{})", if changes == 1 { "" } else { "s" })
                    } else {
                        "Cog-Swap (Rebalance)".into()
                    };
                    if ui
                        .add_enabled(
                            idle && !self.staged_yamls.is_empty(),
                            primary_btn(&swap_lbl, Color32::from_rgb(205, 118, 30)),
                        )
                        .clicked()
                    {
                        self.run_host_cog_swap_async(ctx, false);
                    }
                    if ui
                        .add_enabled(
                            idle && !self.staged_yamls.is_empty(),
                            egui::Button::new("Preview (Dry-Run)").min_size(Vec2::new(0.0, 36.0)),
                        )
                        .clicked()
                    {
                        self.run_host_cog_swap_async(ctx, true);
                    }
                    if is_hosting
                        && ui
                            .add_enabled(
                                idle,
                                egui::Button::new("Resync .apworlds")
                                    .min_size(Vec2::new(0.0, 36.0)),
                            )
                            .on_hover_text(
                                "Rescan your custom_worlds/ folder and push updates to friends.",
                            )
                            .clicked()
                    {
                        if let (Ok(ap_env), Some(rh)) =
                            (self.resolved_ap_env(), self.running_host.as_ref())
                        {
                            let eng = self.resolved_engine(&ap_env).ok();
                            match rh.session.build_published(
                                &ap_env,
                                eng.as_ref(),
                                &rh.pack_name,
                                &rh.server_address,
                                rh.password.is_some(),
                                rh.tunnel_enabled,
                                true,
                            ) {
                                Ok(p) => {
                                    let _ = rh.peer_server.state.update(p);
                                    self.set_ok("Refreshed .apworlds & patches for friends.");
                                }
                                Err(e) => self.set_err(e.message),
                            }
                        }
                    }
                }
            });
        });

        if let Some(name) = to_remove {
            if let Ok(sess) = HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
                match sess.remove_player(&name) {
                    Ok(_) => self.set_ok(format!(
                        "Marked {name} as leaving — click Cog-Swap to rebalance (or Undo)."
                    )),
                    Err(e) => self.set_err(e.message),
                }
            }
            self.refresh_host_roster();
        }
        if let Some(name) = to_restore {
            if let Ok(sess) = HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
                match sess.restore_player(&name) {
                    Ok(_) => self.set_ok(format!("Restored {name} to roster.")),
                    Err(e) => self.set_err(e.message),
                }
            }
            self.refresh_host_roster();
        }

        // Collapsible MultiServer Console
        if let Some(rh) = self.running_host.as_ref() {
            if let Some(log_arc) = &rh.server_logs {
                ui.add_space(10.0);
                egui::CollapsingHeader::new("Archipelago MultiServer Console")
                    .default_open(false)
                    .show(ui, |ui| {
                        card_frame().show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("ms_console")
                                .max_height(140.0)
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
                                        .desired_width(ui.available_width() - 70.0)
                                        .hint_text("/players, /send, /hint..."),
                                );
                                let enter = resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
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
                        });
                    });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn x11_preferred_when_display_present() {
        assert!(super::prefers_x11(true, true));
        assert!(super::prefers_x11(true, false));
        assert!(!super::prefers_x11(false, true));
    }
}
