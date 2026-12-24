//! Roblox Studio's built-in content, downloaded on demand.
//!
//! rustudio ships no Roblox files. When this machine has no Studio install
//! (no `RUSTUDIO_STUDIO_DIR`, no `~/.local/share/rustudio/content` link),
//! rustudio downloads the parts of Studio it reads from Roblox's own
//! deployment CDN (`setup.rbxcdn.com`), the same packages the Studio
//! installer and Linux launchers such as Vinegar fetch, and unpacks them in
//! Studio's folder layout under `~/.local/share/rustudio/studio`:
//!
//! - `content/{avatar,fonts,sky,sounds,textures,models,configs}`: default
//!   characters, fonts, sky, sounds and `rbxasset://` textures,
//! - `PlatformContent/pc/{textures,terrain,fonts}`: studs, terrain colours,
//! - `ExtraContent/{scripts,models,textures}`: the default PlayerModule
//!   (camera + controls), character sounds and other built-in scripts,
//! - `ReflectionMetadata.xml`, taken alone out of `RobloxStudio.zip` with
//!   HTTP range requests (about 30 KB instead of the 120 MB package).
//!
//! About 60 MB to download. `rustudio --install-studio-content` does it in
//! the terminal; a normal launch does it in the background the first time
//! (`RUSTUDIO_NO_STUDIO_FETCH=1` turns that off).

#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(target_arch = "wasm32")]
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// (package, folder it unpacks into, relative to the Studio root).
/// Play-critical packages (`extracontent-scripts.zip`, `content-avatar.zip`)
/// come first so interrupted mobile installs finish them earliest.
const PACKAGES: &[(&str, &str)] = &[
    ("extracontent-scripts.zip", "ExtraContent/scripts"),
    ("content-avatar.zip", "content/avatar"),
    ("content-configs.zip", "content/configs"),
    ("content-fonts.zip", "content/fonts"),
    ("content-models.zip", "content/models"),
    ("content-sky.zip", "content/sky"),
    ("content-sounds.zip", "content/sounds"),
    ("content-textures2.zip", "content/textures"),
    ("content-textures3.zip", "PlatformContent/pc/textures"),
    ("content-terrain.zip", "PlatformContent/pc/terrain"),
    ("content-platform-fonts.zip", "PlatformContent/pc/fonts"),
    ("extracontent-models.zip", "ExtraContent/models"),
    ("extracontent-textures.zip", "ExtraContent/textures"),
];
/// Single files pulled out of a big package by range requests.
const SINGLE_FILES: &[(&str, &str)] = &[("RobloxStudio.zip", "ReflectionMetadata.xml")];

const VERSION_URL: &str = "https://clientsettingscdn.roblox.com/v2/client-version/WindowsStudio64";
const CDN: &str = "https://setup.rbxcdn.com";
const MARKER: &str = ".rustudio-studio-version";
// Bump when the installed content layout changes, even within one CDN version.
const CONTENT_REVISION: &str = "legacy-textures-1";

/// Where the downloaded content lives.
pub fn install_dir() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTUDIO_STUDIO_DOWNLOAD_DIR") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    crate::paths::data().join("rustudio/studio")
}

/// The downloaded Studio root, when a complete download is there.
pub fn installed() -> Option<PathBuf> {
    let d = install_dir();
    d.join(MARKER).is_file().then_some(d)
}

static MESSAGES: Mutex<Vec<(bool, String)>> = Mutex::new(Vec::new());

/// Messages for Output from the background download: (is_error, text).
pub fn take_messages() -> Vec<(bool, String)> {
    MESSAGES.lock().map(|mut m| std::mem::take(&mut *m)).unwrap_or_default()
}
fn post(err: bool, t: String) {
    if let Ok(mut m) = MESSAGES.lock() {
        m.push((err, t));
    }
}

static CONTENT_GEN: AtomicU64 = AtomicU64::new(0);

/// Monotonic counter bumped whenever Studio content installation or backfill
/// finishes, so the editor and GUI font cache refresh automatically.
pub fn generation() -> u64 {
    CONTENT_GEN.load(Ordering::Acquire)
}

/// True while a background Studio content download or backfill is currently
/// running on this machine.
pub fn is_installing() -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        BG_INSTALL_IN_FLIGHT.load(Ordering::Acquire)
    }
    #[cfg(target_arch = "wasm32")]
    {
        false
    }
}

/// Brings a copy rustudio downloaded earlier up to date. A first download
/// happens only on request (`--install-studio-content`).
#[cfg(target_arch = "wasm32")]
pub fn spawn_background_install_if_missing() {}

#[cfg(not(target_arch = "wasm32"))]
static BG_INSTALL_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
#[cfg(not(target_arch = "wasm32"))]
const BG_INSTALL_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(20);

#[cfg(not(target_arch = "wasm32"))]
pub fn spawn_background_install_if_missing() {
    if crate::embedded::active() {
        return;
    }
    fetch_classic_oof_once();
    if std::env::var_os("RUSTUDIO_NO_STUDIO_FETCH").is_some() {
        return;
    }
    if let Some(root) = crate::default_scripts::studio_dir() {
        // Upgrade older rustudio downloads without replacing the rest of their content.
        let need_vs = !has_view_selector(&root);
        let need_lp = !has_lua_package_assets(&root);
        let need_ui = !has_studio_ui_textures(&root);
        let need_rm = !has_reflection_metadata(&root);
        let need_fonts = !has_fonts(&root);
        if root == install_dir() && (need_vs || need_lp || need_ui || need_rm || need_fonts) {
            if BG_INSTALL_IN_FLIGHT.swap(true, Ordering::AcqRel) {
                return;
            }
            if let Some(marker) = std::fs::read_to_string(root.join(MARKER)).ok() {
                if let Some(version) = marker.split_whitespace().next().and_then(studio_version) {
                    let version = version.to_owned();
                    let spawned = std::thread::Builder::new().name("studio-content-upgrade".into()).spawn(move || {
                        let a = agent();
                        let mut updated = false;
                        if need_fonts {
                            match install_fonts(&a, &version, &root) {
                                Ok(()) => updated = true,
                                Err(e) => post(true, format!("Couldn't download Studio's fonts: {e}")),
                            }
                        }
                        if need_vs {
                            match install_view_selector(&a, &version, &root) {
                                Ok(()) => updated = true,
                                Err(e) => post(true, format!("Couldn't download Studio's View Selector: {e}")),
                            }
                        }
                        if need_lp {
                            match install_lua_package_assets(&a, &version, &root) {
                                Ok(()) => updated = true,
                                Err(e) => post(true, format!("Couldn't download Studio's LuaPackages assets: {e}")),
                            }
                        }
                        if need_ui {
                            match install_studio_ui_textures(&a, &version, &root) {
                                Ok(()) => updated = true,
                                Err(e) => post(true, format!("Couldn't download Studio's UI textures: {e}")),
                            }
                        }
                        if need_rm {
                            match install_reflection_metadata(&a, &version, &root) {
                                Ok(()) => updated = true,
                                Err(e) => post(true, format!("Couldn't download Studio's ReflectionMetadata.xml: {e}")),
                            }
                        }
                        if updated {
                            CONTENT_GEN.fetch_add(1, Ordering::AcqRel);
                        }
                        BG_INSTALL_IN_FLIGHT.store(false, Ordering::Release);
                    });
                    if spawned.is_err() {
                        BG_INSTALL_IN_FLIGHT.store(false, Ordering::Release);
                    }
                    return;
                }
            }
            BG_INSTALL_IN_FLIGHT.store(false, Ordering::Release);
        }
        return;
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn agent() -> ureq::Agent {
    use std::time::Duration;
    let config = ureq::Agent::config_builder()
        .timeout_resolve(Some(Duration::from_secs(20)))
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        // Bound per-read stalls instead of capping total body transfer to a
        // short window, so slow Wi-Fi downloads of large archives (such as
        // `content-platform-fonts.zip`) keep progressing without timing out.
        .timeout_per_read(Some(Duration::from_secs(60)))
        .timeout_per_write(Some(Duration::from_secs(30)))
        .timeout_recv_body(Some(Duration::from_secs(1800)))
        .user_agent(concat!("rustudio/", env!("CARGO_PKG_VERSION")))
        .build();
    rustudio_account::http::agent_with_config(config)
}

/// Removes a temporary file when dropped so partial or extracted zips never linger.
#[cfg(not(target_arch = "wasm32"))]
struct RemoveOnDrop(PathBuf);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq, Eq)]
enum ContentRange {
    Range { start: u64, end: u64, total: Option<u64> },
    Unsatisfied { total: u64 },
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_content_range(header: &str) -> Option<ContentRange> {
    let rest = header.trim().strip_prefix("bytes ")?.trim();
    let (range_part, total_part) = rest.split_once('/')?;
    if range_part.trim() == "*" {
        let total = total_part.trim().parse::<u64>().ok()?;
        return Some(ContentRange::Unsatisfied { total });
    }
    let (start_str, end_str) = range_part.split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<u64>().ok()?)
    };
    Some(ContentRange::Range { start, end, total })
}

/// Streams `url` straight to `dest` on disk with HTTP Range resume and bounded
/// retries, avoiding buffering multi-megabyte deployment zips in RAM (important
/// on iOS Jetsam) and preserving partial progress across flaky Wi-Fi drops.
#[cfg(not(target_arch = "wasm32"))]
fn download_to_file(agent: &ureq::Agent, url: &str, dest: &Path) -> Result<(), String> {
    const MAX_STALLED_ATTEMPTS: u32 = 3;
    const MAX_TOTAL_ATTEMPTS: u32 = 8;

    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut last_err = String::new();
    let mut stalled_attempts: u32 = 0;
    for total_attempt in 0..MAX_TOTAL_ATTEMPTS {
        if stalled_attempts >= MAX_STALLED_ATTEMPTS {
            break;
        }
        if total_attempt > 0 {
            let delay = u64::from(stalled_attempts.clamp(1, 4));
            std::thread::sleep(std::time::Duration::from_secs(delay));
        }
        let existing = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        let mut req = agent.get(url);
        if existing > 0 {
            req = req.header("Range", &format!("bytes={existing}-"));
        }
        let req = req.config().http_status_as_error(false).build();
        match req.call() {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let header_content_length = resp
                    .headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok());
                let header_content_range = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range);

                let (append, expected_total) = if status == 206 && existing > 0 {
                    match header_content_range {
                        Some(ContentRange::Range { start, total, .. }) if start == existing => {
                            let expected = total.or_else(|| {
                                header_content_length.and_then(|len| existing.checked_add(len))
                            });
                            (true, expected)
                        }
                        _ => {
                            let _ = std::fs::remove_file(dest);
                            last_err = format!("{url}: unexpected Content-Range on resume");
                            stalled_attempts += 1;
                            continue;
                        }
                    }
                } else if status == 200 {
                    (false, header_content_length)
                } else if status == 416 && existing > 0 {
                    if let Some(ContentRange::Unsatisfied { total }) = header_content_range {
                        if total == existing {
                            return Ok(());
                        }
                    }
                    let _ = std::fs::remove_file(dest);
                    last_err = format!("{url}: HTTP 416 (restarting from byte 0)");
                    continue;
                } else {
                    last_err = format!("{url}: HTTP {}", resp.status());
                    stalled_attempts += 1;
                    continue;
                };

                let copy_res = (|| -> std::io::Result<()> {
                    let mut out = if append {
                        std::fs::OpenOptions::new().append(true).open(dest)?
                    } else {
                        std::fs::File::create(dest)?
                    };
                    let mut reader = resp.body_mut().with_config().limit(1 << 30).reader();
                    std::io::copy(&mut reader, &mut out)?;
                    out.sync_data()?;
                    Ok(())
                })();

                let new_len = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
                match copy_res {
                    Ok(()) => {
                        if let Some(expected) = expected_total {
                            if new_len == expected {
                                return Ok(());
                            }
                            if new_len > expected {
                                let _ = std::fs::remove_file(dest);
                                last_err = format!("{url}: size mismatch ({new_len} > {expected})");
                                stalled_attempts += 1;
                                continue;
                            }
                            last_err = format!("{url}: truncated download ({new_len}/{expected} bytes)");
                            if new_len > existing {
                                stalled_attempts = 0;
                            } else {
                                stalled_attempts += 1;
                            }
                        } else {
                            return Ok(());
                        }
                    }
                    Err(e) => {
                        last_err = format!("{url}: {e}");
                        if new_len > existing {
                            stalled_attempts = 0;
                        } else {
                            stalled_attempts += 1;
                        }
                    }
                }
            }
            Err(e) => {
                last_err = format!("{url}: {e}");
                stalled_attempts += 1;
            }
        }
    }
    Err(last_err)
}

#[cfg(not(target_arch = "wasm32"))]
fn extract_remote_zip<F>(
    agent: &ureq::Agent,
    url: &str,
    tmp_path: PathBuf,
    label: &str,
    keep_partial_on_error: bool,
    mut on_entry: F,
) -> Result<(), String>
where
    F: FnMut(&Entry, &mut std::fs::File) -> Result<(), String>,
{
    if let Err(e) = download_to_file(agent, url, &tmp_path) {
        if !keep_partial_on_error {
            let _ = std::fs::remove_file(&tmp_path);
        }
        return Err(e);
    }
    let _guard = RemoveOnDrop(tmp_path.clone());
    let mut file = std::fs::File::open(&tmp_path).map_err(|e| format!("{label}: {e}"))?;
    let zip = Zip::from_file(&mut file).map_err(|e| format!("{label}: {e}"))?;
    for entry in &zip.entries {
        on_entry(entry, &mut file)?;
    }
    Ok(())
}

/// Deterministic version-keyed staging folder name so interrupted mobile
/// downloads can resume where they left off instead of starting from scratch.
#[cfg(not(target_arch = "wasm32"))]
fn stage_dir_name(version: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in version.bytes().chain(b":".iter().copied()).chain(CONTENT_REVISION.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!(".studio-stage-{h:016x}")
}

/// Removes stale `.studio-stage-*` / legacy `.studio-partial-*` folders in `parent`
/// other than the active `keep_name`.
#[cfg(not(target_arch = "wasm32"))]
fn cleanup_stale_stages(parent: &Path, keep_name: &str) {
    let Ok(rd) = std::fs::read_dir(parent) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if name_str != keep_name
            && (name_str.starts_with(".studio-stage-") || name_str.starts_with(".studio-partial-"))
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn package_marker_path(stage: &Path, pkg: &str) -> PathBuf {
    stage.join(".done").join(format!("{pkg}.done"))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn get(agent: &ureq::Agent, url: &str, range: Option<(u64, u64)>) -> Result<Vec<u8>, String> {
    // An offline exported game asks Roblox for nothing, client flags included.
    if crate::embedded::active() && crate::assets::offline() {
        return Err(format!("{url}: this game is offline"));
    }
    let mut last_err = String::new();
    for attempt in 0..3u32 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(u64::from(attempt)));
        }
        let mut req = agent.get(url);
        if let Some((a, b)) = range {
            req = req.header("Range", &format!("bytes={a}-{b}"));
        }
        match req.call() {
            Ok(mut resp) => {
                if range.is_some() && resp.status().as_u16() != 206 {
                    return Err(format!("{url}: no range support (HTTP {})", resp.status()));
                }
                match resp.body_mut().with_config().limit(1 << 30).read_to_vec() {
                    Ok(bytes) => return Ok(bytes),
                    Err(e) => last_err = format!("{url}: {e}"),
                }
            }
            Err(e) => last_err = format!("{url}: {e}"),
        }
    }
    Err(last_err)
}

#[cfg(not(target_arch = "wasm32"))]
fn content_length(agent: &ureq::Agent, url: &str) -> Result<u64, String> {
    let resp = agent.head(url).call().map_err(|e| format!("{url}: {e}"))?;
    resp.headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("{url}: no Content-Length"))
}

/// Download and unpack everything. Returns the Studio version installed.
/// `progress` gets one line per step.
/// Studio 0.533 (June 2022), the last build whose sounds package has the
/// classic death sound `uuhhh.mp3` ("Oof"); later Studios play a replacement.
const CLASSIC_OOF_PKG: &str = "version-58ed123c874e44c1-content-sounds.zip";

/// Where rustudio keeps the classic Oof it fetched from Roblox's CDN (its own
/// data folder: never inside a Studio install, never in the repo).
pub fn classic_oof() -> PathBuf {
    crate::paths::data().join("rustudio/classic-sounds/uuhhh.mp3")
}

/// Fetch the classic Oof in the background, once, unless it is already here.
#[cfg(target_arch = "wasm32")]
pub fn fetch_classic_oof_once() {}

#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_classic_oof_once() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // (RUSTUDIO_NO_STUDIO_FETCH or the rustudio option turns it off)
    if cfg!(test)
        || !crate::rustudio_settings::classic_death_sound_fetch()
        || classic_oof().is_file()
        || STARTED.swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return;
    }
    let _ = std::thread::Builder::new().name("classic-oof".into()).spawn(|| {
        let dest = classic_oof();
        let got = fetch_one(&agent(), &format!("{CDN}/{CLASSIC_OOF_PKG}"), "uuhhh.mp3").and_then(|data| {
            let dir = dest.parent().ok_or("bad data dir")?;
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            let tmp = dir.join(".uuhhh.mp3.part");
            std::fs::write(&tmp, &data).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())
        });
        if let Err(e) = got {
            post(true, format!("Couldn't fetch the classic death sound (Studio plays its replacement meanwhile): {e}"));
        }
    });
}

fn studio_version(version: &str) -> Option<&str> {
    version.strip_prefix("version-")
        .filter(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(|_| version)
}

fn has_view_selector(root: &Path) -> bool {
    root.join("StudioContent/models/ViewSelector/Basic.mesh").is_file()
        && ["back", "bottom", "front", "left", "right", "top"].iter().all(|face| {
            ["", "_hover"].iter().all(|suffix| {
                root.join(format!("StudioContent/textures/ViewSelector/{face}{suffix}.png")).is_file()
            })
        })
}

#[cfg(not(target_arch = "wasm32"))]
fn install_view_selector(agent: &ureq::Agent, version: &str, root: &Path) -> Result<(), String> {
    // Publish the body last so the renderer can pick up the complete cube.
    for kind in ["textures", "models"] {
        let url = format!("{CDN}/{version}-studiocontent-{kind}.zip");
        let tmp = root.join(format!(".studiocontent-{kind}-{}.zip.part", std::process::id()));
        extract_remote_zip(agent, &url, tmp, &url, false, |entry, file| {
            let Some((dir, fname)) = entry.name.split_once(['\\', '/']) else { return Ok(()) };
            if dir != "ViewSelector" || fname.is_empty() || fname.contains(['\\', '/']) {
                return Ok(());
            }
            let data = Zip::read_entry_from_file(file, entry)
                .map_err(|e| format!("{url} {}: {e}", entry.name))?;
            write_file(&root.join("StudioContent").join(kind), &entry.name, &data)
        })?;
    }
    has_view_selector(root).then_some(()).ok_or_else(|| "Studio packages are missing View Selector files".into())
}

const LUA_PACKAGE_REQUIRED_FILES: &[&str] = &[
    "Packages/_Index/BuilderIcons/BuilderIcons/BuilderIcons.json",
    "Packages/_Index/BuilderIcons/BuilderIcons/Font/BuilderIcons-Regular.ttf",
    "Packages/_Index/BuilderIcons/BuilderIcons/Font/BuilderIcons-Filled.ttf",
    "Packages/_Index/FoundationImages/FoundationImages/SpriteSheets/img_set_1x_4.png",
];

fn is_lua_package_asset(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".ttf")
        || lower.ends_with(".otf")
        || lower.ends_with(".dds")
        || lower.ends_with(".webp")
        || lower.ends_with("buildericons.json")
}

fn has_lua_package_assets(root: &Path) -> bool {
    LUA_PACKAGE_REQUIRED_FILES
        .iter()
        .all(|rel| root.join("ExtraContent/LuaPackages").join(rel).is_file())
}

#[cfg(not(target_arch = "wasm32"))]
fn install_lua_package_assets(agent: &ureq::Agent, version: &str, root: &Path) -> Result<(), String> {
    let url = format!("{CDN}/{version}-extracontent-luapackages.zip");
    let base = root.join("ExtraContent/LuaPackages");
    let tmp = root.join(format!(".extracontent-luapackages-{}.zip.part", std::process::id()));
    extract_remote_zip(agent, &url, tmp, &url, false, |e, file| {
        if e.name.ends_with(['/', '\\']) || !is_lua_package_asset(&e.name) {
            return Ok(());
        }
        let data = Zip::read_entry_from_file(file, e)
            .map_err(|err| format!("{url} {}: {err}", e.name))?;
        write_file(&base, &e.name, &data)
    })?;
    has_lua_package_assets(root)
        .then_some(())
        .ok_or_else(|| "Studio packages are missing LuaPackages UI assets".into())
}

fn has_studio_ui_textures(root: &Path) -> bool {
    root.join("content/studio_svg_textures/Shared/Utility/Dark/Standard/RadioOn.png").is_file()
        && root.join("StudioContent/textures/StudioToolbox/RoundedBackground.png").is_file()
}

fn has_fonts(root: &Path) -> bool {
    root.join("content/fonts/families/SourceSansPro.json").is_file()
        && root.join("content/fonts/families/FredokaOne.json").is_file()
        && root.join("content/fonts/FredokaOne-Regular.ttf").is_file()
}

#[cfg(not(target_arch = "wasm32"))]
fn install_fonts(agent: &ureq::Agent, version: &str, root: &Path) -> Result<(), String> {
    let pkg = "content-fonts.zip";
    let url = format!("{CDN}/{version}-{pkg}");
    let base = root.join("content/fonts");
    let tmp = root.join(format!(".{pkg}-{}.part", std::process::id()));
    extract_remote_zip(agent, &url, tmp, &url, false, |e, file| {
        if e.name.ends_with(['/', '\\']) {
            return Ok(());
        }
        let data = Zip::read_entry_from_file(file, e)
            .map_err(|err| format!("{url} {}: {err}", e.name))?;
        write_file(&base, &e.name, &data)
    })?;
    has_fonts(root)
        .then_some(())
        .ok_or_else(|| "Studio packages are missing content/fonts files".into())
}

fn has_reflection_metadata(root: &Path) -> bool {
    SINGLE_FILES.iter().all(|(_, file)| root.join(file).is_file())
}

#[cfg(not(target_arch = "wasm32"))]
fn install_reflection_metadata(agent: &ureq::Agent, version: &str, root: &Path) -> Result<(), String> {
    for (pkg, file) in SINGLE_FILES {
        if root.join(file).is_file() {
            continue;
        }
        let url = format!("{CDN}/{version}-{pkg}");
        let data = fetch_one(agent, &url, file)?;
        write_file(root, file, &data)?;
    }
    has_reflection_metadata(root)
        .then_some(())
        .ok_or_else(|| "Studio packages are missing ReflectionMetadata.xml".into())
}

#[cfg(not(target_arch = "wasm32"))]
fn install_studio_ui_textures(agent: &ureq::Agent, version: &str, root: &Path) -> Result<(), String> {
    for (pkg, sub) in [
        ("content-studio_svg_textures.zip", "content/studio_svg_textures"),
        ("studiocontent-textures.zip", "StudioContent/textures"),
    ] {
        let url = format!("{CDN}/{version}-{pkg}");
        let base = root.join(sub);
        let tmp = root.join(format!(".{pkg}-{}.part", std::process::id()));
        extract_remote_zip(agent, &url, tmp, &url, false, |e, file| {
            if e.name.ends_with(['/', '\\']) {
                return Ok(());
            }
            let data = Zip::read_entry_from_file(file, e)
                .map_err(|err| format!("{url} {}: {err}", e.name))?;
            write_file(&base, &e.name, &data)
        })?;
    }
    has_studio_ui_textures(root)
        .then_some(())
        .ok_or_else(|| "Studio packages are missing Studio UI textures".into())
}

#[cfg(target_arch = "wasm32")]
pub fn install(_progress: &dyn Fn(&str)) -> Result<String, String> {
    Err("Studio content download is not available in the browser build".into())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn install(progress: &dyn Fn(&str)) -> Result<String, String> {
    let agent = agent();
    let v: serde_json::Value = serde_json::from_slice(&get(&agent, VERSION_URL, None)?)
        .map_err(|e| format!("version answer: {e}"))?;
    let version = v["clientVersionUpload"]
        .as_str()
        .and_then(studio_version)
        .ok_or("version answer has no clientVersionUpload")?
        .to_string();
    progress(&format!("Studio {} ({version})", v["version"].as_str().unwrap_or("?")));

    let dest = install_dir();
    if std::fs::read_to_string(dest.join(MARKER)).is_ok_and(|s| s.trim() == format!("{version} {CONTENT_REVISION}")) {
        let mut updated = false;
        if !has_fonts(&dest) {
            progress("downloading Studio fonts");
            install_fonts(&agent, &version, &dest)?;
            updated = true;
        }
        if !has_view_selector(&dest) {
            progress("downloading Studio View Selector");
            install_view_selector(&agent, &version, &dest)?;
            updated = true;
        }
        if !has_lua_package_assets(&dest) {
            progress("downloading Studio LuaPackages UI assets");
            install_lua_package_assets(&agent, &version, &dest)?;
            updated = true;
        }
        if !has_studio_ui_textures(&dest) {
            progress("downloading Studio UI textures");
            install_studio_ui_textures(&agent, &version, &dest)?;
            updated = true;
        }
        if !has_reflection_metadata(&dest) {
            progress("fetching ReflectionMetadata.xml");
            install_reflection_metadata(&agent, &version, &dest)?;
            updated = true;
        }
        if updated {
            CONTENT_GEN.fetch_add(1, Ordering::AcqRel);
        }
        progress("already installed");
        return Ok(version);
    }
    let parent = dest.parent().ok_or("bad install dir")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let stage_name = stage_dir_name(&version);
    cleanup_stale_stages(parent, &stage_name);
    let stage = parent.join(&stage_name);
    let markers_dir = stage.join(".done");
    std::fs::create_dir_all(&markers_dir).map_err(|e| e.to_string())?;

    for (pkg, sub) in PACKAGES {
        let marker = package_marker_path(&stage, pkg);
        if marker.is_file() {
            progress(&format!("resuming: {pkg} already extracted"));
            continue;
        }
        progress(&format!("downloading {pkg}"));
        let url = format!("{CDN}/{version}-{pkg}");
        let tmp_zip = stage.join(format!(".{pkg}.part"));
        let target_dir = stage.join(sub);
        extract_remote_zip(&agent, &url, tmp_zip, pkg, true, |e, file| {
            if e.name.ends_with(['/', '\\']) {
                return Ok(());
            }
            let data = Zip::read_entry_from_file(file, e)
                .map_err(|err| format!("{pkg} {}: {err}", e.name))?;
            write_file(&target_dir, &e.name, &data)
        })?;
        std::fs::write(&marker, b"ok").map_err(|e| format!("{}: {e}", marker.display()))?;
    }
    // Studio resolves retired rbxasset paths through LegacyContentTable,
    // not another deployment zip. Materialize its missing textures too so
    // a downloaded content tree is usable by file-based consumers.
    let legacy_marker = package_marker_path(&stage, "legacy-content");
    if !legacy_marker.is_file() {
        for line in include_str!("../../../assets/legacy-content.tsv").lines() {
            let Some((path, id)) = line.split_once('\t') else { continue };
            if !path.starts_with("textures/") || stage.join("content").join(path).is_file() {
                continue;
            }
            let id: u64 = id.trim().parse().map_err(|e| format!("legacy texture {path}: {e}"))?;
            progress(&format!("fetching legacy {path}"));
            match crate::assets::remote_cached(id) {
                Ok(bytes) => write_file(&stage.join("content"), path, &bytes)?,
                // Some retired entries have also been removed from asset
                // delivery. They must not prevent installing current content.
                Err(e) => progress(&format!("legacy {path} unavailable: {e}")),
            }
        }
        let _ = std::fs::write(&legacy_marker, b"ok");
    }
    // Secondary UI/metadata extras are non-fatal: keep the core default
    // character, PlayerScripts, textures, and sounds if a range request
    // fails (they will automatically backfill on the next launch/upgrade).
    if !has_view_selector(&stage) {
        progress("downloading Studio View Selector");
        if let Err(e) = install_view_selector(&agent, &version, &stage) {
            progress(&format!("Studio View Selector unavailable (will retry): {e}"));
        }
    }
    if !has_lua_package_assets(&stage) {
        progress("downloading Studio LuaPackages UI assets");
        if let Err(e) = install_lua_package_assets(&agent, &version, &stage) {
            progress(&format!("Studio LuaPackages UI assets unavailable (will retry): {e}"));
        }
    }
    if !has_studio_ui_textures(&stage) {
        progress("downloading Studio UI textures");
        if let Err(e) = install_studio_ui_textures(&agent, &version, &stage) {
            progress(&format!("Studio UI textures unavailable (will retry): {e}"));
        }
    }
    for (pkg, file) in SINGLE_FILES {
        if stage.join(file).is_file() {
            continue;
        }
        progress(&format!("fetching {file} from {pkg}"));
        let url = format!("{CDN}/{version}-{pkg}");
        match fetch_one(&agent, &url, file) {
            Ok(data) => {
                if let Err(e) = write_file(&stage, file, &data) {
                    progress(&format!("{file} write skipped: {e}"));
                }
            }
            Err(e) => progress(&format!("{file} unavailable (continuing): {e}")),
        }
    }
    let _ = std::fs::remove_dir_all(&markers_dir);
    std::fs::write(stage.join(MARKER), format!("{version} {CONTENT_REVISION}\n"))
        .map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&stage, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    CONTENT_GEN.fetch_add(1, Ordering::AcqRel);
    progress(&format!("installed in {}", dest.display()));
    Ok(version)
}

/// Write `name` (a zip path, `\` or `/` separated) under `root`, refusing
/// anything that would land outside it.
fn write_file(root: &Path, name: &str, data: &[u8]) -> Result<(), String> {
    let mut path = root.to_path_buf();
    for part in name.split(['\\', '/']) {
        match part {
            "" | "." => {}
            ".." => return Err(format!("unsafe path in package: {name}")),
            p if p.contains(':') => return Err(format!("unsafe path in package: {name}")),
            p => path.push(p),
        }
    }
    if path == root {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&path, data).map_err(|e| format!("{}: {e}", path.display()))
}

/// One file out of a remote zip: the end record, the central directory and
/// that one entry, by range requests.
#[cfg(not(target_arch = "wasm32"))]
fn fetch_one(agent: &ureq::Agent, url: &str, file: &str) -> Result<Vec<u8>, String> {
    let mut out = fetch_many(agent, url, &[file])?;
    Ok(out.remove(0).1)
}

/// Several files out of a remote zip, reading the central directory once.
#[cfg(not(target_arch = "wasm32"))]
fn fetch_many<'a>(agent: &ureq::Agent, url: &str, files: &[&'a str]) -> Result<Vec<(&'a str, Vec<u8>)>, String> {
    let size = content_length(agent, url)?;
    let tail_len = size.min(65_536 + 22);
    let tail = get(agent, url, Some((size - tail_len, size - 1)))?;
    let (cd_off, cd_len) = Zip::end_record(&tail).map_err(|e| format!("{url}: {e}"))?;
    let cd = get(agent, url, Some((cd_off, cd_off + cd_len - 1)))?;
    let entries = Zip::central(&cd).map_err(|e| format!("{url}: {e}"))?;
    let mut out = Vec::with_capacity(files.len());
    for &file in files {
        let want = file.trim_start_matches(['\\', '/']).replace('\\', "/");
        let e = entries
            .iter()
            .find(|e| {
                e.name
                    .trim_start_matches(['\\', '/'])
                    .replace('\\', "/")
                    .eq_ignore_ascii_case(&want)
            })
            .ok_or_else(|| format!("{file} not in {url}"))?;
        // Local header (30 bytes + name + extra) then the data; read generously.
        let span = 30 + 1024 + e.comp_size;
        let chunk = get(agent, url, Some((e.offset, (e.offset + span).min(size) - 1)))?;
        let mut local = e.clone();
        local.offset = 0;
        out.push((file, Zip::read_entry(&chunk, &local)?));
    }
    Ok(out)
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    method: u16,
    crc: u32,
    comp_size: u64,
    size: u64,
    offset: u64,
}

/// A minimal zip reader (stored + deflate, no zip64): enough for Roblox's
/// deployment packages.
struct Zip {
    entries: Vec<Entry>,
}

fn u16_at(b: &[u8], i: usize) -> Result<u16, String> {
    b.get(i..i + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| "truncated zip".into())
}
fn u32_at(b: &[u8], i: usize) -> Result<u32, String> {
    b.get(i..i + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| "truncated zip".into())
}

impl Zip {
    /// Parses a zip's central directory directly from a seekable `File` without
    /// buffering the entire archive in memory.
    #[cfg(not(target_arch = "wasm32"))]
    fn from_file(file: &mut std::fs::File) -> Result<Zip, String> {
        let file_len = file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("seek zip end: {e}"))?;
        let tail_len = file_len.min(65_536 + 22);
        file.seek(SeekFrom::Start(file_len - tail_len))
            .map_err(|e| format!("seek zip tail: {e}"))?;
        let mut tail = vec![0u8; tail_len as usize];
        file.read_exact(&mut tail)
            .map_err(|e| format!("read zip tail: {e}"))?;
        let (off, len) = Self::end_record(&tail)?;
        if off.checked_add(len).is_none_or(|end| end > file_len) || len > (64 << 20) {
            return Err("central directory out of range".into());
        }
        file.seek(SeekFrom::Start(off))
            .map_err(|e| format!("seek central directory: {e}"))?;
        let mut cd = vec![0u8; len as usize];
        file.read_exact(&mut cd)
            .map_err(|e| format!("read central directory: {e}"))?;
        Ok(Zip { entries: Self::central(&cd)? })
    }

    /// Reads and verifies one entry directly from a seekable `File`.
    #[cfg(not(target_arch = "wasm32"))]
    fn read_entry_from_file(file: &mut std::fs::File, e: &Entry) -> Result<Vec<u8>, String> {
        file.seek(SeekFrom::Start(e.offset))
            .map_err(|err| format!("seek local header: {err}"))?;
        let mut hdr = [0u8; 30];
        file.read_exact(&mut hdr).map_err(|_| "truncated zip".to_string())?;
        if &hdr[0..4] != b"PK\x03\x04" {
            return Err("bad local header".into());
        }
        let nl = u16_at(&hdr, 26)? as u64;
        let el = u16_at(&hdr, 28)? as u64;
        let start = e
            .offset
            .checked_add(30)
            .and_then(|v| v.checked_add(nl))
            .and_then(|v| v.checked_add(el))
            .ok_or("entry data out of range")?;
        file.seek(SeekFrom::Start(start))
            .map_err(|err| format!("seek entry data: {err}"))?;
        let data = match e.method {
            0 => {
                let mut out = vec![0u8; e.comp_size as usize];
                file.read_exact(&mut out)
                    .map_err(|_| "entry data out of range".to_string())?;
                out
            }
            8 => {
                let mut out = Vec::with_capacity(e.size.min(64 << 20) as usize);
                let limited = file.take(e.comp_size);
                flate2::read::DeflateDecoder::new(limited)
                    .read_to_end(&mut out)
                    .map_err(|err| format!("inflate: {err}"))?;
                out
            }
            m => return Err(format!("compression method {m} not supported")),
        };
        let mut crc = flate2::Crc::new();
        crc.update(&data);
        if data.len() as u64 != e.size || crc.sum() != e.crc {
            return Err("checksum mismatch".into());
        }
        Ok(data)
    }

    /// (central directory offset, length) from the tail of a zip.
    fn end_record(tail: &[u8]) -> Result<(u64, u64), String> {
        let pos = tail
            .windows(4)
            .rposition(|w| w == b"PK\x05\x06")
            .ok_or("no zip end record")?;
        let len = u32_at(tail, pos + 12)? as u64;
        let off = u32_at(tail, pos + 16)? as u64;
        if len == 0xFFFF_FFFF || off == 0xFFFF_FFFF {
            return Err("zip64 not supported".into());
        }
        Ok((off, len))
    }

    fn central(cd: &[u8]) -> Result<Vec<Entry>, String> {
        let mut out = Vec::new();
        let mut p = 0;
        while p + 46 <= cd.len() && &cd[p..p + 4] == b"PK\x01\x02" {
            let method = u16_at(cd, p + 10)?;
            let crc = u32_at(cd, p + 16)?;
            let comp_size = u32_at(cd, p + 20)? as u64;
            let size = u32_at(cd, p + 24)? as u64;
            let nl = u16_at(cd, p + 28)? as usize;
            let el = u16_at(cd, p + 30)? as usize;
            let cl = u16_at(cd, p + 32)? as usize;
            let offset = u32_at(cd, p + 42)? as u64;
            let name = cd.get(p + 46..p + 46 + nl).ok_or("truncated zip")?;
            out.push(Entry {
                name: String::from_utf8_lossy(name).into_owned(),
                method,
                crc,
                comp_size,
                size,
                offset,
            });
            p += 46 + nl + el + cl;
        }
        Ok(out)
    }

    /// The entry's data, given bytes where its local header starts at `e.offset`.
    fn read_entry(bytes: &[u8], e: &Entry) -> Result<Vec<u8>, String> {
        let h = e.offset as usize;
        if bytes.get(h..h + 4) != Some(b"PK\x03\x04") {
            return Err("bad local header".into());
        }
        let nl = u16_at(bytes, h + 26)? as usize;
        let el = u16_at(bytes, h + 28)? as usize;
        let start = h + 30 + nl + el;
        let comp = bytes
            .get(start..start + e.comp_size as usize)
            .ok_or("entry data out of range")?;
        let data = match e.method {
            0 => comp.to_vec(),
            8 => {
                let mut out = Vec::with_capacity(e.size as usize);
                flate2::read::DeflateDecoder::new(comp)
                    .read_to_end(&mut out)
                    .map_err(|err| format!("inflate: {err}"))?;
                out
            }
            m => return Err(format!("compression method {m} not supported")),
        };
        let mut crc = flate2::Crc::new();
        crc.update(&data);
        if data.len() as u64 != e.size || crc.sum() != e.crc {
            return Err("checksum mismatch".into());
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_escaping_paths() {
        let d = std::env::temp_dir().join(format!("rs-sc-test-{}", std::process::id()));
        assert!(write_file(&d, "..\\evil.txt", b"x").is_err());
        assert!(write_file(&d, "a/../../evil.txt", b"x").is_err());
        assert!(write_file(&d, "C:\\evil.txt", b"x").is_err());
        assert!(write_file(&d, "\\sub\\ok.txt", b"x").is_ok());
        assert!(d.join("sub/ok.txt").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn play_critical_packages_are_ordered_first() {
        assert_eq!(PACKAGES[0].0, "extracontent-scripts.zip");
        assert_eq!(PACKAGES[1].0, "content-avatar.zip");
    }

    #[test]
    fn stage_dir_is_version_keyed_and_cleans_stale_siblings() {
        let root = std::env::temp_dir().join(format!("rs-sc-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let keep = stage_dir_name("version-abc123");
        let other = stage_dir_name("version-old999");
        assert_ne!(keep, other);
        assert!(keep.starts_with(".studio-stage-"));
        std::fs::create_dir_all(root.join(&keep)).unwrap();
        std::fs::create_dir_all(root.join(&other)).unwrap();
        std::fs::create_dir_all(root.join(".studio-partial-42")).unwrap();
        std::fs::create_dir_all(root.join("unrelated")).unwrap();
        cleanup_stale_stages(&root, &keep);
        assert!(root.join(&keep).is_dir());
        assert!(!root.join(&other).exists());
        assert!(!root.join(".studio-partial-42").exists());
        assert!(root.join("unrelated").is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_from_file_reads_stored_and_deflated_entries() {
        use std::io::Write;
        fn build_zip(items: &[(&str, &[u8], bool)]) -> Vec<u8> {
            let mut out = Vec::new();
            let mut cd = Vec::new();
            for &(name, data, deflate) in items {
                let offset = out.len() as u32;
                let mut crc = flate2::Crc::new();
                crc.update(data);
                let crc_val = crc.sum();
                let (method, comp): (u16, Vec<u8>) = if deflate {
                    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                    enc.write_all(data).unwrap();
                    (8, enc.finish().unwrap())
                } else {
                    (0, data.to_vec())
                };
                out.extend_from_slice(b"PK\x03\x04");
                out.extend_from_slice(&20u16.to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(&method.to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                out.extend_from_slice(&crc_val.to_le_bytes());
                out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(name.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes());
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(&comp);

                cd.extend_from_slice(b"PK\x01\x02");
                cd.extend_from_slice(&20u16.to_le_bytes());
                cd.extend_from_slice(&20u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&method.to_le_bytes());
                cd.extend_from_slice(&0u32.to_le_bytes());
                cd.extend_from_slice(&crc_val.to_le_bytes());
                cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
                cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
                cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u16.to_le_bytes());
                cd.extend_from_slice(&0u32.to_le_bytes());
                cd.extend_from_slice(&offset.to_le_bytes());
                cd.extend_from_slice(name.as_bytes());
            }
            let cd_off = out.len() as u32;
            let cd_len = cd.len() as u32;
            out.extend_from_slice(&cd);
            out.extend_from_slice(b"PK\x05\x06");
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(items.len() as u16).to_le_bytes());
            out.extend_from_slice(&(items.len() as u16).to_le_bytes());
            out.extend_from_slice(&cd_len.to_le_bytes());
            out.extend_from_slice(&cd_off.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out
        }
        let zip_bytes = build_zip(&[
            ("a/stored.txt", b"hello stored", false),
            ("b/deflated.txt", b"hello deflated repeated repeated repeated!", true),
        ]);
        let path = std::env::temp_dir().join(format!("rs-sc-zip-{}.zip", std::process::id()));
        std::fs::write(&path, &zip_bytes).unwrap();
        let mut f = std::fs::File::open(&path).unwrap();
        let zip = Zip::from_file(&mut f).unwrap();
        assert_eq!(zip.entries.len(), 2);
        assert_eq!(Zip::read_entry_from_file(&mut f, &zip.entries[0]).unwrap(), b"hello stored");
        assert_eq!(
            Zip::read_entry_from_file(&mut f, &zip.entries[1]).unwrap(),
            b"hello deflated repeated repeated repeated!"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parses_content_range_headers() {
        assert_eq!(
            parse_content_range("bytes 100-199/500"),
            Some(ContentRange::Range { start: 100, end: 199, total: Some(500) })
        );
        assert_eq!(
            parse_content_range("bytes 0-9/*"),
            Some(ContentRange::Range { start: 0, end: 9, total: None })
        );
        assert_eq!(
            parse_content_range("bytes */500"),
            Some(ContentRange::Unsatisfied { total: 500 })
        );
        assert_eq!(parse_content_range("items 0-5/10"), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn download_to_file_resumes_partial_body_via_range() {
        use std::io::Write;
        use std::net::TcpListener;

        let payload: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
        let split = 5_000usize;
        let payload_srv = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            // Request 1: send partial body and close early to simulate a Wi-Fi drop.
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_srv.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&payload_srv[..split]);
            }
            // Request 2: expect Range: bytes=<split>- and serve the remainder as 206.
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 1024];
                let n = s.read(&mut req).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req[..n]);
                let expected_range = format!("bytes={split}-");
                assert!(
                    req_str.to_ascii_lowercase().contains(&expected_range),
                    "expected Range header `{expected_range}`, got:\n{req_str}"
                );
                let rem = &payload_srv[split..];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    split,
                    payload_srv.len() - 1,
                    payload_srv.len(),
                    rem.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(rem);
            }
        });

        let dest = std::env::temp_dir().join(format!("rs-sc-resume-{}.part", std::process::id()));
        let _ = std::fs::remove_file(&dest);
        let url = format!("http://127.0.0.1:{port}/content-platform-fonts.zip");
        download_to_file(&agent(), &url, &dest).unwrap();
        srv.join().unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
        let _ = std::fs::remove_file(&dest);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn download_to_file_accepts_416_when_already_complete() {
        use std::io::Write;
        use std::net::TcpListener;

        let payload = b"already-complete-zip-bytes".to_vec();
        let total = payload.len();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let hdr = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(hdr.as_bytes());
            }
        });

        let dest = std::env::temp_dir().join(format!("rs-sc-416-{}.part", std::process::id()));
        std::fs::write(&dest, &payload).unwrap();
        let url = format!("http://127.0.0.1:{port}/done.zip");
        download_to_file(&agent(), &url, &dest).unwrap();
        srv.join().unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
        let _ = std::fs::remove_file(&dest);
    }

    #[test]
    fn has_reflection_metadata_detects_missing_and_present() {
        let dir = std::env::temp_dir().join(format!("rs-sc-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!has_reflection_metadata(&dir));
        std::fs::write(dir.join("ReflectionMetadata.xml"), "<roblox/>").unwrap();
        assert!(has_reflection_metadata(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_fonts_detects_missing_and_present() {
        let dir = std::env::temp_dir().join(format!("rs-sc-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("content/fonts/families")).unwrap();
        assert!(!has_fonts(&dir));
        std::fs::write(dir.join("content/fonts/families/SourceSansPro.json"), "{}").unwrap();
        assert!(!has_fonts(&dir));
        std::fs::write(dir.join("content/fonts/families/FredokaOne.json"), "{}").unwrap();
        assert!(!has_fonts(&dir));
        std::fs::write(dir.join("content/fonts/FredokaOne-Regular.ttf"), b"ttf").unwrap();
        assert!(has_fonts(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
