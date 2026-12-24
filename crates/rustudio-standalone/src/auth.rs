//! Sign-in for exported games: profile codes, the server's session tokens and
//! join tickets, and the public friends list.
//!
//! A player proves an account by putting a one-time code in their profile's
//! About. Nothing here reads or sends a Roblox session cookie.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::protocol::Profile;

pub const SESSION_SECONDS: u64 = 12 * 60 * 60;
pub const TICKET_SECONDS: u64 = 60;
pub const PROFILE_CODE_SECONDS: u64 = 10 * 60;
pub const FRIENDS_CACHE_SECONDS: u64 = 60;
/// How often a client asks the hub to look for the code again. Six checks a
/// minute stays well inside the hub's limits.
pub const RECHECK_SECONDS: u32 = 10;
/// The wait after a limit, or a problem only the hub's owner can fix.
pub const BACKOFF_SECONDS: u32 = 60;

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `bytes` random bytes, base64url.
pub fn random_token(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

// ------------------------------------------------------------------ Roblox

/// The page a player edits their About on.
pub fn profile_url(user_id: u64) -> String {
    format!("https://www.roblox.com/users/{user_id}/profile")
}

pub fn open_browser(url: &str) -> Result<(), String> {
    // `cmd /c start` would cut a URL at its first '&'.
    #[cfg(windows)]
    let opened = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .env_remove(API_KEY_ENV)
        .spawn()
        .map(|_| ());
    #[cfg(not(windows))]
    let opened = rustudio_core::platform::open_url(url);
    opened.map_err(|e| format!("cannot open the browser: {e}"))
}

/// Redirects are not followed, so an API key only ever goes to the address it
/// was sent to.
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .https_only(true)
        .max_redirects(0)
        .build()
        .new_agent()
}

const RATE_LIMITED: &str = "Roblox is limiting requests, wait a minute and try again";

fn read_json(response: Result<ureq::http::Response<ureq::Body>, ureq::Error>, what: &str) -> Result<Value, String> {
    let mut response = response.map_err(|e| format!("{what}: {e}"))?;
    let status = response.status().as_u16();
    if status == 429 {
        return Err(RATE_LIMITED.into());
    }
    if !(200..300).contains(&status) {
        return Err(format!("{what}: HTTP {status}"));
    }
    let body = response.body_mut().read_to_string().map_err(|e| format!("{what}: {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("{what}: {e}"))
}

// ------------------------------------------------------------------ API key

/// Holds an Open Cloud API key for the hub's owner, only as a file in the hub's
/// data folder or in the environment. It is not part of `hub.json`, is never
/// sent to a client and is never printed, so this type has no `Debug`.
pub struct ApiKey(String);

pub const API_KEY_ENV: &str = "RUSTUDIO_API_KEY";
pub const API_KEY_FILE: &str = "roblox-api.key";
/// Where an owner makes a key.
pub const API_KEY_PAGE: &str = "https://create.roblox.com/dashboard/credentials?activeTab=ApiKeysTab";

impl ApiKey {
    /// The error never repeats what was typed.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("paste the API key first".into());
        }
        if text.len() > 8192 || !text.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("that does not look like an API key: copy the whole key, with no spaces or line breaks".into());
        }
        Ok(Self(text.to_string()))
    }
}

/// `RUSTUDIO_API_KEY`, else the key file in `data`. Read on every use, so a new
/// key works without restarting the hub.
pub fn load_api_key(data: &Path) -> Option<ApiKey> {
    std::env::var(API_KEY_ENV)
        .ok()
        .and_then(|s| ApiKey::parse(&s).ok())
        .or_else(|| ApiKey::parse(&std::fs::read_to_string(data.join(API_KEY_FILE)).ok()?).ok())
}

pub fn save_api_key(data: &Path, key: &str) -> Result<(), String> {
    let key = ApiKey::parse(key)?;
    std::fs::create_dir_all(data).map_err(|e| format!("{}: {e}", data.display()))?;
    crate::hub::write_private(&data.join(API_KEY_FILE), key.0.as_bytes())
}

/// Reads one public user with the key, to show that Roblox accepts it.
/// Blocks; run it off the UI thread.
pub fn test_api_key(key: &str) -> Result<(), String> {
    let key = ApiKey::parse(key)?;
    match roblox_get(&about_url(1), Some(&key))? {
        (200..=299, _) => Ok(()),
        (status, _) => Err(key_problem(status).message),
    }
}

fn about_url(user_id: u64) -> String {
    format!("https://apis.roblox.com/cloud/v2/users/{user_id}")
}

/// Status and body of a GET.
fn roblox_get(url: &str, key: Option<&ApiKey>) -> Result<(u16, String), String> {
    let mut request = agent().get(url);
    if let Some(key) = key {
        request = request.header("x-api-key", &key.0);
    }
    let mut response = request.call().map_err(|e| format!("cannot reach Roblox: {e}"))?;
    let status = response.status().as_u16();
    let body = response.body_mut().read_to_string().map_err(|e| format!("cannot reach Roblox: {e}"))?;
    Ok((status, body))
}

/// Why a sign-in is not complete yet, and when to look again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotYet {
    pub message: String,
    /// 0: looking again cannot help.
    pub retry_seconds: u32,
}

fn not_yet(message: impl Into<String>, retry_seconds: u32) -> NotYet {
    NotYet { message: message.into(), retry_seconds }
}

/// What an Open Cloud error status means for the person reading it.
fn key_problem(status: u16) -> NotYet {
    match status {
        401 | 403 => not_yet(
            "Roblox rejected the hub's API key, or it has expired. The hub owner has to make a new key (and, if it limits IP addresses, allow this machine's)",
            BACKOFF_SECONDS,
        ),
        429 => not_yet(RATE_LIMITED, BACKOFF_SECONDS),
        _ => not_yet(format!("Roblox answered with HTTP {status}, try again shortly"), BACKOFF_SECONDS),
    }
}

// -------------------------------------------------------------- profile codes

/// Plain words, no digits. Words that Roblox's text filter could read as
/// weapons, drugs, slang or names are left out, since a hidden word (####)
/// breaks the code.
const WORDS: [&str; 64] = [
    "apple", "river", "maple", "tiger", "cloud", "stone", "lemon", "pencil", "rocket", "garden", "window", "orange",
    "silver", "castle", "forest", "planet", "button", "candle", "bridge", "carrot", "dolphin", "engine", "feather",
    "guitar", "bucket", "island", "jacket", "kettle", "ladder", "meadow", "spoon", "ocean", "panda", "pillow",
    "rabbit", "tomato", "table", "umbrella", "valley", "wagon", "yellow", "zebra", "anchor", "basket", "cactus",
    "desert", "falcon", "glacier", "harbor", "igloo", "puzzle", "turtle", "lantern", "marble", "nickel", "olive",
    "parrot", "quilt", "muffin", "sunset", "tulip", "violin", "walnut", "blanket",
];

// Sign-in is tied to the certificate of the connection it happens on. A hub
// sends a random challenge, and the client and the hub each work out what goes
// on the profile from that challenge and the certificate they themselves see. A hub
// that passes another hub's challenge on gets a value that names its own
// certificate, which the other hub refuses.

fn bound(purpose: &str, challenge: &str, cert: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(purpose.as_bytes());
    h.update([0]);
    h.update((challenge.len() as u64).to_le_bytes());
    h.update(challenge.as_bytes());
    h.update(cert);
    h.finalize().into()
}

/// Words in a profile code, 6 bits each. A dishonest hub picks its own
/// challenge and could search for one that collides with another hub's code,
/// so the code is long enough (72 bits) to make that hopeless.
pub const CODE_WORDS: usize = 12;

/// The words a player publishes on their profile to sign in.
pub fn profile_code(challenge: &str, cert: &[u8; 32]) -> String {
    let digest = bound("rustudio profile sign-in", challenge, cert);
    let words: Vec<&str> = digest[..CODE_WORDS].iter().map(|b| WORDS[usize::from(*b) % WORDS.len()]).collect();
    words.join(" ")
}

pub fn valid_username(name: &str) -> bool {
    (3..=20).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn words(s: &str) -> String {
    let words: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    format!(" {} ", words.join(" "))
}

pub fn description_has_code(description: &str, code: &str) -> bool {
    !code.trim().is_empty() && words(description).contains(&words(code))
}

/// A profile-code sign-in in progress on one connection.
pub struct ProfileChallenge {
    pub profile: Profile,
    pub code: String,
    pub expires: u64,
}

/// The `description` of the public users endpoint. Roblox no longer sends it,
/// but it needs no key, so it is used when it is there.
fn public_description(user: &Value) -> Option<&str> {
    user.get("description")?.as_str()
}

/// The About in an Open Cloud user reply. Roblox leaves the field out when it
/// is empty or hidden from the key's owner.
fn cloud_about(status: u16, body: &str, user_id: u64) -> Result<String, NotYet> {
    if !(200..300).contains(&status) {
        return Err(key_problem(status));
    }
    let user: Value = serde_json::from_str(body)
        .map_err(|_| not_yet("Roblox sent an unreadable reply, try again shortly", BACKOFF_SECONDS))?;
    let id = user["id"].as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| user["id"].as_u64());
    if id != Some(user_id) {
        return Err(not_yet("Roblox answered about another account, try again shortly", BACKOFF_SECONDS));
    }
    Ok(user["about"].as_str().unwrap_or("").to_string())
}

fn judge(about: &str, code: &str) -> Result<(), NotYet> {
    if description_has_code(about, code) {
        Ok(())
    } else if about.trim().is_empty() {
        Err(not_yet(
            "your About is empty or not visible to everyone. Add the code to it, save, and let everyone see your About",
            RECHECK_SECONDS,
        ))
    } else {
        Err(not_yet(
            "your About has text but not the code. Paste the whole code and save. Roblox may replace words \
             with ####; if it did, get a new code",
            RECHECK_SECONDS,
        ))
    }
}

impl ProfileChallenge {
    /// `code` comes from [`profile_code`], `profile` from [`resolve_username`].
    pub fn new(profile: Profile, code: String) -> Self {
        Self { profile, code, expires: unix_now() + PROFILE_CODE_SECONDS }
    }

    /// The signed-in user once the code is on the profile. `key` is the hub
    /// owner's. Blocks.
    pub fn check(&self, key: Option<&ApiKey>) -> Result<Profile, NotYet> {
        self.check_with(unix_now(), key, roblox_get)
    }

    fn check_with(
        &self,
        now: u64,
        key: Option<&ApiKey>,
        mut get: impl FnMut(&str, Option<&ApiKey>) -> Result<(u16, String), String>,
    ) -> Result<Profile, NotYet> {
        if now >= self.expires {
            return Err(not_yet("the code has expired, get a new one", 0));
        }
        let id = self.profile.user_id;
        let mut profile = self.profile.clone();
        // No key goes to this address. A failure here is not the end: Open
        // Cloud may still answer.
        let public = get(&format!("https://users.roblox.com/v1/users/{id}"), None)
            .ok()
            .filter(|(status, _)| (200..300).contains(status))
            .and_then(|(_, body)| serde_json::from_str::<Value>(&body).ok())
            .filter(|user| user["id"].as_u64() == Some(id));
        if let Some(user) = &public {
            if user["isBanned"].as_bool() == Some(true) {
                return Err(not_yet("this account cannot be used", 0));
            }
            if let Some(fresh) = user_profile(user) {
                profile = fresh;
            }
            if let Some(description) = public_description(user) {
                return judge(description, &self.code).map(|()| profile);
            }
        }
        let key = key.ok_or_else(|| {
            not_yet(
                "this hub has no Roblox API key, so it cannot read your profile. Ask the hub owner to add one",
                BACKOFF_SECONDS,
            )
        })?;
        let (status, body) = get(&about_url(id), Some(key)).map_err(|e| not_yet(e, RECHECK_SECONDS))?;
        judge(&cloud_about(status, &body, id)?, &self.code).map(|()| profile)
    }
}

fn user_profile(user: &Value) -> Option<Profile> {
    let name = user["name"].as_str().filter(|n| !n.is_empty())?.to_string();
    Some(Profile {
        user_id: user["id"].as_u64().filter(|id| *id > 0)?,
        display_name: user["displayName"].as_str().filter(|n| !n.is_empty()).unwrap_or(&name).to_string(),
        name,
    })
}

pub const NO_SUCH_USER: &str = "no Roblox user has that name";

pub fn resolve_username(username: &str) -> Result<Profile, String> {
    let username = username.trim();
    if !valid_username(username) {
        return Err("that is not a Roblox username".into());
    }
    let reply = read_json(
        agent()
            .post("https://users.roblox.com/v1/usernames/users")
            .send_json(serde_json::json!({ "usernames": [username], "excludeBannedUsers": true })),
        "Roblox username lookup",
    )?;
    user_profile(&reply["data"][0]).ok_or_else(|| NO_SUCH_USER.into())
}

// -------------------------------------------------- session tokens and tickets

/// The server's secret for session tokens and tickets. Give instances the same
/// bytes so they can check the lobby's tickets. It never goes to a client.
#[derive(Clone)]
pub struct TokenKey([u8; 32]);

#[derive(Serialize, Deserialize)]
struct Claims {
    id: u64,
    name: String,
    display: String,
    exp: u64,
    /// Tickets only.
    #[serde(default)]
    instance: u32,
    #[serde(default)]
    nonce: String,
}

pub struct Ticket {
    pub profile: Profile,
    pub nonce: String,
    pub expires: u64,
}

const SESSION: &[u8] = b"rustudio session\0";
const TICKET: &[u8] = b"rustudio ticket\0";

impl TokenKey {
    pub fn random() -> Self {
        let mut key = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut key);
        Self(key)
    }

    pub fn from_bytes(key: [u8; 32]) -> Self {
        Self(key)
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn mac(&self, purpose: &[u8], body: &str) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.0).expect("HMAC takes any key length");
        mac.update(purpose);
        mac.update(body.as_bytes());
        mac
    }

    fn seal(&self, purpose: &[u8], claims: &Claims) -> String {
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).expect("claims serialize"));
        let tag = URL_SAFE_NO_PAD.encode(self.mac(purpose, &body).finalize().into_bytes());
        format!("{body}.{tag}")
    }

    fn open(&self, purpose: &[u8], token: &str, now: u64) -> Option<Claims> {
        if token.len() > 2048 {
            return None;
        }
        let (body, tag) = token.split_once('.')?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        self.mac(purpose, body).verify_slice(&tag).ok()?;
        let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()?;
        (now < claims.exp).then_some(claims)
    }

    pub fn session(&self, profile: &Profile, now: u64) -> String {
        self.seal(SESSION, &claims(profile, now + SESSION_SECONDS, 0, String::new()))
    }

    pub fn verify_session(&self, token: &str, now: u64) -> Option<Profile> {
        self.open(SESSION, token, now).map(profile_of)
    }

    pub fn ticket(&self, profile: &Profile, instance: u32, now: u64) -> String {
        self.seal(TICKET, &claims(profile, now + TICKET_SECONDS, instance, random_token(16)))
    }

    /// Does not check for reuse: see `UsedTickets`.
    pub fn verify_ticket(&self, token: &str, instance: u32, now: u64) -> Option<Ticket> {
        let c = self.open(TICKET, token, now)?;
        if c.instance != instance || c.nonce.is_empty() {
            return None;
        }
        Some(Ticket { nonce: c.nonce.clone(), expires: c.exp, profile: profile_of(c) })
    }
}

fn claims(p: &Profile, exp: u64, instance: u32, nonce: String) -> Claims {
    Claims { id: p.user_id, name: p.name.clone(), display: p.display_name.clone(), exp, instance, nonce }
}

fn profile_of(c: Claims) -> Profile {
    Profile { user_id: c.id, name: c.name, display_name: c.display }
}

/// The nonces an instance has already accepted.
#[derive(Default)]
pub struct UsedTickets {
    seen: HashMap<String, u64>,
}

impl UsedTickets {
    /// False if this nonce was claimed before.
    pub fn claim(&mut self, nonce: &str, expires: u64, now: u64) -> bool {
        self.seen.retain(|_, e| *e > now);
        self.seen.insert(nonce.to_string(), expires).is_none()
    }

    /// Verifies a ticket for `instance` and uses it up.
    pub fn redeem(&mut self, key: &TokenKey, token: &str, instance: u32, now: u64) -> Option<Profile> {
        let ticket = key.verify_ticket(token, instance, now)?;
        self.claim(&ticket.nonce, ticket.expires, now).then_some(ticket.profile)
    }
}

// --------------------------------------------------------------------- limits

/// At most `max` events per key in any `window` seconds.
pub struct RateLimiter<K> {
    max: usize,
    window: u64,
    max_keys: usize,
    hits: HashMap<K, VecDeque<u64>>,
}

impl<K: Hash + Eq + Clone> RateLimiter<K> {
    pub fn new(max: usize, window: u64) -> Self {
        Self { max, window, max_keys: 10_000, hits: HashMap::new() }
    }

    pub fn allow(&mut self, key: &K, now: u64) -> bool {
        let window = self.window;
        if !self.hits.contains_key(key) && self.hits.len() >= self.max_keys {
            self.hits.retain(|_, q| q.back().is_some_and(|t| t + window > now));
            if self.hits.len() >= self.max_keys {
                return false;
            }
        }
        let q = self.hits.entry(key.clone()).or_default();
        while q.front().is_some_and(|t| t + window <= now) {
            q.pop_front();
        }
        if q.len() >= self.max {
            return false;
        }
        q.push_back(now);
        true
    }
}

/// A fixed number of tries, such as profile-code checks on one connection.
pub struct Attempts(u32);

impl Attempts {
    pub fn new(max: u32) -> Self {
        Self(max)
    }

    /// Uses one try; false once none are left.
    pub fn take(&mut self) -> bool {
        let left = self.0 > 0;
        self.0 = self.0.saturating_sub(1);
        left
    }
}

// -------------------------------------------------------------------- friends

type Friends = Result<Arc<HashSet<u64>>, String>;

/// Friend ids from the public endpoint, kept briefly.
#[derive(Default)]
pub struct FriendCache {
    cached: Mutex<HashMap<u64, (u64, Friends)>>,
}

impl FriendCache {
    /// Blocks on a cache miss.
    pub fn friend_ids(&self, user_id: u64) -> Friends {
        self.friend_ids_with(user_id, unix_now(), fetch_friend_ids)
    }

    fn friend_ids_with(&self, user_id: u64, now: u64, fetch: impl FnOnce(u64) -> Result<HashSet<u64>, String>) -> Friends {
        let lock = || self.cached.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((until, friends)) = lock().get(&user_id) {
            if *until > now {
                return friends.clone();
            }
        }
        let friends = fetch(user_id).map(Arc::new);
        // A failure is kept a shorter time, so a refresh cannot hammer Roblox.
        let until = now + if friends.is_ok() { FRIENDS_CACHE_SECONDS } else { 15 };
        let mut cached = lock();
        cached.retain(|_, (until, _)| *until > now);
        cached.insert(user_id, (until, friends.clone()));
        friends
    }
}

/// Ids only: the endpoint no longer fills in names.
pub fn fetch_friend_ids(user_id: u64) -> Result<HashSet<u64>, String> {
    let url = format!("https://friends.roblox.com/v1/users/{user_id}/friends");
    let reply = read_json(agent().get(&url).call(), "Roblox friends")?;
    let data = reply["data"].as_array().ok_or("Roblox friends: unexpected reply")?;
    Ok(data.iter().filter_map(|f| f["id"].as_u64()).filter(|id| *id > 0).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn someone() -> Profile {
        Profile { user_id: 156, name: "builderman".into(), display_name: "Builder".into() }
    }

    #[test]
    fn session_tokens_reject_tamper_expiry_and_other_keys() {
        let key = TokenKey::random();
        let token = key.session(&someone(), NOW);
        assert_eq!(key.verify_session(&token, NOW + 60).unwrap().user_id, 156);
        assert!(key.verify_session(&token, NOW + SESSION_SECONDS).is_none());
        assert!(TokenKey::random().verify_session(&token, NOW).is_none());

        let (body, tag) = token.split_once('.').unwrap();
        let forged = String::from_utf8(URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap().replace("156", "157");
        assert!(key.verify_session(&format!("{}.{tag}", URL_SAFE_NO_PAD.encode(forged)), NOW).is_none());
        assert!(key.verify_session(body, NOW).is_none());
        // A session token is not a ticket, nor the reverse.
        assert!(key.verify_ticket(&token, 0, NOW).is_none());
        assert!(key.verify_session(&key.ticket(&someone(), 1, NOW), NOW).is_none());
    }

    #[test]
    fn tickets_work_once_on_their_own_instance() {
        let key = TokenKey::random();
        let mut used = UsedTickets::default();
        let ticket = key.ticket(&someone(), 3, NOW);
        assert!(used.redeem(&key, &ticket, 4, NOW).is_none());
        assert!(used.redeem(&key, &ticket, 3, NOW + TICKET_SECONDS).is_none());
        assert_eq!(used.redeem(&key, &ticket, 3, NOW + 1).unwrap().user_id, 156);
        assert!(used.redeem(&key, &ticket, 3, NOW + 2).is_none(), "replay");
        assert!(used.redeem(&key, &key.ticket(&someone(), 3, NOW), 3, NOW).is_some());
    }

    #[test]
    fn a_relayed_profile_code_is_refused() {
        let (honest, dishonest) = ([1u8; 32], [2u8; 32]);
        let challenge = "from-the-honest-hub";
        // The dishonest hub passes the challenge on. The player's client binds
        // it to the certificate it is really connected to.
        let published = profile_code(challenge, &dishonest);
        assert!(!description_has_code(&published, &profile_code(challenge, &honest)));
        assert_ne!(profile_code("another", &honest), profile_code(challenge, &honest));
    }

    #[test]
    fn code_words_are_distinct_and_long_enough() {
        let distinct: HashSet<&str> = WORDS.iter().copied().collect();
        assert_eq!(distinct.len(), 64);
        assert!(WORDS.iter().all(|w| w.bytes().all(|b| b.is_ascii_lowercase())));
        assert_eq!(CODE_WORDS * 6, 72);
        let code = profile_code("c", &[7; 32]);
        assert_eq!(code.split(' ').count(), CODE_WORDS);
        assert!(description_has_code(&format!("hi!\nCode: {}.", code.to_uppercase()), &code));
        assert!(!description_has_code("anything", ""));
        assert!(!description_has_code("pineapple river", "apple river"));
        assert!(!valid_username("a b") && !valid_username("ab") && valid_username("a_b"));
    }

    /// Runs a check against canned replies: (public, cloud).
    fn check(public: Value, cloud: (u16, Value), key: bool) -> Result<Profile, NotYet> {
        let challenge = ProfileChallenge { profile: someone(), code: "apple river".into(), expires: NOW + 1 };
        let key = key.then(|| ApiKey::parse("secret-key").unwrap());
        challenge.check_with(NOW, key.as_ref(), |url, sent| {
            if url.starts_with("https://apis.roblox.com/cloud/v2/users/156") {
                assert!(sent.is_some());
                Ok((cloud.0, cloud.1.to_string()))
            } else {
                assert_eq!(url, "https://users.roblox.com/v1/users/156");
                assert!(sent.is_none(), "the key only goes to Open Cloud");
                Ok((200, public.to_string()))
            }
        })
    }

    #[test]
    fn the_description_is_read_where_roblox_still_has_it() {
        let json = |v: &str| serde_json::from_str::<Value>(v).unwrap();
        let bare = json(r#"{"id":156,"name":"builderman","displayName":"B"}"#);
        let about = |text: &str| (200, serde_json::json!({ "id": "156", "about": text }));
        let none = (500, Value::Null);

        let with_field = json(r#"{"id":156,"name":"builderman","description":"Apple, river!"}"#);
        assert_eq!(check(with_field, none.clone(), false).unwrap().user_id, 156);
        assert_eq!(check(bare.clone(), about("apple river"), true).unwrap().display_name, "B");

        let error = |cloud, key| check(bare.clone(), cloud, key).unwrap_err().message;
        assert!(error(about("apple river"), false).contains("no Roblox API key"));
        assert!(error((401, Value::Null), true).contains("rejected"));
        assert!(error((403, Value::Null), true).contains("expired"));
        assert!(error((429, Value::Null), true).contains("limiting"));
        assert!(error((302, Value::Null), true).contains("HTTP 302"));
        assert!(error((200, serde_json::json!({ "id": "156" })), true).contains("empty or not visible"));
        assert!(error(about("apple ####"), true).contains("has text but not the code"));
        assert!(error((200, serde_json::json!({ "id": "7", "about": "apple river" })), true).contains("another account"));
        for message in [error((401, Value::Null), true), error(about("x"), true)] {
            assert!(!message.contains("secret-key"));
        }

        let banned = json(r#"{"id":156,"name":"b","isBanned":true,"description":"apple river"}"#);
        assert!(check(banned, none, true).unwrap_err().message.contains("cannot be used"));
    }

    #[test]
    fn expired_codes_and_api_key_files() {
        let challenge = ProfileChallenge { profile: someone(), code: "apple".into(), expires: NOW };
        let late = challenge.check_with(NOW, None, |_, _| panic!("no request")).unwrap_err();
        assert_eq!(late.retry_seconds, 0);

        for bad in ["", "  ", "two words", "a\nb"] {
            assert!(ApiKey::parse(bad).is_err());
        }
        let dir = std::env::temp_dir().join(format!("rustudio-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        save_api_key(&dir, "  abc+/=123\n").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(API_KEY_FILE)).unwrap(), "abc+/=123");
        assert!(save_api_key(&dir, "a b").is_err());
        if std::env::var_os(API_KEY_ENV).is_none() {
            assert_eq!(load_api_key(&dir).unwrap().0, "abc+/=123");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn limits_and_friend_cache() {
        let mut limit = RateLimiter::new(2, 10);
        assert!(limit.allow(&"a", 0) && limit.allow(&"a", 1) && !limit.allow(&"a", 2));
        assert!(limit.allow(&"b", 2) && limit.allow(&"a", 10));
        let mut tries = Attempts::new(1);
        assert!(tries.take() && !tries.take());

        let cache = FriendCache::default();
        let one = |_| Ok(HashSet::from([7]));
        assert!(cache.friend_ids_with(1, NOW, one).unwrap().contains(&7));
        assert!(cache.friend_ids_with(1, NOW + 1, |_| panic!("cached")).unwrap().contains(&7));
        let after = NOW + FRIENDS_CACHE_SECONDS;
        assert!(cache.friend_ids_with(1, after, |_| Err("down".into())).is_err());
        assert!(cache.friend_ids_with(1, after + 1, |_| panic!("cached")).is_err());
    }
}
