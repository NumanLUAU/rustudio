//! The hub: one executable that serves many games.
//!
//! It loads the `.rsgame` files in its games folder, answers the web portal
//! (TCP) and the lobby (UDP) on one port, and starts a child process of itself
//! for each game server, on the UDP ports above that one.
//!
//! `rustudio-game-server [--data DIR] [--games DIR] [--port N] [--name NAME]
//! [--public-host HOST] [--headless] [--setup]`
//!
//! The process started this way only supervises: the hub itself is its child
//! (see `supervisor`).
//!
//! Profile sign-in needs a Roblox Open Cloud API key: `RUSTUDIO_API_KEY`, or
//! the `roblox-api.key` file in the data folder.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use rustudio_standalone::auth::{
    self, random_token, unix_now, Attempts, FriendCache, ProfileChallenge, RateLimiter, TokenKey,
};
use rustudio_standalone::hub::{self, HubSettings, PortalGame, PortalInfo};
use rustudio_standalone::icons;
use rustudio_standalone::identity;
use rustudio_standalone::manifest::{self, Catalog};
use rustudio_standalone::package::{self, GameConfig, PackageKind, ICON_FILE, PLACE_FILE};
use rustudio_standalone::protocol::{
    GameEntry, IconRef, Profile, ServerEntry, ToClient, ToServer, DOWNLOAD_LINKS, LINK_KEY, LOBBY_FRAME,
    PROTOCOL_VERSION,
};
use rustudio_standalone::rotate::{self, LogFile, MAX_LOG};
use rustudio_standalone::upnp;

use super::store::Store;
use super::supervisor::{self, EXIT_CONFIG, WORKER_FLAG};
use crate::play_link::{Link, Listener, PublicLimits};

/// Lobby connections handled at once, with room for every download slot's
/// extra links.
const MAX_LOBBY: usize = 64 + DOWNLOAD_SLOTS * (DOWNLOAD_LINKS - 1);
/// Lobby connections that have not signed in: their own, smaller pool, so they
/// cannot keep signed-in players out. Past it the oldest one of the address
/// with the most is dropped.
const MAX_UNSIGNED: usize = 32;
const MAX_UNSIGNED_PER_SOURCE: usize = 4;
/// Username lookups remembered, and for how long.
const NAMES_KEPT: usize = 1024;
const NAME_SECONDS: u64 = 10 * 60;
/// A download slot held this long must have averaged `DOWNLOAD_FLOOR` bytes a
/// second.
const DOWNLOAD_GRACE: u64 = 60;
const DOWNLOAD_FLOOR: u64 = 16 << 10;
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a link may stay without signing in. A code still running keeps it
/// open past this, up to the second limit.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(11 * 60);
const SIGN_IN_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Code checks on one link for one code: a full code's life of automatic ones,
/// and some by hand.
const CHECKS_PER_CODE: u32 = 100;
const LOBBY_IDLE: Duration = Duration::from_secs(10 * 60);
const INSTANCE_START: Duration = Duration::from_secs(180);
/// An empty game server is stopped after this long.
const INSTANCE_IDLE: Duration = Duration::from_secs(60);
/// BindToClose may take 30 s; an instance still there after this is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(40);
const HEARTBEAT_AGE: u64 = 10;
const MAX_GAMES: usize = 256;
/// Users downloading at once.
const DOWNLOAD_SLOTS: usize = 8;
/// Links of one user downloading at once.
const USER_DOWNLOAD_LINKS: u32 = 8;
/// Chunk requests a second from one user, over all their links.
const USER_CHUNKS: usize = 2048;
const DOWNLOAD_IDLE: Duration = Duration::from_secs(5);
/// Bytes waiting to leave on one link before the hub reads more requests from
/// it. A client asks for at most 2 MB ahead.
const UNSENT: usize = 4 << 20;
/// A link that takes nothing for this long is dropped.
const LOBBY_STALL: Duration = Duration::from_secs(60);
/// Bytes one user may download in an hour.
const DOWNLOAD_BUDGET: u64 = 8 << 30;
const LOG_LINES: usize = 400;
/// How often UPnP mappings are renewed, well inside their lease.
const UPNP_RENEW: Duration = Duration::from_secs(upnp::LEASE as u64 / 3);
/// Looks, half a second apart, a ready game server may go without a heartbeat
/// before it counts as hung.
const INSTANCE_STALL: u32 = 120;
/// A serve loop quiet for this long stops the heartbeat.
const TICK_LIMIT: u64 = 30;

static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static LOG_FILE: OnceLock<LogFile> = OnceLock::new();
/// Set by Ctrl+C, a typed `stop`, or the supervisor going away.
pub(super) static SIGNALLED: AtomicBool = AtomicBool::new(false);
/// Serve loops running, and when one last went round.
static SERVING: AtomicUsize = AtomicUsize::new(0);
static TICKED: AtomicU64 = AtomicU64::new(0);
/// This process is the supervisor's child.
static SUPERVISED: AtomicBool = AtomicBool::new(false);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// To the console, if there is one.
pub(super) fn print(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn log(line: String) {
    let line = rotate::cut(&line).to_string();
    print(&line);
    let mut kept = lock(&LOG);
    if let Some(file) = LOG_FILE.get() {
        file.line(&line);
    }
    if kept.len() == LOG_LINES {
        kept.pop_front();
    }
    kept.push_back(line);
}

macro_rules! log {
    ($($arg:tt)*) => { log(format!($($arg)*)) };
}

/// Test builds sign anyone in as anyone, so they only listen on this machine.
pub(super) fn bind_ip() -> Ipv4Addr {
    if cfg!(any(test, feature = "insecure-test-auth")) {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    }
}

pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match Options::parse(&args) {
        Ok(o) => o,
        Err(e) => {
            print(&format!("hub: {e}"));
            return EXIT_CONFIG;
        }
    };
    if !options.instance && !options.worker {
        return launch(args, options);
    }
    super::isolate_environment();
    std::env::set_var("RUSTUDIO_NO_AUDIO", "1");
    match start(options) {
        Ok(()) => 0,
        Err((code, e)) => {
            log!("hub: {e}");
            code
        }
    }
}

const USAGE: &str = "usage: rustudio-game-server [--data DIR] [--games DIR] [--port N] [--name NAME] \
                     [--public-host HOST] [--headless] [--setup]";

#[derive(Default)]
struct Options {
    data: Option<PathBuf>,
    games: Option<PathBuf>,
    port: Option<u16>,
    name: Option<String>,
    public_host: Option<String>,
    headless: bool,
    setup: bool,
    worker: bool,
    instance: bool,
    game: Option<PathBuf>,
    slot: Option<u32>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Options::default();
        let mut args = args.iter();
        while let Some(a) = args.next() {
            let mut value = || args.next().cloned().ok_or_else(|| format!("{a}: missing value"));
            match a.as_str() {
                "--data" => o.data = Some(PathBuf::from(value()?)),
                "--games" => o.games = Some(PathBuf::from(value()?)),
                "--port" => o.port = Some(value()?.parse().map_err(|_| "--port takes a number")?),
                "--name" => o.name = Some(value()?),
                "--public-host" => o.public_host = Some(value()?),
                "--headless" => o.headless = true,
                "--setup" => o.setup = true,
                // Set by the hub on the processes it starts.
                WORKER_FLAG => o.worker = true,
                "--instance" => o.instance = true,
                "--game" => o.game = Some(PathBuf::from(value()?)),
                "--slot" => o.slot = Some(value()?.parse().map_err(|e| format!("--slot: {e}"))?),
                _ => return Err(format!("unknown option {a}\n{USAGE}")),
            }
        }
        Ok(o)
    }

    fn data(&self) -> Result<PathBuf, String> {
        match &self.data {
            Some(d) => Ok(d.clone()),
            None => Ok(std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("hub-data")),
        }
    }

    /// The saved settings with the command line's on top.
    fn settings(&self, data: &Path) -> Result<HubSettings, String> {
        let mut settings = HubSettings::load(&data.join("hub.json"))?;
        if let Some(v) = &self.games {
            settings.games_dir = Some(v.clone());
        }
        if let Some(v) = self.port {
            settings.port = v;
        }
        if let Some(v) = &self.name {
            settings.name = v.clone();
        }
        if let Some(v) = &self.public_host {
            settings.public_host = Some(v.clone());
        }
        Ok(settings)
    }
}

/// The process the owner started: takes the data folder, runs the terminal
/// setup if asked, then supervises the hub.
fn launch(mut args: Vec<String>, options: Options) -> i32 {
    let headless = options.headless || options.setup;
    let fail = |code, message: String| {
        print(&format!("hub: {message}"));
        // A window launch may have no console to read this in.
        if !headless {
            rfd::MessageDialog::new().set_title("rustudio game hub").set_description(&message).show();
        }
        code
    };
    let data = match options.data().and_then(|d| {
        std::fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        Ok(d)
    }) {
        Ok(d) => d,
        Err(e) => return fail(EXIT_CONFIG, e),
    };
    let _held = match supervisor::lock(&data) {
        Ok(Some(file)) => file,
        Ok(None) => return fail(1, format!("a hub is already running from {}", data.display())),
        Err(e) => return fail(1, e),
    };
    if let Err(e) = supervisor::claim(&data) {
        return fail(1, e);
    }
    if options.setup {
        let finished = options.settings(&data).and_then(|mut settings| {
            let input = std::io::stdin();
            super::setup::terminal(&data, &mut settings, &mut input.lock(), &mut std::io::stdout())
        });
        match finished {
            Ok(true) => {}
            Ok(false) => return 0,
            Err(e) => return fail(1, e),
        }
        // Restarts must not ask again, and the answers win over old flags.
        args.clear();
        args.extend(["--headless".into(), "--data".into(), data.to_string_lossy().into_owned()]);
    }
    // Not before the questions: there Ctrl+C has to end the program.
    handle_stop_signals();
    let windowless = !headless && leave_console();
    supervisor::supervise(&data, &args, windowless)
}

/// Lets go of a console made only for this program, as when it is double
/// clicked: closing that console would end the hub.
fn leave_console() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
        let mut ids = [0u32; 2];
        // SAFETY: the list has room for the two entries asked for.
        unsafe {
            if GetConsoleProcessList(ids.as_mut_ptr(), 2) == 1 {
                return FreeConsole() != 0;
            }
        }
    }
    false
}

/// The hub's side of supervision: says it is alive, and stops if the
/// supervisor is gone.
fn heartbeat(data: &Path) {
    let data = data.to_path_buf();
    let owner = supervisor::owner(&data);
    std::thread::spawn(move || {
        let mut beat = 0u64;
        loop {
            let quiet = unix_now().saturating_sub(TICKED.load(Ordering::Relaxed));
            if SERVING.load(Ordering::Relaxed) == 0 || quiet < TICK_LIMIT {
                beat += 1;
                let _ = std::fs::write(data.join(supervisor::BEAT_FILE), beat.to_string());
            }
            let replaced = supervisor::owner(&data) != owner;
            if replaced || matches!(supervisor::lock(&data), Ok(Some(_))) {
                log!("hub: the supervisor is gone, stopping");
                SIGNALLED.store(true, Ordering::Relaxed);
                std::thread::sleep(STOP_TIMEOUT + Duration::from_secs(5));
                std::process::exit(0);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// The hub process and its game servers. The error carries the exit code.
fn start(options: Options) -> Result<(), (i32, String)> {
    let config = |e: String| (EXIT_CONFIG, e);
    let data = options.data().map_err(config)?;
    if options.instance {
        let (Some(game), Some(slot), Some(port)) = (&options.game, options.slot, options.port) else {
            return Err(config("--instance needs --game, --slot and --port".into()));
        };
        return super::instance::run(game, slot, port, &data).map_err(|e| (1, e));
    }
    SUPERVISED.store(true, Ordering::Relaxed);
    let _ = LOG_FILE.set(LogFile::new(data.join("hub.log"), MAX_LOG));
    // A window launch has no console, so panics go to the log.
    std::panic::set_hook(Box::new(|info| log(format!("hub: {info}"))));
    handle_stop_signals();
    heartbeat(&data);
    let settings = options.settings(&data).map_err(|e| {
        if !options.headless {
            rfd::MessageDialog::new().set_title("rustudio game hub").set_description(&e).show();
        }
        config(e)
    })?;
    if !options.headless {
        return super::server_gui::run(data, settings).map_err(|e| (1, e));
    }
    settings.validate().map_err(config)?;
    // A damaged certificate stays damaged, unlike a port in use.
    hub::certificate(&data).map_err(config)?;
    let running = Hub::start(&data, settings).map_err(|e| (1, e))?;
    watch_stdin();
    log!("hub: players connect to {}", running.connect_address());
    log!("hub: certificate fingerprint {} (players only need it if it changes)", running.fingerprint());
    while !SIGNALLED.load(Ordering::Relaxed) && !running.finished() {
        std::thread::sleep(Duration::from_millis(100));
    }
    running.stop();
    running.wait().map_err(|e| (1, e))
}

pub(super) fn games_dir(data: &Path, settings: &HubSettings) -> PathBuf {
    settings.games_dir.clone().unwrap_or_else(|| data.join("games"))
}

// ------------------------------------------------------------------ games

struct LoadedGame {
    path: PathBuf,
    stamp: (SystemTime, u64),
    config: GameConfig,
    catalog: Catalog,
    icon: Option<(IconRef, Vec<u8>)>,
}

fn load_game(path: &Path, stamp: (SystemTime, u64)) -> Result<LoadedGame, String> {
    let mut package = package::read_from_exe(path)?;
    if package.kind != PackageKind::Game {
        return Err("not a game package".into());
    }
    package.config.validate()?;
    if !package.files.contains_key(PLACE_FILE) {
        return Err("it holds no place".into());
    }
    // A picture that does not decode is left out, not offered.
    let icon = package.files.remove(ICON_FILE).filter(|b| icons::decode_icon(b).is_ok()).map(|bytes| {
        let reference = IconRef { sha256: manifest::hex(&manifest::hash(&bytes)), size: bytes.len() as u64 };
        (reference, bytes)
    });
    // The place and Studio content are dropped here: the lobby serves neither.
    let catalog = Catalog::build(&mut package.files);
    Ok(LoadedGame { path: path.to_path_buf(), stamp, config: package.config, catalog, icon })
}

/// The `.rsgame` files in `dir` with their modification times and sizes.
pub(super) fn game_files(dir: &Path) -> Vec<(PathBuf, (SystemTime, u64))> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<_> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("rsgame")))
        .filter_map(|e| {
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            Some((e.path(), (m.modified().ok()?, m.len())))
        })
        .collect();
    out.sort();
    out
}

type Games = BTreeMap<String, Arc<LoadedGame>>;

// --------------------------------------------------------------- instances

struct Instance {
    id: u32,
    game: String,
    child: Child,
    stdin: Option<ChildStdin>,
    started: Instant,
    idle_since: Instant,
    stopping: Option<Instant>,
    /// Has sent a heartbeat.
    ready: bool,
    missed: u32,
}

impl Instance {
    fn tell(&mut self, line: &str) {
        if let Some(stdin) = self.stdin.as_mut() {
            let _ = writeln!(stdin, "{line}").and_then(|()| stdin.flush());
        }
    }

    /// One look at the heartbeat; true once a server that was up has hung. A
    /// server still loading is left to the join and idle limits.
    fn hung(&mut self, heard: bool) -> bool {
        self.ready |= heard;
        self.missed = if heard || !self.ready { 0 } else { self.missed + 1 };
        self.missed >= INSTANCE_STALL
    }

    fn stop(&mut self) {
        if self.stopping.is_none() {
            self.tell("stop");
            self.stopping = Some(Instant::now());
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Which instance a join goes to: `Ok(None)` means start one.
/// `loads` is (id, players and reservations) of the game's running instances.
fn choose(loads: &[(u32, usize)], max_players: usize, max_servers: usize, want: Option<u32>) -> Result<Option<u32>, String> {
    if let Some(id) = want {
        return match loads.iter().find(|(i, _)| *i == id) {
            Some((_, n)) if *n < max_players => Ok(Some(id)),
            Some(_) => Err("that server is full".into()),
            None => Err("that server is gone".into()),
        };
    }
    // The fullest server with room, so players meet.
    let open = loads.iter().filter(|(_, n)| *n < max_players);
    match open.max_by_key(|(id, n)| (*n, std::cmp::Reverse(*id))) {
        Some((id, _)) => Ok(Some(*id)),
        None if loads.len() < max_servers => Ok(None),
        None => Err("every server is full".into()),
    }
}

struct Manager {
    instances: Vec<Instance>,
    /// user → (instance, expiry): tickets given out and not yet used.
    reserved: HashMap<u64, (u32, u64)>,
    exe: PathBuf,
    data: PathBuf,
    port: u16,
    max_instances: u32,
    key: TokenKey,
    store: Arc<Store>,
    stopping: bool,
}

impl Manager {
    fn port_of(&self, id: u32) -> u16 {
        // In range: HubSettings::validate.
        self.port + id as u16
    }

    fn spawn(&mut self, game: &str, file: &Path) -> Result<u32, String> {
        if self.instances.len() >= self.max_instances as usize {
            return Err("the hub is running as many servers as it may".into());
        }
        let id = (1..=self.max_instances)
            .find(|&id| {
                self.instances.iter().all(|i| i.id != id)
                    && UdpSocket::bind((bind_ip(), self.port_of(id))).is_ok()
            })
            .ok_or("no free port for another server")?;
        self.store.remove_instance(id)?;
        let mut command = Command::new(&self.exe);
        // Game servers never look anyone up.
        command.env_remove(auth::API_KEY_ENV);
        command
            .args(["--instance", "--slot", &id.to_string(), "--port", &self.port_of(id).to_string()])
            .arg("--game")
            .arg(file)
            .arg("--data")
            .arg(&self.data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Ctrl+C reaches the hub only, which then asks instances to stop.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|e| format!("cannot start a game server: {e}"))?;
        if let Some(out) = child.stdout.take() {
            forward(id, out);
        }
        if let Some(out) = child.stderr.take() {
            forward(id, out);
        }
        let stdin = child.stdin.take();
        let mut instance = Instance {
            id,
            game: game.to_string(),
            child,
            stdin,
            started: Instant::now(),
            idle_since: Instant::now(),
            stopping: None,
            ready: false,
            missed: 0,
        };
        instance.tell(&manifest::hex(self.key.bytes()));
        self.instances.push(instance);
        log!("hub: starting {game} server {id} on port {}", self.port_of(id));
        Ok(id)
    }

    /// Players and reservations per running instance of `game`, without
    /// `except`.
    fn loads(&mut self, game: &str, except: u64) -> Result<Vec<(u32, usize)>, String> {
        let now = unix_now();
        self.reserved.retain(|_, (_, until)| *until > now);
        let players = self.store.players()?;
        Ok(self
            .instances
            .iter()
            .filter(|i| i.stopping.is_none() && i.game == game)
            .map(|i| {
                let mut users: HashSet<u64> =
                    players.iter().filter(|p| p.instance == i.id).map(|p| p.profile.user_id).collect();
                users.extend(self.reserved.iter().filter(|(_, r)| r.0 == i.id).map(|(u, _)| *u));
                users.remove(&except);
                (i.id, users.len())
            })
            .collect())
    }

    /// Picks or starts a server of the game for `user` and holds their place.
    fn reserve(&mut self, game: &LoadedGame, user: u64, want: Option<u32>) -> Result<u32, String> {
        if self.stopping {
            return Err("the hub is shutting down".into());
        }
        let c = &game.config;
        let loads = self.loads(&c.game_id, user)?;
        let id = match choose(&loads, c.max_players as usize, c.max_servers as usize, want)? {
            Some(id) => id,
            None => self.spawn(&c.game_id, &game.path)?,
        };
        self.reserve_in(user, id);
        // One place at a time: the server they are in elsewhere drops them.
        let elsewhere: Vec<u32> = self
            .store
            .players()?
            .iter()
            .filter(|p| p.profile.user_id == user && p.instance != id)
            .map(|p| p.instance)
            .collect();
        for instance in self.instances.iter_mut().filter(|i| elsewhere.contains(&i.id)) {
            instance.tell(&format!("kick {user}"));
        }
        Ok(id)
    }

    fn reserve_in(&mut self, user: u64, id: u32) {
        self.reserved.insert(user, (id, unix_now() + auth::TICKET_SECONDS));
    }

    fn alive(&self, id: u32) -> bool {
        self.instances.iter().any(|i| i.id == id && i.stopping.is_none())
    }

    fn stop_game(&mut self, game: &str) {
        self.instances.iter_mut().filter(|i| i.game == game).for_each(Instance::stop);
    }

    fn tick(&mut self) {
        let mut i = 0;
        while i < self.instances.len() {
            let instance = &mut self.instances[i];
            if instance.stopping.is_some_and(|t| t.elapsed() > STOP_TIMEOUT) {
                let _ = instance.child.kill();
            }
            match instance.child.try_wait() {
                Ok(Some(status)) => {
                    let id = instance.id;
                    log!("hub: {} server {id} ended ({status}) after {:?}", instance.game, instance.started.elapsed());
                    self.instances.remove(i);
                    self.reserved.retain(|_, r| r.0 != id);
                    if let Err(e) = self.store.remove_instance(id) {
                        log!("hub: {e}");
                    }
                }
                _ => i += 1,
            }
        }
        let Ok(players) = self.store.players() else { return };
        let now = unix_now();
        let Ok(rows) = self.store.instances(HEARTBEAT_AGE) else { return };
        for instance in &mut self.instances {
            if instance.stopping.is_none() && instance.hung(rows.iter().any(|r| r.id == instance.id)) {
                log!("hub: {} server {} stopped responding, ending it", instance.game, instance.id);
                // Reaped, and its players forgotten, on a later tick.
                let _ = instance.child.kill();
                continue;
            }
            let used = players.iter().any(|p| p.instance == instance.id)
                || self.reserved.values().any(|r| r.0 == instance.id && r.1 > now);
            if used {
                instance.idle_since = Instant::now();
            } else if instance.stopping.is_none() && instance.idle_since.elapsed() > INSTANCE_IDLE {
                log!("hub: stopping idle {} server {}", instance.game, instance.id);
                instance.stop();
            }
        }
    }
}

fn forward(id: u32, output: impl std::io::Read + Send + 'static) {
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(output).split(b'\n') {
            let Ok(line) = line else { break };
            log!("[{id}] {}", String::from_utf8_lossy(&line).trim_end());
        }
    });
}

// --------------------------------------------------------------- downloads

#[derive(Default)]
struct Downloads {
    /// Users holding a slot, with how many of their connections use it.
    active: HashMap<u64, u32>,
    /// user → (hour started, bytes).
    used: HashMap<u64, (u64, u64)>,
    /// user → (when the slot was taken, bytes since).
    held: HashMap<u64, (u64, u64)>,
}

impl Downloads {
    fn take_slot(&mut self, user: u64) -> bool {
        let full = match self.active.get(&user) {
            Some(&links) => links >= USER_DOWNLOAD_LINKS,
            None => self.active.len() >= DOWNLOAD_SLOTS,
        };
        if full {
            return false;
        }
        *self.active.entry(user).or_insert(0) += 1;
        true
    }

    fn give_slot(&mut self, user: u64) {
        if let Some(n) = self.active.get_mut(&user) {
            *n -= 1;
            if *n == 0 {
                self.active.remove(&user);
                self.held.remove(&user);
            }
        }
    }

    fn spend(&mut self, user: u64, bytes: u64, now: u64) -> bool {
        self.used.retain(|_, (since, _)| now < *since + 3600);
        let (_, used) = self.used.entry(user).or_insert((now, 0));
        if *used + bytes > DOWNLOAD_BUDGET {
            return false;
        }
        *used += bytes;
        true
    }

    /// False when a slot holder has been sipping: a slot must not be kept by
    /// asking for a few bytes now and then.
    fn keeps_pace(&mut self, user: u64, bytes: u64, now: u64) -> bool {
        let (since, total) = self.held.entry(user).or_insert((now, 0));
        *total += bytes;
        let held = now.saturating_sub(*since);
        held < DOWNLOAD_GRACE || *total / held >= DOWNLOAD_FLOOR
    }
}

// --------------------------------------------------------------------- hub

struct Shared {
    settings: HubSettings,
    fingerprint: String,
    key: TokenKey,
    /// Where the API key file is.
    data: PathBuf,
    games: Mutex<Games>,
    manager: Mutex<Manager>,
    store: Arc<Store>,
    friends: FriendCache,
    downloads: Mutex<Downloads>,
    /// Chunk requests per user.
    chunks: Mutex<RateLimiter<u64>>,
    /// Sign-in attempts per address.
    sign_ins: Mutex<RateLimiter<IpAddr>>,
    /// Lookups the hub makes at Roblox for unauthenticated peers.
    lookups: Mutex<RateLimiter<()>>,
    /// Code checks per address, and by the whole hub, apart from the lookups
    /// so that waiting players cannot use up the share of new ones.
    checks: Mutex<RateLimiter<IpAddr>>,
    all_checks: Mutex<RateLimiter<()>>,
    /// Lowercase username → (when, result).
    names: Mutex<Names>,
    /// The certificate players connect to: sign-ins are bound to it.
    cert: manifest::Hash,
    /// Lobby connections that have not signed in, oldest first.
    unsigned: Mutex<Vec<Unsigned>>,
    next_peer: AtomicU64,
    open: AtomicUsize,
    stop: AtomicBool,
    router: Mutex<Router>,
}

/// What UPnP has done so far.
#[derive(Clone, Default)]
pub struct Router {
    pub status: Option<String>,
    pub external: Option<Ipv4Addr>,
}

pub struct GameStatus {
    pub id: String,
    pub name: String,
    pub file: PathBuf,
    pub players: u32,
    pub max_players: u32,
    pub max_servers: u32,
}

pub struct InstanceStatus {
    pub id: u32,
    pub game: String,
    pub port: u16,
    pub players: u32,
    pub ready: bool,
}

type Names = HashMap<String, (u64, Result<Profile, String>)>;

struct Unsigned {
    id: u64,
    source: IpAddr,
    drop: Arc<AtomicBool>,
}

/// Adds a connection that has not signed in, telling an older one to leave when
/// its address or the pool is full. A lone player's link goes only once every
/// address holds just one.
fn park_unsigned(pool: &mut Vec<Unsigned>, new: Unsigned) {
    let count = |pool: &[Unsigned], ip: IpAddr| pool.iter().filter(|u| u.source == ip).count();
    let source = new.source;
    pool.push(new);
    let victim = if count(pool, source) > MAX_UNSIGNED_PER_SOURCE {
        pool.iter().position(|u| u.source == source)
    } else if pool.len() > MAX_UNSIGNED {
        let most = pool.iter().map(|u| count(pool, u.source)).max().unwrap_or(0);
        pool.iter().position(|u| count(pool, u.source) == most)
    } else {
        None
    };
    if let Some(i) = victim {
        pool.remove(i).drop.store(true, Ordering::Relaxed);
    }
}

/// A running hub.
pub struct Hub {
    shared: Arc<Shared>,
    thread: std::thread::JoinHandle<()>,
}

/// The token key survives restarts, so clients stay signed in.
fn load_key(data: &Path) -> Result<TokenKey, String> {
    let path = data.join("session.key");
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(key) = <[u8; 32]>::try_from(bytes.as_slice()) {
            return Ok(TokenKey::from_bytes(key));
        }
    }
    let key = TokenKey::random();
    hub::write_private(&path, key.bytes())?;
    Ok(key)
}

/// This machine's address on the network it would reach the internet by. No
/// packet is sent.
pub(super) fn local_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

impl Hub {
    pub fn start(data: &Path, settings: HubSettings) -> Result<Hub, String> {
        settings.validate()?;
        let at = |e: std::io::Error| format!("{}: {e}", data.display());
        std::fs::create_dir_all(data.join("games")).map_err(at)?;
        let dir = games_dir(data, &settings);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let secrets = hub::certificate(data)?;
        let cert = identity::pin(&secrets);
        let fingerprint = manifest::hex(&cert);
        let store = Arc::new(Store::open(&data.join("hub.db"))?);
        store.clear_presence()?;
        let key = load_key(data)?;
        let limits = PublicLimits { per_source: 8, total: MAX_LOBBY + MAX_UNSIGNED, max_frame: LOBBY_FRAME };
        let port = settings.port;
        let listener = Listener::bind_identity(
            SocketAddr::from((bind_ip(), port)),
            secrets.cert_der,
            secrets.key_der,
            LINK_KEY,
            limits,
        )
        .map_err(|e| format!("UDP port {port}: {e}"))?;
        let portal = tiny_http::Server::http((bind_ip(), port)).map_err(|e| format!("TCP port {port}: {e}"))?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let manager = Manager {
            instances: Vec::new(),
            reserved: HashMap::new(),
            exe,
            // Instances are started with absolute paths.
            data: std::path::absolute(data).map_err(at)?,
            port,
            max_instances: settings.max_instances,
            key: key.clone(),
            store: store.clone(),
            stopping: false,
        };
        let dir = std::path::absolute(&dir).map_err(at)?;
        let shared = Arc::new(Shared {
            settings,
            fingerprint,
            key,
            data: std::path::absolute(data).map_err(at)?,
            games: Mutex::default(),
            manager: Mutex::new(manager),
            store,
            friends: FriendCache::default(),
            downloads: Mutex::default(),
            chunks: Mutex::new(RateLimiter::new(USER_CHUNKS, 1)),
            sign_ins: Mutex::new(RateLimiter::new(10, 60)),
            lookups: Mutex::new(RateLimiter::new(60, 60)),
            checks: Mutex::new(RateLimiter::new(20, 60)),
            all_checks: Mutex::new(RateLimiter::new(120, 60)),
            names: Mutex::default(),
            cert,
            unsigned: Mutex::default(),
            next_peer: AtomicU64::new(0),
            open: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            router: Mutex::default(),
        });
        let mut seen = HashMap::new();
        scan(&shared, &dir, &mut seen);
        let web = shared.clone();
        let portal = Arc::new(portal);
        let serving = portal.clone();
        let web_thread = std::thread::spawn(move || serve_portal(&serving, &web));
        log!(
            "hub: \"{}\" on port {port} (TCP portal, UDP lobby), game servers on UDP {} to {}, games from {}",
            shared.settings.name,
            port + 1,
            u32::from(port) + shared.settings.max_instances,
            dir.display()
        );
        if cfg!(feature = "insecure-test-auth") {
            log!("hub: INSECURE TEST BUILD: anyone can sign in as anyone; listening on 127.0.0.1 only");
        }
        if auth::load_api_key(&shared.data).is_none() {
            log!(
                "hub: no Roblox API key, so players cannot sign in. Make one at {} and add it in the setup, or put it in {} or {}",
                auth::API_KEY_PAGE,
                shared.data.join(auth::API_KEY_FILE).display(),
                auth::API_KEY_ENV
            );
        }
        // Test builds listen on this machine only: nothing to forward.
        let forwarding = (shared.settings.upnp && !cfg!(feature = "insecure-test-auth")).then(|| {
            let shared = shared.clone();
            std::thread::spawn(move || forward_ports(&shared))
        });
        let run = shared.clone();
        let thread = std::thread::spawn(move || {
            SERVING.fetch_add(1, Ordering::Relaxed);
            let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(&run, listener, &dir, seen)));
            SERVING.fetch_sub(1, Ordering::Relaxed);
            if let Err(panic) = served {
                // Under the supervisor a dead hub starts again, even if its
                // window is minimised and not looking.
                if SUPERVISED.load(Ordering::Relaxed) {
                    std::process::exit(1);
                }
                std::panic::resume_unwind(panic);
            }
            portal.unblock();
            let _ = web_thread.join();
            if let Some(thread) = forwarding {
                let _ = thread.join();
            }
        });
        Ok(Hub { shared, thread })
    }

    /// A session token, as a finished sign-in would give.
    #[cfg(test)]
    pub(super) fn session_for(&self, profile: &Profile) -> String {
        self.shared.key.session(profile, unix_now())
    }

    /// Gives every download slot to users who are not there.
    #[cfg(test)]
    pub(super) fn fill_download_slots(&self) {
        let mut downloads = lock(&self.shared.downloads);
        for user in 0..DOWNLOAD_SLOTS as u64 {
            downloads.take_slot(u64::MAX - user);
        }
    }

    /// Asks the hub to stop; game servers save first.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }

    pub fn finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub fn wait(self) -> Result<(), String> {
        self.thread.join().map_err(|_| "the hub stopped unexpectedly".to_string())
    }

    /// SHA-256 of the hub's certificate, in hex.
    pub fn fingerprint(&self) -> &str {
        &self.shared.fingerprint
    }

    /// "host:port", what a player types.
    pub fn connect_address(&self) -> String {
        let s = &self.shared.settings;
        let host = if cfg!(feature = "insecure-test-auth") {
            "127.0.0.1".to_string()
        } else {
            s.public_host.clone().filter(|h| !h.is_empty()).unwrap_or_else(local_ip)
        };
        format!("{host}:{}", s.port)
    }

    pub fn router(&self) -> Router {
        lock(&self.shared.router).clone()
    }

    pub fn games(&self) -> Vec<GameStatus> {
        let players = self.shared.players_by_game();
        lock(&self.shared.games)
            .values()
            .map(|g| GameStatus {
                id: g.config.game_id.clone(),
                name: g.config.game_name.clone(),
                file: g.path.clone(),
                players: players.get(&g.config.game_id).map_or(0, |p| p.0),
                max_players: g.config.max_players,
                max_servers: g.config.max_servers,
            })
            .collect()
    }

    pub fn instances(&self) -> Vec<InstanceStatus> {
        let rows = self.shared.store.instances(HEARTBEAT_AGE).unwrap_or_default();
        lock(&self.shared.manager)
            .instances
            .iter()
            .map(|i| {
                let row = rows.iter().find(|r| r.id == i.id);
                InstanceStatus {
                    id: i.id,
                    game: i.game.clone(),
                    port: self.shared.settings.port + i.id as u16,
                    players: row.map_or(0, |r| r.players),
                    ready: row.is_some(),
                }
            })
            .collect()
    }
}

pub fn recent_log(lines: usize) -> Vec<String> {
    let kept = lock(&LOG);
    kept.iter().skip(kept.len().saturating_sub(lines)).cloned().collect()
}

impl Shared {
    /// game → (players, running servers).
    fn players_by_game(&self) -> HashMap<String, (u32, u32)> {
        let rows = self.store.instances(HEARTBEAT_AGE).unwrap_or_default();
        let manager = lock(&self.manager);
        let mut out: HashMap<String, (u32, u32)> = HashMap::new();
        for i in &manager.instances {
            if let Some(row) = rows.iter().find(|r| r.id == i.id) {
                let e = out.entry(i.game.clone()).or_default();
                e.0 += row.players;
                e.1 += 1;
            }
        }
        out
    }

    fn game(&self, id: &str) -> Result<Arc<LoadedGame>, String> {
        lock(&self.games).get(id).cloned().ok_or_else(|| "the hub has no such game".into())
    }
}

/// Loads new and changed games, drops removed ones and stops their servers.
/// `seen` remembers each file, so a bad one is reported once.
fn scan(shared: &Shared, dir: &Path, seen: &mut HashMap<PathBuf, (SystemTime, u64)>) {
    let files = game_files(dir);
    seen.retain(|path, _| files.iter().any(|(p, _)| p == path));
    let gone: Vec<String> = lock(&shared.games)
        .values()
        .filter(|g| !files.iter().any(|(p, s)| *p == g.path && *s == g.stamp))
        .map(|g| g.config.game_id.clone())
        .collect();
    for id in gone {
        lock(&shared.games).remove(&id);
        lock(&shared.manager).stop_game(&id);
        log!("hub: unloaded {id}");
    }
    for (path, stamp) in files {
        if seen.insert(path.clone(), stamp) == Some(stamp) {
            continue;
        }
        let game = match load_game(&path, stamp) {
            Ok(g) => g,
            Err(e) => {
                log!("hub: {}: {e}", path.display());
                continue;
            }
        };
        let mut games = lock(&shared.games);
        let id = game.config.game_id.clone();
        if let Some(other) = games.get(&id) {
            log!("hub: {}: game id {id} is already served from {}", path.display(), other.path.display());
        } else if games.len() >= MAX_GAMES {
            log!("hub: {}: too many games", path.display());
        } else {
            log!("hub: loaded {id} \"{}\", {} assets", game.config.game_name, game.catalog.entries.len());
            games.insert(id, Arc::new(game));
        }
    }
}

fn serve(shared: &Arc<Shared>, listener: Listener, dir: &Path, mut seen: HashMap<PathBuf, (SystemTime, u64)>) {
    let mut last_tick = Instant::now();
    let mut last_scan = Instant::now();
    while !shared.stop.load(Ordering::Relaxed) {
        TICKED.store(unix_now(), Ordering::Relaxed);
        while let Some(link) = listener.accept() {
            if shared.open.load(Ordering::Acquire) >= MAX_LOBBY + MAX_UNSIGNED {
                let _ = super::send(&link, &error("the hub is busy, try again"));
                continue;
            }
            shared.open.fetch_add(1, Ordering::AcqRel);
            let peer = shared.clone();
            std::thread::spawn(move || {
                Peer::new(&peer, link).serve();
                peer.open.fetch_sub(1, Ordering::AcqRel);
            });
        }
        if last_tick.elapsed() >= Duration::from_millis(500) {
            last_tick = Instant::now();
            lock(&shared.manager).tick();
        }
        if last_scan.elapsed() >= Duration::from_secs(2) {
            last_scan = Instant::now();
            scan(shared, dir, &mut seen);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(listener);
    log!("hub: stopping, waiting for game servers to save");
    {
        let mut manager = lock(&shared.manager);
        manager.stopping = true;
        manager.instances.iter_mut().for_each(Instance::stop);
    }
    loop {
        TICKED.store(unix_now(), Ordering::Relaxed);
        {
            let mut manager = lock(&shared.manager);
            manager.tick();
            if manager.instances.is_empty() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    log!("hub: stopped");
}

/// Keeps the router forwarding the hub's ports until it stops.
fn forward_ports(shared: &Shared) {
    let settings = &shared.settings;
    let mut ports = vec![(settings.port, "TCP")];
    ports.extend((0..=settings.max_instances).map(|i| (settings.port + i as u16, "UDP")));
    let mut gateway = None;
    let mut next = Instant::now();
    let mut last = String::new();
    while !shared.stop.load(Ordering::Relaxed) {
        if Instant::now() >= next {
            let result = upnp::discover().and_then(|found| {
                for &(port, protocol) in &ports {
                    if shared.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    found.map(port, protocol)?;
                }
                let external = found.external_ip();
                gateway = Some(found);
                Ok(external)
            });
            let status = match &result {
                Ok(_) => "the router is forwarding the ports".to_string(),
                Err(e) => format!("UPnP: {e}"),
            };
            if status != last {
                log!("hub: {status}");
                last = status.clone();
            }
            next = Instant::now() + if result.is_ok() { UPNP_RENEW } else { Duration::from_secs(60) };
            *lock(&shared.router) = Router { status: Some(status), external: result.ok().flatten() };
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if let Some(gateway) = gateway {
        for (port, protocol) in ports {
            gateway.unmap(port, protocol);
        }
    }
}

/// A typed `stop` also ends a headless hub. A closed stdin (a service) is
/// ignored.
fn watch_stdin() {
    std::thread::spawn(|| {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line.trim() == "stop" {
                SIGNALLED.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
}

#[cfg(windows)]
fn handle_stop_signals() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn handler(event: u32) -> windows_sys::core::BOOL {
        SIGNALLED.store(true, Ordering::Relaxed);
        // Close, logoff and shutdown end the process when this returns.
        if event >= 2 {
            std::thread::sleep(STOP_TIMEOUT);
        }
        1
    }
    // SAFETY: the handler only touches an atomic and sleeps.
    unsafe {
        SetConsoleCtrlHandler(Some(handler), 1);
    }
}

#[cfg(unix)]
fn handle_stop_signals() {
    extern "C" fn handler(_: libc::c_int) {
        SIGNALLED.store(true, Ordering::Relaxed);
    }
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, handler as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handler as *const () as libc::sighandler_t);
    }
}

/// Read-only JSON. No player names, addresses, tickets or keys.
fn portal_info(shared: &Shared) -> PortalInfo {
    let players = shared.players_by_game();
    let games: Vec<PortalGame> = lock(&shared.games)
        .values()
        .map(|g| {
            let (players, servers) = players.get(&g.config.game_id).copied().unwrap_or_default();
            PortalGame {
                id: g.config.game_id.clone(),
                name: g.config.game_name.clone(),
                players,
                servers,
                max_players: g.config.max_players,
                max_servers: g.config.max_servers,
            }
        })
        .collect();
    PortalInfo {
        name: shared.settings.name.clone(),
        protocol: PROTOCOL_VERSION,
        fingerprint: shared.fingerprint.clone(),
        udp_port: shared.settings.port,
        players: games.iter().map(|g| g.players).sum(),
        games,
    }
}

fn serve_portal(server: &tiny_http::Server, shared: &Shared) {
    for request in server.incoming_requests() {
        let found = *request.method() == tiny_http::Method::Get && request.url() == "/api/info";
        let body = found.then(|| serde_json::to_string(&portal_info(shared)).ok()).flatten();
        let (status, body) = match body {
            Some(v) => (200, v),
            None => (404, "{\"error\":\"not found\"}".to_string()),
        };
        let mut response = tiny_http::Response::from_string(body).with_status_code(status);
        if let Ok(header) = tiny_http::Header::from_bytes("Content-Type", "application/json") {
            response = response.with_header(header);
        }
        let _ = request.respond(response);
    }
}

// ------------------------------------------------------------------- lobby

fn error(message: impl Into<String>) -> ToClient {
    ToClient::Error { message: message.into() }
}

/// `test:<user id>:<name>`, in builds with the test feature only.
#[cfg(feature = "insecure-test-auth")]
fn test_sign_in(token: &str) -> Option<Profile> {
    let (id, name) = token.strip_prefix("test:")?.split_once(':')?;
    let user_id = id.parse().ok().filter(|id| *id > 0)?;
    auth::valid_username(name).then(|| Profile { user_id, name: name.into(), display_name: name.into() })
}

enum Reply {
    Message(ToClient),
    Frame(Vec<u8>),
}

/// One lobby connection, on its own thread so Roblox lookups stall nobody else.
struct Peer<'a> {
    hub: &'a Shared,
    link: Link,
    /// Sent in the greeting; sign-ins are derived from it.
    random: String,
    hello: bool,
    profile: Option<Profile>,
    /// A profile-code sign-in under way.
    code: Option<ProfileChallenge>,
    id: u64,
    /// Set when the unsigned pool needs the room.
    evicted: Arc<AtomicBool>,
    /// Sign-ins left on this connection.
    attempts: Attempts,
    /// Looks at the profile left for the current code.
    checks: Attempts,
    /// The last chunk sent, while this connection holds a download slot.
    downloading: Option<Instant>,
}

impl<'a> Peer<'a> {
    fn new(hub: &'a Shared, link: Link) -> Self {
        Self {
            hub,
            link,
            random: random_token(24),
            hello: false,
            profile: None,
            code: None,
            id: hub.next_peer.fetch_add(1, Ordering::Relaxed),
            evicted: Arc::default(),
            attempts: Attempts::new(20),
            checks: Attempts::new(CHECKS_PER_CODE),
            downloading: None,
        }
    }

    fn release_slot(&mut self) {
        if let (Some(_), Some(p)) = (self.downloading.take(), &self.profile) {
            lock(&self.hub.downloads).give_slot(p.user_id);
        }
    }

    fn serve(mut self) {
        let parked = Unsigned { id: self.id, source: self.link.peer_ip(), drop: self.evicted.clone() };
        park_unsigned(&mut lock(&self.hub.unsigned), parked);
        self.talk();
        self.release_slot();
        self.unpark();
    }

    fn unpark(&self) {
        lock(&self.hub.unsigned).retain(|u| u.id != self.id);
    }

    fn talk(&mut self) {
        let opened = Instant::now();
        let mut heard = Instant::now();
        let mut messages = RateLimiter::new(40, 2);
        while !self.hub.stop.load(Ordering::Relaxed) && !self.evicted.load(Ordering::Relaxed) {
            let limit = if !self.hello {
                opened.elapsed() > HELLO_TIMEOUT
            } else if self.profile.is_none() {
                let waiting = self.code.as_ref().is_some_and(|c| unix_now() < c.expires);
                opened.elapsed() > SIGN_IN_LIMIT || (opened.elapsed() > SIGN_IN_TIMEOUT && !waiting)
            } else {
                heard.elapsed() > LOBBY_IDLE
            };
            if limit {
                return;
            }
            let bytes = match self.link.recv() {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    if self.downloading.is_some_and(|t| t.elapsed() > DOWNLOAD_IDLE) {
                        self.release_slot();
                    }
                    let nap = if self.downloading.is_some() { 2 } else { 20 };
                    std::thread::sleep(Duration::from_millis(nap));
                    continue;
                }
                Err(_) => return,
            };
            heard = Instant::now();
            if bytes.len() > LOBBY_FRAME {
                return;
            }
            let Ok(message) = serde_json::from_slice::<ToServer>(&bytes) else { return };
            match (&message, &self.profile) {
                // Over the rate a chunk request waits: a fast download is
                // slowed, not dropped, however many links it uses.
                (ToServer::Blob { .. }, Some(p)) => {
                    while !lock(&self.hub.chunks).allow(&p.user_id, unix_now()) {
                        if self.hub.stop.load(Ordering::Relaxed) || self.evicted.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    // Without this a client that asks and never reads makes the
                    // hub queue a copy of every chunk.
                    let asked = Instant::now();
                    while self.link.queued_bytes() > UNSENT {
                        let gone = self.link.closed() || asked.elapsed() > LOBBY_STALL;
                        if gone || self.hub.stop.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                _ => {
                    if !messages.allow(&(), unix_now()) {
                        return;
                    }
                }
            }
            let sent = match self.handle(message) {
                Ok(Reply::Message(m)) => super::send(&self.link, &m),
                Ok(Reply::Frame(f)) => self.link.send(f, false),
                Err(e) => {
                    let sent = super::send(&self.link, &error(e));
                    if !self.hello {
                        // Lets the error leave before the link closes.
                        std::thread::sleep(Duration::from_millis(100));
                        return;
                    }
                    sent
                }
            };
            if sent.is_err() {
                return;
            }
        }
    }

    fn try_sign_in(&mut self) -> Result<(), String> {
        let now = unix_now();
        if !self.attempts.take() || !lock(&self.hub.sign_ins).allow(&self.link.peer_ip(), now) {
            return Err("too many sign-in attempts, wait a minute".into());
        }
        Ok(())
    }

    /// Takes one of the hub's shared calls to Roblox.
    fn spend(limit: &Mutex<RateLimiter<()>>) -> Result<(), String> {
        if !lock(limit).allow(&(), unix_now()) {
            return Err("the hub is busy signing others in, wait a minute".into());
        }
        Ok(())
    }

    /// `resolve_username`, remembered, so repeats cost the hub nothing.
    fn resolve(&self, username: &str) -> Result<Profile, String> {
        let username = username.trim();
        if !auth::valid_username(username) {
            return Err("that is not a Roblox username".into());
        }
        let key = username.to_ascii_lowercase();
        let now = unix_now();
        if let Some((when, known)) = lock(&self.hub.names).get(&key) {
            if now < when + NAME_SECONDS {
                return known.clone();
            }
        }
        Self::spend(&self.hub.lookups)?;
        let found = auth::resolve_username(username);
        // A failed request is not remembered: the next try may work.
        if found.as_ref().map_or_else(|e| e == auth::NO_SUCH_USER, |_| true) {
            let mut names = lock(&self.hub.names);
            if names.len() >= NAMES_KEPT {
                names.clear();
            }
            names.insert(key, (now, found.clone()));
        }
        found
    }

    fn signed_in(&mut self, profile: Profile, session: Option<String>) -> Reply {
        self.release_slot();
        let session = session.unwrap_or_else(|| self.hub.key.session(&profile, unix_now()));
        self.code = None;
        self.profile = Some(profile.clone());
        self.unpark();
        Reply::Message(ToClient::SignedIn { profile, session })
    }

    fn check_code(&mut self) -> Result<Reply, String> {
        let challenge = self.code.as_ref().ok_or("ask for a code first")?;
        let not_yet = |message: &str, retry_seconds| {
            Ok(Reply::Message(ToClient::CodeCheck { message: message.into(), retry_seconds }))
        };
        if !self.checks.take() {
            return not_yet("too many checks for this code, get a new one", 0);
        }
        let now = unix_now();
        if !lock(&self.hub.checks).allow(&self.link.peer_ip(), now) || !lock(&self.hub.all_checks).allow(&(), now) {
            return not_yet("the hub is busy checking profiles, it will try again in a minute", auth::BACKOFF_SECONDS);
        }
        match challenge.check(auth::load_api_key(&self.hub.data).as_ref()) {
            Ok(profile) => Ok(self.signed_in(profile, None)),
            Err(e) => not_yet(&e.message, e.retry_seconds),
        }
    }

    fn me(&self) -> Result<Profile, String> {
        self.profile.clone().ok_or_else(|| "sign in first".into())
    }

    fn friends_of(&self, user: u64) -> Result<Arc<HashSet<u64>>, String> {
        // Test users are not real accounts: everyone counts as a friend.
        if cfg!(feature = "insecure-test-auth") {
            let all = self.hub.store.players()?;
            return Ok(Arc::new(all.iter().map(|p| p.profile.user_id).filter(|u| *u != user).collect()));
        }
        self.hub.friends.friend_ids(user)
    }

    fn handle(&mut self, message: ToServer) -> Result<Reply, String> {
        if let ToServer::Hello { version } = &message {
            if *version != PROTOCOL_VERSION {
                return Err("this client and this hub are different versions".into());
            }
            self.hello = true;
            return Ok(Reply::Message(ToClient::Challenge {
                name: self.hub.settings.name.clone(),
                challenge: self.random.clone(),
            }));
        }
        if !self.hello {
            return Err("say hello first".into());
        }
        match message {
            ToServer::ProfileCodeStart { username } => {
                self.try_sign_in()?;
                let profile = self.resolve(&username)?;
                let code = auth::profile_code(&self.random, &self.hub.cert);
                let reply = ToClient::ProfileCode {
                    user_id: profile.user_id,
                    name: profile.name.clone(),
                    expires_in: auth::PROFILE_CODE_SECONDS,
                };
                self.code = Some(ProfileChallenge::new(profile, code));
                self.checks = Attempts::new(CHECKS_PER_CODE);
                Ok(Reply::Message(reply))
            }
            ToServer::ProfileCodeCheck => self.check_code(),
            ToServer::Resume { session } => {
                if !self.attempts.take() {
                    return Err("too many sign-in attempts".into());
                }
                #[cfg(feature = "insecure-test-auth")]
                if let Some(profile) = test_sign_in(&session) {
                    return Ok(self.signed_in(profile, Some(session)));
                }
                let profile = self
                    .hub
                    .key
                    .verify_session(&session, unix_now())
                    .ok_or("your sign-in has expired")?;
                // The same token: resuming does not extend it.
                Ok(self.signed_in(profile, Some(session)))
            }
            ToServer::ListGames => Ok(Reply::Message(self.list(&self.me()?)?)),
            ToServer::Icon { game } => {
                self.me()?;
                let g = self.hub.game(&game)?;
                let (reference, bytes) = g.icon.as_ref().ok_or("that game has no icon")?;
                let id = manifest::parse_hash(&reference.sha256).ok_or("bad icon hash")?;
                Ok(Reply::Frame(manifest::chunk_frame(&id, 0, bytes)))
            }
            ToServer::Manifest { game, page } => {
                self.me()?;
                let g = self.hub.game(&game)?;
                let pages = g.catalog.pages();
                if page >= pages {
                    return Err("no such page".into());
                }
                Ok(Reply::Message(ToClient::Manifest { game, page, pages, assets: g.catalog.page(page) }))
            }
            ToServer::Blob { sha256, offset } => self.blob(&sha256, offset),
            ToServer::Join { game, server, follow } => self.join(&game, server, follow),
            ToServer::Enter { .. } => Err("join a server first".into()),
            ToServer::Hello { .. } => unreachable!("handled above"),
        }
    }

    fn list(&self, me: &Profile) -> Result<ToClient, String> {
        let friends = self.friends_of(me.user_id).unwrap_or_default();
        let players = self.hub.store.players()?;
        let rows = self.hub.store.instances(HEARTBEAT_AGE)?;
        let running: Vec<(u32, String)> =
            lock(&self.hub.manager).instances.iter().map(|i| (i.id, i.game.clone())).collect();
        let games = lock(&self.hub.games)
            .values()
            .map(|g| {
                let c = &g.config;
                let servers: Vec<ServerEntry> = rows
                    .iter()
                    .filter(|r| running.iter().any(|(id, game)| *id == r.id && *game == c.game_id))
                    .map(|r| ServerEntry {
                        id: r.id,
                        players: r.players,
                        friends: players
                            .iter()
                            .filter(|p| p.instance == r.id && friends.contains(&p.profile.user_id))
                            .map(|p| p.profile.clone())
                            .take(50)
                            .collect(),
                    })
                    .collect();
                GameEntry {
                    id: c.game_id.clone(),
                    name: c.game_name.clone(),
                    place_id: c.place_id,
                    universe_id: c.universe_id,
                    players: servers.iter().map(|s| s.players).sum(),
                    max_players: c.max_players,
                    max_servers: c.max_servers,
                    asset_mode: c.asset_mode,
                    servers,
                    icon: g.icon.as_ref().map(|(r, _)| r.clone()),
                }
            })
            .collect();
        Ok(ToClient::Games { games })
    }

    fn blob(&mut self, sha256: &str, offset: u64) -> Result<Reply, String> {
        let user = self.me()?.user_id;
        let id = manifest::parse_hash(sha256).ok_or("bad file hash")?;
        let found = lock(&self.hub.games).values().find_map(|g| g.catalog.blob(&id).cloned());
        let data = found.ok_or("the hub has no such file")?;
        // An empty chunk would hold a slot for free.
        if offset % manifest::CHUNK as u64 != 0 || offset >= data.len().max(1) as u64 {
            return Err("bad offset".into());
        }
        let start = offset as usize;
        let chunk = &data[start..data.len().min(start + manifest::CHUNK)];
        if self.downloading.is_none() && !lock(&self.hub.downloads).take_slot(user) {
            return Ok(Reply::Message(ToClient::Busy));
        }
        self.downloading = Some(Instant::now());
        if !lock(&self.hub.downloads).spend(user, chunk.len() as u64, unix_now()) {
            return Err("download limit reached, try again in an hour".into());
        }
        let paced = lock(&self.hub.downloads).keeps_pace(user, chunk.len() as u64, unix_now());
        if !paced {
            self.release_slot();
            return Err("that download is too slow, try again".into());
        }
        Ok(Reply::Frame(manifest::chunk_frame(&id, offset, chunk)))
    }

    fn join(&mut self, game: &str, server: Option<u32>, follow: Option<u64>) -> Result<Reply, String> {
        let me = self.me()?;
        let game = self.hub.game(game)?;
        let want = match follow {
            Some(friend) => {
                if !self.friends_of(me.user_id)?.contains(&friend) {
                    return Err("you can only follow your friends".into());
                }
                let players = self.hub.store.players()?;
                let row = players.iter().find(|p| p.profile.user_id == friend);
                Some(row.ok_or("your friend is not in a server")?.instance)
            }
            None => server,
        };
        if let Some(id) = want {
            let same = lock(&self.hub.manager).instances.iter().any(|i| i.id == id && i.game == game.config.game_id);
            if !same {
                return Err(if follow.is_some() {
                    "your friend is in another game".into()
                } else {
                    "that server is gone".into()
                });
            }
        }
        let id = lock(&self.hub.manager).reserve(&game, me.user_id, want)?;
        let until = Instant::now() + INSTANCE_START;
        let port = loop {
            if let Some(row) = self.hub.store.instances(HEARTBEAT_AGE)?.into_iter().find(|r| r.id == id) {
                break row.port;
            }
            let alive = lock(&self.hub.manager).alive(id);
            if !alive || Instant::now() >= until || self.hub.stop.load(Ordering::Relaxed) {
                return Err("the game server could not be started".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        lock(&self.hub.manager).reserve_in(me.user_id, id);
        let ticket = self.hub.key.ticket(&me, id, unix_now());
        Ok(Reply::Message(ToClient::JoinReady { server: id, port, ticket }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_fill_one_server_then_start_another() {
        assert_eq!(choose(&[], 4, 2, None).unwrap(), None);
        assert_eq!(choose(&[(1, 0), (2, 3)], 4, 2, None).unwrap(), Some(2));
        assert_eq!(choose(&[(2, 1), (1, 1)], 4, 2, None).unwrap(), Some(1));
        assert_eq!(choose(&[(1, 4)], 4, 2, None).unwrap(), None);
        assert!(choose(&[(1, 4), (2, 4)], 4, 2, None).is_err());
        assert_eq!(choose(&[(1, 3)], 4, 2, Some(1)).unwrap(), Some(1));
        assert!(choose(&[(1, 4)], 4, 2, Some(1)).is_err());
        assert!(choose(&[(1, 0)], 4, 2, Some(7)).is_err());
    }

    #[test]
    fn a_silent_game_server_counts_as_hung() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.arg("--list").stdout(Stdio::null());
        let mut server = Instance {
            id: 1,
            game: "a".into(),
            child: command.spawn().unwrap(),
            stdin: None,
            started: Instant::now(),
            idle_since: Instant::now(),
            stopping: None,
            ready: false,
            missed: 0,
        };
        assert!((0..INSTANCE_STALL * 2).all(|_| !server.hung(false)), "still loading");
        assert!(!server.hung(true));
        assert!((1..INSTANCE_STALL).all(|_| !server.hung(false)));
        assert!(!server.hung(true), "a heartbeat starts the count again");
        assert!((1..INSTANCE_STALL).all(|_| !server.hung(false)));
        assert!(server.hung(false));
    }

    #[test]
    fn downloads_are_bounded() {
        let mut d = Downloads::default();
        for user in 0..DOWNLOAD_SLOTS as u64 {
            assert!(d.take_slot(user));
        }
        assert!(!d.take_slot(99));
        assert!(d.take_slot(0), "a user's second connection shares their slot");
        d.give_slot(0);
        assert!(!d.take_slot(99));
        d.give_slot(0);
        assert!(d.take_slot(99));
        assert!((1..USER_DOWNLOAD_LINKS).all(|_| d.take_slot(99)));
        assert!(!d.take_slot(99), "one user's links are capped");
        assert!(d.spend(1, DOWNLOAD_BUDGET, 10) && !d.spend(1, 1, 11));
        assert!(d.spend(2, 1, 11));
        assert!(d.spend(1, 1, 3610), "a new hour");
        assert!(d.keeps_pace(5, 1, 0) && d.keeps_pace(5, 1, 59));
        assert!(!d.keeps_pace(5, 1, 61), "a sipped slot");
        assert!(d.keeps_pace(6, 1, 0) && d.keeps_pace(6, 64 << 20, 61));
    }

    #[test]
    fn unsigned_links_cannot_fill_the_lobby() {
        let ip = |n: u8| IpAddr::from([10, 0, 0, n]);
        let mut pool = Vec::new();
        let mut flags = Vec::new();
        let mut park = |pool: &mut Vec<Unsigned>, flags: &mut Vec<Arc<AtomicBool>>, source| {
            let drop = Arc::new(AtomicBool::new(false));
            flags.push(drop.clone());
            park_unsigned(pool, Unsigned { id: flags.len() as u64, source, drop });
        };
        // A lone player, then a flood from a few addresses.
        park(&mut pool, &mut flags, ip(200));
        for n in 0..200u8 {
            park(&mut pool, &mut flags, ip(n % 8));
        }
        assert!(pool.len() <= MAX_UNSIGNED);
        assert!(!flags[0].load(Ordering::Relaxed), "the lone player stays");
        assert!(pool.iter().filter(|u| u.source == ip(0)).count() <= MAX_UNSIGNED_PER_SOURCE);
        // A new player still gets in.
        park(&mut pool, &mut flags, ip(201));
        assert!(!flags.last().unwrap().load(Ordering::Relaxed));
    }

    #[cfg(feature = "insecure-test-auth")]
    #[test]
    fn test_tokens_are_strict() {
        assert_eq!(test_sign_in("test:5:alice").unwrap().user_id, 5);
        for bad in ["test:0:alice", "test:x:alice", "test:5:a b", "test:5", "5:alice"] {
            assert!(test_sign_in(bad).is_none(), "{bad}");
        }
    }
}
