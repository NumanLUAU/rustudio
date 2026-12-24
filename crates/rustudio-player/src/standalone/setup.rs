//! What the setup window and the terminal setup share: adding games, saving the
//! settings, starting at sign-in, and the terminal version of the steps.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use rustudio_standalone::auth;
use rustudio_standalone::hub::HubSettings;
use rustudio_standalone::icons;
use rustudio_standalone::package::{self, PackageKind, ICON_FILE};

use super::server;

/// The steps, in order, as both setups name them.
pub const STEPS: [&str; 6] =
    ["Name and port", "Roblox API key", "Games", "Letting people join", "Keeping it running", "Review and start"];

pub const KEY_STEPS: [&str; 4] = [
    "Open the API keys page and sign in to Roblox.",
    "Create a key with any name. Roblox asks for at least one API operation.",
    "Copy the key. Roblox shows it only once.",
    "Paste it here and test it.",
];

pub const KEY_NOTE: &str = "Without a key players cannot sign in. Roblox expires a key after 60 days without use.";

/// A variable wins over the saved key, which would otherwise look ignored.
pub fn env_key_note() -> Option<&'static str> {
    std::env::var_os(auth::API_KEY_ENV)
        .map(|_| "RUSTUDIO_API_KEY is set, so the hub uses it instead of a saved key.")
}

pub enum Added {
    Done(String),
    /// The game id is taken: nothing was changed.
    Taken(String),
}

/// Copies a game file into the games folder, after checking it opens. A game
/// with the same id is replaced only when `replace` says so, and is kept as
/// `.bak`: the new one takes over its saved data.
pub fn add(source: &Path, dir: &Path, replace: bool) -> Result<Added, String> {
    if !source.extension().is_some_and(|x| x.eq_ignore_ascii_case("rsgame")) {
        return Err("choose a .rsgame file".into());
    }
    let package = package::read_from_exe(source)?;
    package.config.validate()?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // Named by the game, so a new export replaces the old one.
    let target = dir.join(format!("{}.rsgame", package.config.game_id));
    if source.canonicalize().ok() != target.canonicalize().ok() {
        if target.exists() {
            if !replace {
                let old = package::read_from_exe(&target).map(|p| p.config.game_name);
                let old = old.unwrap_or_else(|_| "a game that does not open".into());
                return Ok(Added::Taken(format!(
                    "\"{}\" has the same game id ({}) as \"{old}\" and would use its saved data.",
                    package.config.game_name, package.config.game_id
                )));
            }
            let backup = target.with_extension("rsgame.bak");
            std::fs::copy(&target, &backup).map_err(|e| format!("{}: {e}", backup.display()))?;
        }
        // Renamed into place so a running hub never reads half a file.
        let part = target.with_extension("part");
        std::fs::copy(source, &part)
            .and_then(|_| std::fs::rename(&part, &target))
            .map_err(|e| format!("{}: {e}", target.display()))?;
    }
    Ok(Added::Done(format!("Added {}", package.config.game_name)))
}

/// What the lists show about a game file.
pub struct GameInfo {
    pub name: String,
    pub place_id: u64,
    pub icon: Option<image::RgbaImage>,
}

/// Reads the whole package, so not for every frame.
pub fn info(path: &Path) -> Result<GameInfo, String> {
    let package = package::read_from_exe(path)?;
    if package.kind != PackageKind::Game {
        return Err("not a game package".into());
    }
    Ok(GameInfo {
        name: package.config.game_name,
        place_id: package.config.place_id,
        icon: package.files.get(ICON_FILE).and_then(|b| icons::decode_icon(b).ok()),
    })
}

/// The ports a router has to forward.
pub fn ports_text(settings: &HubSettings) -> String {
    let port = settings.port;
    let last = u32::from(port) + settings.max_instances;
    format!("TCP {port}, and UDP {port} to {last}")
}

/// Saves the finished setup and applies the sign-in setting if it changed.
/// The second value is a warning: the settings are saved either way.
pub fn finish(data: &Path, settings: &mut HubSettings, headless: bool) -> Result<Option<String>, String> {
    settings.validate()?;
    std::fs::create_dir_all(data).map_err(|e| format!("{}: {e}", data.display()))?;
    let path = data.join("hub.json");
    let was = HubSettings::load(&path).is_ok_and(|s| s.start_on_sign_in);
    settings.setup_done = true;
    let mut warning = None;
    // Untouched unless the owner turned it on, or off again.
    if was || settings.start_on_sign_in {
        if let Err(e) = autostart::set(data, settings.start_on_sign_in, headless) {
            warning = Some(format!("Start at sign-in was not changed: {e}"));
            settings.start_on_sign_in = was;
        }
    }
    settings.save(&path)?;
    Ok(warning)
}

pub mod autostart {
    //! A value under the current user's Run key.

    use std::path::Path;

    pub const SUPPORTED: bool = cfg!(windows);

    /// One value per data folder, so two hubs do not overwrite each other.
    pub fn value_name(data: &Path) -> String {
        let folder = data.to_string_lossy().to_lowercase();
        let hash = rustudio_standalone::manifest::hash(folder.as_bytes());
        format!("rustudio hub {}", &rustudio_standalone::manifest::hex(&hash)[..8])
    }

    pub fn command_line(exe: &Path, data: &Path, headless: bool) -> String {
        // A trailing backslash would escape the closing quote.
        let data = data.to_string_lossy();
        let data = data.trim_end_matches('\\');
        let data = if data.ends_with(':') { format!("{data}\\\\") } else { data.to_string() };
        let headless = if headless { " --headless" } else { "" };
        format!("\"{}\" --data \"{data}\"{headless}", exe.display())
    }

    #[cfg(windows)]
    pub fn set(data: &Path, enabled: bool, headless: bool) -> Result<(), String> {
        use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
        const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
        /// ERROR_FILE_NOT_FOUND: already not there.
        const MISSING: u32 = 2;
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let data = std::path::absolute(data).map_err(|e| e.to_string())?;
        let (key, name) = (wide(RUN), wide(&value_name(&data)));
        let status = if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let value = wide(&command_line(&exe, &data, headless));
            // SAFETY: every string is null terminated and the size is in bytes.
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    name.as_ptr(),
                    REG_SZ,
                    value.as_ptr().cast(),
                    (value.len() * 2) as u32,
                )
            }
        } else {
            // SAFETY: both strings are null terminated.
            unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) }
        };
        match status {
            0 => Ok(()),
            MISSING if !enabled => Ok(()),
            code => Err(format!("Windows error {code}")),
        }
    }

    #[cfg(not(windows))]
    pub fn set(_: &Path, _: bool, _: bool) -> Result<(), String> {
        Err("starting at sign-in is only built in on Windows. Use a systemd or launchd service".into())
    }
}

/// Turns typing echo off while the key is pasted. Restores it on drop.
struct NoEcho(#[cfg(windows)] Option<u32>, #[cfg(unix)] Option<libc::termios>);

impl NoEcho {
    #[cfg(windows)]
    fn new() -> Self {
        use windows_sys::Win32::System::Console::*;
        let mut mode = 0;
        // SAFETY: reads and writes the mode of our own input handle.
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE);
            if GetConsoleMode(input, &mut mode) == 0 {
                return Self(None);
            }
            SetConsoleMode(input, mode & !ENABLE_ECHO_INPUT);
        }
        Self(Some(mode))
    }

    #[cfg(unix)]
    fn new() -> Self {
        // SAFETY: termios calls on stdin with a struct they fill in first.
        unsafe {
            let mut old: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut old) != 0 {
                return Self(None);
            }
            let mut quiet = old;
            quiet.c_lflag &= !libc::ECHO;
            libc::tcsetattr(0, libc::TCSANOW, &quiet);
            Self(Some(old))
        }
    }
}

impl Drop for NoEcho {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(mode) = self.0 {
            use windows_sys::Win32::System::Console::*;
            // SAFETY: puts back the mode read in `new`.
            unsafe { SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), mode) };
        }
        #[cfg(unix)]
        if let Some(old) = self.0 {
            // SAFETY: puts back the settings read in `new`.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &old) };
        }
    }
}

struct Terminal<'a> {
    input: &'a mut dyn BufRead,
    out: &'a mut dyn Write,
}

impl Terminal<'_> {
    fn say(&mut self, line: &str) {
        let _ = writeln!(self.out, "{line}");
    }

    fn step(&mut self, n: usize) {
        self.say(&format!("\nStep {} of {}: {}", n + 1, STEPS.len(), STEPS[n]));
    }

    /// The trimmed answer, or `default` for an empty one.
    fn ask(&mut self, question: &str, default: &str) -> Result<String, String> {
        let shown = if default.is_empty() { String::new() } else { format!(" [{default}]") };
        let _ = write!(self.out, "{question}{shown}: ");
        let _ = self.out.flush();
        let mut line = String::new();
        if self.input.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("setup was not finished, nothing was started".into());
        }
        let line = line.trim();
        Ok(if line.is_empty() { default.to_string() } else { line.to_string() })
    }

    fn yes(&mut self, question: &str, default: bool) -> Result<bool, String> {
        loop {
            match self.ask(&format!("{question} (y/n)"), if default { "y" } else { "n" })?.to_ascii_lowercase().as_str() {
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => self.say("Answer y or n."),
            }
        }
    }
}

/// The same steps as the window, one question at a time. `Ok(false)` when the
/// owner says not to start.
pub fn terminal(data: &Path, settings: &mut HubSettings, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<bool, String> {
    let mut t = Terminal { input, out };
    t.say("Hub setup. Press Enter to keep the value in brackets.");

    t.step(0);
    loop {
        settings.name = t.ask("Hub name", &settings.name)?;
        let port = t.ask("Port (TCP and UDP)", &settings.port.to_string())?;
        match port.parse() {
            Ok(port) => settings.port = port,
            Err(_) => {
                t.say("The port is a number.");
                continue;
            }
        }
        match settings.validate() {
            Ok(()) => break,
            Err(e) => t.say(&e),
        }
    }

    t.step(1);
    for (n, line) in KEY_STEPS.iter().enumerate() {
        t.say(&format!("  {}. {line}", n + 1));
    }
    t.say(&format!("  {}", auth::API_KEY_PAGE));
    t.say(KEY_NOTE);
    if let Some(warning) = env_key_note() {
        t.say(warning);
    }
    let have = auth::load_api_key(data).is_some();
    loop {
        let question = if have { "API key (Enter keeps the saved one)" } else { "API key (Enter to skip)" };
        let key = {
            let _quiet = NoEcho::new();
            t.ask(question, "")?
        };
        t.say("");
        if key.is_empty() {
            break;
        }
        t.say("Testing the key...");
        match auth::test_api_key(&key) {
            Ok(()) => t.say("Roblox accepts the key."),
            Err(e) => {
                t.say(&e);
                if !t.yes("Save it anyway", false)? {
                    continue;
                }
            }
        }
        match auth::save_api_key(data, &key) {
            Ok(()) => break,
            Err(e) => t.say(&e),
        }
    }

    t.step(2);
    let dir = server::games_dir(data, settings);
    loop {
        let files = server::game_files(&dir);
        t.say(&format!("{} game(s) in {}", files.len(), dir.display()));
        for (path, _) in files {
            match info(&path) {
                Ok(g) => t.say(&format!("  {} (place {})", g.name, g.place_id)),
                Err(e) => t.say(&format!("  {}: {e}", path.display())),
            }
        }
        let path = t.ask("Path of a .rsgame file to add (Enter to go on)", "")?;
        if path.is_empty() {
            break;
        }
        let path = PathBuf::from(path.trim_matches('"'));
        match add(&path, &dir, false) {
            Ok(Added::Done(message)) => t.say(&message),
            Ok(Added::Taken(question)) => {
                t.say(&question);
                if t.yes("Replace it", false)? {
                    match add(&path, &dir, true) {
                        Ok(_) => t.say("Replaced."),
                        Err(e) => t.say(&e),
                    }
                }
            }
            Err(e) => t.say(&e),
        }
    }

    t.step(3);
    t.say(&format!("Players on your network type {}:{}", server::local_ip(), settings.port));
    t.say(&format!("For players elsewhere, forward {} on your router.", ports_text(settings)));
    let host = settings.public_host.clone().unwrap_or_default();
    let host = t.ask("Public host name or address (- for none)", if host.is_empty() { "-" } else { &host })?;
    settings.public_host = Some(host).filter(|h| h != "-" && !h.is_empty());
    settings.upnp = t.yes("Ask the router to forward the ports (UPnP)", settings.upnp)?;

    t.step(4);
    t.say("The hub restarts by itself after a crash or a hang.");
    if autostart::SUPPORTED {
        settings.start_on_sign_in = t.yes("Start when I sign in to Windows", settings.start_on_sign_in)?;
    } else {
        t.say("To start it with the machine, use a systemd or launchd service.");
    }

    t.step(5);
    for (label, value) in review(data, settings) {
        t.say(&format!("  {label}: {value}"));
    }
    if !t.yes("Save and start", true)? {
        return Ok(false);
    }
    if let Some(warning) = finish(data, settings, true)? {
        t.say(&warning);
    }
    Ok(true)
}

/// The last step's summary.
pub fn review(data: &Path, settings: &HubSettings) -> Vec<(&'static str, String)> {
    let on = |b| String::from(if b { "on" } else { "off" });
    let games = server::game_files(&server::games_dir(data, settings)).len();
    let public = settings.public_host.clone().unwrap_or_else(|| "not set".into());
    vec![
        ("Hub name", settings.name.clone()),
        ("Ports", ports_text(settings)),
        ("API key", if auth::load_api_key(data).is_some() { "saved".into() } else { "missing".into() }),
        ("Games", games.to_string()),
        ("Public address", public),
        ("UPnP", on(settings.upnp)),
        ("Restart after a crash", on(true)),
        ("Start at sign-in", on(settings.start_on_sign_in)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustudio_standalone::package::{AssetMode, GameConfig, Package, PLACE_FILE};

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rustudio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_game_with_a_taken_id_is_not_replaced_unasked() {
        let dir = folder("add");
        let games = dir.join("games");
        let write = |file: &str, name: &str| {
            let config = GameConfig {
                game_id: "universe-123".into(),
                game_name: name.into(),
                build_id: "b".into(),
                place_id: 1,
                universe_id: 123,
                creator_id: 0,
                creator_type: "User".into(),
                max_players: 4,
                max_servers: 1,
                asset_mode: AssetMode::Fetch,
            };
            let files = [(PLACE_FILE.to_string(), b"place".to_vec())].into();
            let path = dir.join(file);
            package::write_file(&path, &Package { kind: PackageKind::Game, config, files }).unwrap();
            path
        };
        let target = games.join("universe-123.rsgame");
        let name = |p: &Path| info(p).unwrap().name;
        let (mine, other) = (write("a.rsgame", "Mine"), write("b.rsgame", "Other"));
        assert!(matches!(add(&mine, &games, false), Ok(Added::Done(_))));
        assert!(matches!(add(&other, &games, false), Ok(Added::Taken(_))));
        assert_eq!(name(&target), "Mine");
        assert!(matches!(add(&other, &games, true), Ok(Added::Done(_))));
        assert_eq!(name(&target), "Other");
        assert_eq!(name(&games.join("universe-123.rsgame.bak")), "Mine");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sign_in_command() {
        let exe = Path::new(r"C:\My Hub\hub.exe");
        let line = autostart::command_line(exe, Path::new(r"C:\My Hub\data\"), false);
        assert_eq!(line, r#""C:\My Hub\hub.exe" --data "C:\My Hub\data""#);
        assert!(autostart::command_line(exe, Path::new("d"), true).ends_with("\"d\" --headless"));
        assert!(autostart::command_line(exe, Path::new(r"D:\"), false).ends_with(r#""D:\\""#));
        assert_ne!(autostart::value_name(Path::new("a")), autostart::value_name(Path::new("b")));
        assert_eq!(autostart::value_name(Path::new("A")), autostart::value_name(Path::new("a")));
    }

    #[test]
    fn terminal_setup_saves_and_leaves_opt_ins_off() {
        let dir = folder("wizard");
        let mut settings = HubSettings::default();
        // name, bad port, name, port, no key, no game, no host, then defaults.
        let answers = "My hub\nabc\n\n4000\n\n\n\n\n\n\n";
        let answers = if autostart::SUPPORTED { answers.to_string() } else { answers[1..].to_string() };
        let mut out = Vec::new();
        let env = std::env::var_os(auth::API_KEY_ENV);
        assert!(env.is_none(), "unset {} to run this test", auth::API_KEY_ENV);
        assert!(terminal(&dir, &mut settings, &mut answers.as_bytes(), &mut out).unwrap());
        let saved = HubSettings::load(&dir.join("hub.json")).unwrap();
        assert_eq!((saved.name.as_str(), saved.port), ("My hub", 4000));
        assert!(saved.setup_done && !saved.upnp && !saved.start_on_sign_in && saved.public_host.is_none());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Step 6 of 6") && text.contains("The port is a number"));
        assert!(terminal(&dir, &mut settings, &mut "".as_bytes(), &mut Vec::new()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
