//! The player client: one executable for every hub. It takes an address, signs
//! in, lists the hub's games and downloads the chosen one's assets, then plays
//! it in a child process of its own (session.rs), so nothing one hub sent is
//! still loaded when the next is visited.
//!
//! The hub is not trusted. Its certificate is remembered, its strings are
//! bounded, its files are only "asset/..." keys cached by hash, and the Studio
//! content a game runs on never comes from it.
//!
//! Without a window:
//! `--headless --connect ADDRESS [--fingerprint HEX] [--session TOKEN]
//!  [--game ID] [--server N] [--follow ID] [--seconds S] [--luau FILE] [--data DIR]`
//! A hub built with `insecure-test-auth` takes `test:<user id>:<name>` as TOKEN.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use rustudio_standalone::auth;
use rustudio_standalone::icons;
use rustudio_standalone::hub::{self, HubAddress, KnownHubs};
use rustudio_standalone::manifest::{self, Assembly, Cache, Hash};
use rustudio_standalone::package::{self, valid_game_id};
use rustudio_standalone::protocol::{
    AssetEntry, GameEntry, IconRef, Profile, ToClient, ToServer, DOWNLOAD_LINKS, HUB_FRAME, LINK_KEY,
    PROTOCOL_VERSION,
};

use super::session::{self, Job};
use crate::play_link::Link;

const REPLY: Duration = Duration::from_secs(30);
/// Longest wait for one chunk. The links share the line, so on a slow one each
/// chunk takes several times longer. A dead connection is noticed much sooner.
const CHUNK_REPLY: Duration = Duration::from_secs(180);
/// Bytes of the files links are working on. A file is held in memory until it
/// is whole, so this stops several huge ones being held at once.
const IN_FLIGHT: u64 = 512 << 20;
const REFRESH: Duration = Duration::from_secs(5);
/// Chunk requests in flight on one link.
const WINDOW: usize = 8;
/// Chunk requests a link sends in a second. A hub without a shared rate drops
/// a link that sends more than 512.
const CHUNKS_PER_SECOND: usize = 400;
/// Time between checks asked for by hand.
const BY_HAND: Duration = Duration::from_secs(3);

/// Text from a hub, made safe to show.
fn clean(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

fn clean_profile(mut p: Profile) -> Profile {
    p.name = clean(&p.name, 32);
    p.display_name = clean(&p.display_name, 64);
    p
}

fn clean_games(games: Vec<GameEntry>) -> Vec<GameEntry> {
    let mut out: Vec<GameEntry> = games.into_iter().filter(|g| valid_game_id(&g.id)).take(256).collect();
    for g in &mut out {
        g.icon = g.icon.take().filter(|i| {
            manifest::parse_hash(&i.sha256).is_some() && i.size <= icons::MAX_ICON as u64
        });
        g.name = clean(&g.name, 100);
        g.servers.truncate(1000);
        for s in &mut g.servers {
            s.friends = s.friends.drain(..).take(50).map(clean_profile).collect();
        }
    }
    out
}

/// The hub listens on IPv4, so that is tried first.
fn resolve(host_port: &str) -> Result<SocketAddr, String> {
    let found: Vec<SocketAddr> = host_port
        .to_socket_addrs()
        .map_err(|e| format!("{host_port}: {e}"))?
        .collect();
    found
        .iter()
        .find(|a| a.is_ipv4())
        .or(found.first())
        .copied()
        .ok_or_else(|| format!("{host_port}: no such host"))
}

struct Lobby {
    link: Link,
    addr: SocketAddr,
    pin: Hash,
    name: String,
    challenge: String,
    /// The token of the sign-in, for the download's other links.
    session: RefCell<String>,
}

impl Lobby {
    fn connect(address: &str, fingerprint: &str, known: &KnownHubs) -> Result<Self, String> {
        let address = HubAddress::parse_with(address, fingerprint)?;
        let typed = address.pin();
        let (host_port, vouched, portal) = match &address {
            HubAddress::Direct { host_port, .. } => (host_port.clone(), typed, None),
            HubAddress::Web { url, .. } => {
                let info = hub::fetch_info(url)?;
                let said = manifest::parse_hash(&info.fingerprint).ok_or("the portal gave no fingerprint")?;
                let host = hub::web_host(url).ok_or("bad web address")?;
                // Only https proves who said it.
                let vouched = typed.or(url.starts_with("https://").then_some(said));
                (format!("{host}:{}", info.udp_port), vouched, Some(said))
            }
        };
        let addr = resolve(&host_port)?;
        let remembered = known.fingerprint(address.name())?;
        let (link, seen) = Link::connect_any(addr, LINK_KEY, HUB_FRAME)
            .map_err(|e| format!("cannot reach the hub at {addr}: {e}"))?;
        // Nothing has been sent but the public admission key.
        hub::accept_fingerprint(vouched, remembered, seen)?;
        if typed.is_none() && portal.is_some_and(|p| p != seen) {
            return Err("the web portal and the game port are not the same hub".into());
        }
        known.remember(address.name(), seen)?;
        let mut lobby = Self {
            link,
            addr,
            pin: seen,
            name: String::new(),
            challenge: String::new(),
            session: RefCell::default(),
        };
        match lobby.ask(&ToServer::Hello { version: PROTOCOL_VERSION })? {
            ToClient::Challenge { name, challenge } => {
                if challenge.len() > 128 {
                    return Err("the hub sent a bad greeting".into());
                }
                lobby.name = clean(&name, 100);
                lobby.challenge = challenge;
                Ok(lobby)
            }
            _ => Err(unexpected()),
        }
    }

    fn ask(&self, message: &ToServer) -> Result<ToClient, String> {
        ask(&self.link, message, &AtomicBool::new(false))
    }

    fn sign_in(&self, message: &ToServer, known: &KnownHubs) -> Result<Profile, String> {
        self.keep(self.ask(message)?, known)
    }

    /// Saves the session of a `SignedIn` answer.
    fn keep(&self, reply: ToClient, known: &KnownHubs) -> Result<Profile, String> {
        match reply {
            ToClient::SignedIn { profile, session } if session.len() <= 4096 => {
                known.set_session(&self.pin, Some(&session))?;
                self.session.replace(session);
                Ok(clean_profile(profile))
            }
            _ => Err(unexpected()),
        }
    }

    fn games(&self) -> Result<Vec<GameEntry>, String> {
        match self.ask(&ToServer::ListGames)? {
            ToClient::Games { games } => Ok(clean_games(games)),
            _ => Err(unexpected()),
        }
    }

    /// A game's picture, from the cache or the hub, checked against its hash.
    fn icon(&self, game: &str, icon: &IconRef, cache: &Cache) -> Result<egui::ColorImage, String> {
        let id = manifest::parse_hash(&icon.sha256).ok_or("bad icon hash")?;
        let bytes = match cache.get(&id, icon.size) {
            Some(bytes) => bytes,
            None => {
                super::send(&self.link, &ToServer::Icon { game: game.to_string() })?;
                let frame = frame(&self.link, &AtomicBool::new(false))?;
                let (_, _, data) = manifest::parse_chunk(&frame).ok_or_else(unexpected)?;
                if data.len() as u64 != icon.size || manifest::hash(data) != id {
                    return Err("the hub sent the wrong game icon".into());
                }
                cache.put(data).map_err(|e| format!("asset cache: {e}"))?;
                data.to_vec()
            }
        };
        let picture = icons::decode_icon(&bytes)?;
        let size = [picture.width() as usize, picture.height() as usize];
        Ok(egui::ColorImage::from_rgba_unmultiplied(size, picture.as_raw()))
    }

    fn manifest(&self, game: &str) -> Result<Vec<AssetEntry>, String> {
        let mut all = Vec::new();
        let mut page = 0;
        loop {
            let message = ToServer::Manifest { game: game.to_string(), page };
            let ToClient::Manifest { pages, assets, .. } = self.ask(&message)? else {
                return Err(unexpected());
            };
            if assets.len() > manifest::PAGE || pages as usize > manifest::MAX_ASSETS / manifest::PAGE + 1 {
                return Err("the hub sent a bad asset list".into());
            }
            all.extend(assets);
            page += 1;
            if page >= pages {
                break;
            }
        }
        manifest::check(&all)?;
        Ok(all)
    }

    /// The game's assets, fetching those the cache does not hold over several
    /// links at once.
    fn download(
        &self,
        game: &str,
        cache: &Cache,
        cancel: &AtomicBool,
        progress: &(dyn Fn(String) + Sync),
    ) -> Result<Vec<AssetEntry>, String> {
        let assets = self.manifest(game)?;
        let mut wanted: Vec<(Hash, u64)> = assets
            .iter()
            .filter_map(|a| Some((manifest::parse_hash(&a.sha256)?, a.size)))
            .collect();
        // Once per hash, so no two links write the same file.
        wanted.sort();
        wanted.dedup_by_key(|(id, _)| *id);
        wanted.retain(|(id, size)| cache.get(id, *size).is_none());
        progress(format!("{} assets, {} to download", assets.len(), wanted.len()));
        if wanted.is_empty() {
            return Ok(assets);
        }
        // Largest first, so no link is left with a big file at the end.
        wanted.sort_by_key(|(_, size)| std::cmp::Reverse(*size));
        let door = Door { addr: self.addr, pin: self.pin, session: self.session.borrow().clone() };
        let fetch = Fetch::new(wanted, cache, cancel, progress);
        std::thread::scope(|scope| {
            for _ in 1..DOWNLOAD_LINKS.min(fetch.files) {
                scope.spawn(|| fetch.extra(&door));
            }
            fetch.drive(&self.link);
        });
        fetch.finish()?;
        Ok(assets)
    }
}

/// What another link to the same hub needs.
struct Door {
    addr: SocketAddr,
    pin: Hash,
    session: String,
}

impl Door {
    /// A signed-in link, to the certificate the lobby's link has.
    fn open(&self, cancel: &AtomicBool) -> Result<Link, String> {
        let (link, seen) = Link::connect_any(self.addr, LINK_KEY, HUB_FRAME)?;
        if seen != self.pin {
            return Err("the hub's certificate changed".into());
        }
        let hello = ToServer::Hello { version: PROTOCOL_VERSION };
        let ToClient::Challenge { .. } = ask(&link, &hello, cancel)? else {
            return Err(unexpected());
        };
        match ask(&link, &ToServer::Resume { session: self.session.clone() }, cancel)? {
            ToClient::SignedIn { .. } => Ok(link),
            _ => Err(unexpected()),
        }
    }
}

#[derive(Default)]
struct Queue {
    wanted: VecDeque<(Hash, u64)>,
    /// Files a link has taken and not finished.
    taken: usize,
    /// Size of those files.
    taken_bytes: u64,
    /// Links downloading.
    links: usize,
    /// Why the last link that failed did.
    failure: Option<String>,
}

/// One link's share of the download.
#[derive(Default)]
struct Share {
    /// Its files, in the order asked for. The first is being received.
    held: VecDeque<(Hash, u64)>,
    part: Option<Assembly>,
    /// Bytes of `part`.
    partial: u64,
    /// Chunks asked for and not received.
    sent: VecDeque<(Hash, u64)>,
}

/// A download shared by several links. A file belongs to one link at a time
/// and goes back to the queue if that link fails.
struct Fetch<'a> {
    cache: &'a Cache,
    cancel: &'a AtomicBool,
    progress: &'a (dyn Fn(String) + Sync),
    queue: Mutex<Queue>,
    /// The hub has given the first chunk, so this user holds a slot.
    open: AtomicBool,
    /// Held while a link connects: a hub keeps few that are not signed in.
    dialing: Mutex<()>,
    refused: AtomicBool,
    files: usize,
    bytes: u64,
    files_done: AtomicUsize,
    bytes_done: AtomicU64,
    /// Everything that arrived, for the speed.
    received: AtomicU64,
    started: Instant,
    told: Mutex<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl<'a> Fetch<'a> {
    fn new(
        wanted: Vec<(Hash, u64)>,
        cache: &'a Cache,
        cancel: &'a AtomicBool,
        progress: &'a (dyn Fn(String) + Sync),
    ) -> Self {
        Self {
            cache,
            cancel,
            progress,
            open: AtomicBool::new(false),
            dialing: Mutex::default(),
            refused: AtomicBool::new(false),
            files: wanted.len(),
            bytes: wanted.iter().map(|w| w.1).sum(),
            // The lobby's link counts from the start.
            queue: Mutex::new(Queue { wanted: wanted.into(), links: 1, ..Queue::default() }),
            files_done: AtomicUsize::new(0),
            bytes_done: AtomicU64::new(0),
            received: AtomicU64::new(0),
            started: Instant::now(),
            told: Mutex::new(Instant::now()),
        }
    }

    fn cancelled(&self) -> Result<(), String> {
        match self.cancel.load(Ordering::Relaxed) {
            true => Err("cancelled".into()),
            false => Ok(()),
        }
    }

    /// Opens one more link, once there is a slot for it or nothing else runs.
    fn extra(&self, door: &Door) {
        // Files another link holds may still come back, so only the end of the
        // download ends the wait.
        let over = |q: &Queue| self.cancelled().is_err() || (q.wanted.is_empty() && q.taken == 0);
        loop {
            let q = lock(&self.queue);
            if over(&q) {
                return;
            }
            if !q.wanted.is_empty() && (q.links == 0 || self.open.load(Ordering::Relaxed)) {
                break;
            }
            drop(q);
            std::thread::sleep(Duration::from_millis(5));
        }
        let link = {
            let _dialing = lock(&self.dialing);
            if over(&lock(&self.queue)) || self.refused.load(Ordering::Relaxed) {
                return;
            }
            match door.open(self.cancel) {
                Ok(link) => link,
                // The hub takes no more: carry on with those there are.
                Err(_) => return self.refused.store(true, Ordering::Relaxed),
            }
        };
        lock(&self.queue).links += 1;
        self.drive(&link);
    }

    /// Downloads over `link` until there is nothing left for it.
    fn drive(&self, link: &Link) {
        let mut share = Share::default();
        // A link that panics must still give its files back, or the others wait
        // for them for ever.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run(link, &mut share)))
            .unwrap_or_else(|_| Err("the download crashed".into()));
        // Answers left unread would be taken for the answers to later messages.
        if result.is_err() {
            while !share.sent.is_empty() && frame(link, self.cancel).is_ok() {
                share.sent.pop_front();
            }
        }
        self.bytes_done.fetch_sub(share.partial, Ordering::Relaxed);
        let mut q = lock(&self.queue);
        q.taken -= share.held.len();
        q.taken_bytes -= share.held.iter().map(|f| f.1).sum::<u64>();
        while let Some(file) = share.held.pop_back() {
            q.wanted.push_front(file);
        }
        // A link that stepped back has already left the count.
        if !matches!(result, Ok(true)) {
            q.links -= 1;
        }
        if let Err(e) = result {
            q.failure = Some(e);
        }
    }

    /// True when the hub was busy and other links can finish without this one.
    fn run(&self, link: &Link, share: &mut Share) -> Result<bool, String> {
        let chunk = manifest::CHUNK as u64;
        // `held[asked]` is the next to ask for, from `offset`.
        let (mut asked, mut offset) = (0, 0);
        // When the last second's requests left.
        let mut recent: VecDeque<Instant> = VecDeque::new();
        loop {
            self.cancelled()?;
            while share.sent.len() < WINDOW {
                let now = Instant::now();
                while recent.front().is_some_and(|t| now - *t >= Duration::from_secs(1)) {
                    recent.pop_front();
                }
                if recent.len() >= CHUNKS_PER_SECOND {
                    break;
                }
                if asked == share.held.len() {
                    let mut q = lock(&self.queue);
                    let fits = |f: &&(Hash, u64)| q.taken == 0 || q.taken_bytes + f.1 <= IN_FLIGHT;
                    if q.wanted.front().filter(fits).is_none() {
                        break;
                    }
                    let Some(file) = q.wanted.pop_front() else { break };
                    q.taken += 1;
                    q.taken_bytes += file.1;
                    share.held.push_back(file);
                }
                let (id, size) = share.held[asked];
                super::send(link, &ToServer::Blob { sha256: manifest::hex(&id), offset })?;
                share.sent.push_back((id, offset));
                recent.push_back(now);
                offset += chunk;
                if offset >= size {
                    (asked, offset) = (asked + 1, 0);
                }
            }
            let Some((id, at)) = share.sent.pop_front() else {
                let q = lock(&self.queue);
                if share.held.is_empty() && q.wanted.is_empty() && q.taken == 0 {
                    return Ok(false);
                }
                drop(q);
                // Paced, or waiting in case another link gives a file back.
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let frame = match frame_within(link, self.cancel, CHUNK_REPLY) {
                Ok(frame) => frame,
                Err(e) => {
                    share.sent.push_front((id, at));
                    return Err(e);
                }
            };
            let Some((got_id, got_offset, data)) = manifest::parse_chunk(&frame) else {
                match serde_json::from_slice(&frame).map_err(|_| unexpected())? {
                    ToClient::Busy => {
                        while !share.sent.is_empty() {
                            frame_within(link, self.cancel, CHUNK_REPLY)?;
                            share.sent.pop_front();
                        }
                        {
                            let mut q = lock(&self.queue);
                            if q.links > 1 {
                                q.links -= 1;
                                return Ok(true);
                            }
                        }
                        (asked, offset) = (0, 0);
                        share.part = None;
                        self.bytes_done.fetch_sub(std::mem::take(&mut share.partial), Ordering::Relaxed);
                        (self.progress)("Waiting for a download slot".into());
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                    ToClient::Error { message } => return Err(clean(&message, 500)),
                    _ => return Err(unexpected()),
                }
            };
            if got_id != id || got_offset != at {
                return Err("the hub sent the wrong file".into());
            }
            let size = share.held.front().ok_or_else(unexpected)?.1;
            let whole = share.part.get_or_insert_with(|| Assembly::new(id, size)).push(at, data)?;
            self.open.store(true, Ordering::Relaxed);
            let length = data.len() as u64;
            share.partial += length;
            self.received.fetch_add(length, Ordering::Relaxed);
            self.bytes_done.fetch_add(length, Ordering::Relaxed);
            if let Some(bytes) = whole {
                self.cache.put(&bytes).map_err(|e| format!("asset cache: {e}"))?;
                share.part = None;
                share.partial = 0;
                share.held.pop_front();
                asked -= 1;
                {
                    let mut q = lock(&self.queue);
                    q.taken -= 1;
                    q.taken_bytes -= size;
                }
                self.files_done.fetch_add(1, Ordering::Relaxed);
            }
            self.report(false);
        }
    }

    fn line(&self) -> String {
        let mb = |n: u64| n as f64 / 1e6;
        let speed = mb(self.received.load(Ordering::Relaxed)) / self.started.elapsed().as_secs_f64().max(0.001);
        format!(
            "Downloading {} of {} files, {:.1} of {:.1} MB, {speed:.1} MB/s",
            self.files_done.load(Ordering::Relaxed),
            self.files,
            mb(self.bytes_done.load(Ordering::Relaxed)),
            mb(self.bytes),
        )
    }

    fn report(&self, last: bool) {
        let mut told = lock(&self.told);
        if last || told.elapsed() >= Duration::from_millis(200) {
            *told = Instant::now();
            (self.progress)(self.line());
        }
    }

    /// Called once every link has stopped.
    fn finish(&self) -> Result<(), String> {
        self.cancelled()?;
        let mut q = lock(&self.queue);
        if !q.wanted.is_empty() {
            return Err(q.failure.take().unwrap_or_else(|| "the download stopped".into()));
        }
        drop(q);
        self.report(true);
        Ok(())
    }
}

/// The next frame, unless the download is cancelled first.
fn frame(link: &Link, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    frame_within(link, cancel, REPLY)
}

fn frame_within(link: &Link, cancel: &AtomicBool, wait: Duration) -> Result<Vec<u8>, String> {
    let until = Instant::now() + wait;
    loop {
        match link.recv()? {
            Some(bytes) => return Ok(bytes),
            None if cancel.load(Ordering::Relaxed) => return Err("cancelled".into()),
            None if Instant::now() >= until => return Err("the hub did not answer in time".into()),
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

/// The hub's answer; its errors come back as `Err`.
fn ask(link: &Link, message: &ToServer, cancel: &AtomicBool) -> Result<ToClient, String> {
    super::send(link, message)?;
    match serde_json::from_slice(&frame(link, cancel)?).map_err(|_| unexpected())? {
        ToClient::Error { message } => Err(clean(&message, 500)),
        reply => Ok(reply),
    }
}

fn unexpected() -> String {
    "unexpected answer from the hub".into()
}

struct Dirs {
    data: PathBuf,
}

impl Dirs {
    fn known(&self) -> KnownHubs {
        KnownHubs { path: self.data.join("hubs.json") }
    }

    fn cache(&self) -> Cache {
        Cache { dir: self.data.join("cache") }
    }
}

// --------------------------------------------------------- the game process

#[derive(Clone)]
struct Play {
    game: String,
    server: Option<u32>,
    follow: Option<u64>,
    seconds: f32,
    luau: Option<String>,
    headless: bool,
}

fn job(lobby: &Lobby, dirs: &Dirs, game: &GameEntry, assets: Vec<AssetEntry>, play: Play) -> Result<Job, String> {
    Ok(Job {
        addr: lobby.addr,
        pin: manifest::hex(&lobby.pin),
        session: dirs.known().session(&lobby.pin).ok_or("you are not signed in")?,
        game: play.game,
        name: game.name.clone(),
        asset_mode: game.asset_mode,
        server: play.server,
        follow: play.follow,
        assets,
        cache: dirs.cache().dir,
        headless: play.headless,
        seconds: play.seconds,
        luau: play.luau,
    })
}

type Running = Arc<Mutex<Option<Child>>>;

/// Runs the game process to its end. `line` sees what it prints.
fn run_session(job: &Job, running: &Running, line: &dyn Fn(&str)) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(exe)
        .arg("--session-child")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start the game: {e}"))?;
    // On stdin, so the token is not in the process list.
    let mut text = serde_json::to_vec(job).map_err(|e| e.to_string())?;
    text.push(b'\n');
    let sent = child.stdin.take().ok_or("no pipe to the game")?.write_all(&text);
    let out = child.stdout.take().ok_or("no pipe from the game")?;
    *running.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
    let mut failure = sent.err().map(|e| e.to_string());
    for bytes in std::io::BufReader::new(out).split(b'\n') {
        let Ok(bytes) = bytes else { break };
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim_end();
        match text.strip_prefix(session::ERROR) {
            Some(e) => failure = Some(e.to_string()),
            None => line(text),
        }
    }
    let child = running.lock().unwrap_or_else(|e| e.into_inner()).take();
    let status = child.map(|mut c| c.wait()).transpose().map_err(|e| e.to_string())?;
    match failure {
        Some(e) => Err(e),
        None if status.is_some_and(|s| !s.success()) => Err("the game closed unexpectedly".into()),
        None => Ok(()),
    }
}

// ----------------------------------------------------------------- headless

struct Headless {
    address: String,
    fingerprint: String,
    session: Option<String>,
    game: Option<String>,
    play: Play,
}

fn headless(dirs: &Dirs, run: Headless) -> Result<(), String> {
    let known = dirs.known();
    let lobby = Lobby::connect(&run.address, &run.fingerprint, &known)?;
    println!("connected to \"{}\", fingerprint {}", lobby.name, manifest::hex(&lobby.pin));
    let session = run
        .session
        .or_else(|| known.session(&lobby.pin))
        .ok_or("no saved sign-in for this hub: pass --session TOKEN")?;
    let me = lobby.sign_in(&ToServer::Resume { session }, &known)?;
    println!("signed in: {} {}", me.user_id, me.name);
    let games = lobby.games()?;
    for g in &games {
        println!("game {} \"{}\" players {} (max {} per server)", g.id, g.name, g.players, g.max_players);
        if let Some(icon) = &g.icon {
            match lobby.icon(&g.id, icon, &dirs.cache()) {
                Ok(picture) => println!("  icon {}x{}", picture.size[0], picture.size[1]),
                Err(e) => println!("  icon: {e}"),
            }
        }
        for s in &g.servers {
            let friends: Vec<&str> = s.friends.iter().map(|f| f.name.as_str()).collect();
            println!("  server {} players {}/{} friends {friends:?}", s.id, s.players, g.max_players);
        }
    }
    let Some(id) = run.game else { return Ok(()) };
    let game = games.iter().find(|g| g.id == id).ok_or("the hub has no such game")?;
    let assets = lobby.download(&id, &dirs.cache(), &AtomicBool::new(false), &|p| println!("{p}"))?;
    let job = job(&lobby, dirs, game, assets, Play { game: id, ..run.play })?;
    drop(lobby);
    run_session(&job, &Running::default(), &|line| println!("{line}"))
}

// --------------------------------------------------------------- the window

enum Ask {
    Code(String),
    CheckCode,
    List,
    Play { game: String, server: Option<u32>, follow: Option<u64> },
    SignOut,
}

enum Event {
    Connected { name: String },
    Code(Code),
    NotYet { message: String, retry_seconds: u32 },
    SignedIn(Profile),
    SignedOut,
    Games(Vec<GameEntry>),
    /// A game picture, by its hash.
    Icon(String, egui::ColorImage),
    Status(String),
    Playing,
    Ended(Result<(), String>),
    Failed(String),
    /// The lobby link is unusable.
    Lost(String),
}

struct Worker {
    asks: mpsc::Sender<Ask>,
    events: mpsc::Receiver<Event>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// A profile code the player is putting on their profile.
struct Code {
    words: String,
    user_id: u64,
    name: String,
    expires: Instant,
    /// When to check by itself; None while a check runs or cannot help.
    next_check: Option<Instant>,
    last_check: Option<Instant>,
    checking: bool,
    /// The hub's last answer.
    note: String,
}

impl Code {
    fn new(words: String, user_id: u64, name: String, expires_in: u64, now: Instant) -> Self {
        let expires = now + Duration::from_secs(expires_in.min(auth::PROFILE_CODE_SECONDS));
        let next_check = Some(now + Duration::from_secs(auth::RECHECK_SECONDS.into()));
        Self { words, user_id, name, expires, next_check, last_check: None, checking: false, note: String::new() }
    }

    fn seconds_left(&self, now: Instant) -> u64 {
        self.expires.saturating_duration_since(now).as_secs()
    }

    fn due(&self, now: Instant) -> bool {
        !self.checking && now < self.expires && self.next_check.is_some_and(|t| now >= t)
    }

    fn may_check(&self, now: Instant) -> bool {
        !self.checking && now < self.expires && self.last_check.is_none_or(|t| now >= t + BY_HAND)
    }

    fn started(&mut self, now: Instant) {
        self.checking = true;
        self.last_check = Some(now);
        self.next_check = None;
    }

    /// The hub's pace is followed, but it cannot make the client hammer it.
    fn answered(&mut self, message: String, retry_seconds: u32, now: Instant) {
        self.checking = false;
        self.note = message;
        let wait = retry_seconds.clamp(5, 600);
        self.next_check = (retry_seconds > 0).then(|| now + Duration::from_secs(wait.into()));
    }
}

/// The sign-in steps. Returns what the player asked for.
fn code_steps(ui: &mut egui::Ui, code: &Code, free: bool) -> Option<Ask> {
    let mut ask = None;
    let now = Instant::now();
    let left = code.seconds_left(now);
    ui.group(|ui| {
        ui.set_width(480.0);
        ui.vertical(|ui| {
            ui.label(format!("Signing in as @{}", code.name));
            if now >= code.expires {
                ui.label("The code has expired.");
                if ui.add_enabled(free, egui::Button::new("Get a new code")).clicked() {
                    ask = Some(Ask::Code(code.name.clone()));
                }
                return;
            }
            ui.add_space(8.0);
            ui.strong("1. Open your Roblox profile and sign in there as this account");
            if ui.button("Open profile page").clicked() {
                if let Err(e) = auth::open_browser(&auth::profile_url(code.user_id)) {
                    ui.ctx().copy_text(auth::profile_url(code.user_id));
                    eprintln!("client: {e}");
                }
            }
            ui.add_space(8.0);
            ui.strong("2. Copy this code");
            ui.add(egui::Label::new(egui::RichText::new(&code.words).monospace()).wrap());
            if ui.button("Copy code").clicked() {
                ui.ctx().copy_text(code.words.clone());
            }
            ui.add_space(8.0);
            ui.strong("3. Paste it into About on your profile and save");
            ui.label("Let everyone see your About, or the hub cannot read it.");
            ui.add_space(8.0);
            ui.strong("4. Wait here");
            ui.label("This checks every few seconds. The code signs you in to this hub only, so remove it afterwards.");
            ui.horizontal(|ui| {
                if ui.add_enabled(free && code.may_check(now), egui::Button::new("Check now")).clicked() {
                    ask = Some(Ask::CheckCode);
                }
                if code.checking {
                    ui.spinner();
                }
                ui.label(format!("Code expires in {}:{:02}", left / 60, left % 60));
            });
            if !code.note.is_empty() {
                ui.add(egui::Label::new(egui::RichText::new(&code.note).color(egui::Color32::YELLOW)).wrap());
            }
        });
    });
    ask
}

/// Network and game process work, off the UI thread.
fn work(address: String, fingerprint: String, dirs: Arc<Dirs>, running: Running, ctx: egui::Context) -> Worker {
    let (asks, inbox) = mpsc::channel::<Ask>();
    let (outbox, events) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancelled = cancel.clone();
    std::thread::spawn(move || {
        let tell = |e: Event| {
            let _ = outbox.send(e);
            ctx.request_repaint();
        };
        let known = dirs.known();
        let resume = |lobby: &Lobby| {
            let session = known.session(&lobby.pin)?;
            Some(lobby.sign_in(&ToServer::Resume { session }, &known))
        };
        let signed_in = |result: Result<Profile, String>| match result {
            Ok(profile) => tell(Event::SignedIn(profile)),
            Err(e) => tell(Event::Failed(e)),
        };
        let mut lobby = match Lobby::connect(&address, &fingerprint, &known) {
            Ok(l) => l,
            Err(e) => return tell(Event::Lost(e)),
        };
        tell(Event::Connected { name: lobby.name.clone() });
        if let Some(result) = resume(&lobby) {
            signed_in(result);
        }
        let mut games = Vec::new();
        // Hashes already fetched or given up on.
        let mut pictures = std::collections::HashSet::new();
        for ask in inbox {
            match ask {
                Ask::Code(username) => match lobby.ask(&ToServer::ProfileCodeStart { username }) {
                    Ok(ToClient::ProfileCode { user_id, name, expires_in }) => {
                        // Worked out here, from the certificate this connection really has.
                        let words = auth::profile_code(&lobby.challenge, &lobby.pin);
                        tell(Event::Code(Code::new(words, user_id, clean(&name, 32), expires_in, Instant::now())));
                    }
                    Ok(_) => tell(Event::Failed(unexpected())),
                    Err(e) => tell(Event::Failed(e)),
                },
                Ask::CheckCode => match lobby.ask(&ToServer::ProfileCodeCheck) {
                    Ok(ToClient::CodeCheck { message, retry_seconds }) => {
                        tell(Event::NotYet { message: clean(&message, 500), retry_seconds })
                    }
                    Ok(reply) => signed_in(lobby.keep(reply, &known)),
                    Err(message) => tell(Event::NotYet { message, retry_seconds: auth::BACKOFF_SECONDS }),
                },
                Ask::List => match lobby.games() {
                    Ok(new) => {
                        games = new.clone();
                        tell(Event::Games(new));
                        // A few each refresh, within the hub's message rate.
                        let wanted = games.iter().filter_map(|g| Some((g, g.icon.as_ref()?)));
                        for (g, icon) in wanted.filter(|(_, i)| !pictures.contains(&i.sha256)).take(8).collect::<Vec<_>>() {
                            pictures.insert(icon.sha256.clone());
                            // A game without its picture is still listed.
                            if let Ok(picture) = lobby.icon(&g.id, icon, &dirs.cache()) {
                                tell(Event::Icon(icon.sha256.clone(), picture));
                            }
                        }
                    }
                    Err(e) => tell(Event::Failed(e)),
                },
                Ask::Play { game, server, follow } => {
                    let Some(entry) = games.iter().find(|g| g.id == game) else { continue };
                    let play = Play { game: game.clone(), server, follow, seconds: 0.0, luau: None, headless: false };
                    let job = lobby
                        .download(&game, &dirs.cache(), &cancelled, &|p| tell(Event::Status(p)))
                        .and_then(|assets| job(&lobby, &dirs, entry, assets, play));
                    match job {
                        Ok(job) => {
                            tell(Event::Status("Starting the game".into()));
                            let result = run_session(&job, &running, &|line| {
                                println!("{line}");
                                if line == session::ENTERED {
                                    tell(Event::Playing);
                                } else if let Some(p) = line.strip_prefix(session::PROGRESS) {
                                    tell(Event::Status(p.to_string()));
                                }
                            });
                            // The lobby link may have idled out while playing.
                            match Lobby::connect(&address, &fingerprint, &known) {
                                Ok(l) => lobby = l,
                                Err(e) => return tell(Event::Lost(result.err().unwrap_or(e))),
                            }
                            if let Some(Err(e)) = resume(&lobby) {
                                tell(Event::Failed(e));
                            }
                            tell(Event::Ended(result));
                        }
                        Err(e) => tell(Event::Failed(e)),
                    }
                }
                Ask::SignOut => {
                    if let Err(e) = known.set_session(&lobby.pin, None) {
                        tell(Event::Failed(e));
                    }
                    return tell(Event::SignedOut);
                }
            }
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            // A hub that restarted leaves this link closed for good.
            if lobby.link.recv().is_err() {
                return tell(Event::Lost("lost the connection to the hub, connect again".into()));
            }
        }
    });
    Worker { asks, events, cancel }
}

enum Screen {
    Address,
    Connecting,
    SignIn { code: Option<Code> },
    Games { me: Profile, games: Vec<GameEntry> },
}

struct App {
    dirs: Arc<Dirs>,
    address: String,
    /// Optional, under advanced options.
    fingerprint: String,
    username: String,
    hub_name: String,
    screen: Screen,
    worker: Option<Worker>,
    running: Running,
    status: String,
    busy: bool,
    error: String,
    asked_list: Instant,
    icons: std::collections::HashMap<String, egui::TextureHandle>,
}

impl App {
    fn connect(&mut self, ctx: &egui::Context) {
        self.error.clear();
        self.busy = false;
        self.screen = Screen::Connecting;
        self.worker = Some(work(self.address.clone(), self.fingerprint.clone(), self.dirs.clone(), self.running.clone(), ctx.clone()));
    }

    fn ask(&mut self, ask: Ask) {
        if let Some(w) = &self.worker {
            self.busy = w.asks.send(ask).is_ok();
            self.error.clear();
        }
    }

    /// Looks for the code again when it is time.
    fn recheck(&mut self, ctx: &egui::Context) {
        let Screen::SignIn { code: Some(code) } = &mut self.screen else { return };
        ctx.request_repaint_after(Duration::from_millis(500));
        let now = Instant::now();
        if !self.busy && code.due(now) {
            // Not `ask`: an automatic check must not grey out the screen.
            if self.worker.as_ref().is_some_and(|w| w.asks.send(Ask::CheckCode).is_ok()) {
                code.started(now);
            }
        }
    }

    fn back(&mut self) {
        self.worker = None;
        self.busy = false;
        self.status.clear();
        self.screen = Screen::Address;
        self.icons.clear();
    }

    fn events(&mut self, ctx: &egui::Context) {
        let Some(events) = self.worker.as_ref().map(|w| w.events.try_iter().collect::<Vec<_>>()) else {
            return;
        };
        for event in events {
            match event {
                Event::Status(s) => {
                    self.status = clean(&s, 200);
                    continue;
                }
                Event::Playing => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    self.status = "Playing".into();
                    continue;
                }
                Event::Icon(hash, picture) => {
                    let texture = ctx.load_texture(&hash, picture.clone(), Default::default());
                    self.icons.insert(hash.clone(), texture);
                    continue;
                }
                Event::NotYet { ref message, retry_seconds } => {
                    if let Screen::SignIn { code: Some(code) } = &mut self.screen {
                        code.answered(message.clone(), retry_seconds, Instant::now());
                    }
                    self.busy = false;
                    continue;
                }
                _ => {}
            }
            self.busy = false;
            self.status.clear();
            match event {
                Event::Connected { name } => {
                    self.hub_name = name;
                    self.screen = Screen::SignIn { code: None };
                }
                Event::Code(new) => {
                    if let Screen::SignIn { code } = &mut self.screen {
                        *code = Some(new);
                    }
                }
                Event::SignedIn(me) => {
                    self.screen = Screen::Games { me, games: Vec::new() };
                    self.ask(Ask::List);
                    self.asked_list = Instant::now();
                }
                Event::SignedOut => self.back(),
                Event::Games(new) => {
                    if let Screen::Games { games, .. } = &mut self.screen {
                        *games = new;
                    }
                }
                Event::Ended(result) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    self.error = result.err().unwrap_or_default();
                }
                Event::Failed(e) => self.error = e,
                Event::Lost(e) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    self.back();
                    self.error = e;
                }
                Event::Status(_) | Event::Playing | Event::Icon(..) | Event::NotYet { .. } => {}
            }
        }
    }

    fn menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let free = !self.busy;
        let mut ask = None;
        let mut connect = false;
        let mut back = false;
        ui.vertical_centered(|ui| {
            ui.add_space(24.0);
            match &mut self.screen {
                Screen::Address => {
                    ui.heading("Join a hub");
                    ui.label("Address: host:port or http(s)://webhost");
                    let field = ui.add(egui::TextEdit::singleline(&mut self.address).desired_width(420.0));
                    let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    connect = ui.button("Connect").clicked() || entered;
                    ui.add_space(8.0);
                    egui::CollapsingHeader::new("Advanced options").show(ui, |ui| {
                        ui.label("Fingerprint (optional)");
                        ui.add(egui::TextEdit::singleline(&mut self.fingerprint).desired_width(420.0));
                        ui.label("Only needed to check a hub on the first visit, or after its certificate changes.");
                    });
                }
                Screen::Connecting => {
                    ui.spinner();
                    back = ui.button("Cancel").clicked();
                }
                Screen::SignIn { code } => {
                    ui.heading(&self.hub_name);
                    ui.add_space(8.0);
                    ui.label("Sign in with your Roblox username. No password is asked for.");
                    ui.add(egui::TextEdit::singleline(&mut self.username).hint_text("Roblox username").desired_width(220.0));
                    if ui.add_enabled(free && !self.username.trim().is_empty(), egui::Button::new("Get code")).clicked() {
                        ask = Some(Ask::Code(self.username.trim().to_string()));
                    }
                    if let Some(code) = code {
                        ui.add_space(8.0);
                        if let Some(a) = code_steps(ui, code, free) {
                            ask = Some(a);
                        }
                    }
                    ui.add_space(12.0);
                    back = ui.button("Back").clicked();
                }
                Screen::Games { me, games } => {
                    ui.heading(&self.hub_name);
                    ui.label(format!("Signed in as {} (@{})", me.display_name, me.name));
                    ui.add_space(8.0);
                    if games.is_empty() {
                        ui.label("No games yet.");
                    }
                    egui::ScrollArea::vertical().max_height(ui.available_height() - 90.0).show(ui, |ui| {
                        for g in games.iter() {
                            ui.group(|ui| {
                                ui.set_width(480.0);
                                if let Some(t) = g.icon.as_ref().and_then(|i| self.icons.get(&i.sha256)) {
                                    ui.add(egui::Image::new(t).max_size(egui::vec2(64.0, 64.0)));
                                }
                                ui.strong(&g.name);
                                ui.label(format!("{} playing", g.players));
                                if ui.add_enabled(free, egui::Button::new("Play")).clicked() {
                                    ask = Some(Ask::Play { game: g.id.clone(), server: None, follow: None });
                                }
                                for s in &g.servers {
                                    ui.horizontal(|ui| {
                                        ui.label(format!("Server {}: {}/{}", s.id, s.players, g.max_players));
                                        if ui.add_enabled(free && s.players < g.max_players, egui::Button::new("Join")).clicked() {
                                            ask = Some(Ask::Play { game: g.id.clone(), server: Some(s.id), follow: None });
                                        }
                                    });
                                    for f in &s.friends {
                                        ui.horizontal(|ui| {
                                            ui.label(format!("    Friend: {} (@{})", f.display_name, f.name));
                                            if ui.add_enabled(free, egui::Button::new("Join friend")).clicked() {
                                                ask = Some(Ask::Play { game: g.id.clone(), server: None, follow: Some(f.user_id) });
                                            }
                                        });
                                    }
                                }
                            });
                        }
                    });
                    ui.add_space(8.0);
                    if ui.add_enabled(free, egui::Button::new("Sign out")).clicked() {
                        ask = Some(Ask::SignOut);
                    }
                    back = ui.add_enabled(free, egui::Button::new("Back")).clicked();
                }
            }
            if self.busy {
                ui.spinner();
                ui.label(&self.status);
            }
            if !self.error.is_empty() {
                ui.add_space(8.0);
                ui.colored_label(egui::Color32::LIGHT_RED, &self.error);
            }
        });
        if connect {
            self.connect(&ctx);
        }
        if back {
            self.back();
        }
        match ask {
            Some(Ask::CheckCode) => {
                if let Screen::SignIn { code: Some(code) } = &mut self.screen {
                    if self.worker.as_ref().is_some_and(|w| w.asks.send(Ask::CheckCode).is_ok()) {
                        code.started(Instant::now());
                    }
                }
            }
            Some(a) => self.ask(a),
            None => {}
        }
        if matches!(self.screen, Screen::Games { .. }) && !self.busy && self.asked_list.elapsed() >= REFRESH {
            self.asked_list = Instant::now();
            // A refresh keeps the last error on screen.
            if let Some(w) = &self.worker {
                self.busy = w.asks.send(Ask::List).is_ok();
            }
        }
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

impl eframe::App for App {
    // Not in `ui`: the window is minimized while a game runs, and `ui` stops then.
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.events(ctx);
        self.recheck(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| self.menu(ui));
    }

    fn on_exit(&mut self) {
        if let Some(mut child) = self.running.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn window(dirs: Dirs, address: Option<String>) -> Result<(), String> {
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default().with_inner_size([640.0, 720.0]),
        ..Default::default()
    };
    let address = address.unwrap_or_else(|| dirs.known().last());
    eframe::run_native(
        "rustudio player",
        options,
        Box::new(move |_| {
            Ok(Box::new(App {
                dirs: Arc::new(dirs),
                address,
                fingerprint: String::new(),
                username: String::new(),
                hub_name: String::new(),
                screen: Screen::Address,
                worker: None,
                running: Running::default(),
                status: String::new(),
                busy: false,
                error: String::new(),
                asked_list: Instant::now(),
                icons: Default::default(),
            }))
        }),
    )
    .map_err(|e| e.to_string())
}

const USAGE: &str = "usage: rustudio-game-client [--connect ADDRESS] [--data DIR]\n\
                     without a window: --headless --connect ADDRESS [--fingerprint HEX] [--session TOKEN] [--game ID] \
                     [--server N] [--follow ID] [--seconds S] [--luau FILE]";

fn start() -> Result<(), String> {
    let mut address = None;
    let mut fingerprint = String::new();
    let mut session = None;
    let mut game = None;
    let mut data = None;
    let mut no_window = false;
    let mut child = false;
    let mut play =
        Play { game: String::new(), server: None, follow: None, seconds: 3.0, luau: None, headless: true };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{a}: missing value"));
        match a.as_str() {
            "--session-child" => child = true,
            "--headless" => no_window = true,
            "--connect" => address = Some(value()?),
            "--fingerprint" => fingerprint = value()?,
            "--session" => session = Some(value()?),
            "--game" => game = Some(value()?),
            "--data" => data = Some(PathBuf::from(value()?)),
            "--server" => play.server = Some(value()?.parse().map_err(|_| "--server takes a number")?),
            "--follow" => play.follow = Some(value()?.parse().map_err(|_| "--follow takes a user id")?),
            "--seconds" => play.seconds = value()?.parse().map_err(|_| "--seconds takes a number")?,
            "--luau" => {
                let path = value()?;
                play.luau = Some(std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?);
            }
            _ => return Err(format!("unknown option {a}\n{USAGE}")),
        }
    }
    if child {
        return session::run();
    }
    let dirs = Dirs { data: data.unwrap_or_else(|| rustudio_core::paths::data().join("rustudio-hub-client")) };
    if no_window {
        let address = address.ok_or("--headless needs --connect ADDRESS")?;
        headless(&dirs, Headless { address, fingerprint, session, game, play })
    } else {
        need_studio()?;
        window(dirs, address)
    }
}

/// Asks for a Studio folder before the menu opens, unless the content came
/// packed in this executable.
fn need_studio() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if package::read_optional(&exe)?.is_some() {
        return Ok(());
    }
    crate::studio_prompt::ensure().map(drop).ok_or_else(|| "a Roblox Studio folder is needed to play".into())
}

pub fn run() -> i32 {
    super::isolate_environment();
    match start() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("client: {e}");
            1
        }
    }
}

#[cfg(test)]
#[path = "download_tests.rs"]
mod download_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_text_is_bounded() {
        assert_eq!(clean("a\nb\u{7}c", 2), "ab");
    }

    #[test]
    fn a_code_is_checked_at_the_hubs_pace() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut code = Code::new("apple".into(), 1, "a".into(), u64::MAX, start);
        assert_eq!(code.seconds_left(at(1)), auth::PROFILE_CODE_SECONDS - 1);
        assert!(!code.due(at(9)) && code.due(at(10)) && code.may_check(start));
        code.started(at(10));
        assert!(!code.due(at(11)) && !code.may_check(at(30)));
        code.answered("no".into(), 1, at(11));
        assert!(!code.due(at(15)) && code.due(at(16)), "at least five seconds");
        assert!(!code.may_check(at(12)) && code.may_check(at(13)));
        code.answered("no key".into(), 60, at(20));
        assert!(!code.due(at(79)) && code.due(at(80)));
        code.answered("stop".into(), 0, at(81));
        assert!(!code.due(at(500)));
        assert!(!code.may_check(at(auth::PROFILE_CODE_SECONDS)));
    }
}
