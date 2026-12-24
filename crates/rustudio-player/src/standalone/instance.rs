//! One game server process, started by the hub. It reads the token key from
//! its first stdin line, then `kick ID` and `stop` lines. A closed stdin means
//! the hub is gone: the server saves and leaves, or is ended if it cannot.

use std::collections::HashMap;
use std::io::BufRead;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustudio_account::cloud::{CloudOrigin, CreatorKind};
use rustudio_core::doc::Document;
use rustudio_standalone::auth::{unix_now, TokenKey};
use rustudio_standalone::hub;
use rustudio_standalone::manifest::parse_hash;
use rustudio_standalone::package::{self, GameConfig, Package, PackageKind, PLACE_FILE};
use rustudio_standalone::protocol::{Profile, ToClient, ToServer, LINK_KEY};

use super::store::{self, Store};
use crate::game::{Game, GameHost};
use crate::play::network::{Network, ServerPolicy};
use crate::play::PlayerIdentity;
use crate::play_link::{Link, Listener, PublicLimits};

const TICK: Duration = Duration::from_micros(16_667);
/// What a server whose hub is gone gets to save in.
const ORPHAN_TIMEOUT: Duration = Duration::from_secs(10);
static ORPHANED: AtomicBool = AtomicBool::new(false);
const ENTER_TIMEOUT: Duration = Duration::from_secs(5);
/// Links that have not entered: in all, and from one address. They have their
/// own room beside the players' so they cannot keep players out.
const MAX_WAITING: usize = 32;
const MAX_WAITING_PER_SOURCE: usize = 4;
/// Largest frame a player may send to a game server.
const PLAYER_FRAME: usize = 2 * 1024 * 1024;

enum Order {
    Kick(u64),
    Stop,
}

struct Host;

impl GameHost for Host {
    fn end_test(&mut self, _: String, _: &[rustudio_core::log::LogLine]) {}
}

/// The place, read from memory: no copy of it goes to disk.
fn open_place(bytes: Vec<u8>, config: &GameConfig) -> Result<Document, String> {
    let mut doc = Document::from_place_bytes_owned(bytes, config.game_name.clone())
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
    Ok(doc)
}

struct Running {
    game: Game,
    host: Host,
    net: Network,
    ctx: egui::Context,
    last: Instant,
}

impl Running {
    fn tick(&mut self) -> Result<(), String> {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        rustudio_core::sim_clock::advance();
        self.ctx.begin_pass(egui::RawInput::default());
        self.game.frame_no += 1;
        self.game.poll_assets();
        let step = self.game.play_step(dt);
        let result = self.net.tick(&mut self.game, &mut self.host, &self.ctx, step, false);
        self.game.scene.sync(&mut self.game.doc);
        self.ctx.end_pass().textures_delta.clear();
        for line in self.game.log.drain(..) {
            eprintln!("{}", line.text);
        }
        self.game.log_drained = 0;
        result
    }

    /// Removes a peer's Player and drops its connection.
    fn kick(&mut self, peer: u64) {
        let slot = self.game.play.as_ref().and_then(|s| s.client_ids.iter().position(|&id| id == peer));
        if let Some(slot) = slot {
            self.game.remove_play_client(slot, &mut self.host);
        }
    }

    /// PlayerRemoving, then BindToClose, then the session ends.
    fn close(&mut self) {
        self.game.request_stop(&mut self.host);
        let until = Instant::now() + Duration::from_secs(32);
        // Never tick a stopped game: the host would start a new session.
        while self.game.play.is_some() && !self.game.close_finished() && Instant::now() < until {
            if let Err(e) = self.tick() {
                eprintln!("closing: {e}");
                break;
            }
            std::thread::sleep(TICK);
        }
        if self.game.play.is_some() {
            self.game.stop_play(&mut self.host);
        }
    }
}

fn read_orders(orders: mpsc::Sender<Order>) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let order = match line.trim().split_once(' ') {
                Some(("kick", id)) => id.parse().ok().map(Order::Kick),
                _ => (line.trim() == "stop").then_some(Order::Stop),
            };
            match order {
                Some(order) => {
                    if orders.send(order).is_err() {
                        return;
                    }
                }
                None => eprintln!("unknown order"),
            }
        }
        ORPHANED.store(true, Ordering::Relaxed);
        let _ = orders.send(Order::Stop);
        // Here and not in the game loop, which may be what is stuck. A
        // restarted hub needs the port.
        std::thread::sleep(ORPHAN_TIMEOUT);
        eprintln!("the hub is gone, ending this server");
        std::process::exit(1);
    });
}

pub fn run(game_file: &Path, slot: u32, port: u16, data: &Path) -> Result<(), String> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
    let key = TokenKey::from_bytes(parse_hash(line.trim()).ok_or("no token key on stdin")?);
    let (orders_tx, orders) = mpsc::channel();
    read_orders(orders_tx);

    let secrets = hub::certificate(data)?;
    let Package { kind, config, mut files } = package::read_from_exe(game_file)?;
    if kind != PackageKind::Game {
        return Err("that file is not a game package".into());
    }
    config.validate()?;
    let place = files.remove(PLACE_FILE).ok_or("the game package has no place")?;
    super::start_engine(&config, files);
    // DataStores are per game; who is where is the hub's.
    store::install(&data.join("games").join(format!("{}.db", config.game_id)))?;
    let presence = Store::open(&data.join("hub.db"))?;
    let max_players = config.max_players as usize;

    let mut game = Game::new(None);
    game.keep_game_settings = false;
    game.allow_multi_window = false;
    game.doc = open_place(place, &config)?;
    let net = Network::host_dedicated(ServerPolicy { max_players });
    let mut server = Running { game, host: Host, net, ctx: egui::Context::default(), last: Instant::now() };
    server.tick()?;
    if server.game.play.is_none() {
        return Err("the game did not start".into());
    }
    let limits =
        PublicLimits { per_source: 16, total: max_players + MAX_WAITING + 16, max_frame: PLAYER_FRAME };
    let listener = Listener::bind_identity(
        SocketAddr::from((super::server::bind_ip(), port)),
        secrets.cert_der,
        secrets.key_der,
        LINK_KEY,
        limits,
    )
    .map_err(|e| format!("UDP port {port}: {e}"))?;
    eprintln!("{} server {slot} ready on port {port}", config.game_id);

    let mut waiting: Vec<Waiting<Link>> = Vec::new();
    let mut users: HashMap<u64, u64> = HashMap::new();
    let mut heartbeat: Option<Instant> = None;
    let mut next = Instant::now();
    'game: loop {
        while let Ok(order) = orders.try_recv() {
            match order {
                Order::Kick(user) => {
                    if let Some(peer) = users.remove(&user) {
                        server.kick(peer);
                        presence.remove_player(user, slot)?;
                        heartbeat = None;
                    }
                }
                Order::Stop => break 'game,
            }
        }
        while let Some(link) = listener.accept() {
            let source = link.peer_ip();
            park(&mut waiting, link, source);
        }
        let mut i = 0;
        while i < waiting.len() {
            let frame = match waiting[i].link.recv() {
                Ok(Some(frame)) => frame,
                Ok(None) if waiting[i].since.elapsed() < ENTER_TIMEOUT => {
                    i += 1;
                    continue;
                }
                _ => {
                    waiting.remove(i);
                    continue;
                }
            };
            let link = waiting.remove(i).link;
            match enter(&mut server, &presence, &key, slot, max_players, &mut users, link, &frame) {
                Ok(()) => heartbeat = None,
                Err(e) => eprintln!("refused a join: {e}"),
            }
        }
        server.tick()?;
        // game:Shutdown() ends the session.
        if server.game.play.is_none() {
            break;
        }
        let alive = server.net.peer_ids();
        let gone: Vec<u64> = users.iter().filter(|(_, p)| !alive.contains(p)).map(|(u, _)| *u).collect();
        for user in gone {
            users.remove(&user);
            presence.remove_player(user, slot)?;
            heartbeat = None;
        }
        if heartbeat.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            heartbeat = Some(Instant::now());
            if let Err(e) = presence.upsert_instance(slot, port, users.len() as u32) {
                eprintln!("{e}");
            }
        }
        next += TICK;
        match next.checked_duration_since(Instant::now()) {
            Some(wait) => std::thread::sleep(wait),
            None => next = Instant::now(),
        }
    }
    drop(listener);
    server.close();
    // A restarted hub may already use this slot.
    if !ORPHANED.load(Ordering::Relaxed) {
        presence.remove_instance(slot)?;
    }
    eprintln!("{} server {slot} closed", config.game_id);
    Ok(())
}

struct Waiting<L> {
    link: L,
    source: IpAddr,
    since: Instant,
}

/// Holds a link until it sends its ticket. An address over its share loses its
/// own oldest link; a full list loses the oldest of all. A real player sends
/// the ticket at once, so is rarely the oldest.
fn park<L>(waiting: &mut Vec<Waiting<L>>, link: L, source: IpAddr) {
    let theirs = waiting.iter().filter(|w| w.source == source).count();
    if theirs >= MAX_WAITING_PER_SOURCE {
        if let Some(i) = waiting.iter().position(|w| w.source == source) {
            waiting.remove(i);
        }
    } else if waiting.len() >= MAX_WAITING {
        waiting.remove(0);
    }
    waiting.push(Waiting { link, source, since: Instant::now() });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_cannot_fill_the_waiting_list() {
        let flood = IpAddr::from([10, 0, 0, 1]);
        let mut waiting = Vec::new();
        for n in 0..100 {
            park(&mut waiting, n, flood);
        }
        assert_eq!(waiting.len(), MAX_WAITING_PER_SOURCE);
        park(&mut waiting, 1000, IpAddr::from([10, 0, 0, 2]));
        assert!(waiting.iter().any(|w| w.link == 1000));
    }
}

/// The first frame on a game link: a ticket from the lobby, or nothing.
#[allow(clippy::too_many_arguments)]
fn enter(
    server: &mut Running,
    presence: &Store,
    key: &TokenKey,
    slot: u32,
    max_players: usize,
    users: &mut HashMap<u64, u64>,
    link: Link,
    frame: &[u8],
) -> Result<(), String> {
    let refuse = |link: Link, why: &str| {
        let _ = super::send(&link, &ToClient::Error { message: why.to_string() });
        Err(why.to_string())
    };
    let ticket = match serde_json::from_slice::<ToServer>(frame) {
        Ok(ToServer::Enter { ticket }) if frame.len() <= 4096 => ticket,
        _ => return refuse(link, "expected a join ticket"),
    };
    let Some(ticket) = key.verify_ticket(&ticket, slot, unix_now()) else {
        return refuse(link, "the join ticket is not valid here");
    };
    if !presence.use_ticket(&ticket.nonce, ticket.expires)? {
        return refuse(link, "the join ticket was already used");
    }
    let profile: Profile = ticket.profile;
    let Ok(user_id) = i64::try_from(profile.user_id) else {
        return refuse(link, "bad user id");
    };
    // The newer join replaces the older.
    let replaced = users.remove(&profile.user_id);
    if let Some(peer) = replaced {
        server.kick(peer);
        presence.remove_player(profile.user_id, slot)?;
    }
    // A kicked peer stays listed until `admit` runs.
    if server.net.peer_ids().iter().filter(|&&p| Some(p) != replaced).count() >= max_players {
        return refuse(link, "that server is full");
    }
    super::send(&link, &ToClient::Entered)?;
    let identity =
        PlayerIdentity { user_id, name: profile.name.clone(), display_name: profile.display_name.clone() };
    let peer = server.net.admit(&mut server.game, &mut server.host, link, identity)?;
    users.insert(profile.user_id, peer);
    presence.record_player(&profile, slot)
}
