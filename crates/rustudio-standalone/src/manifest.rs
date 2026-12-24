//! The assets a hub offers, and a client's checks on them.
//!
//! A hub only ever offers "asset/..." files, and never a model that carries
//! scripts. A client treats the hub as hostile: keys and hashes are checked,
//! sizes bounded, and the cache on disk is named by hash alone.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::package::valid_file_name;
use crate::protocol::AssetEntry;

pub type Hash = [u8; 32];

pub const CHUNK: usize = 256 * 1024;
pub const PAGE: usize = 4096;
pub const MAX_ASSETS: usize = 50_000;
pub const MAX_FILE: u64 = 256 << 20;
/// All of one game's assets together.
pub const MAX_TOTAL: u64 = 2 << 30;

pub fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 64 hex digits.
pub fn parse_hash(text: &str) -> Option<Hash> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn valid_asset_key(key: &str) -> bool {
    key.starts_with("asset/") && valid_file_name(key)
}

/// One game's offer, built by the hub from a package's files.
#[derive(Default)]
pub struct Catalog {
    pub entries: Vec<AssetEntry>,
    blobs: HashMap<Hash, Arc<Vec<u8>>>,
}

impl Catalog {
    /// Takes the assets out of `files`, leaving everything else. Script
    /// carrying models and oversized files are not offered.
    pub fn build(files: &mut BTreeMap<String, Vec<u8>>) -> Catalog {
        let names: Vec<String> = files.keys().filter(|k| valid_asset_key(k)).cloned().collect();
        let mut catalog = Catalog::default();
        let mut total = 0;
        for key in names {
            let Some(bytes) = files.remove(&key) else { continue };
            let size = bytes.len() as u64;
            if size > MAX_FILE
                || total + size > MAX_TOTAL
                || catalog.entries.len() >= MAX_ASSETS
                || crate::assets::holds_scripts(&bytes)
            {
                continue;
            }
            total += size;
            let id = hash(&bytes);
            catalog.entries.push(AssetEntry { key, sha256: hex(&id), size });
            catalog.blobs.entry(id).or_insert_with(|| Arc::new(bytes));
        }
        catalog
    }

    pub fn blob(&self, id: &Hash) -> Option<&Arc<Vec<u8>>> {
        self.blobs.get(id)
    }

    pub fn pages(&self) -> u32 {
        self.entries.len().div_ceil(PAGE).max(1) as u32
    }

    pub fn page(&self, page: u32) -> Vec<AssetEntry> {
        self.entries.chunks(PAGE).nth(page as usize).map(<[_]>::to_vec).unwrap_or_default()
    }
}

/// A client's check of a whole manifest.
pub fn check(entries: &[AssetEntry]) -> Result<(), String> {
    let bad = |what: &str| Err(format!("the hub sent a bad asset list: {what}"));
    if entries.len() > MAX_ASSETS {
        return bad("too many files");
    }
    let mut keys = HashSet::new();
    let mut total: u64 = 0;
    for e in entries {
        if !valid_asset_key(&e.key) {
            return bad("a file is not an asset");
        }
        if !keys.insert(e.key.as_str()) {
            return bad("a file is listed twice");
        }
        if parse_hash(&e.sha256).is_none() {
            return bad("a hash is malformed");
        }
        if e.size > MAX_FILE {
            return bad("a file is too large");
        }
        total += e.size;
        if total > MAX_TOTAL {
            return bad("the files are too large together");
        }
    }
    Ok(())
}

// ------------------------------------------------------------------- chunks

/// A zero byte (no JSON message starts with it), the hash, the offset, data.
const HEADER: usize = 1 + 32 + 8;

pub fn chunk_frame(id: &Hash, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + data.len());
    out.push(0);
    out.extend_from_slice(id);
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(data);
    out
}

pub fn parse_chunk(frame: &[u8]) -> Option<(Hash, u64, &[u8])> {
    if frame.len() < HEADER || frame.len() > HEADER + CHUNK || frame[0] != 0 {
        return None;
    }
    let id = frame[1..33].try_into().ok()?;
    let offset = u64::from_le_bytes(frame[33..HEADER].try_into().ok()?);
    Some((id, offset, &frame[HEADER..]))
}

/// One file being received, in order.
pub struct Assembly {
    id: Hash,
    size: u64,
    data: Vec<u8>,
}

impl Assembly {
    pub fn new(id: Hash, size: u64) -> Self {
        Self { id, size, data: Vec::new() }
    }

    /// The whole file once the last chunk is in and its hash is right.
    pub fn push(&mut self, offset: u64, chunk: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let have = self.data.len() as u64;
        let end = have + chunk.len() as u64;
        // Every chunk but the last is full, so the number of chunks is known.
        let full = chunk.len() as u64 == (self.size - have).min(CHUNK as u64);
        if offset != have || end > self.size || !full {
            return Err("the hub sent a file out of order or of the wrong size".into());
        }
        self.data.extend_from_slice(chunk);
        if end < self.size {
            return Ok(None);
        }
        let data = std::mem::take(&mut self.data);
        if hash(&data) != self.id {
            return Err("a downloaded file does not match its hash".into());
        }
        Ok(Some(data))
    }
}

/// Downloaded files, one per hash, shared by every hub. A file is used only if
/// its content still hashes to its name.
pub struct Cache {
    pub dir: PathBuf,
}

impl Cache {
    pub fn get(&self, id: &Hash, size: u64) -> Option<Vec<u8>> {
        let path = self.dir.join(hex(id));
        if std::fs::metadata(&path).ok()?.len() != size {
            return None;
        }
        std::fs::read(path).ok().filter(|b| hash(b) == *id)
    }

    /// Stores `bytes` under its own hash.
    pub fn put(&self, bytes: &[u8]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let name = hex(&hash(bytes));
        // Numbered: two threads must never write one part file.
        static PARTS: AtomicU64 = AtomicU64::new(0);
        let n = PARTS.fetch_add(1, Ordering::Relaxed);
        let part = self.dir.join(format!("{name}.{}.{n}.part", std::process::id()));
        let written = std::fs::File::create(&part)
            .and_then(|mut f| f.write_all(bytes))
            .and_then(|()| std::fs::rename(&part, self.dir.join(name)));
        if written.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, bytes: &[u8]) -> AssetEntry {
        AssetEntry { key: key.into(), sha256: hex(&hash(bytes)), size: bytes.len() as u64 }
    }

    #[test]
    fn catalog_offers_only_scriptless_assets() {
        let script = br#"<roblox version="4"><Item class="ModuleScript" referent="a"></Item></roblox>"#;
        let mut files = BTreeMap::from([
            ("asset/1".to_string(), b"image".to_vec()),
            ("asset/2_v3".to_string(), b"image".to_vec()),
            ("asset/4".to_string(), script.to_vec()),
            ("place.rbxl".to_string(), b"place".to_vec()),
            ("content/ExtraContent/scripts/a.lua".to_string(), b"code".to_vec()),
        ]);
        let c = Catalog::build(&mut files);
        assert_eq!(c.entries.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["asset/1", "asset/2_v3"]);
        assert!(c.blob(&hash(b"image")).is_some());
        for hidden in [&b"place"[..], b"code", script] {
            assert!(c.blob(&hash(hidden)).is_none());
        }
        assert!(files.contains_key("place.rbxl"));
    }

    #[test]
    fn client_refuses_bad_manifests() {
        assert!(check(&[entry("asset/1", b"a"), entry("asset/1_v2", b"a")]).is_ok());
        let keys = [
            "content/content/x.lua",
            "place.rbxl",
            "asset/../x",
            "asset/1/../../x",
            "asset/",
            "asset/a",
            "../asset/1",
            "asset/1_v",
        ];
        for key in keys {
            assert!(check(&[entry(key, b"a")]).is_err(), "{key}");
        }
        assert!(check(&[entry("asset/1", b"a"), entry("asset/1", b"b")]).is_err());
        let mut e = entry("asset/1", b"a");
        e.size = MAX_FILE + 1;
        assert!(check(std::slice::from_ref(&e)).is_err());
        e.size = 1;
        e.sha256 = "../../../x".into();
        assert!(check(&[e]).is_err());
        let many: Vec<_> = (0..9).map(|i| AssetEntry { size: MAX_FILE, ..entry(&format!("asset/{i}"), b"a") }).collect();
        assert!(check(&many).is_err());
    }

    #[test]
    fn chunks_are_bounded_ordered_and_hashed() {
        let data: Vec<u8> = (0..CHUNK + 5).map(|i| i as u8).collect();
        let id = hash(&data);
        let frame = chunk_frame(&id, 7, b"abc");
        assert_eq!(parse_chunk(&frame), Some((id, 7, &b"abc"[..])));
        assert!(parse_chunk(&frame[..10]).is_none());
        assert!(parse_chunk(&chunk_frame(&id, 0, &vec![0; CHUNK + 1])).is_none());
        assert!(parse_chunk(br#"{"t":"Busy"}"#).is_none());

        let mut a = Assembly::new(id, data.len() as u64);
        assert!(a.push(0, &data[..10]).is_err(), "short chunk");
        assert!(a.push(1, &data[..CHUNK]).is_err(), "gap");
        assert_eq!(a.push(0, &data[..CHUNK]).unwrap(), None);
        assert!(a.push(CHUNK as u64, &[0; 6]).is_err(), "too long");
        assert_eq!(a.push(CHUNK as u64, &data[CHUNK..]).unwrap(), Some(data.clone()));
        let mut wrong = Assembly::new(hash(b"x"), 1);
        assert!(wrong.push(0, b"y").is_err());
        assert_eq!(Assembly::new(hash(b""), 0).push(0, b"").unwrap(), Some(Vec::new()));
    }

    #[test]
    fn cache_returns_only_matching_content() {
        let cache = Cache { dir: std::env::temp_dir().join(format!("rustudio-cache-{}", std::process::id())) };
        cache.put(b"hello").unwrap();
        let id = hash(b"hello");
        assert_eq!(cache.get(&id, 5).as_deref(), Some(&b"hello"[..]));
        assert!(cache.get(&id, 4).is_none());
        std::fs::write(cache.dir.join(hex(&id)), b"HELLO").unwrap();
        assert!(cache.get(&id, 5).is_none());
        let _ = std::fs::remove_dir_all(&cache.dir);
    }
}
