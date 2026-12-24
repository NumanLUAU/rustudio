//! In-memory virtual Studio content & asset store for `wasm32`.
//!
//! Uses a two-stage bundle so initial page load is fast:
//! 1. `./studio-boot.pack.gz` (~3–4 MB) — fetched in parallel with WASM so
//!    `BuilderSans`/`BuilderMono` fonts, `ReflectionMetadata.xml`, the 3D
//!    `ViewSelector` cube, skyboxes (`sky512`, `indoor512`), `studs.dds`,
//!    `brdfLUT.dds`, and built-in Baseplate/Sky textures are ready on frame 1.
//! 2. `./studio-extra.pack.gz` — streamed silently in the background after the
//!    editor is already interactive (extra fonts, water normals, clouds, R15/R6
//!    avatar rigs & animations, `PlayerScripts`, sounds + classic Oof, UI
//!    textures, and legacy assets), merging into the same VFS.
//! 3. `./rbx-assets/<id>.bin` — on-demand 512×512 Roblox PBR material packs.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

#[cfg(target_arch = "wasm32")]
#[path = "studio_cdn_web.rs"]
pub mod cdn;

#[derive(Default)]
struct Bundle {
    /// Lowercased normalized relative path from Studio root -> raw bytes.
    files: HashMap<String, Arc<Vec<u8>>>,
    /// Lowercased normalized directory path -> sorted (entry_name, is_dir).
    dirs: HashMap<String, Vec<(String, bool)>>,
    /// Lowercased `studio_svg_textures` icon stem -> lowercased path in `files`.
    svg_icons: HashMap<String, String>,
}

impl Bundle {
    fn insert_dir_entry(
        dirs: &mut HashMap<String, Vec<(String, bool)>>,
        parent: String,
        name: &str,
        is_dir: bool,
    ) {
        let list = dirs.entry(parent).or_default();
        match list.binary_search_by(|(existing, _)| existing.as_str().cmp(name)) {
            Ok(idx) => list[idx].1 |= is_dir,
            Err(idx) => list.insert(idx, (name.to_string(), is_dir)),
        }
    }

    fn should_skip_mobile(key: &str, mobile: bool) -> bool {
        mobile
            && (key.ends_with("@3x.png")
                || (key.starts_with("content/studio_svg_textures/") && key.contains("/light/")))
    }

    fn insert_entry(&mut self, orig_path: &str, data: impl Into<Arc<Vec<u8>>>, mobile: bool) -> bool {
        let key = norm(orig_path);
        if key.is_empty() || Self::should_skip_mobile(&key, mobile) {
            return false;
        }
        let parts: Vec<&str> = orig_path
            .split(['/', '\\'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        if parts.is_empty() || parts.iter().any(|p| *p == ".." || p.contains(':')) {
            return false;
        }
        let mut parent = String::new();
        for (i, part) in parts.iter().enumerate() {
            let is_dir = i + 1 < parts.len();
            Self::insert_dir_entry(&mut self.dirs, parent.clone(), part, is_dir);
            if i > 0 {
                parent.push('/');
            }
            parent.push_str(&part.to_ascii_lowercase());
        }
        if key.starts_with("content/studio_svg_textures/") && key.ends_with(".png") {
            if let Some(fname) = key.rsplit('/').next() {
                if let Some(stem) = fname.strip_suffix(".png") {
                    let dark = key.contains("/dark/");
                    let insert = !self.svg_icons.contains_key(stem) || dark;
                    if insert {
                        self.svg_icons.insert(stem.to_string(), key.clone());
                    }
                    if let Some(no_rib) = stem.strip_prefix("ribbon") {
                        let clean = no_rib.strip_suffix("small").unwrap_or(no_rib);
                        if !clean.is_empty() && (!self.svg_icons.contains_key(clean) || dark) {
                            self.svg_icons.insert(clean.to_string(), key.clone());
                        }
                    }
                }
            }
        }
        self.files.insert(key, data.into());
        true
    }
}

/// True on browsers with strict per-tab RAM limits (mobile Safari/Android,
/// Xbox Edge SRA sandbox, or mobile-SoC tablets) where eager multi-thousand
/// file packs and unbounded dynamic asset caches risk OOM tab kills.
#[cfg(target_arch = "wasm32")]
fn constrained_memory_browser() -> bool {
    if crate::rustudio_settings::mobile_ui() {
        return true;
    }
    static CONSTRAINED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CONSTRAINED.get_or_init(|| {
        use wasm_bindgen::JsCast;
        let Some(w) = web_sys::window() else { return false };
        let call = |name: &str| {
            js_sys::Reflect::get(&w, &name.into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok())
                .and_then(|f| f.call0(&w).ok())
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        };
        call("__rswIsXbox") || call("__rswIsMobileGpu")
    })
}

/// On mobile/console browsers (iOS Safari ~1 GB Jetsam cap, Xbox Edge SRA),
/// keep dynamically fetched `rbxassetid://` binaries bounded in FIFO order so
/// raw PNG/DDS/mesh/sound blobs don't grow WASM linear memory unboundedly.
#[cfg(target_arch = "wasm32")]
const MOBILE_RBX_DYNAMIC_MAX_BYTES: usize = 24 * 1024 * 1024;

#[derive(Default)]
struct DynamicRbxStore {
    files: HashMap<u64, Arc<Vec<u8>>>,
    order: VecDeque<u64>,
    total_bytes: usize,
}

impl DynamicRbxStore {
    fn get(&self, id: u64) -> Option<Arc<Vec<u8>>> {
        self.files.get(&id).cloned()
    }

    fn insert(&mut self, id: u64, bytes: Arc<Vec<u8>>) {
        let len = bytes.len();
        if let Some(old) = self.files.insert(id, bytes) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        } else {
            self.order.push_back(id);
        }
        self.total_bytes = self.total_bytes.saturating_add(len);
        #[cfg(target_arch = "wasm32")]
        if constrained_memory_browser() {
            self.trim_to(MOBILE_RBX_DYNAMIC_MAX_BYTES, Some(id));
        }
    }

    fn remove(&mut self, id: u64) {
        if let Some(old) = self.files.remove(&id) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
    }

    fn trim_to(&mut self, max_bytes: usize, keep: Option<u64>) {
        let mut remaining_checks = self.order.len();
        while self.total_bytes > max_bytes && remaining_checks > 0 {
            let Some(id) = self.order.pop_front() else {
                break;
            };
            remaining_checks -= 1;
            if Some(id) == keep {
                self.order.push_back(id);
                continue;
            }
            if let Some(old) = self.files.remove(&id) {
                self.total_bytes = self.total_bytes.saturating_sub(old.len());
            }
        }
        if self.files.is_empty() {
            self.order.clear();
            self.total_bytes = 0;
        }
    }
}

static LOADED: AtomicBool = AtomicBool::new(false);
static BG_LOADING: AtomicUsize = AtomicUsize::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static BUNDLE: LazyLock<RwLock<Bundle>> = LazyLock::new(|| RwLock::new(Bundle::default()));

/// Bumped whenever files are added to the VFS or a background pack finishes
/// loading, so the renderer retries `rbxasset://` assets that were pending.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Marks a background Studio asset pack download as in-flight so `rbxasset://`
/// lookups return `Fetch::Pending` instead of permanently failing before the
/// pack finishes streaming in.
pub fn begin_bg_load() {
    BG_LOADING.fetch_add(1, Ordering::AcqRel);
}

/// Balances a prior [`begin_bg_load`] call once the background pack finishes.
pub fn end_bg_load() {
    let _ = BG_LOADING.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| Some(n.saturating_sub(1)));
    GENERATION.fetch_add(1, Ordering::Release);
}

/// True while background Studio asset packs (`studio-extra`, `studio-coreui`)
/// are still downloading and unpacking into the VFS.
pub fn is_bg_loading() -> bool {
    BG_LOADING.load(Ordering::Acquire) > 0
}

/// On `wasm32`, lazily starts a one-time CDN download of `content-sounds.zip`
/// (plus classic Oof) if a `rbxasset://sounds/*` asset is requested after boot
/// and wasn't present in the loaded pack (e.g. mobile browsers that skipped
/// `studio-extra.pack.gz`). Returns `true` if a load is now in flight.
#[cfg(target_arch = "wasm32")]
pub fn ensure_sounds_loading() -> bool {
    static SOUNDS_STARTED: AtomicBool = AtomicBool::new(false);
    if SOUNDS_STARTED.swap(true, Ordering::AcqRel) {
        return is_bg_loading();
    }
    begin_bg_load();
    wasm_bindgen_futures::spawn_local(async move {
        match cdn::load_sounds_from_cdn().await {
            Ok(n) => log::info!("Loaded Studio sounds from Roblox CDN ({n} files)"),
            Err(e) => log::warn!("Studio sounds CDN fetch failed: {e}"),
        }
        end_bg_load();
    });
    true
}

/// On `wasm32`, lazily starts a one-time CDN download of
/// `content-studio_svg_textures.zip` if a `rbxasset://studio_svg_textures/*`
/// or `rbxlocaltheme://*` icon is requested and wasn't present in the loaded
/// pack. Returns `true` if a load is now in flight.
#[cfg(target_arch = "wasm32")]
pub fn ensure_svg_textures_loading() -> bool {
    // On mobile and console browsers (iOS Safari ~1 GB Jetsam cap, Xbox Edge
    // SRA sandbox), skip downloading and unpacking the 7,473-file desktop
    // ribbon SVG zip (~73 MB WASM heap) unless the user explicitly opted into
    // extra packs (`?extra=1`).
    if constrained_memory_browser() {
        let allow = web_sys::window()
            .and_then(|w| w.location().search().ok())
            .is_some_and(|s| s.contains("extra=1"));
        if !allow {
            return false;
        }
    }
    static SVG_STARTED: AtomicBool = AtomicBool::new(false);
    if SVG_STARTED.swap(true, Ordering::AcqRel) {
        return is_bg_loading();
    }
    begin_bg_load();
    wasm_bindgen_futures::spawn_local(async move {
        match cdn::load_svg_textures_from_cdn().await {
            Ok(n) => log::info!("Loaded Studio SVG textures from Roblox CDN ({n} files)"),
            Err(e) => log::warn!("Studio SVG textures CDN fetch failed: {e}"),
        }
        end_bg_load();
    });
    true
}
static RBX_DYNAMIC: LazyLock<Mutex<DynamicRbxStore>> =
    LazyLock::new(|| Mutex::new(DynamicRbxStore::default()));
static CORE_PATCH_BYTES: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// Stores raw `DataModelPatch.rbxm` bytes fetched in the browser for `core_scripts`.
pub fn set_core_patch(bytes: Vec<u8>) {
    if let Ok(mut g) = CORE_PATCH_BYTES.lock() {
        *g = Some(bytes);
    }
}

/// True when raw `DataModelPatch.rbxm` bytes are ready to decode.
pub fn has_core_patch() -> bool {
    CORE_PATCH_BYTES.lock().ok().is_some_and(|g| g.is_some())
}

/// Takes (and frees from VFS) the raw `DataModelPatch.rbxm` bytes for decoding.
pub fn take_core_patch() -> Option<Vec<u8>> {
    CORE_PATCH_BYTES.lock().ok().and_then(|mut g| g.take())
}

/// Borrows the raw `DataModelPatch.rbxm` bytes in-place so `wasm32` can decode
/// and move directly into the client `Document` without keeping a duplicate
/// decoded `WeakDom` cached in `PATCH_CACHE`.
pub fn with_core_patch<R>(f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    let g = CORE_PATCH_BYTES.lock().ok()?;
    g.as_deref().map(f)
}

fn norm(rel: &str) -> String {
    rel.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
        .to_ascii_lowercase()
}

/// Unpacks and merges a gzipped `RSWP` Studio bundle into memory.
/// Streams directly from `GzDecoder` entry-by-entry so unpacking a 40 MB
/// bundle never holds a second full-bundle raw copy in WASM linear memory.
/// Safe to call multiple times (boot pack first, extra pack in background).
pub fn install_bundle(gz_bytes: &[u8]) -> Result<usize, String> {
    let mut gz = flate2::read::GzDecoder::new(gz_bytes);
    let mut header = [0u8; 8];
    gz.read_exact(&mut header)
        .map_err(|e| format!("studio bundle gunzip header failed: {e}"))?;
    if &header[..4] != b"RSWP" {
        return Err("studio bundle has invalid magic".into());
    }
    let count = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    #[cfg(target_arch = "wasm32")]
    let mobile = constrained_memory_browser();
    #[cfg(not(target_arch = "wasm32"))]
    let mobile = false;

    let mut b = BUNDLE.write().map_err(|_| "studio vfs poisoned".to_string())?;
    b.files.reserve(count);
    let mut path_buf = Vec::new();
    let mut added = 0usize;

    for _ in 0..count {
        let mut len2 = [0u8; 2];
        gz.read_exact(&mut len2)
            .map_err(|_| "truncated studio bundle path length".to_string())?;
        let plen = u16::from_le_bytes(len2) as usize;
        path_buf.resize(plen, 0);
        gz.read_exact(&mut path_buf)
            .map_err(|_| "truncated studio bundle path".to_string())?;
        let orig_path = std::str::from_utf8(&path_buf)
            .map_err(|e| format!("invalid utf8 path: {e}"))?;
        let mut len4 = [0u8; 4];
        gz.read_exact(&mut len4)
            .map_err(|_| "truncated studio bundle data length".to_string())?;
        let dlen = u32::from_le_bytes(len4) as usize;
        let key = norm(orig_path);

        // On mobile browsers, skip unpacking unused high-DPI @3x sprites and
        // light-theme Studio SVG icons to keep WASM memory low at boot.
        if Bundle::should_skip_mobile(&key, mobile) {
            std::io::copy(&mut gz.by_ref().take(dlen as u64), &mut std::io::sink())
                .map_err(|_| "truncated studio bundle data".to_string())?;
            continue;
        }

        let mut data_vec = vec![0u8; dlen];
        gz.read_exact(&mut data_vec)
            .map_err(|_| "truncated studio bundle data".to_string())?;

        if b.insert_entry(orig_path, data_vec, mobile) {
            added += 1;
        }
    }

    LOADED.store(true, Ordering::Release);
    GENERATION.fetch_add(1, Ordering::Release);
    Ok(added)
}

/// Inserts a single Studio file into the in-memory VFS (used by browser CDN fallback).
pub fn insert_studio_file(orig_path: &str, data: Vec<u8>) -> Result<(), String> {
    #[cfg(target_arch = "wasm32")]
    let mobile = constrained_memory_browser();
    #[cfg(not(target_arch = "wasm32"))]
    let mobile = false;
    let mut b = BUNDLE.write().map_err(|_| "studio vfs poisoned".to_string())?;
    b.insert_entry(orig_path, data, mobile);
    LOADED.store(true, Ordering::Release);
    GENERATION.fetch_add(1, Ordering::Release);
    Ok(())
}

/// Extracts matching files from a standard ZIP archive straight into the Studio VFS
/// under `mount_prefix` (e.g. `"content/fonts"`), skipping entries rejected by `filter`
/// or mobile memory guards.
pub fn install_zip_entries(
    zip_bytes: &[u8],
    mount_prefix: &str,
    filter: impl Fn(&str) -> bool,
) -> Result<usize, String> {
    #[cfg(target_arch = "wasm32")]
    let mobile = constrained_memory_browser();
    #[cfg(not(target_arch = "wasm32"))]
    let mobile = false;

    let eocd_off = zip_bytes
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .ok_or_else(|| "ZIP end-of-central-directory not found".to_string())?;
    if eocd_off + 22 > zip_bytes.len() {
        return Err("truncated ZIP EOCD".into());
    }
    let cd_size = u32::from_le_bytes(zip_bytes[eocd_off + 12..eocd_off + 16].try_into().unwrap()) as usize;
    let cd_off = u32::from_le_bytes(zip_bytes[eocd_off + 16..eocd_off + 20].try_into().unwrap()) as usize;
    let cd_end = cd_off
        .checked_add(cd_size)
        .filter(|&end| end <= zip_bytes.len())
        .ok_or_else(|| "ZIP central directory out of bounds".to_string())?;

    let prefix = mount_prefix.trim_matches(['/', '\\']);
    let mut b = BUNDLE.write().map_err(|_| "studio vfs poisoned".to_string())?;
    let mut pos = cd_off;
    let mut added = 0usize;

    while pos + 46 <= cd_end {
        if &zip_bytes[pos..pos + 4] != b"PK\x01\x02" {
            break;
        }
        let method = u16::from_le_bytes(zip_bytes[pos + 10..pos + 12].try_into().unwrap());
        let comp_size = u32::from_le_bytes(zip_bytes[pos + 20..pos + 24].try_into().unwrap()) as usize;
        let uncomp_size = u32::from_le_bytes(zip_bytes[pos + 24..pos + 28].try_into().unwrap()) as usize;
        let name_len = u16::from_le_bytes(zip_bytes[pos + 28..pos + 30].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(zip_bytes[pos + 30..pos + 32].try_into().unwrap()) as usize;
        let comment_len = u16::from_le_bytes(zip_bytes[pos + 32..pos + 34].try_into().unwrap()) as usize;
        let local_off = u32::from_le_bytes(zip_bytes[pos + 42..pos + 46].try_into().unwrap()) as usize;

        let name_end = pos + 46 + name_len;
        if name_end > cd_end {
            break;
        }
        let raw_name = String::from_utf8_lossy(&zip_bytes[pos + 46..name_end]).replace('\\', "/");
        pos = name_end + extra_len + comment_len;

        if raw_name.ends_with('/') || raw_name.is_empty() || !filter(&raw_name) {
            continue;
        }
        let clean = raw_name.trim_start_matches('/');
        let full_path = if prefix.is_empty() {
            clean.to_string()
        } else {
            format!("{prefix}/{clean}")
        };
        if Bundle::should_skip_mobile(&norm(&full_path), mobile) {
            continue;
        }
        if local_off + 30 > zip_bytes.len() || &zip_bytes[local_off..local_off + 4] != b"PK\x03\x04" {
            continue;
        }
        let l_name = u16::from_le_bytes(zip_bytes[local_off + 26..local_off + 28].try_into().unwrap()) as usize;
        let l_extra = u16::from_le_bytes(zip_bytes[local_off + 28..local_off + 30].try_into().unwrap()) as usize;
        let data_start = local_off + 30 + l_name + l_extra;
        let Some(data_end) = data_start.checked_add(comp_size) else { continue };
        if data_end > zip_bytes.len() {
            continue;
        }
        let raw = &zip_bytes[data_start..data_end];
        let data_vec = match method {
            0 => raw.to_vec(),
            8 => {
                let mut out = Vec::with_capacity(uncomp_size.min(64 * 1024 * 1024));
                let mut dec = flate2::read::DeflateDecoder::new(raw);
                if dec.read_to_end(&mut out).is_err() {
                    continue;
                }
                out
            }
            _ => continue,
        };
        if b.insert_entry(&full_path, data_vec, mobile) {
            added += 1;
        }
    }

    if added > 0 {
        LOADED.store(true, Ordering::Release);
        GENERATION.fetch_add(1, Ordering::Release);
    }
    Ok(added)
}

pub fn is_loaded() -> bool {
    load_embedded();
    LOADED.load(Ordering::Acquire)
}

/// An exported game's "content/..." files are the whole Studio folder, so
/// nothing is read from, or written to, one on disk.
fn load_embedded() {
    static DONE: std::sync::Once = std::sync::Once::new();
    if !crate::embedded::active() {
        return;
    }
    DONE.call_once(|| {
        let Ok(mut b) = BUNDLE.write() else { return };
        for key in crate::embedded::keys() {
            if let (Some(rel), Some(data)) = (key.strip_prefix("content/"), crate::embedded::get(key)) {
                b.insert_entry(rel, data, false);
            }
        }
        LOADED.store(true, Ordering::Release);
        GENERATION.fetch_add(1, Ordering::Release);
    });
}

/// Reads a file by path relative to the Studio root (case-insensitive).
pub fn read_studio(rel: &str) -> Option<Arc<Vec<u8>>> {
    if !is_loaded() {
        return None;
    }
    let b = BUNDLE.read().ok()?;
    b.files.get(&norm(rel)).cloned()
}

pub fn read_studio_text(rel: &str) -> Option<String> {
    let bytes = read_studio(rel)?;
    String::from_utf8(bytes.as_ref().clone()).ok()
}

pub const VFS_STUDIO_ROOT: &str = "/__studio_vfs__";

/// If `path` is under the virtual `/__studio_vfs__` root, returns the normalized relative path.
pub fn vfs_rel(path: &std::path::Path) -> Option<String> {
    let s = path.to_string_lossy();
    s.strip_prefix(VFS_STUDIO_ROOT)
        .map(|r| r.trim_start_matches('/').to_string())
}

/// Checks whether a virtual `/__studio_vfs__/...` file exists in the loaded bundle.
pub fn exists_vfs_path(path: &std::path::Path) -> bool {
    vfs_rel(path).is_some_and(|rel| read_studio(&rel).is_some())
}

/// Reads a virtual `/__studio_vfs__/...` file from the loaded bundle.
pub fn read_vfs_path(path: &std::path::Path) -> Option<Arc<Vec<u8>>> {
    let rel = vfs_rel(path)?;
    read_studio(&rel)
}

/// Reads a virtual `/__studio_vfs__/...` UTF-8 text file from the loaded bundle.
pub fn read_vfs_path_text(path: &std::path::Path) -> Option<String> {
    let rel = vfs_rel(path)?;
    read_studio_text(&rel)
}

pub fn has_studio_dir(rel: &str) -> bool {
    if !is_loaded() {
        return false;
    }
    BUNDLE
        .read()
        .ok()
        .is_some_and(|b| b.dirs.contains_key(&norm(rel)))
}

pub fn list_dir(rel: &str) -> Vec<(String, bool)> {
    if !is_loaded() {
        return Vec::new();
    }
    BUNDLE
        .read()
        .ok()
        .and_then(|b| b.dirs.get(&norm(rel)).cloned())
        .unwrap_or_default()
}

/// Resolves an `rbxasset://` or `rbxlocaltheme://` URI against the loaded bundle.
pub fn read_uri(id: &str) -> Option<Arc<Vec<u8>>> {
    if !is_loaded() {
        return None;
    }
    let b = BUNDLE.read().ok()?;
    let id = id.trim();
    if let Some(rest) = id.strip_prefix("rbxasset://") {
        let rest = norm(rest);
        for prefix in [
            "content/",
            "studiocontent/",
            "platformcontent/pc/",
            "extracontent/",
        ] {
            if let Some(data) = b.files.get(&format!("{prefix}{rest}")) {
                return Some(data.clone());
            }
        }
        if matches!(rest.as_str(), "sounds/uuhhh.mp3" | "sounds/uuhhh.wav") {
            if let Some(data) = b.files.get("classic-sounds/uuhhh.mp3") {
                return Some(data.clone());
            }
            if let Some(data) = b.files.get("content/sounds/oof.ogg") {
                return Some(data.clone());
            }
        }
        return None;
    }
    if let Some(rest) = id.strip_prefix("rbxlocaltheme://") {
        let stem = norm(rest);
        let stem = stem.strip_suffix(".png").unwrap_or(&stem);
        let path = b.svg_icons.get(stem)?;
        return b.files.get(path).cloned();
    }
    None
}

/// Looks up a bundled or dynamically fetched `rbxassetid://<id>` binary.
pub fn read_rbx_asset(id: u64) -> Option<Arc<Vec<u8>>> {
    if let Ok(m) = RBX_DYNAMIC.lock() {
        if let Some(v) = m.get(id) {
            return Some(v);
        }
    }
    if let Some(v) = crate::embedded::get(&format!("asset/{id}")) {
        return Some(v);
    }
    if !is_loaded() {
        return None;
    }
    let b = BUNDLE.read().ok()?;
    b.files.get(&format!("rbx/{id}.bin")).cloned()
}

/// Stores a dynamically fetched `rbxassetid://<id>` binary in memory.
pub fn insert_rbx_asset(id: u64, bytes: Arc<Vec<u8>>) {
    if let Ok(mut m) = RBX_DYNAMIC.lock() {
        m.insert(id, bytes);
    }
}

/// Drops a dynamically fetched `rbxassetid://<id>` binary from memory.
pub fn remove_rbx_asset(id: u64) {
    if let Ok(mut m) = RBX_DYNAMIC.lock() {
        m.remove(id);
    }
}

/// Evicts oldest dynamically fetched `rbxassetid://` binaries down to `max_bytes`.
pub fn trim_rbx_assets(max_bytes: usize) {
    if let Ok(mut m) = RBX_DYNAMIC.lock() {
        m.trim_to(max_bytes, None);
    }
}

/// Returns whether `./rbx-assets/<id>.bin` is served by the current web host.
///
/// Queries `./rbx-assets/index.json` at most once per session (coalescing
/// concurrent callers) so hosted deployments without bundled `rbx-assets/`
/// skip per-asset 404 round-trips entirely and go straight to Roblox CDN.
#[cfg(target_arch = "wasm32")]
pub async fn has_local_rbx_asset(id: u64) -> bool {
    use std::cell::RefCell;
    use std::collections::HashSet;

    enum State {
        Uninit,
        Loading,
        Ready(HashSet<u64>),
    }

    thread_local! {
        static LOCAL_IDS: RefCell<State> = const { RefCell::new(State::Uninit) };
    }

    let mut is_loader = false;
    let cached = LOCAL_IDS.with(|cell| {
        let mut st = cell.borrow_mut();
        match &*st {
            State::Ready(set) => Some(set.contains(&id)),
            State::Loading => None,
            State::Uninit => {
                *st = State::Loading;
                is_loader = true;
                None
            }
        }
    });
    if let Some(has) = cached {
        return has;
    }

    if is_loader {
        let mut set = HashSet::new();
        if let Ok(bytes) = fetch_url_bytes("./rbx-assets/index.json").await {
            if let Ok(ids) = serde_json::from_slice::<Vec<u64>>(&bytes) {
                set.extend(ids);
            }
        }
        LOCAL_IDS.with(|cell| {
            *cell.borrow_mut() = State::Ready(set);
        });
    } else {
        for _ in 0..200 {
            let ready = LOCAL_IDS.with(|cell| match &*cell.borrow() {
                State::Ready(set) => Some(set.contains(&id)),
                _ => None,
            });
            if let Some(has) = ready {
                return has;
            }
            sleep_ms(10).await;
        }
    }

    LOCAL_IDS.with(|cell| match &*cell.borrow() {
        State::Ready(set) => set.contains(&id),
        _ => false,
    })
}

/// Async browser timer helper exposed to crates (such as `rustudio-render`)
/// that depend on `rustudio-core` without pulling in `rustudio-account` on wasm.
#[cfg(target_arch = "wasm32")]
pub async fn sleep_ms(ms: u32) {
    rustudio_account::web::web_http::sleep_ms(ms).await;
}

/// Fetches raw bytes from a relative or absolute URL via the browser Fetch API.
/// If `window.__rswBootPack` was prefetched in `<head>` for `./studio-boot.pack.gz`,
/// reuses that in-flight promise so the asset pack downloads in parallel with WASM.
#[cfg(target_arch = "wasm32")]
pub async fn fetch_url_bytes(url: &str) -> Result<Vec<u8>, String> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen_futures::JsFuture;

    let window = web_sys::window().ok_or_else(|| "no browser window".to_string())?;
    if url == "./studio-boot.pack.gz" {
        if let Ok(p) = js_sys::Reflect::get(&window, &"__rswBootPack".into()) {
            if let Ok(promise) = p.dyn_into::<js_sys::Promise>() {
                let _ = js_sys::Reflect::delete_property(&window, &"__rswBootPack".into());
                if let Ok(ab) = JsFuture::from(promise).await {
                    if !ab.is_null() && !ab.is_undefined() {
                        return Ok(js_sys::Uint8Array::new(&ab).to_vec());
                    }
                }
            }
        }
    }
    let resp_val = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(|e| format!("fetch {url}: {e:?}"))?;
    let resp: web_sys::Response = resp_val
        .dyn_into()
        .map_err(|_| format!("fetch {url}: response cast failed"))?;
    if !resp.ok() {
        return Err(format!("fetch {url}: HTTP {}", resp.status()));
    }
    let ab_promise = resp
        .array_buffer()
        .map_err(|e| format!("fetch {url}: array_buffer: {e:?}"))?;
    let ab = JsFuture::from(ab_promise)
        .await
        .map_err(|e| format!("fetch {url}: body: {e:?}"))?;
    let arr = js_sys::Uint8Array::new(&ab);
    Ok(arr.to_vec())
}

/// Requests or exits HTML5 Pointer Lock on `#rustudio_canvas`.
#[cfg(target_arch = "wasm32")]
pub fn set_pointer_lock(on: bool) {
    use wasm_bindgen::JsCast as _;
    let Some(win) = web_sys::window() else { return };
    if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswSetPointerLock".into()) {
        if let Ok(func) = fn_val.dyn_into::<js_sys::Function>() {
            let _ = func.call1(&wasm_bindgen::JsValue::NULL, &wasm_bindgen::JsValue::from_bool(on));
        }
    }
}

/// Shows or hides the CSS cursor on `#rustudio_canvas`.
#[cfg(target_arch = "wasm32")]
pub fn set_cursor_visible(visible: bool) {
    use wasm_bindgen::JsCast as _;
    let Some(win) = web_sys::window() else { return };
    if let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswSetCursorVisible".into()) {
        if let Ok(func) = fn_val.dyn_into::<js_sys::Function>() {
            let _ = func.call1(&wasm_bindgen::JsValue::NULL, &wasm_bindgen::JsValue::from_bool(visible));
        }
    }
}

/// Drains accumulated HTML5 Pointer Lock mouse deltas `(dx, dy)` in CSS pixels.
#[cfg(target_arch = "wasm32")]
pub fn take_pointer_lock_delta() -> (f32, f32) {
    use wasm_bindgen::JsCast as _;
    let Some(win) = web_sys::window() else { return (0.0, 0.0) };
    let Ok(fn_val) = js_sys::Reflect::get(&win, &"__rswTakeLockDelta".into()) else {
        return (0.0, 0.0);
    };
    let Ok(func) = fn_val.dyn_into::<js_sys::Function>() else {
        return (0.0, 0.0);
    };
    let Ok(res) = func.call0(&wasm_bindgen::JsValue::NULL) else {
        return (0.0, 0.0);
    };
    let Ok(arr) = res.dyn_into::<js_sys::Array>() else {
        return (0.0, 0.0);
    };
    let dx = arr.get(0).as_f64().unwrap_or(0.0) as f32;
    let dy = arr.get(1).as_f64().unwrap_or(0.0) as f32;
    (dx, dy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn make_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, deflate) in entries {
            let local_off = out.len() as u32;
            let (method, payload): (u16, Vec<u8>) = if deflate {
                let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                enc.write_all(data).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, data.to_vec())
            };
            let name_b = name.as_bytes();
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_b);
            out.extend_from_slice(&payload);

            // Central directory header
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name_b);
        }
        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // End of central directory
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn install_zip_entries_handles_stored_deflated_and_rejects_traversal() {
        let zip = make_zip(&[
            ("families/BuilderSans.json", br#"{"name":"BuilderSans"}"#, true),
            ("plain.txt", b"hello-vfs", false),
            ("../escape.txt", b"nope", false),
            ("skip.bin", b"ignored", false),
        ]);
        let n = install_zip_entries(&zip, "__test_zip_mount", |name| !name.ends_with(".bin")).unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            read_studio("__test_zip_mount/families/BuilderSans.json").as_deref().map(Vec::as_slice),
            Some(&br#"{"name":"BuilderSans"}"#[..]),
        );
        assert_eq!(
            read_studio("__test_zip_mount/plain.txt").as_deref().map(Vec::as_slice),
            Some(&b"hello-vfs"[..]),
        );
        assert!(read_studio("__test_zip_mount/skip.bin").is_none());
        assert!(read_studio("escape.txt").is_none());
    }
}
