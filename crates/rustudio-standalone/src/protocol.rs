//! Messages between a player client and a hub, as JSON frames on the encrypted
//! link. Asset bytes travel as binary frames ([`crate::manifest::chunk_frame`]).
//!
//! Lobby link (UDP hub port): Hello, Challenge, Resume or ProfileCodeStart
//! and ProfileCodeCheck, SignedIn, then ListGames, Manifest, Blob and Join.
//! Game link (an instance's port): the client's first frame is `Enter`, the
//! server answers `Entered` or `Error`, and replication follows.

use serde::{Deserialize, Serialize};

use crate::package::AssetMode;

pub const PROTOCOL_VERSION: u32 = 4;

/// The link's admission key. Every client has it, so it protects nothing:
/// the hub's certificate authenticates the hub, sign-in and tickets the player.
pub const LINK_KEY: [u8; 16] = *b"rustudio-hub-v02";

/// Largest frame a hub reads on a lobby link.
pub const LOBBY_FRAME: usize = 8 * 1024;
/// Largest frame a client reads on a lobby link.
pub const HUB_FRAME: usize = 4 << 20;

/// Links a client downloads over at once, the lobby's among them. Below what a
/// hub takes from one address (8), so a second player behind it can still join.
pub const DOWNLOAD_LINKS: usize = 6;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum ToServer {
    Hello { version: u32 },
    /// Start a profile-code sign-in for `username`. Both sides derive the code.
    ProfileCodeStart { username: String },
    /// Look for the code on the profile now.
    ProfileCodeCheck,
    /// A session token from an earlier sign-in to this hub.
    Resume { session: String },
    ListGames,
    /// A game's picture, answered with one chunk frame.
    Icon { game: String },
    Manifest { game: String, page: u32 },
    /// One chunk of a file named in a manifest.
    Blob { sha256: String, offset: u64 },
    /// `server` None picks any with room. `follow` picks a friend's server.
    Join { game: String, server: Option<u32>, follow: Option<u64> },
    Enter { ticket: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub user_id: u64,
    pub name: String,
    pub display_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerEntry {
    pub id: u32,
    pub players: u32,
    /// Friends of the asking player who are in this server.
    pub friends: Vec<Profile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GameEntry {
    pub id: String,
    pub name: String,
    pub place_id: u64,
    pub universe_id: u64,
    pub players: u32,
    pub max_players: u32,
    pub max_servers: u32,
    pub asset_mode: AssetMode,
    pub servers: Vec<ServerEntry>,
    #[serde(default)]
    pub icon: Option<IconRef>,
}

/// A game's picture: a small PNG.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IconRef {
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
}

/// A file the hub offers for one game.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetEntry {
    /// "asset/<id>" or "asset/<id>_v<version>".
    pub key: String,
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum ToClient {
    /// `challenge` is bound to this connection's certificate by both sides
    /// (`auth::profile_code`). It is never used as sent.
    Challenge { name: String, challenge: String },
    /// The hub found the user. The code is the client's to derive.
    ProfileCode { user_id: u64, name: String, expires_in: u64 },
    /// Not signed in yet: why, and how long to wait before checking again
    /// (0 when checking again cannot help).
    CodeCheck { message: String, retry_seconds: u32 },
    SignedIn { profile: Profile, session: String },
    Games { games: Vec<GameEntry> },
    Manifest { game: String, page: u32, pages: u32, assets: Vec<AssetEntry> },
    /// Every download slot is taken; ask again shortly.
    Busy,
    /// Connect to the hub's host on `port` and send `Enter` with `ticket`.
    JoinReady { server: u32, port: u16, ticket: String },
    Entered,
    Error { message: String },
}
