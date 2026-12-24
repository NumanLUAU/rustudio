//! What a hub and a player client agree on outside the link: hub settings and
//! certificate, the address a player types, the web portal's JSON, and the
//! hubs a client remembers.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::identity::{self, ServerSecrets};
use crate::manifest::{hex, parse_hash, Hash};

pub const DEFAULT_PORT: u16 = 53640;

/// `hub.json` in the hub's data folder. The Roblox API key is not in it: see
/// `auth::load_api_key`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HubSettings {
    pub name: String,
    /// TCP portal and UDP lobby. Game servers use the UDP ports above it.
    pub port: u16,
    /// Where the `.rsgame` files are; `games` in the data folder when unset.
    pub games_dir: Option<PathBuf>,
    /// Game server processes running at once, over all games.
    pub max_instances: u32,
    /// Host name or address shown in the connect address.
    pub public_host: Option<String>,
    /// Ask the router to forward the ports over UPnP.
    pub upnp: bool,
    /// Start the hub when the owner signs in to Windows.
    pub start_on_sign_in: bool,
    /// The setup steps were finished once, so the hub starts at launch.
    pub setup_done: bool,
}

impl Default for HubSettings {
    fn default() -> Self {
        Self {
            name: "rustudio hub".into(),
            port: DEFAULT_PORT,
            games_dir: None,
            max_instances: 32,
            public_host: None,
            upnp: false,
            start_on_sign_in: false,
            setup_done: false,
        }
    }
}

impl HubSettings {
    pub fn load(path: &Path) -> Result<Self, String> {
        let at = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| at(&e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(at(&e)),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() || self.name.len() > 100 || self.name.chars().any(char::is_control) {
            return Err("the hub needs a name of at most 100 characters".into());
        }
        if self.port == 0 || self.max_instances == 0 || u32::from(self.port) + self.max_instances > u32::from(u16::MAX) {
            return Err("port and max instances must be at least 1 and add up to at most 65535".into());
        }
        Ok(())
    }
}

/// Writes a file only its owner can read (on Windows the folder's own
/// permissions apply).
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The hub's certificate, made on first run. A damaged or half present pair is
/// an error: a new certificate would lock every client out.
pub fn certificate(data: &Path) -> Result<ServerSecrets, String> {
    let (cert, key) = (data.join("hub.cert.der"), data.join("hub.key.der"));
    if !cert.exists() && !key.exists() {
        let made = identity::generate()?;
        write_private(&key, &made.key_der)?;
        write_private(&cert, &made.cert_der)?;
        return Ok(made);
    }
    let read = |p: &Path| {
        std::fs::read(p)
            .ok()
            .filter(|b| !b.is_empty())
            .ok_or_else(|| format!("{}: missing or empty; restore it, or delete both hub.*.der files", p.display()))
    };
    Ok(ServerSecrets { cert_der: read(&cert)?, key_der: read(&key)? })
}

// ------------------------------------------------------------------ address

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubAddress {
    /// "host:port" of the UDP lobby.
    Direct { host_port: String, pin: Option<Hash> },
    /// The web portal's base URL, without a trailing slash.
    Web { url: String, pin: Option<Hash> },
}

impl HubAddress {
    /// [`Self::parse`] with the client's separate fingerprint field, which may
    /// be empty. A filled field wins over one in the address.
    pub fn parse_with(address: &str, fingerprint: &str) -> Result<Self, String> {
        let mut parsed = Self::parse(address)?;
        if let Some(typed) = parse_fingerprint(fingerprint)? {
            match &mut parsed {
                Self::Direct { pin, .. } | Self::Web { pin, .. } => *pin = Some(typed),
            }
        }
        Ok(parsed)
    }

    /// `host:port` or `http(s)://webhost[:port]`. Text from older hubs with
    /// `#<fingerprint>` on the end is still accepted.
    pub fn parse(text: &str) -> Result<Self, String> {
        let bad = || "enter host:port or http(s)://webhost".to_string();
        let text = text.trim();
        let (address, pin) = match text.split_once('#') {
            Some((a, f)) => (a, Some(parse_fingerprint(f)?.ok_or(BAD_FINGERPRINT)?)),
            None => (text, None),
        };
        if address.is_empty() || address.len() > 255 || address.chars().any(|c| c.is_control() || c == ' ') {
            return Err(bad());
        }
        let lower = address.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("http://").or_else(|| lower.strip_prefix("https://")) {
            if rest.trim_end_matches('/').is_empty() || rest.contains(['@', '?']) {
                return Err(bad());
            }
            return Ok(Self::Web { url: lower.trim_end_matches('/').to_string(), pin });
        }
        let (host, port) = lower.rsplit_once(':').ok_or_else(bad)?;
        if host.is_empty() || host.contains(['/', '@']) || !port.parse::<u16>().is_ok_and(|p| p != 0) {
            return Err(bad());
        }
        Ok(Self::Direct { host_port: lower, pin })
    }

    /// What a remembered fingerprint is stored under.
    pub fn name(&self) -> &str {
        match self {
            Self::Direct { host_port, .. } => host_port,
            Self::Web { url, .. } => url,
        }
    }

    pub fn pin(&self) -> Option<Hash> {
        match self {
            Self::Direct { pin, .. } | Self::Web { pin, .. } => *pin,
        }
    }
}

const BAD_FINGERPRINT: &str = "the fingerprint must be 64 hex digits";

/// None when nothing was typed. Colons and spaces between digits are ignored.
pub fn parse_fingerprint(text: &str) -> Result<Option<Hash>, String> {
    let digits: String = text.chars().filter(|c| *c != ':' && !c.is_whitespace()).collect();
    if digits.is_empty() {
        return Ok(None);
    }
    parse_hash(&digits.to_ascii_lowercase()).map(Some).ok_or_else(|| BAD_FINGERPRINT.into())
}

/// The host of a web portal URL, keeping IPv6 brackets.
pub fn web_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    let host = match authority.strip_prefix('[') {
        Some(v6) => &authority[..v6.find(']')? + 2],
        None => authority.split(':').next()?,
    };
    (!host.is_empty()).then_some(host)
}

/// Whether the certificate a hub showed may be used. `vouched` is a
/// fingerprint the player typed or an https portal gave; it wins over memory.
/// Without it the remembered one must still match, and a new hub is trusted.
pub fn accept_fingerprint(vouched: Option<Hash>, remembered: Option<Hash>, seen: Hash) -> Result<(), String> {
    match (vouched, remembered) {
        (Some(want), _) if want != seen => Err(format!(
            "this is not the hub you asked for, so the connection was stopped. Check the Fingerprint \
             field under Advanced options. Expected {}, got {}",
            hex(&want),
            hex(&seen)
        )),
        (Some(_), _) | (None, None) => Ok(()),
        (None, Some(old)) if old == seen => Ok(()),
        (None, Some(old)) => Err(format!(
            "THE HUB'S CERTIFICATE HAS CHANGED, so the connection was stopped. Someone may be \
             impersonating it. Remembered {}, got {}. If the owner confirms the new one, enter it \
             in the Fingerprint field under Advanced options: {}",
            hex(&old),
            hex(&seen),
            hex(&seen)
        )),
    }
}

// ------------------------------------------------------------------- portal

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PortalGame {
    pub id: String,
    pub name: String,
    pub players: u32,
    pub servers: u32,
    pub max_players: u32,
    pub max_servers: u32,
}

/// `GET /api/info`. Public: nothing secret, no player names.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PortalInfo {
    pub name: String,
    pub protocol: u32,
    pub fingerprint: String,
    pub udp_port: u16,
    pub players: u32,
    #[serde(default)]
    pub games: Vec<PortalGame>,
}

const MAX_INFO: u64 = 512 * 1024;

pub fn fetch_info(url: &str) -> Result<PortalInfo, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .max_redirects(0)
        .build()
        .new_agent();
    let fail = |e: &dyn std::fmt::Display| format!("{url}: {e}");
    let mut response = agent.get(format!("{url}/api/info")).call().map_err(|e| fail(&e))?;
    let mut body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_INFO + 1)
        .read_to_end(&mut body)
        .map_err(|e| fail(&e))?;
    if body.len() as u64 > MAX_INFO || !response.status().is_success() {
        return Err(fail(&"that is not a hub's web portal"));
    }
    serde_json::from_slice(&body).map_err(|_| fail(&"that is not a hub's web portal"))
}

// ------------------------------------------------------------------- memory

#[derive(Default, Serialize, Deserialize)]
struct Known {
    /// Address to fingerprint.
    #[serde(default)]
    hubs: BTreeMap<String, String>,
    /// Fingerprint to session token, so a token only goes to the hub that
    /// issued it.
    #[serde(default)]
    sessions: BTreeMap<String, String>,
    #[serde(default)]
    last: String,
}

/// A client's memory of hubs, one private JSON file.
pub struct KnownHubs {
    pub path: PathBuf,
}

impl KnownHubs {
    fn read(&self) -> Result<Known, String> {
        match std::fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| {
                format!("{}: {e}. Delete it to forget every hub", self.path.display())
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Known::default()),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }

    fn change(&self, f: impl FnOnce(&mut Known)) -> Result<(), String> {
        let mut known = self.read()?;
        f(&mut known);
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        write_private(&self.path, &serde_json::to_vec_pretty(&known).map_err(|e| e.to_string())?)
    }

    /// An unreadable file is an error, so a damaged one cannot silently drop
    /// the fingerprints.
    pub fn fingerprint(&self, address: &str) -> Result<Option<Hash>, String> {
        match self.read()?.hubs.get(address) {
            Some(text) => parse_hash(text)
                .map(Some)
                .ok_or_else(|| format!("{}: bad fingerprint", self.path.display())),
            None => Ok(None),
        }
    }

    pub fn remember(&self, address: &str, pin: Hash) -> Result<(), String> {
        self.change(|k| {
            k.hubs.insert(address.to_string(), hex(&pin));
            k.last = address.to_string();
        })
    }

    pub fn last(&self) -> String {
        self.read().map(|k| k.last).unwrap_or_default()
    }

    pub fn session(&self, pin: &Hash) -> Option<String> {
        self.read().ok()?.sessions.get(&hex(pin)).cloned()
    }

    pub fn set_session(&self, pin: &Hash, token: Option<&str>) -> Result<(), String> {
        self.change(|k| {
            match token {
                Some(t) => k.sessions.insert(hex(pin), t.to_string()),
                None => k.sessions.remove(&hex(pin)),
            };
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Temp {
            let p = std::env::temp_dir().join(format!("rustudio-hub-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Temp(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn addresses() {
        let pin = "ab".repeat(32);
        let direct = HubAddress::parse(&format!(" Example.com:5000#{pin} ")).unwrap();
        assert_eq!(direct.name(), "example.com:5000");
        assert_eq!(direct.pin(), Some([0xab; 32]));
        assert_eq!(HubAddress::parse("[::1]:5000").unwrap().pin(), None);
        let field = format!("  {} ", "CD:".repeat(31) + "CD");
        assert_eq!(HubAddress::parse_with("h:1", &field).unwrap().pin(), Some([0xcd; 32]));
        assert_eq!(HubAddress::parse_with(&format!("h:1#{pin}"), "").unwrap().pin(), Some([0xab; 32]));
        assert_eq!(HubAddress::parse_with(&format!("h:1#{pin}"), &field).unwrap().pin(), Some([0xcd; 32]));
        assert!(HubAddress::parse_with("h:1", "12").is_err());
        let web = HubAddress::parse("HTTPS://hub.example.com/").unwrap();
        assert_eq!(web, HubAddress::Web { url: "https://hub.example.com".into(), pin: None });
        assert_eq!(web_host("http://[::1]:80/x"), Some("[::1]"));
        assert_eq!(web_host("http://a.b:8080"), Some("a.b"));
        for bad in ["", "host", "host:0", "host:x", "a b:5", "ftp://x", "http://", "http://u@h", "h:5#12", "h/x:5"] {
            assert!(HubAddress::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_changed_certificate_is_refused_unless_vouched_for() {
        let (a, b) = ([1; 32], [2; 32]);
        assert!(accept_fingerprint(None, None, a).is_ok());
        assert!(accept_fingerprint(None, Some(a), a).is_ok());
        let changed = accept_fingerprint(None, Some(a), b).unwrap_err();
        assert!(changed.contains("CHANGED") && changed.contains("Fingerprint field") && !changed.contains('#'));
        assert!(accept_fingerprint(Some(b), Some(a), b).is_ok());
        assert!(accept_fingerprint(Some(a), None, b).is_err());
    }

    #[test]
    fn memory_keeps_tokens_per_fingerprint() {
        let t = Temp::new("known");
        let known = KnownHubs { path: t.0.join("sub/hubs.json") };
        assert_eq!(known.fingerprint("a:1").unwrap(), None);
        known.remember("a:1", [1; 32]).unwrap();
        known.set_session(&[1; 32], Some("token")).unwrap();
        assert_eq!(known.fingerprint("a:1").unwrap(), Some([1; 32]));
        assert_eq!(known.session(&[1; 32]).as_deref(), Some("token"));
        assert_eq!(known.session(&[2; 32]), None);
        known.set_session(&[1; 32], None).unwrap();
        assert_eq!(known.session(&[1; 32]), None);
        assert_eq!(known.last(), "a:1");
        std::fs::write(&known.path, b"{broken").unwrap();
        assert!(known.fingerprint("a:1").is_err());
        assert!(known.remember("a:1", [2; 32]).is_err());
    }

    #[test]
    fn certificate_is_kept_and_never_silently_replaced() {
        let t = Temp::new("cert");
        let first = certificate(&t.0).unwrap();
        assert_eq!(certificate(&t.0).unwrap().cert_der, first.cert_der);
        std::fs::remove_file(t.0.join("hub.key.der")).unwrap();
        assert!(certificate(&t.0).is_err());
    }

    #[test]
    fn settings_round_trip_and_checks() {
        let t = Temp::new("settings");
        let path = t.0.join("hub.json");
        assert_eq!(HubSettings::load(&path).unwrap(), HubSettings::default());
        let mut s = HubSettings { name: "n".into(), port: 1234, ..Default::default() };
        s.save(&path).unwrap();
        assert_eq!(HubSettings::load(&path).unwrap(), s);
        assert!(s.validate().is_ok());
        // Settings from before this version still load.
        std::fs::write(&path, br#"{"name":"n","port":1234,"oauth_client_id":"1"}"#).unwrap();
        assert_eq!(HubSettings::load(&path).unwrap(), s);
        s.port = u16::MAX;
        assert!(s.validate().is_err());
    }

    /// Writes two small games for trying a hub by hand:
    /// `RUSTUDIO_TEST_GAMES=DIR cargo test -p rustudio-standalone write_test_games -- --ignored`
    #[test]
    #[ignore]
    fn write_test_games() {
        use crate::package::{self, AssetMode, GameConfig, Package, PackageKind, PLACE_FILE};
        use rbx_dom_weak::{types::Vector3, InstanceBuilder, WeakDom};

        let dir = PathBuf::from(std::env::var_os("RUSTUDIO_TEST_GAMES").expect("set RUSTUDIO_TEST_GAMES"));
        std::fs::create_dir_all(&dir).unwrap();
        let studio = crate::content::studio_folder(&|line| println!("{line}")).unwrap();
        let mut content = BTreeMap::new();
        crate::content::pack(&studio, &mut content).unwrap();
        for (id, max_players) in [("alpha", 1u32), ("beta", 4)] {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            let root = dom.root_ref();
            let workspace = dom.insert(root, InstanceBuilder::new("Workspace"));
            dom.insert(
                workspace,
                InstanceBuilder::new("SpawnLocation")
                    .with_name("SpawnLocation")
                    .with_property("Anchored", true)
                    .with_property("size", Vector3::new(64.0, 1.0, 64.0)),
            );
            let server = dom.insert(root, InstanceBuilder::new("ServerScriptService"));
            let script = format!(
                "local store = game:GetService('DataStoreService'):GetDataStore('visits')\n\
                 game:GetService('Players').PlayerAdded:Connect(function(p)\n\
                 local n = store:IncrementAsync(tostring(p.UserId), 1)\n\
                 print('{id} server: ' .. p.Name .. ' ' .. p.UserId .. ' visit ' .. n)\nend)"
            );
            dom.insert(server, InstanceBuilder::new("Script").with_property("Source", script));
            let starter = dom.insert(root, InstanceBuilder::new("StarterPlayer"));
            let scripts = dom.insert(starter, InstanceBuilder::new("StarterPlayerScripts"));
            let local = format!(
                "print('{id} client: ' .. game:GetService('Players').LocalPlayer.Name)\n\
                 print('http allowed', (pcall(function() game:GetService('HttpService'):GetAsync('http://127.0.0.1') end)))"
            );
            dom.insert(scripts, InstanceBuilder::new("LocalScript").with_property("Source", local));
            let top = dom.get_by_ref(root).unwrap().children().to_vec();
            let mut place = Vec::new();
            rbx_binary::to_writer(&mut place, &dom, &top).unwrap();

            let mut files = content.clone();
            files.insert(PLACE_FILE.to_string(), place);
            files.insert("asset/1234567".to_string(), format!("test asset of {id}").into_bytes());
            let config = GameConfig {
                game_id: id.into(),
                game_name: format!("Test {id}"),
                build_id: "test".into(),
                place_id: 1,
                universe_id: 2,
                creator_id: 3,
                creator_type: "User".into(),
                max_players,
                max_servers: 3,
                asset_mode: AssetMode::Embedded,
            };
            let out = dir.join(format!("{id}.rsgame"));
            package::write_file(&out, &Package { kind: PackageKind::Game, config, files }).unwrap();
            println!("wrote {}", out.display());
        }
    }
}
