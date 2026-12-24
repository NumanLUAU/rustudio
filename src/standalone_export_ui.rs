//! File > Export Standalone Game…, and `--export-game` on the command line.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};

use rustudio_core::doc::{DocKind, Document};
use rustudio_standalone::export::{export, file_name, ExportOptions, ExportReport, Targets};
use rustudio_standalone::package::AssetMode;

use crate::app::Editor;

enum Message {
    Progress(String),
    Done(Box<Result<ExportReport, String>>),
}

#[derive(Clone, Copy)]
enum Pick {
    Folder,
    GameIcon,
    SoloIcon,
    HubIcon,
    ClientIcon,
}

/// The dialog's text fields, parsed when Export is pressed.
struct Form {
    document: u64,
    targets: Targets,
    game_name: String,
    place_id: String,
    universe_id: String,
    creator_id: u64,
    creator_type: String,
    max_players: String,
    max_servers: String,
    asset_mode: AssetMode,
    pack_content: bool,
    game_icon: String,
    solo_name: String,
    solo_icon: String,
    hub_name: String,
    hub_icon: String,
    client_name: String,
    client_icon: String,
    out_dir: String,
}

#[derive(Default)]
pub struct GameExportState {
    form: Option<Form>,
    job: Option<Receiver<Message>>,
    picking: Option<(Pick, Receiver<Option<PathBuf>>)>,
    progress: String,
    outcome: Option<Result<ExportReport, String>>,
}

/// `Players.MaxPlayers`, when the place saved one.
fn max_players(doc: &Document) -> Option<u32> {
    let root = doc.dom.root_ref();
    let players = doc.find_child(root, "Players")?;
    match doc.dom.get_by_ref(players)?.properties.get(&rbx_dom_weak::ustr("MaxPlayers"))? {
        rbx_dom_weak::types::Variant::Int32(n) => u32::try_from(*n).ok().filter(|n| *n > 0),
        _ => None,
    }
}

fn number<T: std::str::FromStr>(text: &str, what: &str) -> Result<T, String> {
    text.trim().parse().map_err(|_| format!("{what} must be a number"))
}

fn optional_path(text: &str) -> Option<PathBuf> {
    let t = text.trim();
    (!t.is_empty()).then(|| PathBuf::from(t))
}

impl Form {
    fn new(doc: &Document) -> Form {
        let title = doc.title.trim();
        let title = [".rbxl", ".rbxlx"].iter().find_map(|e| title.strip_suffix(e)).unwrap_or(title);
        let cloud = doc.cloud.as_ref();
        let name = cloud
            .map(|c| if c.experience.is_empty() { c.name.as_str() } else { c.experience.as_str() })
            .filter(|n| !n.is_empty())
            .unwrap_or(if title.is_empty() { "Game" } else { title });
        let d = ExportOptions::new(Vec::new(), PathBuf::new(), name);
        Form {
            document: doc.id,
            targets: d.targets,
            game_name: d.game_name,
            place_id: cloud.map_or(0, |c| c.place_id).to_string(),
            universe_id: cloud.map_or(0, |c| c.universe_id).to_string(),
            creator_id: cloud.map_or(0, |c| c.creator_id),
            creator_type: cloud.map_or("User", |c| c.creator_type.as_str()).to_string(),
            max_players: max_players(doc).unwrap_or(d.max_players).to_string(),
            max_servers: d.max_servers.to_string(),
            asset_mode: d.asset_mode,
            pack_content: d.pack_content,
            game_icon: String::new(),
            solo_name: d.solo_name,
            solo_icon: String::new(),
            hub_name: d.hub_name,
            hub_icon: String::new(),
            client_name: d.client_name,
            client_icon: String::new(),
            out_dir: String::new(),
        }
    }

    fn options(&self, place: Vec<u8>) -> Result<ExportOptions, String> {
        let out = optional_path(&self.out_dir).ok_or("choose an output folder")?;
        let mut o = ExportOptions::new(place, out, self.game_name.trim());
        o.targets = self.targets;
        o.place_id = number(&self.place_id, "PlaceId")?;
        o.universe_id = number(&self.universe_id, "UniverseId")?;
        o.creator_id = self.creator_id;
        o.creator_type = self.creator_type.clone();
        o.max_players = number(&self.max_players, "Max players")?;
        o.max_servers = number(&self.max_servers, "Max servers")?;
        o.asset_mode = self.asset_mode;
        o.pack_content = self.pack_content;
        o.game_icon = optional_path(&self.game_icon);
        o.solo_name = self.solo_name.trim().to_string();
        o.solo_icon = optional_path(&self.solo_icon);
        o.hub_name = self.hub_name.trim().to_string();
        o.hub_icon = optional_path(&self.hub_icon);
        o.client_name = self.client_name.trim().to_string();
        o.client_icon = optional_path(&self.client_icon);
        Ok(o)
    }

    /// The rows of the dialog. Returns the Browse button pressed.
    fn show(&mut self, ui: &mut egui::Ui) -> Option<Pick> {
        let mut pick = None;
        ui.label("Build");
        ui.checkbox(&mut self.targets.game_file, "Game file for a hub server (.rsgame)");
        ui.checkbox(&mut self.targets.solo, "Single-player executable (offline)");
        ui.checkbox(&mut self.targets.hub, "Hub server");
        ui.checkbox(&mut self.targets.client, "Player client");
        ui.separator();
        let t = self.targets;
        let game = t.game_file || t.solo;
        egui::Grid::new("game_export_grid").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            let field = |ui: &mut egui::Ui, label: &str, value: &mut String| {
                ui.label(label);
                ui.add(egui::TextEdit::singleline(value).desired_width(280.0));
                ui.end_row();
            };
            let mut file = |ui: &mut egui::Ui, label: &str, value: &mut String, which: Pick| {
                ui.label(label);
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(value).desired_width(204.0));
                    if ui.button("Browse…").clicked() {
                        pick = Some(which);
                    }
                });
                ui.end_row();
            };
            if game {
                field(ui, "Game name", &mut self.game_name);
                field(ui, "PlaceId", &mut self.place_id);
                field(ui, "UniverseId", &mut self.universe_id);
                field(ui, "Players per server", &mut self.max_players);
                file(ui, "Game icon (.png, .ico)", &mut self.game_icon, Pick::GameIcon);
            }
            if t.game_file {
                field(ui, "Max servers", &mut self.max_servers);
                ui.label("Assets in the game file");
                egui::ComboBox::from_id_salt("game_export_assets")
                    .width(280.0)
                    .selected_text(match self.asset_mode {
                        AssetMode::Fetch => "Download from Roblox when needed",
                        AssetMode::Embedded => "Predownload every asset",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.asset_mode, AssetMode::Fetch, "Download from Roblox when needed");
                        ui.selectable_value(&mut self.asset_mode, AssetMode::Embedded, "Predownload every asset");
                    });
                ui.end_row();
            }
            if t.solo {
                field(ui, "Single-player file name", &mut self.solo_name);
                file(ui, "Single-player icon", &mut self.solo_icon, Pick::SoloIcon);
            }
            if t.hub {
                field(ui, "Hub server file name", &mut self.hub_name);
                file(ui, "Hub server icon", &mut self.hub_icon, Pick::HubIcon);
            }
            if t.client {
                field(ui, "Client file name", &mut self.client_name);
                file(ui, "Client icon", &mut self.client_icon, Pick::ClientIcon);
            }
            file(ui, "Output folder", &mut self.out_dir, Pick::Folder);
        });
        if t.solo {
            ui.label("The single-player game always holds every asset.");
        }
        if t.solo || t.client {
            ui.checkbox(&mut self.pack_content, "Pack this Studio's CoreScripts and content, encrypted");
            ui.label(if self.pack_content {
                "You would be handing out Roblox's files, which its terms don't allow."
            } else {
                "Players use their own Roblox Studio folder."
            });
        }
        pick
    }
}

fn start_job(options: ExportOptions, ctx: egui::Context) -> Result<Receiver<Message>, String> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("game-export".into())
        .spawn(move || {
            let send = |m| {
                let _ = tx.send(m);
                ctx.request_repaint();
            };
            let result = export(&options, &|p| send(Message::Progress(p.to_string())));
            send(Message::Done(Box::new(result)));
        })
        .map_err(|e| e.to_string())?;
    Ok(rx)
}

fn report_text(r: &ExportReport) -> String {
    let mut text = String::new();
    for (label, path) in [
        ("Game file", &r.game_file),
        ("Single-player", &r.solo_exe),
        ("Hub server", &r.hub_exe),
        ("Player client", &r.client_exe),
    ] {
        if let Some(path) = path {
            text.push_str(&format!("{label}: {}\n", path.display()));
        }
    }
    text.push_str(&format!("Read {}", r.readme.display()));
    if !r.game_id.is_empty() {
        text.push_str(&format!("\n{} assets downloaded", r.assets_packed));
        if r.assets_fetched_at_run_time > 0 {
            text.push_str(&format!(
                ", {} of them left out of the game file for players to download",
                r.assets_fetched_at_run_time
            ));
        }
    }
    for w in &r.warnings {
        text.push_str(&format!("\nWarning: {w}"));
    }
    if !r.failed_assets.is_empty() {
        text.push_str(&format!("\n{} assets could not be downloaded:", r.failed_assets.len()));
        for (name, why) in &r.failed_assets {
            text.push_str(&format!("\n  {name}: {why}"));
        }
    }
    text
}

impl Editor {
    pub fn open_game_export(&mut self) {
        if self.refuse_during_play("export the game") {
            return;
        }
        if self.game.doc.kind != DocKind::Place {
            self.error("Only a place can be exported as a game");
            return;
        }
        let state = &mut self.game_export;
        if state.form.as_ref().is_none_or(|f| f.document != self.game.doc.id) && state.job.is_none() {
            state.form = Some(Form::new(&self.game.doc));
            state.outcome = None;
        }
    }

    /// The place as Save writes it. The file path and unsaved state stay.
    fn start_game_export(&mut self, ctx: &egui::Context) -> Result<(), String> {
        let Some(form) = self.game_export.form.as_ref() else { return Ok(()) };
        if form.document != self.game.doc.id {
            return Err("another place is open now: close this and start again".into());
        }
        if self.refuse_during_play("export the game") {
            return Ok(());
        }
        self.flush_clip_scene();
        self.game.sync_camera_to_doc();
        let place = self.with_restored_anim_pose(|ed| ed.game.doc.encode_all(false))?;
        let Some(form) = self.game_export.form.as_ref() else { return Ok(()) };
        let options = form.options(place)?;
        #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
        if rustudio_player::studio_prompt::ensure().is_none() {
            return Err("exporting needs a Roblox Studio folder".into());
        }
        self.game_export.job = Some(start_job(options, ctx.clone())?);
        self.game_export.progress = "Starting".into();
        Ok(())
    }

    pub fn game_export_ui(&mut self, ctx: &egui::Context) {
        let mut messages = Vec::new();
        if let Some(job) = &self.game_export.job {
            loop {
                match job.try_recv() {
                    Ok(m) => messages.push(m),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        if !messages.iter().any(|m| matches!(m, Message::Done(_))) {
                            messages.push(Message::Done(Box::new(Err("the export stopped unexpectedly".into()))));
                        }
                        break;
                    }
                }
            }
        }
        for message in messages {
            match message {
                Message::Progress(p) => self.game_export.progress = p,
                Message::Done(result) => {
                    self.game_export.job = None;
                    match &*result {
                        Ok(r) => self.system(format!("Game exported\n{}", report_text(r))),
                        Err(e) => self.error(format!("Game export failed: {e}")),
                    }
                    self.game_export.outcome = Some(*result);
                }
            }
        }
        if let Some((which, rx)) = &self.game_export.picking {
            if let Ok(path) = rx.try_recv() {
                let which = *which;
                self.game_export.picking = None;
                if let (Some(path), Some(form)) = (path, self.game_export.form.as_mut()) {
                    let field = match which {
                        Pick::Folder => &mut form.out_dir,
                        Pick::GameIcon => &mut form.game_icon,
                        Pick::SoloIcon => &mut form.solo_icon,
                        Pick::HubIcon => &mut form.hub_icon,
                        Pick::ClientIcon => &mut form.client_icon,
                    };
                    *field = path.display().to_string();
                }
            }
        }
        let state = &mut self.game_export;
        let Some(form) = state.form.as_mut() else { return };
        let running = state.job.is_some();
        let mut open = true;
        let (mut start, mut close, mut pick) = (false, false, None);
        let mut window = egui::Window::new("Export Standalone Game")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]);
        if !running {
            window = window.open(&mut open);
        }
        window.show(ctx, |ui| {
            ui.add_enabled_ui(!running, |ui| pick = form.show(ui));
            ui.separator();
            if running {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(&state.progress);
                });
                return;
            }
            if let Some(outcome) = &state.outcome {
                let (color, text) = match outcome {
                    Ok(r) => (ui.visuals().text_color(), report_text(r)),
                    Err(e) => (ui.visuals().error_fg_color, e.clone()),
                };
                egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                    ui.set_max_width(440.0);
                    ui.colored_label(color, text);
                });
            }
            ui.horizontal(|ui| {
                start = ui.button("Export").clicked();
                close = ui.button("Close").clicked();
            });
        });
        if let (Some(which), None) = (pick, &state.picking) {
            let (tx, rx) = channel();
            let dialog = rfd::AsyncFileDialog::new();
            let dialog = match which {
                Pick::Folder => dialog,
                _ => dialog.add_filter("Icon", &["png", "ico"]),
            };
            let folder = matches!(which, Pick::Folder);
            let ctx = ctx.clone();
            let chosen = if folder {
                Box::pin(dialog.pick_folder()) as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
            } else {
                Box::pin(dialog.pick_file())
            };
            std::thread::spawn(move || {
                let _ = tx.send(pollster::block_on(chosen).map(|h| h.path().to_path_buf()));
                ctx.request_repaint();
            });
            state.picking = Some((which, rx));
        }
        if close || !open {
            state.form = None;
            state.outcome = None;
        }
        if start {
            if let Err(e) = self.start_game_export(ctx) {
                self.game_export.outcome = Some(Err(e));
            }
        }
    }
}

const USAGE: &str = "usage: rustudio --export-game PLACE OUTDIR [--build game,solo,hub,client] [--name S] \
[--place-id N] [--universe-id N] [--creator-id N] [--creator-type User|Group] [--max-players N] \
[--max-servers N] [--assets fetch|embedded] [--pack-content] [--game-icon F] [--solo-name S] [--solo-icon F] \
[--hub-name S] [--hub-icon F] [--client-name S] [--client-icon F]";

fn targets(list: &str) -> Result<Targets, String> {
    let mut t = Targets::default();
    for name in list.split(',') {
        match name.trim() {
            "game" => t.game_file = true,
            "solo" => t.solo = true,
            "hub" => t.hub = true,
            "client" => t.client = true,
            other => return Err(format!("--build takes game, solo, hub and client, not \"{other}\"")),
        }
    }
    Ok(t)
}

/// `args` are those after `--export-game`.
fn parse(args: &[String]) -> Result<(PathBuf, ExportOptions), String> {
    let (Some(place), Some(out)) = (args.first(), args.get(1)) else { return Err(USAGE.into()) };
    if place.starts_with("--") || out.starts_with("--") {
        return Err(USAGE.into());
    }
    let place = PathBuf::from(place);
    let stem = place.file_stem().map_or_else(|| "Game".into(), |s| s.to_string_lossy().into_owned());
    let mut o = ExportOptions::new(Vec::new(), out.into(), &stem);
    let mut solo_name = None;
    let mut rest = args[2..].to_vec();
    if let Some(i) = rest.iter().position(|a| a == "--pack-content") {
        rest.remove(i);
        o.pack_content = true;
    }
    for pair in rest.chunks(2) {
        let [flag, value] = pair else { return Err(format!("{} needs a value\n{USAGE}", pair[0])) };
        match flag.as_str() {
            "--build" => o.targets = targets(value)?,
            "--name" => o.game_name = value.clone(),
            "--place-id" => o.place_id = number(value, flag)?,
            "--universe-id" => o.universe_id = number(value, flag)?,
            "--creator-id" => o.creator_id = number(value, flag)?,
            "--creator-type" => o.creator_type = rustudio_account::cloud::CreatorKind::parse(value).as_str().into(),
            "--max-players" => o.max_players = number(value, flag)?,
            "--max-servers" => o.max_servers = number(value, flag)?,
            "--assets" => {
                o.asset_mode = match value.as_str() {
                    "fetch" => AssetMode::Fetch,
                    "embedded" => AssetMode::Embedded,
                    _ => return Err("--assets is fetch or embedded".into()),
                }
            }
            "--game-icon" => o.game_icon = Some(value.into()),
            "--solo-name" => solo_name = Some(value.clone()),
            "--solo-icon" => o.solo_icon = Some(value.into()),
            "--hub-name" => o.hub_name = value.clone(),
            "--hub-icon" => o.hub_icon = Some(value.into()),
            "--client-name" => o.client_name = value.clone(),
            "--client-icon" => o.client_icon = Some(value.into()),
            _ => return Err(format!("unknown option {flag}\n{USAGE}")),
        }
    }
    o.solo_name = solo_name.unwrap_or_else(|| file_name(&o.game_name));
    Ok((place, o))
}

/// Runs `--export-game` if it is on the command line. Returns the exit code.
pub fn cli(argv: &[String]) -> Option<i32> {
    let at = argv.iter().position(|a| a == "--export-game")?;
    let run = || -> Result<ExportReport, String> {
        let (place, mut options) = parse(&argv[at + 1..])?;
        let doc = Document::open(&place)?;
        if let Some(n) = max_players(&doc).filter(|_| !argv.iter().any(|a| a == "--max-players")) {
            options.max_players = n;
        }
        options.place = doc.encode_all(false)?;
        let last = std::cell::RefCell::new(std::time::Instant::now());
        export(&options, &|p| {
            // Asset counts come fast; print one a second.
            if p.starts_with("Assets: ") && last.borrow().elapsed().as_secs() < 1 {
                return;
            }
            *last.borrow_mut() = std::time::Instant::now();
            eprintln!("export: {p}");
        })
    };
    Some(match run() {
        Ok(report) => {
            println!("{}", report_text(&report));
            0
        }
        Err(e) => {
            eprintln!("export: {e}");
            1
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_options() {
        let args = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        let (place, o) = parse(&args(
            "a/My.rbxl out --build solo,client --place-id 5 --universe-id 6 --assets embedded --client-name play",
        ))
        .unwrap();
        assert_eq!(place, PathBuf::from("a/My.rbxl"));
        assert_eq!((o.place_id, o.universe_id), (5, 6));
        assert_eq!(o.targets, Targets { solo: true, client: true, ..Targets::default() });
        assert_eq!((o.solo_name.as_str(), o.client_name.as_str()), ("My", "play"));
        assert_eq!(o.asset_mode, AssetMode::Embedded);
        assert!(parse(&args("a.rbxl out")).unwrap().1.targets.game_file);
        assert!(parse(&args("a.rbxl")).is_err());
        assert!(parse(&args("a.rbxl out --name")).is_err());
        assert!(parse(&args("a.rbxl out --nope 1")).is_err());
        assert!(parse(&args("a.rbxl out --build server")).is_err());
    }
}
