//! The single-player export: server and client in one process, offline, with
//! DataStores saved for this user of this machine.
//!
//! `--data DIR` keeps the saved data somewhere else. `--smoke SECONDS` plays
//! without a window, prints Output and exits through BindToClose (tests).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustudio_account::cloud::{CloudOrigin, CreatorKind};
use rustudio_core::doc::Document;
use rustudio_core::log::Level;
use rustudio_engine::runtime::{RunMode, Side};
use rustudio_engine::theme;
use rustudio_standalone::content;
use rustudio_standalone::package::{self, GameConfig, Package, PackageKind, ICON_FILE, PLACE_FILE};

use super::store;
use crate::game::{Game, GameHost};

const USAGE: &str = "usage: [--data DIR] [--name NAME] [--smoke SECONDS]";
const TITLE: &str = "Game";

#[derive(Debug, Default, PartialEq)]
struct Args {
    data: Option<PathBuf>,
    name: Option<String>,
    smoke: Option<f32>,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut out = Args::default();
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
        match flag.as_str() {
            "--data" => out.data = Some(value.into()),
            "--name" if valid_name(&value) => out.name = Some(value),
            "--name" => return Err(NAME_RULE.into()),
            "--smoke" => {
                let seconds = value.parse::<f32>().ok().filter(|s| *s > 0.0 && *s <= 3600.0);
                out.smoke = Some(seconds.ok_or("--smoke takes a number of seconds")?);
            }
            _ => return Err(format!("unknown option {flag}\n{USAGE}")),
        }
    }
    Ok(out)
}

const NAME_RULE: &str = "A name is 3 to 20 letters, digits or _";

/// Roblox's username alphabet, which also keeps the name safe inside Luau.
fn valid_name(name: &str) -> bool {
    (3..=20).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn saved_name(data: &Path) -> Option<String> {
    let text = std::fs::read_to_string(data.join("name.txt")).ok()?;
    Some(text.trim().to_string()).filter(|n| valid_name(n))
}

fn save_name(data: &Path, name: &str) -> Result<(), String> {
    let path = data.join("name.txt");
    std::fs::write(&path, name).map_err(|e| format!("{}: {e}", path.display()))
}

/// Everything read from the executable.
struct Loaded {
    config: GameConfig,
    place: Vec<u8>,
    icon: Option<Vec<u8>>,
    data: PathBuf,
}

/// Reads the package, starts the engine from memory and opens the saved data.
fn load(data: Option<PathBuf>) -> Result<Loaded, String> {
    let Package { kind, config, mut files } = package::read_current()?;
    if kind != PackageKind::Solo {
        return Err("this executable does not hold a single-player game".into());
    }
    super::isolate_environment();
    std::env::set_var("RUSTUDIO_OFFLINE", "1");
    let data = data.unwrap_or_else(|| rustudio_core::paths::data().join("rustudio-games").join(&config.game_id));
    std::fs::create_dir_all(&data).map_err(|e| format!("{}: {e}", data.display()))?;
    let place = files.remove(PLACE_FILE).ok_or("the game package has no place")?;
    let icon = files.remove(ICON_FILE);
    if !content::has_studio_content(&files) {
        add_studio_content(&mut files)?;
    }
    super::start_engine(&config, files);
    store::install(&data.join("saves.db"))?;
    Ok(Loaded { config, place, icon, data })
}

/// Studio content from this computer, under what the game brought itself.
fn add_studio_content(files: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let studio = crate::studio_prompt::ensure().ok_or("a Roblox Studio folder is needed to play")?;
    let mut shared = BTreeMap::new();
    content::pack(&studio, &mut shared)?;
    for (name, bytes) in shared {
        files.entry(name).or_insert(bytes);
    }
    Ok(())
}

#[derive(Default)]
struct Host {
    ended: bool,
}

impl GameHost for Host {
    fn end_test(&mut self, _: String, _: &[rustudio_core::log::LogLine]) {
        self.ended = true;
    }
}

/// The local Play.
struct Session {
    game: Game,
    host: Host,
    name: String,
    started: bool,
    /// Play has been running; false after a start that failed.
    ran: bool,
    since: rustudio_core::time::Instant,
    last: Instant,
}

impl Session {
    fn new(
        render: Option<egui_wgpu::RenderState>,
        config: &GameConfig,
        place: Vec<u8>,
        name: String,
    ) -> Result<Self, String> {
        let mut doc = Document::from_place_bytes_owned(place, config.game_name.clone())
            .map_err(|e| format!("cannot open the place: {e}"))?;
        doc.cloud = Some(CloudOrigin {
            universe_id: config.universe_id,
            place_id: config.place_id,
            root_place_id: config.place_id,
            name: config.game_name.clone(),
            experience: config.game_name.clone(),
            creator_id: config.creator_id,
            creator_type: CreatorKind::parse(&config.creator_type),
            ..Default::default()
        });
        let mut game = Game::new(render);
        game.doc = doc;
        game.account.offline_name = Some(name.clone());
        if !game.use_saved_camera() {
            game.frame_all();
        }
        game.allow_multi_window = false;
        Ok(Self {
            game,
            host: Host::default(),
            name,
            started: false,
            ran: false,
            since: rustudio_core::time::Instant::now(),
            last: Instant::now(),
        })
    }

    /// Not on the gameplay worker: its Stop can leave the server unstepped, so
    /// a BindToClose that yields would never finish and saves would be lost.
    fn start(&mut self) {
        self.game.start_play(RunMode::Play, &mut self.host, false, None);
        self.started = true;
        self.since = rustudio_core::time::Instant::now();
    }

    /// The Player exists under the chosen name.
    fn joined(&mut self) -> bool {
        if !self.game.is_playing() {
            return false;
        }
        let code = format!("assert(game:GetService('Players'):FindFirstChild('{}'))", self.name);
        self.game.run_luau(Side::Server, &code).is_none()
    }

    /// Begins Stop. False once there is nothing left to wait for.
    fn request_close(&mut self) -> bool {
        if self.game.is_playing() {
            self.game.request_stop(&mut self.host);
        }
        self.game.is_playing()
    }

    /// Ends the session once BindToClose has returned (or timed out).
    fn finish_close(&mut self) -> bool {
        let done = self.game.close_finished();
        if done {
            self.game.stop_play(&mut self.host);
        }
        done
    }

    fn step_time(&mut self) -> f32 {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        dt
    }
}

enum Stage {
    Name { loaded: Box<Loaded>, text: String, error: String },
    Play(Box<Session>),
    Failed(String),
}

struct App {
    stage: Stage,
    render: Option<egui_wgpu::RenderState>,
}

fn begin(render: Option<egui_wgpu::RenderState>, loaded: Loaded, name: String) -> Stage {
    match Session::new(render, &loaded.config, loaded.place, name) {
        Ok(session) => Stage::Play(Box::new(session)),
        Err(e) => Stage::Failed(e),
    }
}

fn message(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::bg())).show(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.35);
            add(ui);
        });
    });
}

impl App {
    fn ask_name(&mut self, ui: &mut egui::Ui) {
        let Stage::Name { loaded, text, error } = &mut self.stage else { return };
        let mut play = false;
        message(ui, |ui| {
            ui.heading(&loaded.config.game_name);
            ui.label("Choose your player name");
            let field = ui.add(egui::TextEdit::singleline(text).char_limit(20).desired_width(220.0));
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            play = ui.button("Play").clicked() || entered;
            if !error.is_empty() {
                ui.colored_label(ui.visuals().error_fg_color, error.as_str());
            }
        });
        if !play {
            return;
        }
        let name = text.trim().to_string();
        if !valid_name(&name) {
            *error = NAME_RULE.into();
        } else if let Err(e) = save_name(&loaded.data, &name) {
            *error = e;
        } else {
            let stage = std::mem::replace(&mut self.stage, Stage::Failed(String::new()));
            if let Stage::Name { loaded, .. } = stage {
                self.stage = begin(self.render.clone(), *loaded, name);
            }
        }
    }

    /// Why the game could not start, when it did not.
    fn play(s: &mut Session, ui: &mut egui::Ui) -> Option<String> {
        let ctx = ui.ctx().clone();
        rustudio_core::sim_clock::advance();
        let dt = s.step_time();
        s.game.frame_no += 1;
        s.game.poll_assets();
        s.game.game_keys(&ctx, true);
        if s.game.is_playing() {
            let step = s.game.play_step(dt);
            s.game.pre_capture_focused_client_input(&ctx);
            s.game.play_tick(&ctx, step, &mut s.host, true, false);
        }
        if s.game.is_playing() {
            s.game.drain_play_clients_for_render(None);
        }
        s.game.scene.sync(&mut s.game.doc);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::bg())).show(ui, |ui| {
            s.game.player_viewport(ui, s.since);
        });
        rustudio_engine::runtime::domains::assets_cloud::capture::frame_tick(&ctx, s.game.viewport_rect);
        if !s.started && s.game.viewport_rect.is_positive() && s.game.frame_no >= 2 {
            s.start();
        }
        s.ran |= s.game.is_playing();
        if s.started && !s.ran {
            let errors: Vec<&str> = s
                .game
                .log
                .iter()
                .filter(|l| l.level == Level::Error)
                .map(|l| l.text.as_str())
                .collect();
            return Some(format!("The game could not start.\n{}", errors.join("\n")));
        }
        if s.game.is_closing() {
            egui::Area::new(egui::Id::new("closing"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| ui.label("Saving. Close again to quit now."));
                });
            if s.finish_close() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if s.started && (!s.game.is_playing() || s.host.ended) {
            // Leave in the game menu, or the game ended itself.
            if !s.request_close() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if rustudio_engine::runtime::THROTTLE_FRAMERATE.load(std::sync::atomic::Ordering::Relaxed) {
            ctx.request_repaint_after(Duration::from_secs_f32(1.0 / rustudio_core::mech::APP_THROTTLE_FPS));
        } else {
            ctx.request_repaint();
        }
        None
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        rustudio_render::gpu_health::check();
        rustudio_render::pipeline_cache::save(false);
        let ctx = ui.ctx().clone();
        if rustudio_engine::fallback::poll(&ctx) {
            rustudio_engine::ti::install(&ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if let Stage::Play(s) = &mut self.stage {
                // BindToClose runs first; a second close ends the session now.
                if s.request_close() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
            }
        }
        match &mut self.stage {
            Stage::Play(s) => {
                if let Some(error) = Self::play(s, ui) {
                    self.stage = Stage::Failed(error);
                    ctx.request_repaint();
                }
            }
            Stage::Name { .. } => self.ask_name(ui),
            Stage::Failed(e) => message(ui, |ui| {
                ui.label(e.as_str());
            }),
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let Stage::Play(s) = &mut self.stage else { return };
        if s.game.play_game_input() && ctx.memory(|m| m.focused().is_none()) {
            crate::keys::PhysicalKeys::keep_tab_for_game(raw);
        }
        s.game.phys.ingest(raw);
    }

    fn on_exit(&mut self) {
        // The window can go without a close request (the system shutting down).
        if let Stage::Play(s) = &mut self.stage {
            if s.game.is_playing() {
                s.game.stop_play_now(&mut s.host);
            }
        }
        rustudio_render::pipeline_cache::save(true);
    }
}

fn window_icon(png: &[u8]) -> Option<egui::IconData> {
    let picture = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?.into_rgba8();
    let (width, height) = picture.dimensions();
    Some(egui::IconData { rgba: picture.into_raw(), width, height })
}

fn window(loaded: Result<Loaded, String>, name: Option<String>) -> Result<(), String> {
    let title = loaded.as_ref().map_or_else(|_| TITLE.to_string(), |l| l.config.game_name.clone());
    let mut viewport = egui::ViewportBuilder::default().with_inner_size([1600.0, 900.0]).with_title(title.as_str());
    if let Some(icon) = loaded.as_ref().ok().and_then(|l| window_icon(l.icon.as_deref()?)) {
        viewport = viewport.with_icon(icon);
    }
    let mut wgpu_options = crate::offscreen::wgpu_options(false);
    wgpu_options.surface.present_mode = eframe::egui_wgpu::wgpu::PresentMode::AutoVsync;
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport,
        wgpu_options,
        ..Default::default()
    };
    let result = eframe::run_native(&title, options, Box::new(move |cc| {
        use eframe::egui_wgpu::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
        let wayland = cc.window_handle().ok().map(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)));
        rustudio_engine::ti::install(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx);
        // Ctrl+Q belongs to the game (see player_app.rs).
        if !cfg!(target_os = "macos") {
            cc.egui_ctx.options_mut(|o| o.quit_shortcuts.clear());
        }
        rustudio_engine::mouse_lock::note_window(wayland);
        let render = cc.wgpu_render_state.clone();
        let stage = match loaded {
            Ok(loaded) => match name.or_else(|| saved_name(&loaded.data)) {
                Some(name) => begin(render.clone(), loaded, name),
                None => Stage::Name { loaded: Box::new(loaded), text: String::new(), error: String::new() },
            },
            Err(e) => Stage::Failed(e),
        };
        Ok(Box::new(App { stage, render }))
    }));
    // As player_app.rs: GPU jobs finish before the device goes away.
    let _ = std::panic::catch_unwind(rustudio_render::render_thread::wait);
    let limit = Duration::from_secs_f32(rustudio_core::mech::GPU_WORKER_EXIT_WAIT_S);
    rustudio_render::render_thread::quiesce(limit);
    result.map_err(|e| e.to_string())
}

fn print_output(game: &mut Game) {
    for line in game.log.drain(..) {
        println!("{}", line.text);
    }
    game.log_drained = 0;
}

fn smoke(loaded: Loaded, name: Option<String>, seconds: f32) -> Result<(), String> {
    let name = name.or_else(|| saved_name(&loaded.data)).unwrap_or_else(|| "Player".into());
    save_name(&loaded.data, &name)?;
    let mut s = Session::new(None, &loaded.config, loaded.place, name)?;
    s.start();
    if !s.game.is_playing() {
        print_output(&mut s.game);
        return Err("Play did not start".into());
    }
    const FRAME: Duration = Duration::from_micros(16_667);
    let until = Instant::now() + Duration::from_secs_f32(seconds);
    let mut named = false;
    while Instant::now() < until && s.game.is_playing() && !s.host.ended {
        let dt = s.step_time();
        let step = s.game.play_step(dt);
        s.game.play_tick_hidden(step, &mut s.host, true);
        named = named || s.joined();
        print_output(&mut s.game);
        std::thread::sleep(FRAME);
    }
    if s.request_close() {
        while !s.finish_close() {
            let dt = s.step_time();
            let step = s.game.play_step(dt);
            s.game.play_tick_hidden(step, &mut s.host, true);
            print_output(&mut s.game);
            std::thread::sleep(FRAME);
        }
    }
    print_output(&mut s.game);
    if named {
        Ok(())
    } else {
        Err("the player never joined".into())
    }
}

pub fn run() -> i32 {
    let args = match parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let loaded = load(args.data);
    let result = match args.smoke {
        Some(seconds) => loaded.and_then(|l| smoke(l, args.name, seconds)),
        None => window(loaded, args.name),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_break_out_of_luau() {
        for good in ["abc", "Player_1", "A234567890123456789"] {
            assert!(valid_name(good), "{good}");
        }
        for bad in ["", "ab", "a b c", "x'; error()", "abc\\", "abc\n", "\u{e9}\u{e9}\u{e9}", "a12345678901234567890"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn arguments() {
        let run = |s: &str| parse(s.split_whitespace().map(str::to_string));
        assert_eq!(run("").unwrap(), Args::default());
        let a = run("--data d --name Bob --smoke 2.5").unwrap();
        assert_eq!((a.data, a.name.as_deref(), a.smoke), (Some("d".into()), Some("Bob"), Some(2.5)));
        assert!(run("--smoke 0").is_err());
        assert!(run("--smoke").is_err());
        assert!(run("--name a'b").is_err());
        assert!(run("--nope 1").is_err());
    }
}
