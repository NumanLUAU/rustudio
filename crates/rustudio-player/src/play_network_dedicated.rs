//! A server with no local player: admitted links become real players.
use super::*;
use crate::play::PlayerIdentity;
use rustudio_engine::avatar::AvatarLook;
use std::sync::mpsc;

/// How long a join waits for the player's avatar before using the default body.
const AVATAR_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) struct ServerPolicy {
    pub max_players: usize,
}

struct Admitted {
    identity: PlayerIdentity,
    look: Option<AvatarLook>,
    fetch: Option<(mpsc::Receiver<Option<AvatarLook>>, std::time::Instant)>,
}

/// The dedicated part of a `PlaySession`.
pub(in crate::play) struct Session {
    pub max_players: usize,
    /// Handed to the next client slot.
    pending: Option<Admitted>,
    players: HashMap<u64, Admitted>,
}

impl Session {
    fn new(max_players: usize) -> Self {
        Self { max_players, pending: None, players: HashMap::new() }
    }

    /// Gives the pending identity to client `id`; returns its name and UserId.
    pub fn bind(&mut self, id: u64) -> Option<(String, i64)> {
        let admitted = self.pending.take()?;
        let out = (admitted.identity.name.clone(), admitted.identity.user_id);
        self.players.insert(id, admitted);
        Some(out)
    }

    pub fn identity(&self, id: u64) -> Option<&PlayerIdentity> {
        self.players.get(&id).map(|p| &p.identity)
    }

    pub fn look(&self, id: u64) -> Option<&AvatarLook> {
        self.players.get(&id)?.look.as_ref()
    }

    #[cfg(test)]
    pub fn set_look(&mut self, id: u64, look: AvatarLook) {
        if let Some(p) = self.players.get_mut(&id) {
            p.look = Some(look);
        }
    }

    /// Whether client `id` can join now: its avatar is in or given up on.
    pub fn ready(&mut self, id: u64) -> bool {
        let Some(player) = self.players.get_mut(&id) else { return true };
        let Some((fetch, since)) = &player.fetch else { return true };
        match fetch.try_recv() {
            Ok(look) => player.look = look,
            Err(mpsc::TryRecvError::Disconnected) => {}
            Err(mpsc::TryRecvError::Empty) if since.elapsed() < AVATAR_WAIT => return false,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        player.fetch = None;
        true
    }
}

/// Starts looking up a user's avatar, without any Roblox session.
fn fetch_look(user_id: u64) -> Option<mpsc::Receiver<Option<AvatarLook>>> {
    if cfg!(test) || rustudio_core::assets::offline() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("avatar".into())
        .spawn(move || {
            let look = rustudio_account::avatar::fetch_avatar(user_id).map_err(|e| e.to_string()).and_then(|info| {
                let nobody: rustudio_core::assets::SharedClient = Default::default();
                rustudio_engine::avatar::look_from_info(&nobody, user_id, &info, &mut |line| eprintln!("{line}"))
            });
            let _ = tx.send(look.map_err(|e| eprintln!("Avatar of user {user_id}: {e}")).ok());
        })
        .ok()?;
    Some(rx)
}

pub(crate) struct Dedicated {
    policy: ServerPolicy,
    pub(super) peers: Vec<Peer>,
    started: bool,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 64 && !name.chars().any(char::is_control)
}

impl Dedicated {
    pub(super) fn new(policy: ServerPolicy) -> Self {
        Self { policy, peers: Vec::new(), started: false }
    }

    /// Starts the server's scripts with no players. Once only: a game that
    /// shut itself down stays down.
    pub(super) fn start(&mut self, game: &mut Game, host: &mut dyn GameHost) -> Result<(), String> {
        if self.started {
            return Ok(());
        }
        let max = self.policy.max_players.max(1);
        game.play_shows_client = false;
        game.doc.ensure_services();
        if let Some(players) = game.doc.find_child(game.doc.dom.root_ref(), "Players") {
            game.doc.set_prop_live(players, ustr("MaxPlayers"), Variant::Int32(max as i32));
        }
        game.start_play_multi(0, host, false, None);
        let s = game.play.as_mut().ok_or("Unable to start Play server")?;
        s.dedicated = Some(Box::new(Session::new(max)));
        self.started = true;
        Ok(())
    }

    /// Drops peers whose player already left the session.
    fn forget_gone(&mut self, game: &mut Game) {
        let Some(s) = game.play.as_mut() else {
            self.peers.clear();
            return;
        };
        self.peers.retain_mut(|peer| {
            let live = s.client_ids.contains(&peer.id);
            if !live {
                peer.bodies.release(s);
            }
            live
        });
        // (a peer whose link failed is already out of `peers`)
        if let Some(d) = s.dedicated.as_mut() {
            d.players.retain(|id, _| s.client_ids.contains(id));
        }
    }

    pub(super) fn admit(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        link: Link,
        identity: PlayerIdentity,
    ) -> Result<u64, String> {
        if identity.user_id <= 0 || !valid_name(&identity.name) || !valid_name(&identity.display_name) {
            return Err("invalid player identity".into());
        }
        self.start(game, host)?;
        self.forget_gone(game);
        let s = game.play.as_mut().filter(|s| s.closing.is_none()).ok_or("the server is closing")?;
        let session = s.dedicated.as_mut().ok_or("not a dedicated session")?;
        if self.peers.len() >= session.max_players {
            return Err("that server is full".into());
        }
        if session.players.values().any(|p| p.identity.user_id == identity.user_id) {
            return Err("that player is already in this server".into());
        }
        let fetch = fetch_look(identity.user_id as u64).map(|rx| (rx, std::time::Instant::now()));
        session.pending = Some(Admitted { identity, look: None, fetch });
        let slot = game.add_play_slot(host, true);
        let id = slot.and_then(|slot| game.play.as_ref()?.client_ids.get(slot).copied());
        let Some(id) = id else {
            if let Some(d) = game.play.as_mut().and_then(|s| s.dedicated.as_mut()) {
                d.pending = None;
            }
            return Err("unable to add the player".into());
        };
        let mut peer = Peer::new(id, PeerLink::Quic(link));
        peer.strict = Some(Default::default());
        peer.bodies.strict = true;
        self.peers.push(peer);
        Ok(id)
    }

    /// Disconnects kicked players, after the tick that told them.
    pub(super) fn drop_kicked(&mut self, game: &mut Game, host: &mut dyn GameHost) {
        self.forget_gone(game);
        let kicked: Vec<u64> = match game.play.as_ref() {
            Some(s) => self.peers.iter().map(|p| p.id).filter(|&id| s.client_kicked(id)).collect(),
            None => return,
        };
        for id in kicked {
            let slot = game.play.as_ref().and_then(|s| s.client_ids.iter().position(|&c| c == id));
            if let Some(slot) = slot {
                game.remove_play_client(slot, host);
            }
        }
        self.forget_gone(game);
    }
}
