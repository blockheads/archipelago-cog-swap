//! Desktop GUI (`eframe`/`egui`) for Archipelago Cog Swap: Player, Host, and Setup tabs.
use archipelago_cog_swap::{
    ap_env::{self, ApEnv},
    config::Settings,
    deploy::{DeployState, Target},
    engine::EngineRunner,
    host::{HostSession, StagedYaml},
    pack::Pack,
    peer::{self, PeerServer, RoomCode, SharedState, YamlInbox},
    server::{ServerConfig, ServerSupervisor},
    store::Store,
    sync, Error, Result,
};
use eframe::egui;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Player,
    Host,
    Setup,
}

enum UiMsg {
    Log(String),
    Progress(String, f32),
    PackLoaded(Pack),
    BusyDone(String),
    Error(String),
}

struct RunningHost {
    session: HostSession,
    room_code: String,
    peer_server: PeerServer,
    supervisor: Option<ServerSupervisor>,
    server_logs: Option<Arc<Mutex<VecDeque<String>>>>,
    pack_name: String,
    server_address: String,
    port: u16,
    password: Option<String>,
}

struct App {
    tab: Tab,
    settings: Settings,

    // Setup editable fields
    ap_root_str: String,
    store_str: String,
    python_str: String,
    engine_str: String,
    slot_str: String,
    speed_str: String,

    // Player tab state
    room_code_input: String,
    yaml_path_input: String,
    loaded_pack: Option<Pack>,
    watching: bool,
    watch_stop: Arc<AtomicBool>,

    // Host tab state
    session_dir_str: String,
    pack_name_str: String,
    server_addr_str: String,
    server_port_str: String,
    server_pw_str: String,
    no_server: bool,
    staged_yamls: Vec<StagedYaml>,
    console_input: String,
    running_host: Option<RunningHost>,

    // Shared UI feedback
    busy: bool,
    progress_text: String,
    progress_frac: f32,
    logs: VecDeque<String>,
    tx: mpsc::Sender<UiMsg>,
    rx: mpsc::Receiver<UiMsg>,
}

pub fn run() -> Result<()> {
    let settings = Settings::load().unwrap_or_default();
    let (tx, rx) = mpsc::channel();

    let log_tx = tx.clone();
    archipelago_cog_swap::set_event_sink(move |line| {
        let _ = log_tx.send(UiMsg::Log(line.to_owned()));
    });
    let prog_tx = tx.clone();
    archipelago_cog_swap::set_progress_sink(move |label, frac| {
        let _ = prog_tx.send(UiMsg::Progress(label.to_owned(), frac));
    });

    let ap_default = settings
        .ap_root
        .clone()
        .or_else(ap_env::auto_detect)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let store_default = settings
        .resolved_store()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let engine_default = settings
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

    let mut app = App {
        tab: Tab::Player,
        room_code_input: settings.last_code.clone().unwrap_or_default(),
        slot_str: settings.slot_name.clone().unwrap_or_default(),
        python_str: settings
            .python
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        speed_str: settings
            .speed_limit
            .map(|v| v.to_string())
            .unwrap_or_default(),
        ap_root_str: ap_default,
        store_str: store_default,
        engine_str: engine_default,
        settings,
        yaml_path_input: String::new(),
        loaded_pack,
        watching: false,
        watch_stop: Arc::new(AtomicBool::new(false)),
        session_dir_str: default_session.to_string_lossy().into_owned(),
        pack_name_str: "Archipelago Session".into(),
        server_addr_str: "127.0.0.1:38281".into(),
        server_port_str: "38281".into(),
        server_pw_str: String::new(),
        no_server: false,
        staged_yamls: vec![],
        console_input: String::new(),
        running_host: None,
        busy: false,
        progress_text: String::new(),
        progress_frac: 0.0,
        logs: VecDeque::with_capacity(200),
        tx,
        rx,
    };
    app.refresh_staged_yamls();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([860.0, 640.0])
            .with_title("Archipelago Cog Swap (acs)"),
        ..Default::default()
    };

    eframe::run_native(
        "Archipelago Cog Swap",
        options,
        Box::new(|_cc| Ok(Box::new(app))),
    )
    .map_err(|e| Error::new("gui_error", e.to_string()))
}

impl App {
    fn push_log(&mut self, msg: impl Into<String>) {
        if self.logs.len() >= 250 {
            self.logs.pop_front();
        }
        self.logs.push_back(msg.into());
    }

    fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                UiMsg::Log(l) => self.push_log(l),
                UiMsg::Progress(t, f) => {
                    self.progress_text = t;
                    self.progress_frac = f;
                }
                UiMsg::PackLoaded(p) => self.loaded_pack = Some(p),
                UiMsg::BusyDone(m) => {
                    self.busy = false;
                    self.progress_text.clear();
                    self.push_log(m);
                }
                UiMsg::Error(e) => {
                    self.busy = false;
                    self.progress_text.clear();
                    self.push_log(format!("ERROR: {e}"));
                }
            }
        }
    }

    fn refresh_staged_yamls(&mut self) {
        if let Ok(sess) = HostSession::open(&PathBuf::from(&self.session_dir_str)) {
            self.staged_yamls = sess.list_staged_yamls().unwrap_or_default();
        }
    }

    fn resolved_ap_env(&self) -> Result<ApEnv> {
        let root = if self.ap_root_str.trim().is_empty() {
            ap_env::auto_detect().ok_or_else(|| {
                Error::new(
                    "setup_required",
                    "Configure your Archipelago folder in the Setup tab first.",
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
        self.settings.speed_limit = self.speed_str.trim().parse::<f64>().ok();
        archipelago_cog_swap::throttle::set(self.settings.speed_limit_bytes());
        match self.settings.save() {
            Ok(()) => self.push_log("Settings saved."),
            Err(e) => self.push_log(format!("ERROR saving settings: {e}")),
        }
    }

    fn start_player_sync(&mut self) {
        let code_str = self.room_code_input.trim().to_owned();
        let code = match RoomCode::parse(&code_str) {
            Ok(c) => c,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let store_path = match self.settings.resolved_store() {
            Ok(p) => p,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        self.settings.last_code = Some(code_str);
        let _ = self.settings.save();
        let slot = (!self.slot_str.trim().is_empty()).then(|| self.slot_str.trim().to_owned());
        let tx = self.tx.clone();
        self.busy = true;
        self.push_log("Connecting to host to sync...");

        std::thread::spawn(move || {
            let res = (|| -> Result<String> {
                let store = Store::open(&store_path)?;
                let sum = sync::join_and_sync(&code, None, &ap_env.root, &store, slot.as_deref())?;
                if let Some(p) = store.pack()? {
                    let _ = tx.send(UiMsg::PackLoaded(p));
                }
                Ok(format!(
                    "Synced '{}' (epoch {}): {} placed, {} unchanged.",
                    sum.pack_name, sum.epoch, sum.deploy.placed, sum.deploy.unchanged
                ))
            })();
            match res {
                Ok(msg) => {
                    let _ = tx.send(UiMsg::BusyDone(msg));
                }
                Err(e) => {
                    let _ = tx.send(UiMsg::Error(e.to_string()));
                }
            }
        });
    }

    fn toggle_watch(&mut self) {
        if self.watching {
            self.watch_stop.store(true, Ordering::Relaxed);
            self.watching = false;
            self.push_log("Stopped auto-sync watcher.");
            return;
        }
        let code = match RoomCode::parse(self.room_code_input.trim()) {
            Ok(c) => c,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let store_path = match self.settings.resolved_store() {
            Ok(p) => p,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let slot = (!self.slot_str.trim().is_empty()).then(|| self.slot_str.trim().to_owned());
        let stop = Arc::new(AtomicBool::new(false));
        self.watch_stop = stop.clone();
        self.watching = true;
        self.push_log("Auto-sync watcher started (polling host every 10s for /cog-swap updates).");

        std::thread::spawn(move || {
            if let Ok(store) = Store::open(&store_path) {
                let _ = sync::watch(
                    &code,
                    None,
                    &ap_env.root,
                    &store,
                    slot.as_deref(),
                    Duration::from_secs(10),
                    &stop,
                );
            }
        });
    }

    fn push_player_yaml(&mut self) {
        let code = match RoomCode::parse(self.room_code_input.trim()) {
            Ok(c) => c,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let path = PathBuf::from(self.yaml_path_input.trim());
        if !path.is_file() {
            self.push_log(format!("ERROR: YAML file not found: {}", path.display()));
            return;
        }
        let tx = self.tx.clone();
        self.busy = true;
        std::thread::spawn(move || match peer::upload_yaml(&code, None, &path, None) {
            Ok(name) => {
                let _ = tx.send(UiMsg::BusyDone(format!(
                    "Uploaded {name} to host (auto-accepted into Players/)."
                )));
            }
            Err(e) => {
                let _ = tx.send(UiMsg::Error(e.to_string()));
            }
        });
    }

    fn disable_pack(&mut self) {
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        match Target::new(ap_env.root).disable() {
            Ok(r) => self.push_log(format!(
                "Disabled pack: removed {} synced files, restored {} original files.",
                r.removed, r.restored
            )),
            Err(e) => self.push_log(format!("ERROR: {e}")),
        }
    }

    fn start_host(&mut self) {
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let session = match HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
            Ok(s) => s,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let engine = self.resolved_engine(&ap_env).ok();
        let port = self.server_port_str.trim().parse::<u16>().unwrap_or(38281);
        let password =
            (!self.server_pw_str.trim().is_empty()).then(|| self.server_pw_str.trim().to_owned());
        let published = match session.build_published(
            &ap_env,
            engine.as_ref(),
            self.pack_name_str.trim(),
            self.server_addr_str.trim(),
            password.is_some(),
            true,
        ) {
            Ok(p) => p,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let key = match session.key() {
            Ok(k) => k,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let token = match session.token() {
            Ok(t) => t,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let tx = self.tx.clone();
        let inbox = YamlInbox {
            players_dir: session.players_dir(),
            token: Some(token.clone()),
            on_received: Some(Arc::new(move |fname, _| {
                let _ = tx.send(UiMsg::Log(format!("Received YAML from friend: {fname}")));
            })),
        };
        let shared = match SharedState::new(published, Some(inbox)) {
            Ok(s) => s,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let peer_server = match PeerServer::start(key, shared, None, None) {
            Ok(p) => p,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let room_code = RoomCode::format(&peer_server.endpoint_id, Some(&token));

        let mut supervisor = None;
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
                    self.push_log(format!("WARNING: MultiServer did not start: {e}"));
                } else {
                    server_logs = Some(sup.logs_handle());
                    supervisor = Some(sup);
                }
            }
        }

        self.push_log(format!("Host started! Room code: {room_code}"));
        self.running_host = Some(RunningHost {
            session,
            room_code,
            peer_server,
            supervisor,
            server_logs,
            pack_name: self.pack_name_str.trim().to_owned(),
            server_address: self.server_addr_str.trim().to_owned(),
            port,
            password,
        });
        self.refresh_staged_yamls();
    }

    fn stop_host(&mut self) {
        if let Some(mut rh) = self.running_host.take() {
            if let Some(mut sup) = rh.supervisor.take() {
                let _ = sup.graceful_stop(Duration::from_secs(5));
            }
            let _ = rh.peer_server.shutdown();
            self.push_log("Host stopped cleanly.");
        }
    }

    fn trigger_host_generate(&mut self) {
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let engine = match self.resolved_engine(&ap_env) {
            Ok(e) => e,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let session = match HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
            Ok(s) => s,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        match session.generate(&ap_env, &engine, None) {
            Ok(res) => {
                self.push_log(format!(
                    "Generated seed {:?} ({} players) -> {}",
                    res.seed_name,
                    res.players.len(),
                    res.multidata
                ));
                if let Some(rh) = self.running_host.as_mut() {
                    if let Ok(pub_new) = rh.session.build_published(
                        &ap_env,
                        Some(&engine),
                        &rh.pack_name,
                        &rh.server_address,
                        rh.password.is_some(),
                        true,
                    ) {
                        let _ = rh.peer_server.state.update(pub_new);
                    }
                }
            }
            Err(e) => self.push_log(format!("ERROR generating seed: {e}")),
        }
    }

    fn trigger_host_cog_swap(&mut self, dry_run: bool) {
        let ap_env = match self.resolved_ap_env() {
            Ok(e) => e,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };
        let engine = match self.resolved_engine(&ap_env) {
            Ok(e) => e,
            Err(e) => {
                self.push_log(format!("ERROR: {e}"));
                return;
            }
        };

        let mut pending_logs: Vec<String> = vec![];
        if let Some(rh) = self.running_host.as_mut() {
            if !dry_run {
                if let Some(sup) = rh.supervisor.as_mut() {
                    let _ = sup.graceful_stop(Duration::from_secs(5));
                }
            }
            let res = rh.session.cog_swap(&ap_env, &engine, dry_run, None);
            match res {
                Ok(report) => {
                    pending_logs.push(format!(
                        "{} (epoch {}): continuing={:?}, swapped={:?}, joining={:?}, departing={:?}, filler_added={}, filler_trimmed={}, overflow_granted={}",
                        if dry_run { "Dry-run /cog-swap" } else { "/cog-swap complete" },
                        report.epoch,
                        report.continuing,
                        report.swapped,
                        report.joining,
                        report.departing,
                        report.filler_added,
                        report.filler_trimmed,
                        report.overflow_granted,
                    ));
                    for w in report.warnings {
                        pending_logs.push(format!("WARNING: {w}"));
                    }
                    if !dry_run {
                        if let Ok(pub_new) = rh.session.build_published(
                            &ap_env,
                            Some(&engine),
                            &rh.pack_name,
                            &rh.server_address,
                            rh.password.is_some(),
                            true,
                        ) {
                            let _ = rh.peer_server.state.update(pub_new);
                        }
                        if let Some(sup) = rh.supervisor.as_mut() {
                            let _ = sup.restart_with(&rh.session.multidata_path());
                        } else if !self.no_server {
                            if let Ok(cmd) = ap_env.require_server_cmd() {
                                let mut sup = ServerSupervisor::new(
                                    ServerConfig {
                                        cmd: cmd.clone(),
                                        multidata: rh.session.multidata_path(),
                                        port: rh.port,
                                        password: rh.password.clone(),
                                        bind_host: None,
                                    },
                                    None,
                                );
                                if sup.start().is_ok() {
                                    rh.server_logs = Some(sup.logs_handle());
                                    rh.supervisor = Some(sup);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    pending_logs.push(format!("ERROR during /cog-swap: {e}"));
                    if !dry_run {
                        if let Some(sup) = rh.supervisor.as_mut() {
                            let _ = sup.start();
                        }
                    }
                }
            }
        } else {
            let session = match HostSession::open(&PathBuf::from(self.session_dir_str.trim())) {
                Ok(s) => s,
                Err(e) => {
                    self.push_log(format!("ERROR: {e}"));
                    return;
                }
            };
            match session.cog_swap(&ap_env, &engine, dry_run, None) {
                Ok(r) => pending_logs.push(format!(
                    "/cog-swap ok (epoch {}): continuing={:?}, joining={:?}, departing={:?}",
                    r.epoch, r.continuing, r.joining, r.departing
                )),
                Err(e) => pending_logs.push(format!("ERROR: {e}")),
            }
        }
        for line in pending_logs {
            self.push_log(line);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages();
        if self.busy || self.watching || self.running_host.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        egui::TopBottomPanel::top("top_tabs").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Archipelago Cog Swap");
                ui.separator();
                ui.selectable_value(&mut self.tab, Tab::Player, "Player");
                ui.selectable_value(&mut self.tab, Tab::Host, "Host");
                ui.selectable_value(&mut self.tab, Tab::Setup, "Setup");
            });
        });

        egui::TopBottomPanel::bottom("log_panel")
            .resizable(true)
            .default_height(150.0)
            .show(ctx, |ui| {
                if !self.progress_text.is_empty() {
                    ui.add(
                        egui::ProgressBar::new(self.progress_frac).text(self.progress_text.clone()),
                    );
                }
                ui.label("Activity Log:");
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &self.logs {
                            ui.monospace(line);
                        }
                    });
            });

        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Player => self.ui_player(ui),
            Tab::Host => self.ui_host(ui),
            Tab::Setup => self.ui_setup(ui),
        });
    }
}

impl App {
    fn ui_player(&mut self, ui: &mut egui::Ui) {
        ui.heading("Sync to Host");
        egui::Grid::new("player_grid")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Room Code:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.room_code_input)
                        .desired_width(480.0)
                        .hint_text("<host_endpoint_id>:<token>"),
                );
                ui.end_row();

                ui.label("Your Slot Name (optional):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.slot_str)
                        .desired_width(240.0)
                        .hint_text("e.g. Alice"),
                );
                ui.end_row();
            });

        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.busy, egui::Button::new("Sync & Enable"))
                .clicked()
            {
                self.start_player_sync();
            }
            let watch_lbl = if self.watching {
                "Stop Auto-Sync Watcher"
            } else {
                "Watch for /cog-swap"
            };
            if ui.button(watch_lbl).clicked() {
                self.toggle_watch();
            }
            if ui.button("Disable & Restore").clicked() {
                self.disable_pack();
            }
        });

        ui.separator();
        ui.heading("Send / Swap Your YAML");
        ui.horizontal(|ui| {
            ui.label("YAML Path:");
            ui.add(
                egui::TextEdit::singleline(&mut self.yaml_path_input)
                    .desired_width(420.0)
                    .hint_text("/path/to/your_slot.yaml"),
            );
            if ui
                .add_enabled(!self.busy, egui::Button::new("Push YAML to Host"))
                .clicked()
            {
                self.push_player_yaml();
            }
        });

        if let Ok(ap_env) = self.resolved_ap_env() {
            let state = Target::new(ap_env.root).state();
            ui.separator();
            match state {
                DeployState::Clean => {
                    ui.label("Deploy State: Clean (original Archipelago files active)");
                }
                DeployState::Interrupted => {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        "Deploy State: Interrupted (click Sync or Disable to recover)",
                    );
                }
                DeployState::Loaded {
                    pack_name, epoch, ..
                } => {
                    ui.colored_label(
                        egui::Color32::GREEN,
                        format!("Deploy State: Active — '{pack_name}' (epoch {epoch})"),
                    );
                }
            }
        }

        if let Some(pack) = &self.loaded_pack {
            ui.separator();
            ui.heading(format!(
                "Session: {} (Epoch {})",
                pack.name, pack.room.epoch
            ));
            ui.horizontal(|ui| {
                ui.label(format!("Archipelago Server: {}", pack.room.server_address));
                if ui.button("Copy Address").clicked() {
                    ui.ctx().copy_text(pack.room.server_address.clone());
                }
            });
            if !pack.room.active_players.is_empty() {
                ui.label("Active Players:");
                egui::Grid::new("roster_tbl").striped(true).show(ui, |ui| {
                    ui.strong("Slot");
                    ui.strong("Player");
                    ui.strong("Game");
                    ui.strong("Checks");
                    ui.end_row();
                    for p in &pack.room.active_players {
                        ui.label(p.slot.to_string());
                        ui.label(&p.name);
                        ui.label(&p.game);
                        ui.label(format!("{}/{}", p.checks_done, p.checks_total));
                        ui.end_row();
                    }
                });
            }
        }
    }

    fn ui_host(&mut self, ui: &mut egui::Ui) {
        ui.heading("Host Session & /cog-swap");
        let is_hosting = self.running_host.is_some();

        egui::Grid::new("host_cfg")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Session Dir:");
                ui.add_enabled(
                    !is_hosting,
                    egui::TextEdit::singleline(&mut self.session_dir_str).desired_width(400.0),
                );
                ui.end_row();

                ui.label("Pack Name:");
                ui.add_enabled(
                    !is_hosting,
                    egui::TextEdit::singleline(&mut self.pack_name_str).desired_width(260.0),
                );
                ui.end_row();

                ui.label("Server Address (shown to friends):");
                ui.add_enabled(
                    !is_hosting,
                    egui::TextEdit::singleline(&mut self.server_addr_str).desired_width(260.0),
                );
                ui.end_row();

                ui.label("MultiServer Port / Password:");
                ui.horizontal(|ui| {
                    ui.add_enabled(
                        !is_hosting,
                        egui::TextEdit::singleline(&mut self.server_port_str).desired_width(70.0),
                    );
                    ui.add_enabled(
                        !is_hosting,
                        egui::TextEdit::singleline(&mut self.server_pw_str)
                            .desired_width(140.0)
                            .hint_text("optional password"),
                    );
                    ui.add_enabled(
                        !is_hosting,
                        egui::Checkbox::new(&mut self.no_server, "Sync only (--no-server)"),
                    );
                });
                ui.end_row();
            });

        ui.horizontal(|ui| {
            if !is_hosting {
                if ui.button("Start Host").clicked() {
                    self.start_host();
                }
            } else if ui.button("Stop Host").clicked() {
                self.stop_host();
            }
            if ui.button("Refresh Roster").clicked() {
                self.refresh_staged_yamls();
            }
            if ui.button("Generate Seed").clicked() {
                self.trigger_host_generate();
            }
            if ui.button("Dry-Run /cog-swap").clicked() {
                self.trigger_host_cog_swap(true);
            }
            if ui.button("Run /cog-swap").clicked() {
                self.trigger_host_cog_swap(false);
            }
        });

        if let Some(rh) = &self.running_host {
            ui.separator();
            ui.horizontal(|ui| {
                ui.strong("Room Code:");
                ui.monospace(&rh.room_code);
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(rh.room_code.clone());
                }
            });
        }

        ui.separator();
        ui.label(format!(
            "Staged Players/*.yaml ({}):",
            self.staged_yamls.len()
        ));
        let mut to_remove: Option<String> = None;
        egui::ScrollArea::vertical()
            .id_salt("staged_scroll")
            .max_height(120.0)
            .show(ui, |ui| {
                for s in &self.staged_yamls {
                    ui.horizontal(|ui| {
                        ui.label(format!("{} — {} ({})", s.name, s.game, s.file));
                        if ui.small_button("Remove").clicked() {
                            to_remove = Some(s.name.clone());
                        }
                    });
                }
            });
        if let Some(name) = to_remove {
            if let Ok(sess) = HostSession::open(&PathBuf::from(&self.session_dir_str)) {
                match sess.remove_player(&name) {
                    Ok(r) => self.push_log(format!("Removed from Players/: {r:?}")),
                    Err(e) => self.push_log(format!("ERROR: {e}")),
                }
            }
            self.refresh_staged_yamls();
        }

        if let Some(rh) = self.running_host.as_mut() {
            if let Some(log_arc) = &rh.server_logs {
                ui.separator();
                ui.label("MultiServer Console:");
                egui::ScrollArea::vertical()
                    .id_salt("ms_console")
                    .max_height(120.0)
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
                            .desired_width(440.0)
                            .hint_text("Type MultiServer command (/players, /send, /hint...)"),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (enter || ui.button("Send").clicked())
                        && !self.console_input.trim().is_empty()
                    {
                        let cmd = self.console_input.trim().to_owned();
                        self.console_input.clear();
                        if let Some(sup) = rh.supervisor.as_mut() {
                            let _ = sup.send_command(&cmd);
                        }
                    }
                });
            }
        }
    }

    fn ui_setup(&mut self, ui: &mut egui::Ui) {
        ui.heading("Environment Setup");
        egui::Grid::new("setup_grid")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Archipelago / MWGG Root:");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.ap_root_str).desired_width(380.0));
                    if ui.button("Auto-detect").clicked() {
                        if let Some(p) = ap_env::auto_detect() {
                            self.ap_root_str = p.to_string_lossy().into_owned();
                        } else {
                            self.push_log("Could not auto-detect an Archipelago folder.");
                        }
                    }
                });
                ui.end_row();

                ui.label("Object Cache Store:");
                ui.add(egui::TextEdit::singleline(&mut self.store_str).desired_width(380.0));
                ui.end_row();

                ui.label("Python Interpreter (Host only):");
                ui.add(
                    egui::TextEdit::singleline(&mut self.python_str)
                        .desired_width(380.0)
                        .hint_text("auto-detected from AP venv / PATH"),
                );
                ui.end_row();

                ui.label("Engine Directory (Host only):");
                ui.add(egui::TextEdit::singleline(&mut self.engine_str).desired_width(380.0));
                ui.end_row();

                ui.label("Speed Limit (MB/s, 0 = none):");
                ui.add(egui::TextEdit::singleline(&mut self.speed_str).desired_width(100.0));
                ui.end_row();
            });

        if ui.button("Save Settings").clicked() {
            self.save_settings();
        }
    }
}
