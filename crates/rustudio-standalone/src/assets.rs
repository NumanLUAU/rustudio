//! Finds every asset a place refers to and downloads what has to be packed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use rbx_dom_weak::types::{Content, ContentType, Variant};
use rbx_dom_weak::WeakDom;
use rustudio_account::api::{public_asset_typed, AssetDownloadError};
use rustudio_core::assets::asset_ref;
use rustudio_core::doc::Document;

/// Asset id and, when the reference names one, version.
pub type Id = (u64, Option<u64>);

/// The package path of an asset.
pub fn key((id, version): Id) -> String {
    match version {
        Some(v) => format!("asset/{id}_v{v}"),
        None => format!("asset/{id}"),
    }
}

/// What a place, a script or a downloaded asset refers to.
#[derive(Default, Debug)]
pub struct Refs {
    pub assets: BTreeSet<Id>,
    /// `rbxasset://` paths, lowercase scheme removed.
    pub files: BTreeSet<String>,
}

impl Refs {
    fn content(&mut self, value: &str) {
        let value = value.trim();
        if value.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("rbxasset://")) {
            self.files.insert(value[11..].replace('\\', "/"));
        }
        if let Some(a) = asset_ref(value) {
            if a.id != 0 {
                self.assets.insert((a.id, a.version));
            }
        }
    }

    fn id(&mut self, id: i64) {
        if id > 0 {
            self.assets.insert((id as u64, None));
        }
    }

    /// Asset ids written in free text: script sources, JSON, attribute strings.
    pub fn text(&mut self, text: &str) {
        let lower = text.to_ascii_lowercase();
        let ends_token = |c: char| c.is_whitespace() || "\"'`()<>[]{},;".contains(c);
        for token in lower.split(ends_token).filter(|t| !t.is_empty()) {
            if let Some(i) = token.find("rbxassetid://") {
                let rest = &token[i + 13..];
                if let Some(id) = digits(rest) {
                    self.assets.insert((id, after(rest, "version=")));
                }
            } else if token.contains("roblox.com") && token.contains("asset") {
                if let Some(id) = after(token, "?id=")
                    .or_else(|| after(token, "&id="))
                    .or_else(|| after(token, "assetid="))
                {
                    self.assets.insert((id, after(token, "version=")));
                }
            }
        }
        // Paths keep their case.
        let mut at = 0;
        while let Some(i) = lower[at..].find("rbxasset://") {
            let start = at + i;
            let len = text[start..].find(['"', '\'', '`', '\n', '\r', '<', ']']).unwrap_or(text.len() - start);
            self.content(text[start..start + len].trim_end());
            at = start + 11;
        }
        // Ids handed to require and InsertService:LoadAsset as numbers.
        for call in ["require", "loadasset", "loadassetversion"] {
            for (i, _) in lower.match_indices(call) {
                let rest = lower[i + call.len()..].trim_start();
                let Some(rest) = rest.strip_prefix('(') else { continue };
                let rest = rest.trim_start();
                let n = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
                if n >= 5 && rest[n..].trim_start().starts_with(')') {
                    if let Ok(id) = rest[..n].parse() {
                        self.assets.insert((id, None));
                    }
                }
            }
        }
    }

    fn value(&mut self, value: &Variant) {
        match value {
            Variant::ContentId(c) => self.content(c.as_str()),
            Variant::Content(c) => self.uri(c),
            Variant::String(s) => self.text(s),
            Variant::BinaryString(b) => {
                if let Ok(s) = std::str::from_utf8(b.as_ref()) {
                    self.text(s);
                }
            }
            Variant::Font(f) => {
                self.content(&f.family);
                if let Some(face) = &f.cached_face_id {
                    self.content(face);
                }
            }
            Variant::Attributes(a) => {
                for (_, v) in a.iter() {
                    self.value(v);
                }
            }
            _ => {}
        }
    }

    fn uri(&mut self, c: &Content) {
        if let ContentType::Uri(u) = c.value() {
            self.content(u);
        }
    }

    pub fn dom(&mut self, dom: &WeakDom) {
        for inst in dom.descendants() {
            let numbers = match inst.class.as_str() {
                "HumanoidDescription" => &[
                    "Shirt", "Pants", "GraphicTShirt", "Face", "Head", "Torso", "LeftArm", "RightArm", "LeftLeg",
                    "RightLeg", "ClimbAnimation", "FallAnimation", "IdleAnimation", "JumpAnimation",
                    "MoodAnimation", "RunAnimation", "SwimAnimation", "WalkAnimation",
                ][..],
                "CharacterMesh" => &["BaseTextureId", "MeshId", "OverlayTextureId"][..],
                _ => &[][..],
            };
            for (name, value) in &inst.properties {
                match value {
                    Variant::Int64(n) if numbers.contains(&name.as_str()) => self.id(*n),
                    Variant::String(s) if inst.class == "HumanoidDescription" && name.ends_with("Accessory") => {
                        for n in s.split(',') {
                            self.id(n.trim().parse().unwrap_or(0));
                        }
                    }
                    _ => self.value(value),
                }
            }
        }
    }

    /// References inside a downloaded asset: models (packs, decals,
    /// animations), font family JSON and material texture packs.
    fn asset(&mut self, bytes: &[u8]) {
        if is_texture_pack(bytes) {
            let text = String::from_utf8_lossy(bytes);
            for tag in ["color", "normal", "metalness", "roughness", "emissive"] {
                if let Some(n) = after(&text, &format!("<{tag}>")) {
                    self.assets.insert((n, None));
                }
            }
        } else if bytes.starts_with(b"<roblox") {
            if let Ok(dom) = Document::decode(bytes) {
                self.dom(&dom);
            }
        } else if bytes.first() == Some(&b'{') {
            if let Ok(text) = std::str::from_utf8(bytes) {
                self.text(text);
            }
        }
    }
}

fn digits(s: &str) -> Option<u64> {
    let n = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    s[..n].parse().ok().filter(|id| *id != 0)
}

fn after(s: &str, marker: &str) -> Option<u64> {
    s.find(marker).and_then(|i| digits(&s[i + marker.len()..]))
}

fn is_texture_pack(bytes: &[u8]) -> bool {
    bytes.starts_with(b"<roblox>") && bytes.windows(20).take(200).any(|w| w == b"<texturepack_version")
}

/// Whether a downloaded asset is a model that carries code (or a model that
/// cannot be read, so it might). Such an asset stays out of the client.
pub fn holds_scripts(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"<roblox") || is_texture_pack(bytes) {
        return false;
    }
    match Document::decode(bytes) {
        Ok(dom) => dom.descendants().any(|i| matches!(i.class.as_str(), "Script" | "LocalScript" | "ModuleScript")),
        Err(_) => true,
    }
}

/// Where assets come from.
pub trait Delivery: Sync {
    /// Without any account, as the running game would fetch it.
    fn anonymous(&self, id: u64) -> Result<Vec<u8>, String>;
    /// With the developer's own session, at export time only.
    fn signed_in(&self, id: u64, version: Option<u64>) -> Result<Vec<u8>, String>;
}

/// Roblox asset delivery.
pub struct Roblox {
    session: Mutex<Option<rustudio_account::session::Session>>,
    pause: Pause,
}

/// A rate limit is for the whole account or address, so when Roblox gives one
/// every worker waits, not only the one that was told.
#[derive(Default)]
struct Pause(Mutex<Option<Instant>>);

impl Pause {
    fn hold(&self, time: Duration) {
        let mut until = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *until = (*until).max(Some(Instant::now() + time));
    }

    fn wait(&self) {
        loop {
            let until = *self.0.lock().unwrap_or_else(|e| e.into_inner());
            match until.and_then(|t| t.checked_duration_since(Instant::now())) {
                Some(left) if !left.is_zero() => std::thread::sleep(left),
                _ => return,
            }
        }
    }
}

impl Roblox {
    /// Uses the editor's session, else the one rustudio has stored.
    pub fn open() -> Roblox {
        let live = rustudio_core::assets::session_client()
            .and_then(|c| c.lock().ok()?.as_ref().map(|c| c.session.downloader()));
        let session = live.or_else(|| {
            let config = rustudio_account::AccountConfig::load().ok()?;
            Some(rustudio_account::Client::open(config).ok()?.session.downloader())
        });
        Roblox { session: Mutex::new(session), pause: Pause::default() }
    }

    pub fn signed_in_to_roblox(&self) -> bool {
        self.session.lock().is_ok_and(|s| s.is_some())
    }
}

/// Retries rate limits and server hiccups.
fn retrying(
    pause: &Pause,
    mut get: impl FnMut() -> Result<Vec<u8>, AssetDownloadError>,
) -> Result<Vec<u8>, String> {
    let mut wait = 1;
    loop {
        pause.wait();
        match get() {
            Ok(b) if b.is_empty() => return Err("empty answer".into()),
            Ok(b) => return Ok(b),
            Err(AssetDownloadError::Transient { status, retry_after, error }) => {
                if wait > 16 {
                    return Err(error.to_string());
                }
                let asked = retry_after.and_then(|h| h.to_str().ok()?.parse::<u64>().ok());
                let time = Duration::from_secs(asked.unwrap_or(wait).min(60));
                if status == 429 {
                    pause.hold(time);
                } else {
                    std::thread::sleep(time);
                }
                wait *= 2;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

impl Delivery for Roblox {
    fn anonymous(&self, id: u64) -> Result<Vec<u8>, String> {
        retrying(&self.pause, || public_asset_typed(id))
    }

    fn signed_in(&self, id: u64, version: Option<u64>) -> Result<Vec<u8>, String> {
        let session = self.session.lock().ok().and_then(|s| s.as_ref().map(|s| s.downloader()));
        let fail = match session {
            Some(s) => match retrying(&self.pause, || s.download_asset_typed(id, version)) {
                Ok(b) => return Ok(b),
                Err(e) => e,
            },
            None => "not signed in to Roblox".to_string(),
        };
        // A copy rustudio downloaded from Roblox earlier.
        let cached = rustudio_core::assets::cache_path(rustudio_core::assets::AssetRef { id, version });
        std::fs::read(cached).ok().filter(|b| !b.is_empty()).ok_or(fail)
    }
}

#[derive(Default)]
pub struct Gathered {
    /// Package path to bytes.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Paths in `files` that anyone can download without an account, so a
    /// package in Fetch mode may leave them out.
    pub public: BTreeSet<String>,
    /// Package path and why it could not be downloaded.
    pub failed: Vec<(String, String)>,
}

const WORKERS: usize = 16;
const MAX_ASSETS: usize = 50_000;

/// Downloads `seeds` and everything they refer to.
pub fn gather(
    seeds: &BTreeSet<Id>,
    delivery: &dyn Delivery,
    progress: &dyn Fn(&str),
) -> Gathered {
    let mut out = Gathered::default();
    let mut seen: BTreeSet<Id> = seeds.clone();
    let (jobs, queue) = mpsc::channel::<Id>();
    let queue = Mutex::new(queue);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            let (tx, queue) = (tx.clone(), &queue);
            scope.spawn(move || loop {
                let Ok(Ok(id)) = queue.lock().map(|q| q.recv()) else { break };
                // Every job must answer, or the wait below never ends.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fetch(id, delivery)))
                    .unwrap_or_else(|_| Err("the download crashed".into()));
                let _ = tx.send((id, result));
            });
        }
        drop(tx);
        let mut pending = seeds.iter().filter(|&&id| jobs.send(id).is_ok()).count();
        let mut done = 0;
        while pending > 0 {
            let Ok((id, result)) = rx.recv() else { break };
            pending -= 1;
            done += 1;
            match result {
                Ok((bytes, public)) => {
                    // What this one refers to starts now.
                    let mut found = Refs::default();
                    found.asset(&bytes);
                    for new in found.assets {
                        if seen.len() < MAX_ASSETS && seen.insert(new) && jobs.send(new).is_ok() {
                            pending += 1;
                        }
                    }
                    if public {
                        out.public.insert(key(id));
                    }
                    out.files.insert(key(id), bytes);
                }
                Err(e) => out.failed.push((key(id), e)),
            }
            progress(&format!("Assets: {done} of {}", seen.len()));
        }
        // Ends the workers.
        drop(jobs);
    });
    if seen.len() >= MAX_ASSETS {
        out.failed.push(("assets".into(), format!("stopped after {MAX_ASSETS} assets")));
    }
    out.failed.sort();
    out
}

/// The bytes, and whether they came without an account.
fn fetch((id, version): Id, delivery: &dyn Delivery) -> Result<(Vec<u8>, bool), String> {
    // Anonymous delivery has no versions.
    let public = match version {
        None => delivery.anonymous(id),
        Some(_) => Err("a version needs a sign-in".into()),
    };
    match public {
        Ok(bytes) => Ok((bytes, true)),
        Err(anonymous) => delivery
            .signed_in(id, version)
            .map(|b| (b, false))
            .map_err(|signed| format!("{anonymous}; {signed}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(text: &str) -> Vec<Id> {
        let mut r = Refs::default();
        r.text(text);
        r.assets.into_iter().collect()
    }

    #[test]
    fn script_source_ids() {
        assert_eq!(
            ids(r#"
                sound.SoundId = "rbxassetid://111"
                anim.AnimationId = 'http://www.roblox.com/asset/?id=222'
                x.Texture = "https://assetdelivery.roblox.com/v1/asset/?id=333&version=4"
                local M = require(1234567)
                InsertService:LoadAsset( 7654321 )
                local y = "RBXASSETID://444?version=2"
                z.Image = `rbxassetid://555`
            "#),
            vec![(111, None), (222, None), (333, Some(4)), (444, Some(2)), (555, None), (1234567, None), (7654321, None)]
        );
        // Not assets.
        assert!(ids("require(script.Parent) require(12) x = 123456789 'rbxassetid://' .. id").is_empty());
        assert!(ids("https://example.com/asset/?id=5 https://www.roblox.com/users/9/profile").is_empty());
    }

    #[test]
    fn script_source_content_paths() {
        let mut r = Refs::default();
        r.text(r#"a = "rbxasset://Sounds/My Sound.ogg" b = [[rbxasset://textures/x.png]]"#);
        assert!(r.files.contains("Sounds/My Sound.ogg"));
        assert!(r.files.contains("textures/x.png"));
    }

    struct Fake;
    impl Delivery for Fake {
        fn anonymous(&self, id: u64) -> Result<Vec<u8>, String> {
            match id {
                1 => Ok(br#"{"faces":[{"assetId":"rbxassetid://2"}]}"#.to_vec()),
                2 => Ok(b"ttf".to_vec()),
                _ => Err("private".into()),
            }
        }
        fn signed_in(&self, id: u64, _: Option<u64>) -> Result<Vec<u8>, String> {
            match id {
                3 => Ok(br#"<roblox version="4"><Item class="ModuleScript" referent="a"></Item></roblox>"#.to_vec()),
                _ => Err("refused".into()),
            }
        }
    }

    /// Asset 1 answers only once 3, which 2 refers to, has been asked for.
    struct Chain(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
    impl Delivery for Chain {
        fn anonymous(&self, id: u64) -> Result<Vec<u8>, String> {
            match id {
                1 => self.1.lock().unwrap().recv_timeout(Duration::from_secs(10)).map_err(|e| e.to_string())?,
                2 => return Ok(br#"{"a":"rbxassetid://3"}"#.to_vec()),
                _ => self.0.send(()).map_err(|e| e.to_string())?,
            }
            Ok(b"x".to_vec())
        }
        fn signed_in(&self, _: u64, _: Option<u64>) -> Result<Vec<u8>, String> {
            Err("refused".into())
        }
    }

    #[test]
    fn found_assets_do_not_wait_for_the_others() {
        let (tx, rx) = mpsc::channel();
        let g = gather(&BTreeSet::from([(1, None), (2, None)]), &Chain(tx, Mutex::new(rx)), &|_| {});
        assert!(g.failed.is_empty(), "{:?}", g.failed);
        assert_eq!(g.files.len(), 3);
    }

    #[test]
    fn a_rate_limit_holds_every_worker() {
        let pause = Pause::default();
        let started = Instant::now();
        pause.hold(Duration::from_millis(200));
        pause.hold(Duration::from_millis(1));
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    retrying(&pause, || Ok(vec![1])).unwrap();
                    assert!(started.elapsed() >= Duration::from_millis(200));
                });
            }
        });
    }

    #[test]
    fn gathers_dependencies_marks_public_ones_and_reports_failures() {
        let seeds = BTreeSet::from([(1, None), (3, None), (4, None)]);
        let g = gather(&seeds, &Fake, &|_| {});
        assert_eq!(g.files.keys().collect::<Vec<_>>(), ["asset/1", "asset/2", "asset/3"]);
        assert_eq!(g.public.iter().collect::<Vec<_>>(), ["asset/1", "asset/2"]);
        assert!(holds_scripts(&g.files["asset/3"]));
        assert!(!holds_scripts(&g.files["asset/2"]));
        assert_eq!(g.failed.len(), 1);
        assert_eq!(g.failed[0].0, "asset/4");
    }
}
