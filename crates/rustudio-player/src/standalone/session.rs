//! The player client's game process. It gets one [`Job`] on stdin, loads the
//! Studio content this client carries (or Roblox's own download) and the
//! hub's cached assets, joins, and plays until the window closes.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustudio_engine::{runtime::Side, theme};
use rustudio_standalone::content;
use rustudio_standalone::manifest::{self, Cache};
use rustudio_standalone::package::{self, AssetMode, GameConfig, PackageKind};
use rustudio_standalone::protocol::{AssetEntry, ToClient, ToServer, LINK_KEY, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};

use crate::game::Game;
use crate::play::network::Network;
use crate::play_link::Link;

/// Line prefixes the client reads from this process.
pub(super) const ERROR: &str = "session-error: ";
pub(super) const PROGRESS: &str = "session-progress: ";
pub(super) const ENTERED: &str = "entered";

const REPLY: Duration = Duration::from_secs(30);
/// A join may wait for a new server to load the place.
const JOIN_REPLY: Duration = Duration::from_secs(200);

#[derive(Serialize, Deserialize)]
pub(super) struct Job {
    pub addr: SocketAddr,
    /// The hub's certificate, already accepted.
    pub pin: String,
    pub session: String,
    pub game: String,
    pub name: String,
    pub asset_mode: AssetMode,
    pub server: Option<u32>,
    pub follow: Option<u64>,
    pub assets: Vec<AssetEntry>,
    pub cache: PathBuf,
    pub headless: bool,
    pub seconds: f32,
    pub luau: Option<String>,
}

/// The "content/..." files: baked into this executable by the exporter, else
/// downloaded from Roblox. Never from a hub.
fn content_files() -> Result<BTreeMap<String, Vec<u8>>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    match package::read_optional(&exe)? {
        Some(p) if p.kind == PackageKind::ClientContent => {
            Ok(p.files.into_iter().filter(|(name, _)| name.starts_with("content/")).collect())
        }
        Some(_) => Err("this executable holds a game, not client content".into()),
        None => {
            let progress = |line: &str| println!("{PROGRESS}{line}");
            let studio = content::studio_folder(&progress)?;
            let mut files = BTreeMap::new();
            content::pack(&studio, &mut files)?;
            Ok(files)
        }
    }
}

fn join(job: &Job) -> Result<Link, String> {
    let pin = manifest::parse_hash(&job.pin).ok_or("bad fingerprint")?;
    let connect = |addr: SocketAddr| {
        Link::connect_pinned(addr, pin, LINK_KEY).map_err(|e| format!("cannot reach the hub at {addr}: {e}"))
    };
    let lobby = connect(job.addr)?;
    let ask = |link: &Link, message: &ToServer, timeout| -> Result<ToClient, String> {
        super::send(link, message)?;
        match super::receive::<ToClient>(link, timeout)? {
            ToClient::Error { message } => Err(message.chars().filter(|c| !c.is_control()).take(500).collect::<String>()),
            reply => Ok(reply),
        }
    };
    let unexpected = || "unexpected answer from the hub".to_string();
    ask(&lobby, &ToServer::Hello { version: PROTOCOL_VERSION }, REPLY)?;
    ask(&lobby, &ToServer::Resume { session: job.session.clone() }, REPLY)?;
    let message = ToServer::Join { game: job.game.clone(), server: job.server, follow: job.follow };
    let ToClient::JoinReady { server, port, ticket } = ask(&lobby, &message, JOIN_REPLY)? else {
        return Err(unexpected());
    };
    println!("joining server {server}");
    let link = connect(SocketAddr::new(job.addr.ip(), port))?;
    match ask(&link, &ToServer::Enter { ticket }, REPLY)? {
        ToClient::Entered => Ok(link),
        _ => Err(unexpected()),
    }
}

struct Playing {
    game: Game,
    net: Network,
    joined: bool,
    last: Instant,
    started: rustudio_core::time::Instant,
}

impl Playing {
    fn new(render: Option<egui_wgpu::RenderState>, link: Link) -> Self {
        let mut game = Game::new(render);
        game.allow_multi_window = false;
        Self {
            game,
            net: Network::guest_from_link(link),
            joined: false,
            last: Instant::now(),
            started: rustudio_core::sim_clock::now(),
        }
    }

    /// One frame of replication and client scripts. False: the player left.
    fn step(&mut self, ctx: &egui::Context) -> Result<bool, String> {
        rustudio_core::sim_clock::advance();
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        let game = &mut self.game;
        game.frame_no += 1;
        game.poll_assets();
        game.game_keys(ctx, true);
        let step = game.play_step(dt);
        self.net.tick(game, &mut (), ctx, step, false)?;
        if game.is_playing() {
            self.joined = true;
            game.drain_play_clients_for_render(None);
        }
        game.scene.sync(&mut game.doc);
        Ok(!self.joined || game.play.is_some())
    }

    fn leave(mut self) {
        if self.game.play.is_some() {
            self.game.stop_play(&mut ());
        }
    }
}

struct App {
    playing: Option<Playing>,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        rustudio_render::gpu_health::check();
        rustudio_render::pipeline_cache::save(false);
        let ctx = ui.ctx().clone();
        if rustudio_engine::fallback::poll(&ctx) {
            rustudio_engine::ti::install(&ctx);
        }
        let Some(playing) = self.playing.as_mut() else { return };
        match playing.step(&ctx) {
            Ok(true) => {
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(theme::bg()))
                    .show(ui, |ui| {
                        playing.game.player_viewport(ui, playing.started);
                        if !playing.joined {
                            ui.centered_and_justified(|ui| ui.spinner());
                        }
                    });
                ctx.request_repaint();
            }
            outcome => {
                if let Err(e) = outcome {
                    println!("{ERROR}Disconnected: {}", e.replace('\n', " "));
                }
                if let Some(p) = self.playing.take() {
                    p.leave();
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let Some(p) = self.playing.as_mut() else { return };
        if p.game.play_game_input() && ctx.memory(|m| m.focused().is_none()) {
            crate::keys::PhysicalKeys::keep_tab_for_game(raw);
        }
        p.game.phys.ingest(raw);
    }

    fn on_exit(&mut self) {
        if let Some(p) = self.playing.take() {
            p.leave();
        }
        rustudio_render::pipeline_cache::save(true);
    }
}

fn window(name: &str, link: Link) -> Result<(), String> {
    let mut wgpu_options = crate::offscreen::wgpu_options(false);
    wgpu_options.surface.present_mode = eframe::egui_wgpu::wgpu::PresentMode::AutoVsync;
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default().with_inner_size([1600.0, 900.0]),
        wgpu_options,
        ..Default::default()
    };
    let result = eframe::run_native(name, options, Box::new(move |cc| {
        use eframe::egui_wgpu::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
        let wayland = cc.window_handle().ok().map(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)));
        rustudio_engine::ti::install(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx);
        // Ctrl+Q belongs to the game (see player_app.rs).
        if !cfg!(target_os = "macos") {
            cc.egui_ctx.options_mut(|o| o.quit_shortcuts.clear());
        }
        rustudio_engine::mouse_lock::note_window(wayland);
        Ok(Box::new(App { playing: Some(Playing::new(cc.wgpu_render_state.clone(), link)) }))
    }));
    // As player_app.rs: GPU jobs finish before the device goes away.
    let _ = std::panic::catch_unwind(rustudio_render::render_thread::wait);
    let limit = Duration::from_secs_f32(rustudio_core::mech::GPU_WORKER_EXIT_WAIT_S);
    rustudio_render::render_thread::quiesce(limit);
    result.map_err(|e| e.to_string())
}

fn smoke(job: &Job, link: Link) -> Result<(), String> {
    let ctx = egui::Context::default();
    let mut playing = Playing::new(None, link);
    let until = Instant::now() + Duration::from_secs(120);
    let mut joined_at = None;
    let tick = |playing: &mut Playing| {
        ctx.begin_pass(egui::RawInput::default());
        let step = playing.step(&ctx);
        ctx.end_pass().textures_delta.clear();
        for line in playing.game.log.drain(..) {
            println!("log: {}", line.text);
        }
        playing.game.log_drained = 0;
        std::thread::sleep(Duration::from_millis(16));
        step
    };
    loop {
        if !tick(&mut playing)? {
            return Err("the game session ended".into());
        }
        if playing.joined {
            let since = *joined_at.get_or_insert_with(Instant::now);
            if since.elapsed().as_secs_f32() >= job.seconds {
                break;
            }
        } else if Instant::now() >= until {
            return Err("never received the game".into());
        }
    }
    if let Some(code) = &job.luau {
        if let Some(e) = playing.game.run_luau(Side::Client, code) {
            return Err(format!("luau: {e}"));
        }
        for _ in 0..60 {
            tick(&mut playing)?;
        }
    }
    let doc = &playing.game.doc;
    let players = doc.find_child(doc.dom.root_ref(), "Players").and_then(|p| doc.dom.get_by_ref(p));
    let names: Vec<String> = players
        .map(|p| p.children().to_vec())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| doc.dom.get_by_ref(r))
        .filter(|i| i.class == "Player")
        .map(|i| i.name.to_string())
        .collect();
    println!("joined; players: {}", names.join(", "));
    playing.leave();
    Ok(())
}

fn play() -> Result<(), String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
    let job: Job = serde_json::from_str(&line).map_err(|e| format!("bad job: {e}"))?;
    manifest::check(&job.assets)?;
    println!("{PROGRESS}Loading content");
    let mut files = content_files()?;
    let cache = Cache { dir: job.cache.clone() };
    for asset in &job.assets {
        let id = manifest::parse_hash(&asset.sha256).ok_or("bad file hash")?;
        let bytes = cache.get(&id, asset.size).ok_or("a downloaded asset is missing from the cache")?;
        // A model with scripts has no business arriving from a hub.
        if !rustudio_standalone::assets::holds_scripts(&bytes) {
            files.insert(asset.key.clone(), bytes);
        }
    }
    if job.headless {
        std::env::set_var("RUSTUDIO_NO_AUDIO", "1");
    }
    // Only the asset mode matters to the engine here.
    let config = GameConfig {
        game_id: job.game.clone(),
        game_name: job.name.clone(),
        build_id: String::new(),
        place_id: 0,
        universe_id: 0,
        creator_id: 0,
        creator_type: "User".into(),
        max_players: 1,
        max_servers: 1,
        asset_mode: job.asset_mode,
    };
    super::start_engine(&config, files);
    println!("{PROGRESS}Joining");
    let link = join(&job)?;
    println!("{ENTERED}");
    if job.headless {
        smoke(&job, link)
    } else {
        window(&job.name, link)
    }
}

pub(super) fn run() -> Result<(), String> {
    play().map_err(|e| {
        println!("{ERROR}{}", e.replace('\n', " "));
        e
    })
}
