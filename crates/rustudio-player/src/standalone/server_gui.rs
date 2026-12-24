//! The hub's window: the setup steps on first run, then a dashboard.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use egui::{Color32, RichText};
use rustudio_standalone::auth;
use rustudio_standalone::hub::HubSettings;

use super::server::{self, Hub, SIGNALLED};
use super::setup::{self, Added, GameInfo};

const BACKGROUND: Color32 = Color32::from_rgb(20, 22, 27);
const CARD: Color32 = Color32::from_rgb(29, 32, 39);
const FIELD: Color32 = Color32::from_rgb(14, 15, 19);
const LINE: Color32 = Color32::from_rgb(52, 57, 68);
const TEXT: Color32 = Color32::from_rgb(222, 225, 232);
const DIM: Color32 = Color32::from_rgb(146, 153, 168);
const ACCENT: Color32 = Color32::from_rgb(77, 124, 230);
const GOOD: Color32 = Color32::from_rgb(94, 196, 126);
const WARN: Color32 = Color32::from_rgb(229, 178, 82);
const BAD: Color32 = Color32::from_rgb(232, 111, 111);

fn theme(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        use egui::{FontId, TextStyle};
        style.text_styles.insert(TextStyle::Heading, FontId::proportional(22.0));
        style.text_styles.insert(TextStyle::Body, FontId::proportional(14.5));
        style.text_styles.insert(TextStyle::Button, FontId::proportional(14.5));
        style.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
        style.text_styles.insert(TextStyle::Monospace, FontId::monospace(12.5));
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 28.0;
        // Takes its own room, so it does not cover the cards.
        style.spacing.scroll = egui::style::ScrollStyle::solid();
        let v = &mut style.visuals;
        v.panel_fill = BACKGROUND;
        v.window_fill = CARD;
        v.extreme_bg_color = FIELD;
        v.override_text_color = Some(TEXT);
        v.selection.bg_fill = ACCENT;
        v.hyperlink_color = ACCENT;
        v.widgets.noninteractive.bg_stroke.color = LINE;
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(45, 50, 61);
        v.widgets.inactive.bg_fill = Color32::from_rgb(45, 50, 61);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(59, 66, 80);
        v.widgets.active.weak_bg_fill = ACCENT;
    });
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(CARD)
        .corner_radius(8)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).strong().size(15.0));
}

fn note(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.add(egui::Label::new(RichText::new(text).color(DIM)).wrap());
}

fn primary(ui: &mut egui::Ui, text: &str) -> bool {
    let text = RichText::new(text).color(Color32::WHITE);
    ui.add(egui::Button::new(text).fill(ACCENT)).clicked()
}

fn field(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str, secret: bool) {
    ui.label(label);
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .password(secret)
            .margin(egui::vec2(8.0, 6.0))
            .desired_width(360.0),
    );
}

/// An address with its copy button.
fn address(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        let size = egui::vec2(140.0, 28.0);
        ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_size(size);
            ui.label(RichText::new(label).color(DIM));
        });
        ui.label(RichText::new(value).monospace().size(17.0));
        if ui.button("Copy").clicked() {
            ui.ctx().copy_text(value.to_string());
        }
    });
}

fn uptime(seconds: u64) -> String {
    let (d, h, m) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    match (d, h) {
        (0, 0) => format!("{m} min {} s", seconds % 60),
        (0, _) => format!("{h} h {m} min"),
        _ => format!("{d} d {h} h"),
    }
}

/// Game files, read on another thread since each holds a whole place.
struct Library {
    known: HashMap<PathBuf, (SystemTime, Option<Result<Row, String>>)>,
    send: mpsc::Sender<(PathBuf, Result<GameInfo, String>)>,
    read: mpsc::Receiver<(PathBuf, Result<GameInfo, String>)>,
}

struct Row {
    name: String,
    place_id: u64,
    icon: Option<egui::TextureHandle>,
}

impl Library {
    fn new() -> Self {
        let (send, read) = mpsc::channel();
        Self { known: HashMap::new(), send, read }
    }

    /// The files in `dir`, reading new and changed ones.
    fn scan(&mut self, ctx: &egui::Context, dir: &Path) -> Vec<PathBuf> {
        while let Ok((path, info)) = self.read.try_recv() {
            let row = info.map(|g| {
                let icon = g.icon.map(|i| {
                    let size = [i.width() as usize, i.height() as usize];
                    let picture = egui::ColorImage::from_rgba_unmultiplied(size, &i);
                    ctx.load_texture(path.to_string_lossy(), picture, Default::default())
                });
                Row { name: g.name, place_id: g.place_id, icon }
            });
            if let Some(known) = self.known.get_mut(&path) {
                known.1 = Some(row);
            }
        }
        let files = server::game_files(dir);
        for (path, (stamp, _)) in &files {
            if self.known.get(path).is_none_or(|k| k.0 != *stamp) {
                self.known.insert(path.clone(), (*stamp, None));
                let (send, path, ctx) = (self.send.clone(), path.clone(), ctx.clone());
                std::thread::spawn(move || {
                    let info = setup::info(&path);
                    let _ = send.send((path, info));
                    ctx.request_repaint();
                });
            }
        }
        files.into_iter().map(|f| f.0).collect()
    }
}

struct Wizard {
    step: usize,
    draft: HubSettings,
    port: String,
    public_host: String,
    key: String,
    /// The key test under way, and its result.
    testing: Option<mpsc::Receiver<Result<(), String>>>,
    tested: Option<Result<(), String>>,
    error: String,
}

impl Wizard {
    fn new(settings: &HubSettings) -> Self {
        Self {
            step: 0,
            draft: settings.clone(),
            port: settings.port.to_string(),
            public_host: settings.public_host.clone().unwrap_or_default(),
            key: String::new(),
            testing: None,
            tested: None,
            error: String::new(),
        }
    }

    /// Checks and keeps what this step holds.
    fn leave_step(&mut self, data: &Path) -> Result<(), String> {
        match self.step {
            0 => {
                self.draft.port = self.port.trim().parse().map_err(|_| "The port is a number.")?;
                self.draft.validate()
            }
            1 if !self.key.trim().is_empty() => {
                auth::save_api_key(data, &self.key)?;
                self.key.clear();
                Ok(())
            }
            3 => {
                let host = self.public_host.trim();
                self.draft.public_host = Some(host.to_string()).filter(|h| !h.is_empty());
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

struct App {
    data: PathBuf,
    settings: HubSettings,
    wizard: Option<Wizard>,
    hub: Option<Hub>,
    since: Instant,
    /// The owner pressed Stop, so nothing starts the hub by itself.
    stopped: bool,
    /// Start again once the running hub has stopped.
    restart: bool,
    /// When to try a failed start again, and how many have failed.
    retry: Option<Instant>,
    failures: u32,
    error: String,
    message: String,
    library: Library,
    files: Vec<PathBuf>,
    listed: Instant,
    /// A game whose Remove button was pressed once.
    removing: Option<PathBuf>,
    /// A file that would replace a game, and the question to ask.
    replacing: Option<(PathBuf, String)>,
    asking_to_close: bool,
    quitting: bool,
}

impl App {
    fn new(data: PathBuf, settings: HubSettings) -> Self {
        let wizard = (!settings.setup_done).then(|| Wizard::new(&settings));
        Self {
            data,
            settings,
            wizard,
            hub: None,
            since: Instant::now(),
            stopped: false,
            restart: false,
            retry: None,
            failures: 0,
            error: String::new(),
            message: String::new(),
            library: Library::new(),
            files: Vec::new(),
            listed: Instant::now() - Duration::from_secs(10),
            removing: None,
            replacing: None,
            asking_to_close: false,
            quitting: false,
        }
    }

    fn games_dir(&self) -> PathBuf {
        let settings = self.wizard.as_ref().map_or(&self.settings, |w| &w.draft);
        server::games_dir(&self.data, settings)
    }

    fn start(&mut self) {
        self.stopped = false;
        self.retry = None;
        match Hub::start(&self.data, self.settings.clone()) {
            Ok(hub) => {
                self.hub = Some(hub);
                self.since = Instant::now();
                self.failures = 0;
                self.error.clear();
            }
            Err(e) => {
                // A port still held by something else frees up by itself.
                self.failures += 1;
                let wait = (1u64 << self.failures.min(6)).min(60);
                self.retry = Some(Instant::now() + Duration::from_secs(wait));
                self.error = e;
            }
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.restart = false;
        self.retry = None;
        if let Some(hub) = &self.hub {
            hub.stop();
        }
    }

    fn add(&mut self, path: &Path, replace: bool) {
        self.replacing = None;
        match setup::add(path, &self.games_dir(), replace) {
            Ok(Added::Done(message)) => self.message = message,
            Ok(Added::Taken(question)) => {
                self.message.clear();
                self.replacing = Some((path.to_path_buf(), question));
            }
            Err(e) => self.message = e,
        }
        self.listed = Instant::now() - Duration::from_secs(10);
    }

    fn pick_games(&mut self) {
        let picked = rfd::FileDialog::new().add_filter("rustudio game", &["rsgame"]).pick_files();
        for path in picked.unwrap_or_default() {
            self.add(&path, false);
            // One question at a time.
            if self.replacing.is_some() {
                break;
            }
        }
    }

    /// The game list with its add and remove controls.
    fn games(&mut self, ui: &mut egui::Ui, heading: &str) {
        let status = self.hub.as_ref().map(|h| (h.games(), h.instances()));
        ui.horizontal(|ui| {
            title(ui, heading);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Add games").clicked() {
                    self.pick_games();
                }
            });
        });
        if let Some((path, question)) = self.replacing.clone() {
            ui.label(RichText::new(question).color(WARN));
            ui.horizontal(|ui| {
                if ui.button("Replace it").clicked() {
                    self.add(&path, true);
                }
                if ui.button("Cancel").clicked() {
                    self.replacing = None;
                }
            });
        }
        if !self.message.is_empty() {
            note(ui, self.message.clone());
        }
        if self.files.is_empty() {
            note(ui, "No games yet. Add .rsgame files here, or drop them on the window.");
        }
        for path in self.files.clone() {
            ui.separator();
            let row = self.library.known.get(&path).and_then(|k| k.1.as_ref());
            let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string();
            let live = status.as_ref().and_then(|(games, servers)| {
                let game = games.iter().find(|g| g.file.file_name() == path.file_name())?;
                let running: Vec<_> = servers.iter().filter(|s| s.game == game.id).collect();
                Some((game.players, running.len(), running.iter().filter(|s| !s.ready).count()))
            });
            let mut remove = false;
            ui.horizontal(|ui| {
                let (name, detail) = match row {
                    Some(Ok(r)) => (r.name.clone(), format!("Place {}", r.place_id)),
                    Some(Err(e)) => (file.clone(), e.clone()),
                    None => (file.clone(), "Reading...".into()),
                };
                match row {
                    Some(Ok(Row { icon: Some(icon), .. })) => {
                        ui.add(egui::Image::new(icon).fit_to_exact_size(egui::vec2(40.0, 40.0)).corner_radius(6));
                    }
                    _ => {
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
                        ui.painter().rect_filled(rect, 6.0, FIELD);
                        let letter: String = name.chars().take(1).flat_map(char::to_uppercase).collect();
                        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, letter, egui::FontId::proportional(18.0), DIM);
                    }
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(name).strong());
                    ui.label(RichText::new(detail).small().color(DIM));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let sure = self.removing.as_ref() == Some(&path);
                    remove = ui.button(if sure { "Delete the file?" } else { "Remove" }).clicked();
                    if let Some((players, servers, starting)) = live {
                        let starting = if starting > 0 { ", starting" } else { "" };
                        let text = format!("{players} playing, {servers} server(s){starting}");
                        ui.label(RichText::new(text).color(if players > 0 { GOOD } else { DIM }));
                    }
                });
            });
            if remove {
                if self.removing.as_ref() == Some(&path) {
                    self.message = match std::fs::remove_file(&path) {
                        Ok(()) => format!("Removed {file}. Its saved data is kept."),
                        Err(e) => e.to_string(),
                    };
                    self.removing = None;
                    self.listed = Instant::now() - Duration::from_secs(10);
                } else {
                    self.removing = Some(path.clone());
                }
            }
        }
    }

    fn dashboard(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("status").frame(egui::Frame::new().fill(CARD).inner_margin(14)).show(ui, |ui| {
            ui.horizontal(|ui| {
                let stopping = self.hub.is_some() && (self.stopped || self.restart);
                let (color, state) = match &self.hub {
                    Some(_) if stopping => (WARN, "Stopping, game servers are saving".to_string()),
                    Some(_) => (GOOD, format!("Running for {}", uptime(self.since.elapsed().as_secs()))),
                    None if self.retry.is_some() => (BAD, "Not running, trying again soon".to_string()),
                    None => (DIM, "Stopped".to_string()),
                };
                let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 6.0, color);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.heading(&self.settings.name);
                    ui.label(RichText::new(state).color(DIM));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Settings").clicked() {
                        self.wizard = Some(Wizard::new(&self.settings));
                        self.message.clear();
                    }
                    if self.hub.is_some() {
                        if ui.add_enabled(!stopping, egui::Button::new("Stop hub")).clicked() {
                            self.stop();
                        }
                    } else if primary(ui, "Start hub") {
                        self.start();
                    }
                });
            });
        });
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BACKGROUND).inner_margin(14)).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                if !self.error.is_empty() {
                    card(ui, |ui| ui.label(RichText::new(&self.error).color(BAD)));
                }
                if auth::load_api_key(&self.data).is_none() {
                    card(ui, |ui| {
                        ui.label(RichText::new("No Roblox API key, so players cannot sign in. Add one in Settings.").color(WARN));
                    });
                }
                if let Some(hub) = &self.hub {
                    let router = hub.router();
                    card(ui, |ui| {
                        title(ui, "Players type this in the game client");
                        let local = if cfg!(feature = "insecure-test-auth") {
                            "127.0.0.1".into()
                        } else {
                            server::local_ip()
                        };
                        address(ui, "Same network", &format!("{local}:{}", self.settings.port));
                        let public = self.settings.public_host.clone();
                        match public.or_else(|| router.external.map(|ip| ip.to_string())) {
                            Some(host) => address(ui, "Over the internet", &format!("{host}:{}", self.settings.port)),
                            None => note(ui, "For players elsewhere, set a public address in Settings."),
                        }
                        match &router.status {
                            Some(status) => note(ui, status.clone()),
                            None => note(ui, format!("Router ports: {}.", setup::ports_text(&self.settings))),
                        }
                    });
                }
                card(ui, |ui| self.games(ui, "Games"));
                card(ui, |ui| {
                    title(ui, "Recent activity");
                    egui::Frame::new().fill(FIELD).corner_radius(6).inner_margin(8).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical().id_salt("log").max_height(130.0).stick_to_bottom(true).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for line in server::recent_log(100) {
                                ui.add(egui::Label::new(RichText::new(line).monospace().color(DIM)).wrap());
                            }
                        });
                    });
                    note(ui, format!("Full log: {}", self.data.join("hub.log").display()));
                });
            });
        });
    }

    fn step(&mut self, ui: &mut egui::Ui, wizard: &mut Wizard) {
        match wizard.step {
            0 => card(ui, |ui| {
                field(ui, "Hub name, shown to players", &mut wizard.draft.name, "My hub", false);
                field(ui, "Port (TCP and UDP)", &mut wizard.port, "53640", false);
                note(ui, "Keep 53640 unless something else on this machine uses it.");
            }),
            1 => card(ui, |ui| {
                note(ui, "Players prove who they are with a code on their Roblox profile. The hub needs your Open Cloud API key to read it.");
                for (n, line) in setup::KEY_STEPS.iter().enumerate() {
                    ui.label(format!("{}. {line}", n + 1));
                }
                if ui.button("Open the API keys page").clicked() {
                    if let Err(e) = auth::open_browser(auth::API_KEY_PAGE) {
                        wizard.error = e;
                    }
                }
                ui.add_space(4.0);
                let saved = auth::load_api_key(&self.data).is_some();
                let hint = if saved { "a key is saved, paste to replace it" } else { "paste the key" };
                field(ui, "API key", &mut wizard.key, hint, true);
                if let Some(result) = wizard.testing.as_ref().and_then(|r| r.try_recv().ok()) {
                    wizard.tested = Some(result);
                    wizard.testing = None;
                }
                ui.horizontal(|ui| {
                    let ready = !wizard.key.trim().is_empty() && wizard.testing.is_none();
                    if ui.add_enabled(ready, egui::Button::new("Test key")).clicked() {
                        let (send, result) = mpsc::channel();
                        let (key, ctx) = (wizard.key.clone(), ui.ctx().clone());
                        std::thread::spawn(move || {
                            let _ = send.send(auth::test_api_key(&key));
                            ctx.request_repaint();
                        });
                        wizard.testing = Some(result);
                        wizard.tested = None;
                    }
                    if wizard.testing.is_some() {
                        ui.spinner();
                    }
                });
                match &wizard.tested {
                    Some(Ok(())) => {
                        ui.label(RichText::new("Roblox accepts the key.").color(GOOD));
                    }
                    Some(Err(e)) => {
                        ui.add(egui::Label::new(RichText::new(e).color(BAD)).wrap());
                    }
                    None => {}
                }
                note(ui, setup::KEY_NOTE);
                if let Some(warning) = setup::env_key_note() {
                    ui.label(RichText::new(warning).color(WARN));
                }
            }),
            2 => card(ui, |ui| self.games(ui, "Games this hub serves")),
            3 => card(ui, |ui| {
                title(ui, "On your network");
                address(ui, "Players type", &format!("{}:{}", server::local_ip(), wizard.draft.port));
                ui.separator();
                title(ui, "Over the internet");
                note(ui, format!("Forward {} on your router to this machine.", setup::ports_text(&wizard.draft)));
                field(ui, "Public host name or address (optional)", &mut wizard.public_host, "play.example.com", false);
                ui.checkbox(&mut wizard.draft.upnp, "Ask the router to forward the ports (UPnP)");
                note(ui, "This opens the ports to the internet while the hub runs. Off by default, and some routers do not allow it.");
            }),
            4 => card(ui, |ui| {
                title(ui, "Restart after a crash: on");
                note(ui, "A second small process watches the hub and starts it again if it crashes or stops responding.");
                ui.separator();
                let supported = setup::autostart::SUPPORTED;
                ui.add_enabled(supported, egui::Checkbox::new(&mut wizard.draft.start_on_sign_in, "Start when I sign in to Windows"));
                if supported {
                    note(ui, "Adds a startup entry for your account. Untick it here later to remove it.");
                } else {
                    note(ui, "To start it with the machine, use a systemd or launchd service.");
                }
                note(ui, "Turn off sleep in the power settings if the hub should be reachable all day.");
            }),
            _ => card(ui, |ui| {
                egui::Grid::new("review").num_columns(2).spacing([24.0, 8.0]).show(ui, |ui| {
                    for (label, value) in setup::review(&self.data, &wizard.draft) {
                        ui.label(RichText::new(label).color(DIM));
                        ui.label(value);
                        ui.end_row();
                    }
                });
                note(ui, "From now on, starting the program serves these settings right away.");
            }),
        }
    }

    fn setup_view(&mut self, ui: &mut egui::Ui, mut wizard: Wizard) {
        let last = setup::STEPS.len() - 1;
        let side = egui::Frame::new().fill(CARD).inner_margin(16);
        egui::Panel::left("steps").frame(side).resizable(false).exact_size(210.0).show(ui, |ui| {
            ui.heading("Hub setup");
            ui.label(RichText::new(format!("Step {} of {}", wizard.step + 1, last + 1)).color(DIM));
            ui.add(egui::ProgressBar::new((wizard.step + 1) as f32 / (last + 1) as f32).desired_height(6.0).fill(ACCENT));
            ui.add_space(8.0);
            for (n, name) in setup::STEPS.iter().enumerate() {
                let color = if n == wizard.step { TEXT } else if n < wizard.step { GOOD } else { DIM };
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
                    let fill = if n == wizard.step { ACCENT } else { FIELD };
                    ui.painter().circle_filled(rect.center(), 11.0, fill);
                    let number = (n + 1).to_string();
                    let font = egui::FontId::proportional(12.0);
                    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, number, font, TEXT);
                    ui.label(RichText::new(*name).color(color));
                });
            }
        });
        let mut done = false;
        let mut cancel = false;
        let bar = egui::Frame::new().fill(BACKGROUND).inner_margin(14);
        egui::Panel::bottom("buttons").frame(bar).show(ui, |ui| {
            if !wizard.error.is_empty() {
                ui.label(RichText::new(&wizard.error).color(BAD));
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(wizard.step > 0, egui::Button::new("Back")).clicked() {
                    wizard.step -= 1;
                    wizard.error.clear();
                }
                if self.settings.setup_done && ui.button("Cancel").clicked() {
                    cancel = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let next = match wizard.step {
                        n if n < last => "Next",
                        _ if self.hub.is_some() => "Save and restart hub",
                        _ => "Save and start hub",
                    };
                    if primary(ui, next) {
                        match wizard.leave_step(&self.data) {
                            Ok(()) if wizard.step < last => {
                                wizard.step += 1;
                                wizard.error.clear();
                            }
                            Ok(()) => done = true,
                            Err(e) => wizard.error = e,
                        }
                    }
                });
            });
        });
        let middle = egui::Frame::new().fill(BACKGROUND).inner_margin(16);
        egui::CentralPanel::default().frame(middle).show(ui, |ui| {
            ui.heading(setup::STEPS[wizard.step]);
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.step(ui, &mut wizard));
        });
        if cancel {
            return;
        }
        if done {
            match setup::finish(&self.data, &mut wizard.draft, false) {
                Ok(warning) => {
                    self.settings = wizard.draft;
                    self.message = warning.clone().unwrap_or_default();
                    self.error = warning.unwrap_or_default();
                    match &self.hub {
                        Some(hub) => {
                            hub.stop();
                            self.restart = true;
                        }
                        None => self.start(),
                    }
                    return;
                }
                Err(e) => wizard.error = e,
            }
        }
        self.wizard = Some(wizard);
    }

    fn close_question(&mut self, ctx: &egui::Context) {
        if !self.asking_to_close {
            return;
        }
        egui::Modal::new("close".into()).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("The hub is running");
            ui.label("Stopping it disconnects everyone playing.");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if primary(ui, "Keep running, minimised") {
                    self.asking_to_close = false;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                if ui.button("Stop and quit").clicked() {
                    self.asking_to_close = false;
                    self.quitting = true;
                    self.stop();
                }
                if ui.button("Cancel").clicked() {
                    self.asking_to_close = false;
                }
            });
        });
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if SIGNALLED.load(Ordering::Relaxed) && !self.quitting {
            self.quitting = true;
            self.stop();
        }
        if self.hub.as_ref().is_some_and(Hub::finished) {
            if let Some(Err(e)) = self.hub.take().map(Hub::wait) {
                self.error = e;
            }
            if std::mem::take(&mut self.restart) {
                self.start();
            }
        }
        if !self.stopped && self.retry.is_some_and(|t| Instant::now() >= t) {
            self.start();
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.hub.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.quitting {
                self.asking_to_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            }
        }
        if self.quitting && self.hub.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.listed.elapsed() > Duration::from_secs(1) {
            self.files = self.library.scan(&ctx, &self.games_dir());
            self.listed = Instant::now();
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        for path in dropped {
            self.add(&path, false);
        }
        match self.wizard.take() {
            Some(wizard) => self.setup_view(ui, wizard),
            None => self.dashboard(ui),
        }
        self.close_question(&ctx);
    }

    fn on_exit(&mut self) {
        if let Some(h) = self.hub.take() {
            h.stop();
            let _ = h.wait();
        }
    }
}

pub(super) fn run(data: PathBuf, settings: HubSettings) -> Result<(), String> {
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default().with_inner_size([860.0, 700.0]).with_min_inner_size([700.0, 520.0]),
        ..Default::default()
    };
    let mut app = App::new(data, settings);
    eframe::run_native(
        "rustudio game hub",
        options,
        Box::new(move |cc| {
            theme(&cc.egui_ctx);
            // Set up once before: serve at once, with no clicks.
            if app.wizard.is_none() {
                app.start();
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string())
}
