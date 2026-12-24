//! The game payload: appended to an exported executable, or alone in a
//! `.rsgame` file.
//!
//! No package holds a server secret, and client content never holds a place.
//!
//! File layout after the executable's own bytes:
//! `AES-256-GCM(zstd(payload))`, then a fixed trailer:
//! key seed (32), nonce (12), plain length (u64), cipher length (u64),
//! format version (u32), magic (8). The payload is a u32 header length, a
//! JSON header (kind, config, file names and sizes), then the file bytes
//! in header order.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Package path of the place file (Game and Solo packages).
pub const PLACE_FILE: &str = "place.rbxl";
/// Package path of the picture a hub shows in its game list, a PNG.
pub const ICON_FILE: &str = "icon.png";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssetMode {
    /// Fetch from assetdelivery at run time. Assets that are not anonymously
    /// downloadable are still packed, so nothing goes missing.
    Fetch,
    /// Pack every asset the exporter can find. Run time stays offline.
    Embedded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PackageKind {
    /// A `.rsgame` file for a hub: the place, Studio content and assets.
    Game,
    /// A single-player executable: the same, run on this machine only.
    Solo,
    /// Studio content baked into a player client. No place.
    ClientContent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GameConfig {
    /// Stable across re-exports: names the game's saved data. [a-z0-9-] only.
    pub game_id: String,
    pub game_name: String,
    /// New on every export.
    pub build_id: String,
    pub place_id: u64,
    pub universe_id: u64,
    pub creator_id: u64,
    /// "User" or "Group".
    pub creator_type: String,
    pub max_players: u32,
    pub max_servers: u32,
    pub asset_mode: AssetMode,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Package {
    pub kind: PackageKind,
    pub config: GameConfig,
    /// "place.rbxl", "icon.png", "content/<path under the Studio folder>",
    /// "asset/<id>" or "asset/<id>_v<version>".
    pub files: BTreeMap<String, Vec<u8>>,
}

const MAGIC: &[u8; 8] = b"RSGAMEP1";
const VERSION: u32 = 2;
const TRAILER: u64 = 32 + 12 + 8 + 8 + 4 + 8;
/// Largest payload accepted, packed or unpacked.
const MAX_PAYLOAD: u64 = 3 << 30;
const MAX_HEADER: usize = 64 << 20;

impl GameConfig {
    /// Refuses values that could not have come from the exporter. `game_id`
    /// names a data folder, so it is held to a safe alphabet.
    pub fn validate(&self) -> Result<(), String> {
        if !valid_game_id(&self.game_id) {
            return Err("game id must be 1 to 64 of a-z, 0-9 and -".into());
        }
        let short = |s: &str, max: usize| s.len() <= max && !s.chars().any(char::is_control);
        if self.game_name.trim().is_empty() || !short(&self.game_name, 200) {
            return Err("game name must be 1 to 200 bytes of text".into());
        }
        if self.build_id.is_empty() || !short(&self.build_id, 64) {
            return Err("bad build id".into());
        }
        if !matches!(self.creator_type.as_str(), "User" | "Group") {
            return Err("creator type must be User or Group".into());
        }
        if !(1..=MAX_PLAYERS).contains(&self.max_players) {
            return Err(format!("max players must be 1 to {MAX_PLAYERS}"));
        }
        if !(1..=MAX_SERVERS).contains(&self.max_servers) {
            return Err(format!("max servers must be 1 to {MAX_SERVERS}"));
        }
        Ok(())
    }
}

pub const MAX_PLAYERS: u32 = 700;
pub const MAX_SERVERS: u32 = 1000;

/// Windows device names are refused: a folder cannot have one.
pub fn valid_game_id(id: &str) -> bool {
    let device = matches!(id, "con" | "prn" | "aux" | "nul")
        || id.len() == 4 && (id.starts_with("com") || id.starts_with("lpt")) && id.ends_with(|c: char| c.is_ascii_digit());
    (1..=64).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !device
}

/// Whether `name` is one of the package paths listed on [`Package::files`],
/// with no way to climb out of a folder.
pub fn valid_file_name(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit());
    if name == PLACE_FILE || name == ICON_FILE {
        return true;
    }
    if let Some(id) = name.strip_prefix("asset/") {
        return match id.split_once("_v") {
            Some((id, version)) => digits(id) && digits(version),
            None => digits(id),
        };
    }
    name.strip_prefix("content/").is_some_and(|rest| {
        rest.len() <= 1024
            && !rest.contains(['\\', ':'])
            && !rest.chars().any(char::is_control)
            && rest.split('/').all(|part| !matches!(part, "" | "." | ".."))
    })
}

#[derive(Serialize, Deserialize)]
struct Header {
    kind: PackageKind,
    config: GameConfig,
    files: Vec<(String, u64)>,
}

struct Trailer {
    seed: [u8; 32],
    nonce: [u8; 12],
    plain_len: u64,
    cipher_len: u64,
}

impl Trailer {
    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(TRAILER as usize);
        out.extend_from_slice(&self.seed);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.plain_len.to_le_bytes());
        out.extend_from_slice(&self.cipher_len.to_le_bytes());
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(MAGIC);
        out
    }

    /// Authenticated with the ciphertext, so no trailer field can change.
    fn aad(&self) -> Vec<u8> {
        self.bytes()
    }

    fn cipher(&self) -> Aes256Gcm {
        let mut h = Sha256::new();
        h.update(b"rustudio game package");
        h.update(self.seed);
        Aes256Gcm::new(&h.finalize())
    }
}

/// The trailer at the end of `file`, if the file has one.
fn read_trailer(file: &mut std::fs::File) -> Result<Option<(Trailer, u64)>, String> {
    let len = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    if len < TRAILER {
        return Ok(None);
    }
    let mut t = [0u8; TRAILER as usize];
    file.seek(SeekFrom::Start(len - TRAILER)).map_err(|e| e.to_string())?;
    file.read_exact(&mut t).map_err(|e| e.to_string())?;
    if &t[64..] != MAGIC {
        return Ok(None);
    }
    let u64_at = |i: usize| u64::from_le_bytes(t[i..i + 8].try_into().unwrap());
    let version = u32::from_le_bytes(t[60..64].try_into().unwrap());
    if version != VERSION {
        return Err(format!("game package version {version} is not supported"));
    }
    let trailer = Trailer {
        seed: t[..32].try_into().unwrap(),
        nonce: t[32..44].try_into().unwrap(),
        plain_len: u64_at(44),
        cipher_len: u64_at(52),
    };
    let start = (len - TRAILER)
        .checked_sub(trailer.cipher_len)
        .ok_or("game package is damaged: length out of range")?;
    if trailer.plain_len > MAX_PAYLOAD || trailer.cipher_len > MAX_PAYLOAD {
        return Err("game package is damaged: too large".into());
    }
    Ok(Some((trailer, start)))
}

fn encode(package: &Package) -> Result<Vec<u8>, String> {
    let header = Header {
        kind: package.kind,
        config: package.config.clone(),
        files: package.files.iter().map(|(n, b)| (n.clone(), b.len() as u64)).collect(),
    };
    let header = serde_json::to_vec(&header).map_err(|e| e.to_string())?;
    if header.len() > MAX_HEADER {
        return Err("game package header is too large".into());
    }
    let total: u64 = 4 + header.len() as u64 + package.files.values().map(|b| b.len() as u64).sum::<u64>();
    if total > MAX_PAYLOAD {
        return Err(format!("game package is {} MB, over the {} MB limit", total >> 20, MAX_PAYLOAD >> 20));
    }
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);
    for bytes in package.files.values() {
        out.extend_from_slice(bytes);
    }
    Ok(out)
}

fn decode(payload: &[u8]) -> Result<Package, String> {
    let bad = |what: &str| format!("game package is damaged: {what}");
    let len = payload.get(..4).ok_or_else(|| bad("no header"))?;
    let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
    if len > MAX_HEADER {
        return Err(bad("header too large"));
    }
    let mut rest = &payload[4..];
    let header = rest.get(..len).ok_or_else(|| bad("header cut short"))?;
    let header: Header = serde_json::from_slice(header).map_err(|e| bad(&e.to_string()))?;
    rest = &rest[len..];
    let mut files = BTreeMap::new();
    for (name, size) in header.files {
        let size = usize::try_from(size).ok().filter(|s| *s <= rest.len()).ok_or_else(|| bad("file cut short"))?;
        let (bytes, tail) = rest.split_at(size);
        rest = tail;
        if files.insert(name, bytes.to_vec()).is_some() {
            return Err(bad("duplicate file"));
        }
    }
    if !rest.is_empty() {
        return Err(bad("trailing bytes"));
    }
    let package = Package { kind: header.kind, config: header.config, files };
    check(&package)?;
    Ok(package)
}

/// Game and Solo packages hold the place; client content never does.
fn check(package: &Package) -> Result<(), String> {
    package.config.validate()?;
    if let Some(name) = package.files.keys().find(|n| !valid_file_name(n)) {
        return Err(format!("game package has a bad file name: {name:?}"));
    }
    let has_place = package.files.contains_key(PLACE_FILE);
    match package.kind {
        PackageKind::ClientContent if has_place => Err("client content must not hold a place".into()),
        PackageKind::Game | PackageKind::Solo if !has_place => Err("the game package has no place".into()),
        _ => Ok(()),
    }
}

/// Appends `package`, compressed and encrypted, to the executable at `exe`.
/// A package already there is replaced.
///
/// Encryption keeps the CoreScripts and assets away from casual extraction.
/// The key travels with the file, so it does not stop a determined reader.
pub fn append_to_exe(exe: &Path, package: &Package) -> Result<(), String> {
    check(package)?;
    let at = |e: std::io::Error| format!("{}: {e}", exe.display());
    let plain = encode(package)?;
    let packed = zstd::encode_all(&plain[..], 6).map_err(|e| format!("compress: {e}"))?;
    let mut trailer = Trailer {
        seed: [0; 32],
        nonce: [0; 12],
        plain_len: plain.len() as u64,
        // GCM adds a 16 byte tag.
        cipher_len: packed.len() as u64 + 16,
    };
    drop(plain);
    rand::rngs::OsRng.fill_bytes(&mut trailer.seed);
    rand::rngs::OsRng.fill_bytes(&mut trailer.nonce);
    let sealed = trailer
        .cipher()
        .encrypt(Nonce::from_slice(&trailer.nonce), Payload { msg: &packed, aad: &trailer.aad() })
        .map_err(|_| "encrypt failed".to_string())?;
    let mut file = OpenOptions::new().read(true).write(true).open(exe).map_err(at)?;
    let end = match read_trailer(&mut file)? {
        Some((_, start)) => {
            file.set_len(start).map_err(at)?;
            start
        }
        None => file.seek(SeekFrom::End(0)).map_err(at)?,
    };
    file.seek(SeekFrom::Start(end)).map_err(at)?;
    file.write_all(&sealed).map_err(at)?;
    file.write_all(&trailer.bytes()).map_err(at)?;
    file.sync_all().map_err(at)
}

/// Writes `package` alone to `path`, a `.rsgame` file, replacing it.
pub fn write_file(path: &Path, package: &Package) -> Result<(), String> {
    check(package)?;
    std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    append_to_exe(path, package)
}

/// Reads the package of an executable or a `.rsgame` file.
pub fn read_from_exe(exe: &Path) -> Result<Package, String> {
    read_optional(exe)?.ok_or_else(|| format!("{}: no game package", exe.display()))
}

/// [`read_from_exe`], with None for a file that carries no package at all.
/// A damaged one is still an error.
pub fn read_optional(exe: &Path) -> Result<Option<Package>, String> {
    let at = |e: std::io::Error| format!("{}: {e}", exe.display());
    let mut file = std::fs::File::open(exe).map_err(at)?;
    let Some((trailer, start)) = read_trailer(&mut file)? else { return Ok(None) };
    file.seek(SeekFrom::Start(start)).map_err(at)?;
    let mut sealed = vec![0; trailer.cipher_len as usize];
    file.read_exact(&mut sealed).map_err(at)?;
    let packed = trailer
        .cipher()
        .decrypt(Nonce::from_slice(&trailer.nonce), Payload { msg: &sealed, aad: &trailer.aad() })
        .map_err(|_| "game package is damaged or was changed".to_string())?;
    drop(sealed);
    let mut plain = Vec::new();
    zstd::Decoder::new(&packed[..])
        .map_err(|e| e.to_string())?
        .take(trailer.plain_len + 1)
        .read_to_end(&mut plain)
        .map_err(|e| format!("decompress: {e}"))?;
    if plain.len() as u64 != trailer.plain_len {
        return Err("game package is damaged: wrong size".into());
    }
    decode(&plain).map(Some)
}

/// Reads the package appended to the running executable.
pub fn read_current() -> Result<Package, String> {
    read_from_exe(&std::env::current_exe().map_err(|e| e.to_string())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> GameConfig {
        GameConfig {
            game_id: "universe-2".into(),
            game_name: "g".into(),
            build_id: "b".into(),
            place_id: 1,
            universe_id: 2,
            creator_id: 3,
            creator_type: "User".into(),
            max_players: 4,
            max_servers: 6,
            asset_mode: AssetMode::Fetch,
        }
    }

    fn game() -> Package {
        Package {
            kind: PackageKind::Game,
            config: config(),
            files: BTreeMap::from([
                (PLACE_FILE.to_string(), b"secret place".repeat(100)),
                ("asset/5".to_string(), vec![9; 1000]),
                ("content/empty".to_string(), Vec::new()),
            ]),
        }
    }

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new(name: &str) -> Temp {
            let p = std::env::temp_dir().join(format!("rustudio-package-{name}-{}", std::process::id()));
            std::fs::write(&p, b"MZ fake executable").unwrap();
            Temp(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn roundtrip_keeps_exe_and_hides_contents() {
        let t = Temp::new("roundtrip");
        let p = game();
        assert!(read_optional(&t.0).unwrap().is_none());
        append_to_exe(&t.0, &p).unwrap();
        let read = read_from_exe(&t.0).unwrap();
        assert_eq!(read.files, p.files);
        assert_eq!(read.kind, PackageKind::Game);
        assert_eq!(read.config.build_id, "b");
        let raw = std::fs::read(&t.0).unwrap();
        assert!(raw.starts_with(b"MZ fake executable"));
        assert!(!raw.windows(12).any(|w| w == b"secret place"));
        // Appending again replaces the package.
        append_to_exe(&t.0, &p).unwrap();
        assert!(std::fs::read(&t.0).unwrap().len() <= raw.len() + 64);
        assert_eq!(read_from_exe(&t.0).unwrap().files, p.files);
        // A .rsgame file is the package alone.
        write_file(&t.0, &p).unwrap();
        assert!(!std::fs::read(&t.0).unwrap().starts_with(b"MZ"));
        assert_eq!(read_from_exe(&t.0).unwrap().files, p.files);
    }

    #[test]
    fn tampering_is_rejected() {
        let t = Temp::new("tamper");
        append_to_exe(&t.0, &game()).unwrap();
        let good = std::fs::read(&t.0).unwrap();
        let n = good.len();
        let start = b"MZ fake executable".len();
        // Ciphertext, seed, nonce, plain length, cipher length, version, magic.
        let t_at = n - TRAILER as usize;
        for at in [start, start + 10, t_at, t_at + 32, t_at + 44, t_at + 51, t_at + 52, t_at + 59, t_at + 60, n - 9] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            std::fs::write(&t.0, &bad).unwrap();
            assert!(read_from_exe(&t.0).is_err(), "byte {at}");
        }
        for bad in [&good[..n - 1], &b"MZ"[..]] {
            std::fs::write(&t.0, bad).unwrap();
            assert!(read_from_exe(&t.0).is_err());
        }
        let mut magic = good.clone();
        magic[n - 1] ^= 1;
        std::fs::write(&t.0, &magic).unwrap();
        assert!(read_from_exe(&t.0).is_err());
    }

    #[test]
    fn kinds_and_the_place() {
        let t = Temp::new("kinds");
        let mut p = game();
        p.kind = PackageKind::ClientContent;
        assert!(append_to_exe(&t.0, &p).is_err());
        for kind in [PackageKind::Game, PackageKind::Solo] {
            let mut p = game();
            p.kind = kind;
            p.files.remove(PLACE_FILE);
            assert!(append_to_exe(&t.0, &p).is_err());
        }
        assert_eq!(std::fs::read(&t.0).unwrap(), b"MZ fake executable");
        p.files.remove(PLACE_FILE);
        append_to_exe(&t.0, &p).unwrap();
    }

    #[test]
    fn unsafe_names_and_config_are_refused() {
        for name in ["place.rbxl", "icon.png", "asset/1", "asset/1_v2", "content/a/b c.png"] {
            assert!(valid_file_name(name), "{name}");
        }
        for name in [
            "", "x", "../x", "content/", "content/../x", "content/a//b", "content/a\\b", "content/c:/x",
            "content/./a", "asset/", "asset/x", "asset/1_v", "asset/../1", "/content/a",
        ] {
            assert!(!valid_file_name(name), "{name}");
        }
        for id in ["", "A", "..", "a/b", "a b", "con", "com1", &"a".repeat(65)] {
            let mut c = config();
            c.game_id = id.to_string();
            assert!(c.validate().is_err(), "{id}");
        }
        for change in [
            |c: &mut GameConfig| c.max_players = 0,
            |c: &mut GameConfig| c.max_servers = MAX_SERVERS + 1,
            |c: &mut GameConfig| c.creator_type = "x".into(),
            |c: &mut GameConfig| c.game_name = "a\nb".into(),
        ] {
            let mut c = config();
            change(&mut c);
            assert!(c.validate().is_err());
        }
        // Checked when read, not only when written.
        let mut p = game();
        p.files.insert("content/../../x".into(), vec![1]);
        assert!(decode(&encode(&p).unwrap()).is_err());
    }

    #[test]
    fn decode_checks_lengths() {
        let good = encode(&game()).unwrap();
        assert!(decode(&good).is_ok());
        assert!(decode(&good[..good.len() - 1]).is_err());
        assert!(decode(&[good.clone(), vec![0]].concat()).is_err());
        assert!(decode(&u32::MAX.to_le_bytes()).is_err());
        assert!(decode(&[]).is_err());
    }
}
