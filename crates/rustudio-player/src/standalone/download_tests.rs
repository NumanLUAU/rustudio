//! Downloads from a real hub on this machine, over the real link.

use std::collections::BTreeMap;
use std::net::UdpSocket;
use std::path::Path;

use rustudio_standalone::hub::HubSettings;
use rustudio_standalone::package::{self, AssetMode, GameConfig, Package, PackageKind, PLACE_FILE};

use super::super::server::Hub;
use super::*;

const GAME: &str = "downloads";

/// Bytes that differ from file to file and do not compress.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    out.push(1);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn free_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Fixture {
    hub: Option<Hub>,
    dir: PathBuf,
    port: u16,
    files: usize,
    bytes: u64,
}

impl Fixture {
    fn new(name: &str, sizes: &[usize]) -> Self {
        let dir = std::env::temp_dir().join(format!("rustudio-download-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hub/games")).unwrap();
        let mut files = BTreeMap::from([(PLACE_FILE.to_string(), b"place".to_vec())]);
        for (i, &size) in sizes.iter().enumerate() {
            files.insert(format!("asset/{}", i + 1), noise(i as u64 + 1, size));
        }
        let config = GameConfig {
            game_id: GAME.into(),
            game_name: "Downloads".into(),
            build_id: "test".into(),
            place_id: 1,
            universe_id: 2,
            creator_id: 3,
            creator_type: "User".into(),
            max_players: 4,
            max_servers: 1,
            asset_mode: AssetMode::Embedded,
        };
        let game = dir.join("hub/games/downloads.rsgame");
        package::write_file(&game, &Package { kind: PackageKind::Game, config, files }).unwrap();
        let port = free_port();
        let settings = HubSettings { port, ..HubSettings::default() };
        let hub = Hub::start(&dir.join("hub"), settings).unwrap();
        let bytes = sizes.iter().map(|s| *s as u64).sum();
        Self { hub: Some(hub), dir, port, files: sizes.len(), bytes }
    }

    /// A signed-in lobby link through `port`, with its own data folder.
    fn sign_in(&self, port: u16, client: &str, user: u64) -> (Lobby, Dirs) {
        let dirs = Dirs { data: self.dir.join(client) };
        std::fs::create_dir_all(&dirs.data).unwrap();
        let known = dirs.known();
        let lobby = Lobby::connect(&format!("127.0.0.1:{port}"), "", &known).unwrap();
        let profile = Profile { user_id: user, name: "tester".into(), display_name: "tester".into() };
        let session = self.hub.as_ref().unwrap().session_for(&profile);
        lobby.sign_in(&ToServer::Resume { session }, &known).unwrap();
        (lobby, dirs)
    }

    fn check_cache(&self, assets: &[AssetEntry], cache: &Path) {
        assert_eq!(assets.len(), self.files);
        let cache = Cache { dir: cache.to_path_buf() };
        for a in assets {
            let id = manifest::parse_hash(&a.sha256).unwrap();
            assert!(cache.get(&id, a.size).is_some(), "{}", a.key);
        }
        let parts = std::fs::read_dir(&cache.dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .count();
        assert_eq!(parts, 0);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.take() {
            hub.stop();
            let _ = hub.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Passes datagrams to the hub and back, each held for `one_way`.
fn delay_proxy(hub: u16, one_way: Duration) -> u16 {
    fn later(socket: UdpSocket, to: Option<SocketAddr>) -> mpsc::Sender<(Instant, Vec<u8>)> {
        let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
        std::thread::spawn(move || {
            for (due, data) in rx {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                let _ = match to {
                    Some(to) => socket.send_to(&data, to),
                    None => socket.send(&data),
                };
            }
        });
        tx
    }
    let front = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = front.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut clients = std::collections::HashMap::new();
        let mut buffer = [0u8; 65536];
        loop {
            // Windows reports a closed client here as an error.
            let Ok((n, from)) = front.recv_from(&mut buffer) else { continue };
            let up = clients.entry(from).or_insert_with(|| {
                let up = UdpSocket::bind("127.0.0.1:0").unwrap();
                up.connect(("127.0.0.1", hub)).unwrap();
                let back = later(front.try_clone().unwrap(), Some(from));
                let reading = up.try_clone().unwrap();
                std::thread::spawn(move || {
                    let mut buffer = [0u8; 65536];
                    while let Ok(n) = reading.recv(&mut buffer) {
                        let _ = back.send((Instant::now() + one_way, buffer[..n].to_vec()));
                    }
                });
                later(up, None)
            });
            let _ = up.send((Instant::now() + one_way, buffer[..n].to_vec()));
        }
    });
    port
}

fn mixed_sizes(small: usize, medium: usize, large: usize, huge: usize) -> Vec<usize> {
    let small = (0..small).map(|i| 2_000 + (i * 7919) % 38_000);
    let medium = (0..medium).map(|i| 100_000 + (i * 104_729) % 500_000);
    let large = std::iter::repeat_n(4 << 20, large);
    small.chain(medium).chain(large).chain(std::iter::repeat_n(16 << 20, huge)).collect()
}

fn text(progress: &Mutex<Vec<String>>) -> Vec<String> {
    progress.lock().unwrap().clone()
}

#[test]
fn several_links_fetch_every_file_once_and_report_it() {
    let fixture = Fixture::new("all", &mixed_sizes(700, 10, 2, 0));
    let (lobby, dirs) = fixture.sign_in(fixture.port, "client", 1);
    let lines = Mutex::new(Vec::new());
    let progress = |line: String| lines.lock().unwrap().push(line);
    let assets = lobby.download(GAME, &dirs.cache(), &AtomicBool::new(false), &progress).unwrap();
    fixture.check_cache(&assets, &dirs.cache().dir);
    let last = text(&lines).pop().unwrap();
    let mb = fixture.bytes as f64 / 1e6;
    assert!(last.starts_with(&format!("Downloading 712 of 712 files, {mb:.1} of {mb:.1} MB, ")), "{last}");
    // The lobby's link still answers, and nothing is left to fetch.
    lines.lock().unwrap().clear();
    lobby.download(GAME, &dirs.cache(), &AtomicBool::new(false), &progress).unwrap();
    assert_eq!(text(&lines), ["712 assets, 0 to download"]);
}

#[test]
fn a_hub_that_refuses_more_links_is_still_downloaded_from() {
    let fixture = Fixture::new("refused", &mixed_sizes(40, 5, 3, 0));
    // The same address as the download, taking all but one of its links.
    let others: Vec<_> = (0..7).map(|i| fixture.sign_in(fixture.port, &format!("other{i}"), 2)).collect();
    let (lobby, dirs) = others.first().map(|(l, d)| (l, d)).unwrap();
    let assets = lobby.download(GAME, &dirs.cache(), &AtomicBool::new(false), &|_| {}).unwrap();
    fixture.check_cache(&assets, &dirs.cache().dir);
}

#[test]
fn a_busy_hub_is_waited_for_and_cancel_stops_it() {
    let fixture = Fixture::new("busy", &mixed_sizes(20, 0, 3, 0));
    fixture.hub.as_ref().unwrap().fill_download_slots();
    let (lobby, dirs) = fixture.sign_in(fixture.port, "waiting", 1);
    let cancel = AtomicBool::new(false);
    let waited = AtomicBool::new(false);
    let got = lobby.download(GAME, &dirs.cache(), &cancel, &|line| {
        if line == "Waiting for a download slot" {
            waited.store(true, Ordering::Relaxed);
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert_eq!(got.unwrap_err(), "cancelled");
    assert!(waited.load(Ordering::Relaxed));
}

#[test]
fn cancel_stops_every_link() {
    let fixture = Fixture::new("cancel", &mixed_sizes(0, 0, 0, 12));
    let (lobby, dirs) = fixture.sign_in(fixture.port, "client", 1);
    let cancel = AtomicBool::new(false);
    let got = lobby.download(GAME, &dirs.cache(), &cancel, &|line| {
        if line.starts_with("Downloading") {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    // Returning means every link's thread has ended.
    assert_eq!(got.unwrap_err(), "cancelled");
    let files = std::fs::read_dir(dirs.cache().dir).map_or(0, |d| d.count());
    assert!(files < 12, "{files}");
}

#[test]
fn a_failed_download_leaves_the_lobby_link_usable() {
    let fixture = Fixture::new("failed", &mixed_sizes(200, 10, 3, 0));
    let (lobby, dirs) = fixture.sign_in(fixture.port, "client", 1);
    // A file where the cache folder goes: nothing can be stored.
    std::fs::write(dirs.cache().dir, b"").unwrap();
    let got = lobby.download(GAME, &dirs.cache(), &AtomicBool::new(false), &|_| {});
    assert!(got.as_ref().is_err_and(|e| e.starts_with("asset cache")), "{:?}", got.err());
    assert_eq!(lobby.games().unwrap().len(), 1);
}

#[test]
fn a_link_that_panics_gives_its_files_back() {
    let fixture = Fixture::new("panic", &mixed_sizes(30, 0, 2, 0));
    let (lobby, dirs) = fixture.sign_in(fixture.port, "client", 1);
    let wanted: Vec<_> = lobby
        .manifest(GAME)
        .unwrap()
        .iter()
        .map(|a| (manifest::parse_hash(&a.sha256).unwrap(), a.size))
        .collect();
    let files = wanted.len();
    let (cache, cancel) = (dirs.cache(), AtomicBool::new(false));
    let fetch = Fetch::new(wanted, &cache, &cancel, &|_| panic!("test"));
    // So the first chunk is reported, and the report panics.
    *lock(&fetch.told) = Instant::now() - Duration::from_secs(1);
    fetch.drive(&lobby.link);
    let q = lock(&fetch.queue);
    let done = fetch.files_done.load(Ordering::Relaxed);
    assert_eq!((q.wanted.len(), q.taken, q.taken_bytes, q.links), (files - done, 0, 0, 0));
    assert_eq!(q.failure.as_deref(), Some("the download crashed"));
    assert_eq!(lobby.games().unwrap().len(), 1);
}

#[test]
fn a_client_that_reads_late_gets_every_chunk() {
    let fixture = Fixture::new("late", &[4 << 20]);
    let (lobby, _dirs) = fixture.sign_in(fixture.port, "client", 1);
    let asset = lobby.manifest(GAME).unwrap().remove(0);
    let id = manifest::parse_hash(&asset.sha256).unwrap();
    // 100 MB, more than the client's queue and the hub's limit hold together.
    let offsets: Vec<u64> = (0..400).map(|i| (i % 16) * manifest::CHUNK as u64).collect();
    for &offset in &offsets {
        super::super::send(&lobby.link, &ToServer::Blob { sha256: asset.sha256.clone(), offset }).unwrap();
    }
    std::thread::sleep(Duration::from_secs(2));
    for &offset in &offsets {
        let frame = frame(&lobby.link, &AtomicBool::new(false)).unwrap();
        let (got, at, _) = manifest::parse_chunk(&frame).unwrap();
        assert_eq!((got, at), (id, offset));
    }
}

#[test]
fn files_go_back_when_a_link_fails() {
    let cache = Cache { dir: std::env::temp_dir().join("rustudio-download-unused") };
    let cancel = AtomicBool::new(false);
    let fetch = Fetch::new(vec![([1; 32], 10), ([2; 32], 5)], &cache, &cancel, &|_| {});
    let listener = crate::play_link::Listener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let link = Link::connect(listener.addr(), &listener.invite()).unwrap();
    // The other end goes away with both files asked for.
    let until = Instant::now() + Duration::from_secs(5);
    let peer = loop {
        match listener.accept() {
            Some(peer) => break peer,
            None => assert!(Instant::now() < until),
        }
    };
    drop(peer);
    fetch.drive(&link);
    let q = fetch.queue.lock().unwrap();
    assert_eq!(q.wanted.iter().map(|w| w.1).collect::<Vec<_>>(), [10, 5]);
    assert_eq!((q.taken, q.links), (0, 0));
    assert!(q.failure.is_some());
}

/// `cargo test --profile agent -p rustudio-player download_speed -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, not a check"]
fn download_speed() {
    measure("many", &mixed_sizes(600, 100, 8, 2));
    // Under 512 chunks in all.
    measure("few", &mixed_sizes(200, 30, 4, 1));
}

fn measure(name: &str, sizes: &[usize]) {
    let fixture = Fixture::new(name, sizes);
    let mut user = 0;
    for rtt in [0, 40, 100] {
        let mut times = Vec::new();
        for _ in 0..3 {
            user += 1;
            let port = match rtt {
                0 => fixture.port,
                _ => delay_proxy(fixture.port, Duration::from_millis(rtt / 2)),
            };
            let (lobby, dirs) = fixture.sign_in(port, &format!("client{user}"), user);
            let started = Instant::now();
            let got = lobby.download(GAME, &dirs.cache(), &AtomicBool::new(false), &|_| {});
            let taken = started.elapsed().as_secs_f64();
            match got {
                Ok(assets) => {
                    fixture.check_cache(&assets, &dirs.cache().dir);
                    times.push(taken);
                }
                Err(e) => println!("{name}, rtt {rtt} ms: failed after {taken:.2} s: {e}"),
            }
        }
        times.sort_by(f64::total_cmp);
        if let Some(median) = times.get(times.len() / 2) {
            let mb = fixture.bytes as f64 / 1e6;
            println!(
                "{name}, rtt {rtt} ms: {} files, {mb:.1} MB, median {median:.2} s ({:.1} MB/s), all {times:.2?}",
                fixture.files,
                mb / median
            );
        }
    }
}
