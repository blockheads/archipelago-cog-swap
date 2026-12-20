//! The room panel is independent of the local Host tab. Secrets are kept
//! separate from the player code and never appear in the general log.
use archipelago_cog_swap::{
    files,
    managed::{self, Action, Request, Status},
    peer::{self, RoomCode},
    Result,
};
use eframe::egui;
use std::sync::mpsc;

#[derive(Default)]
pub struct Panel {
    room: String,
    password: String,
    status: Option<Status>,
    pending: Option<mpsc::Receiver<Result<Status>>>,
    confirmation: String,
    name: String,
    note: String,
    error: String,
    copied: bool,
}

impl Panel {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    fn request(&mut self, ctx: &egui::Context, room: &RoomCode, action: Action, value: String) {
        let code = room.clone();
        let save = std::mem::take(&mut self.password);
        let req = Request {
            action,
            value,
            revision: self
                .status
                .as_ref()
                .map(|s| s.revision.clone())
                .unwrap_or_default(),
            confirm: std::mem::take(&mut self.confirmation),
        };
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.copied = false;
        self.error.clear();
        self.note.clear();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let key = managed::credential(&code, &save)?;
                let reply = peer::manage(&code, None, &key, &req)?;
                if !save.trim().is_empty() {
                    files::write_atomic(&managed::credential_file(&code)?, save.trim().as_bytes())?;
                }
                Ok(reply)
            })();
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    pub fn render(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, input: &str) {
        let Ok(room) = RoomCode::parse(input) else {
            return;
        };
        let Ok(path) = managed::credential_file(&room) else {
            return;
        };
        if self.room != input {
            *self = Self {
                room: input.to_owned(),
                ..Self::default()
            };
            if path.is_file() {
                self.request(ctx, &room, Action::Status, String::new());
            }
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(mut state)) => {
                    self.note = std::mem::take(&mut state.message);
                    self.status = Some(state);
                    self.pending = None;
                }
                Ok(Err(err)) => {
                    if err.code == "denied" {
                        self.status = None;
                    }
                    if let Some(s) = &mut self.status {
                        s.ready = false;
                    }
                    self.error = err.message;
                    self.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error =
                        "Request interrupted. Refresh the room to verify the result.".into();
                    self.pending = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(150))
                }
            }
        }
        egui::CollapsingHeader::new("Room administration")
            .id_salt((&room.endpoint_id, "control"))
            .default_open(path.is_file())
            .show(ui, |ui| self.controls(ctx, ui, &room, input));
    }

    fn controls(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, room: &RoomCode, input: &str) {
        if self.pending.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Waiting for the server…");
            });
            return;
        }
        if !self.error.is_empty() {
            ui.colored_label(ui.visuals().error_fg_color, &self.error);
        }
        if !self.note.is_empty() {
            ui.label(&self.note);
        }
        let Some(state) = &self.status else {
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.password)
                        .password(true)
                        .hint_text("Administrator code"),
                );
                if ui.button("Connect and remember").clicked() {
                    self.request(ctx, room, Action::Status, String::new());
                }
            });
            return;
        };
        let mut next = None;
        ui.horizontal_wrapped(|ui| {
            ui.strong(if state.owner {
                "Owner"
            } else {
                "Administrator"
            });
            if ui.button("Refresh").clicked() {
                next = Some((Action::Status, String::new()));
            }
            if ui.button("Copy player code").clicked() {
                ctx.copy_text(input.to_owned());
                self.note = "Player code copied.".into();
            }
            if ui.button("Preview swap").clicked() {
                next = Some((Action::Preview, String::new()));
            }
            if state.ready {
                ui.label("Type SWAP to disconnect players and apply");
                ui.add(egui::TextEdit::singleline(&mut self.confirmation).desired_width(70.));
                if ui
                    .add_enabled(self.confirmation == "SWAP", egui::Button::new("Apply swap"))
                    .clicked()
                {
                    next = Some((Action::Swap, String::new()));
                }
            }
        });
        ui.collapsing(format!("Staged players ({})", state.players.len()), |ui| {
            ui.weak("Remove or undo changes the next roster. The current game stays online.");
            for (file, label) in &state.players {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Remove").clicked() {
                        next = Some((Action::Remove, file.clone()));
                    }
                    ui.label(label).on_hover_text(file);
                });
            }
            for file in &state.removed {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Undo removal").clicked() {
                        next = Some((Action::Undo, file.clone()));
                    }
                    ui.weak(file);
                });
            }
        });
        if state.owner {
            ui.horizontal_wrapped(|ui| {
                ui.label("Generator RAM target");
                egui::ComboBox::from_id_salt("memory")
                    .selected_text(managed::memory_label(state.memory))
                    .show_ui(ui, |ui| {
                        for t in managed::TARGETS {
                            if ui
                                .selectable_label(t == state.memory, managed::memory_label(t))
                                .clicked()
                            {
                                next = Some((Action::Memory, t.to_string()));
                            }
                        }
                    });
                ui.weak("Soft target · disk paging enabled");
            });
            ui.weak(
                "Applies to the next preview, swap or new game. Automatic lets Linux manage RAM.",
            );
            if let Some(invite) = &state.invitation {
                if ui
                    .button(if self.copied {
                        "Admin code copied"
                    } else {
                        "Copy new admin code"
                    })
                    .clicked()
                {
                    ctx.copy_text(invite.clone());
                    self.copied = true;
                }
                ui.weak("Copy it before refreshing. Send it privately with the player code.");
            }
            ui.collapsing("Manage administrators", |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.name).hint_text("Friend's name"));
                    if ui
                        .add_enabled(
                            !self.name.trim().is_empty(),
                            egui::Button::new("Create code"),
                        )
                        .clicked()
                    {
                        next = Some((
                            Action::Grant,
                            std::mem::take(&mut self.name).trim().to_owned(),
                        ));
                    }
                });
                for n in &state.admins {
                    ui.horizontal(|ui| {
                        ui.label(n);
                        if ui.button("Revoke").clicked() {
                            next = Some((Action::Revoke, n.clone()));
                        }
                    });
                }
            });
            ui.collapsing(format!("Files awaiting review ({})",state.pending.len()),|ui|{
                    ui.label("APWorlds run Python on the server and on players’ PCs. Check the source and BLAKE3 digest first. Type INSTALL to approve.");
                    ui.add(egui::TextEdit::singleline(&mut self.confirmation).id_salt("install").desired_width(95.));
                    for (name,hash) in &state.pending {
                        ui.horizontal_wrapped(|ui|{
                            ui.label(name);
                            if ui.button("Copy digest").on_hover_text(hash).clicked(){ctx.copy_text(hash.clone());}
                            if ui.add_enabled(self.confirmation=="INSTALL",egui::Button::new("Install")).clicked(){next=Some((Action::Accept,name.clone()));}
                            if ui.button("Reject").clicked(){next=Some((Action::Reject,name.clone()));}
                        });
                    }
                });
            ui.collapsing("Backups and new game",|ui|{
                    if ui.button("Back up now").clicked(){next=Some((Action::Backup,String::new()));}
                    ui.label("New games and restores disconnect everyone and replace the current session. The server makes a backup first.");
                    ui.horizontal_wrapped(|ui|{
                        ui.add(egui::TextEdit::singleline(&mut self.confirmation).id_salt("replace").hint_text("NEW or RESTORE").desired_width(140.));
                        if ui.add_enabled(self.confirmation=="NEW",egui::Button::new("Generate new game")).clicked(){next=Some((Action::Generate,String::new()));}
                    });
                    for id in &state.backups{
                        ui.horizontal(|ui|{
                            if ui.add_enabled(self.confirmation=="RESTORE",egui::Button::new("Restore")).clicked(){next=Some((Action::Restore,id.clone()));}
                            ui.monospace(id);
                        });
                    }
                });
        }
        if let Some((action, value)) = next {
            self.request(ctx, room, action, value);
        }
    }
}

use archipelago_cog_swap::{
    config::Settings,
    desktop::{self, Action as RoomAction, Review},
};

/// Dedicated never loads a legacy administrator credential. Only reviewed
/// digests are trusted locally, even after another member publishes a game.
#[derive(Default)]
pub struct DesktopPanel {
    code: Option<RoomCode>,
    review: Option<Review>,
    task: Option<mpsc::Receiver<Result<Review>>>,
    confirmation: String,
    error: String,
    refresh: bool,
}

impl DesktopPanel {
    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    pub fn connected(&self) -> bool {
        self.review.is_some()
    }

    pub fn draft(&self) -> bool {
        self.review.as_ref().is_some_and(|r| r.state.version == 0)
    }

    pub fn refresh(&mut self) {
        self.refresh = true;
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        settings: &Settings,
        action: RoomAction,
        value: String,
    ) {
        archipelago_cog_swap::CANCELLED.store(false, std::sync::atomic::Ordering::Relaxed);
        let request = desktop::Request {
            action,
            value,
            revision: self.review.as_ref().map(|r| r.state.revision),
            confirm: std::mem::take(&mut self.confirmation),
            ..Default::default()
        };
        let client = peer::dedicated::Client::new(self.code.as_ref().unwrap(), None);
        let settings = settings.clone();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        self.task = Some(rx);
        self.error.clear();
        self.refresh = false;
        std::thread::spawn(move || {
            let _ = tx.send(desktop::run(&client, &settings, request));
            ctx.request_repaint();
        });
    }

    pub fn render(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        code: &RoomCode,
        settings: &Settings,
        slot: &mut String,
        idle: bool,
    ) -> bool {
        if self.code.as_ref() != Some(code) {
            *self = Self {
                code: Some(code.clone()),
                refresh: true,
                ..Default::default()
            };
        }
        if let Some(rx) = &self.task {
            let outcome = match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Working on the room… Keep ACS open until this finishes.");
                    });
                    ctx.request_repaint_after(std::time::Duration::from_millis(150));
                    return false;
                }
                Err(_) => Err(archipelago_cog_swap::Error::new(
                    "interrupted",
                    "Request interrupted. Check the last job before trying again.",
                )),
            };
            self.task = None;
            match outcome {
                Ok(r) => self.review = Some(r),
                Err(e) => {
                    if let Some(r) = &mut self.review {
                        r.preview = None;
                    }
                    self.error = e.message;
                }
            }
        }
        if self.refresh {
            self.start(ctx, settings, RoomAction::Status, String::new());
            return false;
        }
        ui.separator();
        let mut next = None;
        let mut play = false;
        ui.horizontal_wrapped(|ui| {
            ui.strong("ACS Dedicated");
            if let Some(r) = &self.review {
                ui.weak(format!(
                    "Game {} · revision {}",
                    r.state.version, r.state.revision
                ));
            }
            if ui.button("Refresh").clicked() {
                next = Some((RoomAction::Status, String::new()));
            }
            if ui.button("Check last job").clicked() {
                next = Some((RoomAction::Lookup, String::new()));
            }
        });
        if !self.error.is_empty() {
            ui.colored_label(ui.visuals().error_fg_color, &self.error);
        }
        if let Some(r) = &self.review {
            if let Some(receipt) = &r.receipt {
                if let Some(id) = receipt["backup"].as_str() {
                    ui.label(format!("Saved backup {id}"));
                } else {
                    ui.label(format!(
                        "Job {} · {}",
                        receipt["id"].as_str().unwrap_or_default(),
                        receipt["status"].as_str().unwrap_or_default()
                    ));
                }
            }
            if let Some(msg) = &r.problem {
                ui.colored_label(ui.visuals().error_fg_color, msg);
            } else if r.state.busy {
                ui.label("A job is in progress. Refresh after it finishes.");
            } else {
                let mut can_play = true;
                let mut can_generate = true;
                let untrusted: Vec<_> = r
                    .worlds
                    .iter()
                    .filter(|(_, h)| !r.approved.contains(*h))
                    .collect();
                if !untrusted.is_empty() {
                    ui.group(|ui| {
                        ui.strong("Review custom worlds");
                        ui.label(
                            "APWorlds run Python on this PC. Verify each source and \
                             BLAKE3 digest, then type TRUST for each file.",
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.confirmation)
                                .id_salt("trust")
                                .desired_width(100.),
                        );
                        for (path, hash) in untrusted {
                            can_generate = false;
                            if !path.starts_with("pending/") {
                                can_play = false;
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.label(path);
                                if ui.button("Copy digest").clicked() {
                                    ctx.copy_text(hash.clone());
                                }
                                if ui
                                    .add_enabled(
                                        self.confirmation == "TRUST",
                                        egui::Button::new("Trust on this PC"),
                                    )
                                    .clicked()
                                {
                                    next = Some((RoomAction::Approve, hash.clone()));
                                }
                            });
                            ui.monospace(hash);
                        }
                    });
                }
                if !r.slots.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Playing as");
                        egui::ComboBox::from_id_salt("dedicated_slot")
                            .selected_text(if slot.is_empty() {
                                "Select a player"
                            } else {
                                slot.as_str()
                            })
                            .show_ui(ui, |ui| {
                                for p in &r.slots {
                                    ui.selectable_value(
                                        slot,
                                        p.name.clone(),
                                        format!("{} · {}", p.name, p.game),
                                    );
                                }
                            });
                        if ui
                            .add_enabled(
                                idle && can_play && r.slots.iter().any(|s| s.name == *slot),
                                egui::Button::new("Play"),
                            )
                            .clicked()
                        {
                            play = true;
                        }
                        if r.state.tunnel_enabled {
                            ui.weak("Play opens a local game address.");
                        } else {
                            ui.monospace(&r.state.address);
                            if ui.small_button("Copy address").clicked() {
                                ctx.copy_text(r.state.address.clone());
                            }
                        }
                    });
                }
                let heading = format!(
                    "Next roster · {} players · {} pending",
                    r.roster.len(),
                    r.pending.len(),
                );
                egui::CollapsingHeader::new(heading)
                    .default_open(!r.pending.is_empty() || r.slots.is_empty())
                    .show(ui, |ui| {
                        for (file, (name, game)) in &r.roster {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(format!("{name} · {game}")).on_hover_text(file);
                                if !r.pending.contains_key(&format!("pending/Players/{file}"))
                                    && ui.small_button("Remove").clicked()
                                {
                                    next = Some((RoomAction::Remove, file.clone()));
                                }
                            });
                        }
                        for (path, hash) in &r.pending {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(path.trim_start_matches("pending/"))
                                    .on_hover_text(hash);
                                if ui.small_button("Undo").clicked() {
                                    next = Some((RoomAction::Undo, path.clone()));
                                }
                            });
                        }
                        ui.weak(
                            "Generation or a swap activates the pending roster and \
                         dependencies. Other players can stay offline.",
                        );
                    });
                let prepared = can_generate && !r.roster.is_empty() && idle;
                if r.state.version == 0 {
                    if ui
                        .add_enabled(prepared, egui::Button::new("Generate"))
                        .clicked()
                    {
                        next = Some((RoomAction::Generate, String::new()));
                    }
                } else {
                    if ui
                        .add_enabled(prepared, egui::Button::new("Preview changes"))
                        .clicked()
                    {
                        next = Some((RoomAction::Preview, String::new()));
                    }
                    if let Some(preview) = &r.preview {
                        for (key, label) in [
                            ("joining", "Joining"),
                            ("departing", "Leaving"),
                            ("swapped", "Changing games"),
                            ("continuing", "Continuing"),
                            ("warnings", "Warnings"),
                        ] {
                            if let Some(entries) = preview[key].as_array().filter(|a| !a.is_empty())
                            {
                                let text = entries
                                    .iter()
                                    .filter_map(|v| v.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                ui.label(format!("{label} · {text}"));
                            }
                        }
                        ui.label(format!(
                            "{} open locations. Type SWAP to disconnect players, \
                             back up and recheck final progress.",
                            preview["open_locations"],
                        ));
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.confirmation)
                                    .id_salt("swap")
                                    .desired_width(95.),
                            );
                            if ui
                                .add_enabled(
                                    prepared && self.confirmation == "SWAP",
                                    egui::Button::new("Apply swap"),
                                )
                                .clicked()
                            {
                                next = Some((RoomAction::Swap, String::new()));
                            }
                        });
                    }
                }
            }
            if !r.state.busy {
                ui.collapsing("New game, backups and recovery", |ui| {
                    ui.label("Type NEW or RESTORE to replace the game after an automatic backup.");
                    if r.problem.is_some() {
                        ui.label("RESET recovers the last committed archive.");
                    } else {
                        ui.label("RESET discards all pending edits.");
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.confirmation)
                                .id_salt("replace_room")
                                .desired_width(100.),
                        );
                        if r.state.version > 0 {
                            if ui.button("Back up now").clicked() {
                                next = Some((RoomAction::Backup, String::new()));
                            }
                            if ui
                                .add_enabled(
                                    idle && self.confirmation == "NEW",
                                    egui::Button::new("Generate new game"),
                                )
                                .clicked()
                            {
                                next = Some((RoomAction::Generate, String::new()));
                            }
                        }
                        if ui
                            .add_enabled(
                                self.confirmation == "RESET",
                                egui::Button::new(if r.problem.is_some() {
                                    "Recover archive"
                                } else {
                                    "Discard pending edits"
                                }),
                            )
                            .clicked()
                        {
                            next = Some((RoomAction::Reset, String::new()));
                        }
                    });
                    for id in &r.state.backups {
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    idle && self.confirmation == "RESTORE",
                                    egui::Button::new("Restore game"),
                                )
                                .clicked()
                            {
                                next = Some((RoomAction::Restore, id.clone()));
                            }
                            ui.monospace(id);
                        });
                    }
                });
            }
        }
        if let Some((action, value)) = next {
            self.start(ctx, settings, action, value);
        }
        play
    }
}
