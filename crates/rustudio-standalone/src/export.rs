//! Builds what an export asks for: a `.rsgame` file for a hub, a
//! single-player executable, and copies of the hub server and player client
//! made from the template executables that ship beside rustudio.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rand::RngCore;
use rustudio_core::doc::Document;
use sha2::{Digest, Sha256};

use crate::assets::{self, Delivery, Gathered, Refs};
use crate::package::{
    self, AssetMode, GameConfig, Package, PackageKind, ICON_FILE, MAX_PLAYERS, MAX_SERVERS, PLACE_FILE,
};
use crate::{content, icons};

pub const HUB_TEMPLATE: &str = "rustudio-game-server";
pub const CLIENT_TEMPLATE: &str = "rustudio-game-client";
pub const SOLO_TEMPLATE: &str = "rustudio-game-solo";
pub const GAME_EXTENSION: &str = "rsgame";

/// What to build. At least one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Targets {
    /// A `.rsgame` file to add to a hub.
    pub game_file: bool,
    /// One executable that plays the game on this machine, offline.
    pub solo: bool,
    /// The hub server. It holds no game.
    pub hub: bool,
    /// The player client for any hub, with Studio content baked in.
    pub client: bool,
}

impl Targets {
    fn any(self) -> bool {
        self.game_file || self.solo || self.hub || self.client
    }

    /// Whether the place goes into anything.
    fn needs_place(self) -> bool {
        self.game_file || self.solo
    }
}

#[derive(Clone, Debug)]
pub struct ExportOptions {
    /// The place, serialized as Save writes it.
    pub place: Vec<u8>,
    pub out_dir: PathBuf,
    pub targets: Targets,
    pub game_name: String,
    pub place_id: u64,
    pub universe_id: u64,
    pub creator_id: u64,
    /// "User" or "Group".
    pub creator_type: String,
    pub max_players: u32,
    pub max_servers: u32,
    /// For the `.rsgame` file. A single-player export always packs everything.
    pub asset_mode: AssetMode,
    /// Pack this machine's Studio content into the single-player exe and the
    /// player client, encrypted. Off: they read the player's own Studio folder.
    pub pack_content: bool,
    /// The picture in a hub's game list, .png or .ico.
    pub game_icon: Option<PathBuf>,
    /// Executable names, without an extension.
    pub solo_name: String,
    pub hub_name: String,
    pub client_name: String,
    /// .png or .ico. The single-player one falls back to `game_icon`.
    pub solo_icon: Option<PathBuf>,
    pub hub_icon: Option<PathBuf>,
    pub client_icon: Option<PathBuf>,
}

impl ExportOptions {
    pub fn new(place: Vec<u8>, out_dir: PathBuf, game_name: &str) -> ExportOptions {
        ExportOptions {
            place,
            out_dir,
            targets: Targets { game_file: true, ..Targets::default() },
            game_name: game_name.to_string(),
            place_id: 0,
            universe_id: 0,
            creator_id: 0,
            creator_type: "User".into(),
            max_players: 12,
            max_servers: 8,
            asset_mode: AssetMode::Fetch,
            pack_content: false,
            game_icon: None,
            solo_name: file_name(game_name),
            hub_name: "GameHub".into(),
            client_name: "GamePlayer".into(),
            solo_icon: None,
            hub_icon: None,
            client_icon: None,
        }
    }
}

/// `name` made usable as a file name.
pub fn file_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if r#"\/:*?"<>|"#.contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_end_matches('.').to_string();
    if clean.is_empty() {
        "game".into()
    } else {
        clean
    }
}

/// The id a game keeps across exports, which names its saved data: the
/// universe, else the place, else the game's name.
pub fn game_id(universe_id: u64, place_id: u64, game_name: &str) -> String {
    if universe_id != 0 {
        return format!("universe-{universe_id}");
    }
    if place_id != 0 {
        return format!("place-{place_id}");
    }
    let name = game_name.trim().to_lowercase();
    let slug: String = name.chars().filter_map(|c| match c {
        'a'..='z' | '0'..='9' => Some(c),
        ' ' | '-' | '_' => Some('-'),
        _ => None,
    }).take(32).collect();
    // The hash keeps names apart that have the same letters and digits.
    let hash = hex(&Sha256::digest(name.as_bytes())[..6]);
    format!("name-{slug}-{hash}")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Default)]
pub struct ExportReport {
    pub game_file: Option<PathBuf>,
    pub solo_exe: Option<PathBuf>,
    pub hub_exe: Option<PathBuf>,
    pub client_exe: Option<PathBuf>,
    pub readme: PathBuf,
    /// Empty when no game was packaged.
    pub game_id: String,
    pub assets_packed: usize,
    /// Public assets left out of the `.rsgame` for the game to download.
    pub assets_fetched_at_run_time: usize,
    /// Package path of each asset that could not be downloaded, and why.
    pub failed_assets: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

/// Where the template executables are: `RUSTUDIO_TEMPLATE_DIR`, else the
/// folder of the running executable.
pub fn template_dir() -> Result<PathBuf, String> {
    if let Some(d) = std::env::var_os("RUSTUDIO_TEMPLATE_DIR").filter(|d| !d.is_empty()) {
        return Ok(d.into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(exe.parent().ok_or("the running executable has no folder")?.to_path_buf())
}

fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn check(o: &ExportOptions) -> Result<(), String> {
    let t = o.targets;
    if !t.any() {
        return Err("choose something to build".into());
    }
    let mut names: Vec<String> = Vec::new();
    for (wanted, name) in [(t.solo, &o.solo_name), (t.hub, &o.hub_name), (t.client, &o.client_name)] {
        if !wanted {
            continue;
        }
        if name.is_empty() || file_name(name) != *name {
            return Err(format!("\"{name}\" cannot be used as an executable name"));
        }
        if names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Err(format!("two executables are named \"{name}\""));
        }
        names.push(name.clone());
    }
    if t.needs_place() {
        if o.game_name.trim().is_empty() {
            return Err("the game needs a name".into());
        }
        if !(1..=MAX_PLAYERS).contains(&o.max_players) {
            return Err(format!("max players must be 1 to {MAX_PLAYERS}"));
        }
        if !(1..=MAX_SERVERS).contains(&o.max_servers) {
            return Err(format!("max servers must be 1 to {MAX_SERVERS}"));
        }
        if !o.place.starts_with(b"<roblox") {
            return Err("the place is not a Roblox place file".into());
        }
    }
    let icons = [
        (t.needs_place(), &o.game_icon),
        (t.solo, &o.solo_icon),
        (t.hub, &o.hub_icon),
        (t.client, &o.client_icon),
    ];
    for (wanted, icon) in icons {
        if let Some(icon) = icon.as_ref().filter(|i| wanted && !i.is_file()) {
            return Err(format!("{}: no such icon file", icon.display()));
        }
    }
    Ok(())
}

struct Templates {
    solo: PathBuf,
    hub: PathBuf,
    client: PathBuf,
}

pub fn export(opts: &ExportOptions, progress: &dyn Fn(&str)) -> Result<ExportReport, String> {
    check(opts)?;
    let dir = template_dir()?;
    let template = |wanted: bool, name: &str| {
        let path = dir.join(exe_name(name));
        if !wanted || path.is_file() {
            Ok(path)
        } else {
            Err(format!(
                "{} not found. Build it with: cargo build --release -p rustudio-player --bins \
                 (or set RUSTUDIO_TEMPLATE_DIR)",
                path.display()
            ))
        }
    };
    let t = opts.targets;
    let templates = Templates {
        solo: template(t.solo, SOLO_TEMPLATE)?,
        hub: template(t.hub, HUB_TEMPLATE)?,
        client: template(t.client, CLIENT_TEMPLATE)?,
    };
    let studio = if t.needs_place() || t.client {
        content::studio_folder(progress)?
    } else {
        PathBuf::new()
    };
    export_with(opts, progress, &templates, &studio, &assets::Roblox::open())
}

/// [`export`] with its machine-dependent inputs given.
fn export_with(
    opts: &ExportOptions,
    progress: &dyn Fn(&str),
    templates: &Templates,
    studio: &Path,
    delivery: &dyn Delivery,
) -> Result<ExportReport, String> {
    let t = opts.targets;
    let mut report = ExportReport::default();
    std::fs::create_dir_all(&opts.out_dir).map_err(|e| format!("{}: {e}", opts.out_dir.display()))?;
    let out_exe = |wanted: bool, name: &str| wanted.then(|| opts.out_dir.join(exe_name(name)));
    report.solo_exe = out_exe(t.solo, &opts.solo_name);
    report.hub_exe = out_exe(t.hub, &opts.hub_name);
    report.client_exe = out_exe(t.client, &opts.client_name);
    let taken = [Some(templates.solo.clone()), Some(templates.hub.clone()), Some(templates.client.clone()), std::env::current_exe().ok()];
    for out in [&report.solo_exe, &report.hub_exe, &report.client_exe].into_iter().flatten() {
        if taken.iter().flatten().any(|t| same_file(t, out)) {
            return Err(format!("{} would overwrite a rustudio executable: choose another folder or name", out.display()));
        }
    }

    let mut shared = BTreeMap::new();
    if t.needs_place() || t.client {
        progress("Reading Studio content");
        content::pack(studio, &mut shared)?;
    }
    let mut random = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut random);
    let build_id = hex(&random);

    if let Some(out) = &report.client_exe {
        progress("Writing the player client");
        let package = opts.pack_content.then(|| Package {
            kind: PackageKind::ClientContent,
            config: GameConfig {
                game_id: "client-content".into(),
                game_name: opts.client_name.clone(),
                build_id: build_id.clone(),
                place_id: 0,
                universe_id: 0,
                creator_id: 0,
                creator_type: "User".into(),
                max_players: 1,
                max_servers: 1,
                asset_mode: AssetMode::Fetch,
            },
            files: shared.clone(),
        });
        write_exe(&templates.client, out, opts.client_icon.as_deref(), package.as_ref(), &mut report.warnings)?;
    }
    if let Some(out) = &report.hub_exe {
        progress("Writing the hub server");
        write_exe(&templates.hub, out, opts.hub_icon.as_deref(), None, &mut report.warnings)?;
    }
    if t.needs_place() {
        write_game(opts, progress, templates, shared, build_id, delivery, &mut report)?;
    }

    report.readme = opts.out_dir.join("README.txt");
    std::fs::write(&report.readme, readme(&report)).map_err(|e| format!("{}: {e}", report.readme.display()))?;
    progress("Done");
    Ok(report)
}

/// The `.rsgame` file and the single-player executable.
fn write_game(
    opts: &ExportOptions,
    progress: &dyn Fn(&str),
    templates: &Templates,
    mut files: BTreeMap<String, Vec<u8>>,
    build_id: String,
    delivery: &dyn Delivery,
    report: &mut ExportReport,
) -> Result<(), String> {
    // What came from Studio, as opposed to what the game brings.
    let studio_files: Vec<String> = files.keys().cloned().collect();
    progress("Reading the place");
    let mut refs = Refs::default();
    refs.dom(&Document::decode(&opts.place)?);
    // Offline play needs what the character and player scripts name too.
    if opts.targets.solo || opts.asset_mode == AssetMode::Embedded {
        for (name, bytes) in &files {
            if name.starts_with("content/content/avatar/") && (name.ends_with(".rbxm") || name.ends_with(".rbxmx")) {
                if let Ok(dom) = Document::decode(bytes) {
                    refs.dom(&dom);
                }
            } else if name.starts_with("content/ExtraContent/scripts/") && name.ends_with(".lua") {
                refs.text(&String::from_utf8_lossy(bytes));
            }
        }
    }
    project_files(&refs, &mut files, &mut report.warnings);
    if let Some(icon) = &opts.game_icon {
        files.insert(ICON_FILE.to_string(), icons::game_icon(icon)?);
    }
    files.insert(PLACE_FILE.to_string(), opts.place.clone());

    let Gathered { files: found, public, failed } = assets::gather(&refs.assets, delivery, progress);
    report.failed_assets = failed;
    report.assets_packed = found.len();

    report.game_id = game_id(opts.universe_id, opts.place_id, &opts.game_name);
    let config = GameConfig {
        game_id: report.game_id.clone(),
        game_name: opts.game_name.trim().to_string(),
        build_id,
        place_id: opts.place_id,
        universe_id: opts.universe_id,
        creator_id: opts.creator_id,
        creator_type: opts.creator_type.clone(),
        max_players: opts.max_players,
        max_servers: opts.max_servers,
        asset_mode: opts.asset_mode,
    };
    if config.place_id == 0 || config.universe_id == 0 {
        report.warnings.push("PlaceId or UniverseId is 0: game.PlaceId and game.GameId will read 0".into());
    }

    if opts.targets.game_file {
        progress("Writing the game file");
        let out = opts.out_dir.join(format!("{}.{GAME_EXTENSION}", file_name(&config.game_name)));
        let mut game = files.clone();
        for (name, bytes) in &found {
            if opts.asset_mode == AssetMode::Fetch && public.contains(name) {
                report.assets_fetched_at_run_time += 1;
            } else {
                game.insert(name.clone(), bytes.clone());
            }
        }
        let package = Package { kind: PackageKind::Game, config: config.clone(), files: game };
        replace_file(&out, |part| package::write_file(part, &package))?;
        report.game_file = Some(out);
    }
    if let Some(out) = report.solo_exe.clone() {
        progress("Writing the single-player game");
        files.extend(found);
        if !opts.pack_content {
            for name in &studio_files {
                files.remove(name);
            }
        }
        let config = GameConfig { asset_mode: AssetMode::Embedded, ..config };
        let package = Package { kind: PackageKind::Solo, config, files };
        let icon = opts.solo_icon.as_deref().or(opts.game_icon.as_deref());
        write_exe(&templates.solo, &out, icon, Some(&package), &mut report.warnings)?;
        if !report.failed_assets.is_empty() {
            report.warnings.push(
                "single-player runs offline: the assets that could not be downloaded will be missing".into(),
            );
        }
    }
    Ok(())
}

/// `rbxasset://` files the place names that are the developer's own, not part
/// of the Studio folders already packed.
fn project_files(refs: &Refs, files: &mut BTreeMap<String, Vec<u8>>, warnings: &mut Vec<String>) {
    let packed: BTreeSet<String> = files.keys().map(|k| k.to_ascii_lowercase()).collect();
    for rel in &refs.files {
        let lower = rel.to_ascii_lowercase();
        let found = ["content/content/", "content/platformcontent/pc/", "content/extracontent/"]
            .iter()
            .any(|p| packed.contains(&format!("{p}{lower}")));
        // Never a place or model file: it could hold server code.
        if found || [".rbxl", ".rbxlx", ".rbxm", ".rbxmx", ".lua", ".luau"].iter().any(|e| lower.ends_with(e)) {
            continue;
        }
        let name = format!("content/content/{rel}");
        // A path that climbs out must not pull the developer's files in.
        if !package::valid_file_name(&name) {
            warnings.push(format!("rbxasset://{rel} is not a content path and is not packed"));
            continue;
        }
        match rustudio_core::assets::resolve(&format!("rbxasset://{rel}"), None).and_then(|p| std::fs::read(p).ok()) {
            Some(bytes) => {
                files.insert(name, bytes);
            }
            // Old built-in files are asset ids and were collected as such.
            None if rustudio_core::assets::asset_ref(&format!("rbxasset://{rel}")).is_some() => {}
            None => warnings.push(format!("rbxasset://{rel} was not found and is not packed")),
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Builds `out` under another name and moves it into place when complete.
fn replace_file(out: &Path, build: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let mut part = out.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let result = build(&part)
        .and_then(|()| std::fs::rename(&part, out).map_err(|e| format!("{}: {e}", out.display())));
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// Copies the template, sets the icon, then appends the package (in that
/// order: rewriting the executable would drop an appended package).
fn write_exe(
    template: &Path,
    out: &Path,
    icon: Option<&Path>,
    package: Option<&Package>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    replace_file(out, |part| {
        std::fs::copy(template, part).map_err(|e| format!("{}: {e}", out.display()))?;
        if let Some(icon) = icon {
            warnings.extend(icons::set_icon(part, icon)?);
        }
        match package {
            Some(package) => package::append_to_exe(part, package),
            None => Ok(()),
        }
    })
}

fn readme(r: &ExportReport) -> String {
    let name = |p: &PathBuf| p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let mut text = String::new();
    if let Some(p) = &r.solo_exe {
        text.push_str(&format!(
            "{}\r\n  Single-player. Runs on its own, offline. Saved data is kept per user\r\n\
             \x20 in the data folder under rustudio-games/{}.\r\n\r\n",
            name(p),
            r.game_id,
        ));
    }
    if let Some(p) = &r.game_file {
        text.push_str(&format!(
            "{}\r\n  The game, for a hub server: add it in the hub's setup window or put it\r\n\
             \x20 in the hub's games folder. It holds the place, so give it to hub owners only.\r\n\r\n",
            name(p),
        ));
    }
    if let Some(p) = &r.hub_exe {
        text.push_str(&format!(
            "{}\r\n  The hub server. Holds no game of its own. Open its TCP and UDP port\r\n\
             \x20 to players. Run it without --headless for the setup window.\r\n\r\n",
            name(p),
        ));
    }
    if let Some(p) = &r.client_exe {
        text.push_str(&format!(
            "{}\r\n  The player client, for any hub. Give this one to players. They enter the\r\n\
             \x20 hub's address and sign in with their Roblox account. It never asks for\r\n\
             \x20 a password or a .ROBLOSECURITY cookie.\r\n",
            name(p),
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::InstanceBuilder;

    struct Public;
    impl Delivery for Public {
        fn anonymous(&self, id: u64) -> Result<Vec<u8>, String> {
            if id == 9 {
                Ok(b"png".to_vec())
            } else {
                Err("private".into())
            }
        }
        fn signed_in(&self, id: u64, _: Option<u64>) -> Result<Vec<u8>, String> {
            if id == 8 {
                Ok(b"private".to_vec())
            } else {
                Err("no".into())
            }
        }
    }

    #[test]
    fn game_ids_are_stable_and_safe() {
        assert_eq!(game_id(5, 6, "a"), "universe-5");
        assert_eq!(game_id(0, 6, "a"), "place-6");
        assert_eq!(game_id(0, 0, "My Game"), game_id(0, 0, " my game "));
        assert_ne!(game_id(0, 0, "a!"), game_id(0, 0, "a"));
        for name in ["My Game", "../../x", "\u{e9}\u{df}", &"x".repeat(500)] {
            assert!(package::valid_game_id(&game_id(0, 0, name)), "{name}");
        }
    }

    #[test]
    fn each_target_gets_what_it_should() {
        let dir = std::env::temp_dir().join(format!("rustudio-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let studio = dir.join("studio");
        for (path, data) in [
            ("ExtraContent/scripts/PlayerScripts/a.lua", "return 1"),
            ("ExtraContent/models/DataModelPatch/DataModelPatch.rbxm", "patch"),
            ("content/fonts/f.ttf", "font"),
            ("StudioContent/editor-only.png", "no"),
        ] {
            let p = studio.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        }
        let template = dir.join("template");
        std::fs::write(&template, b"template").unwrap();
        let templates = Templates { solo: template.clone(), hub: template.clone(), client: template.clone() };

        let mut dom = rbx_dom_weak::WeakDom::new(InstanceBuilder::new("DataModel"));
        let root = dom.root_ref();
        let sss = dom.insert(root, InstanceBuilder::new("ServerScriptService"));
        dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_property("Source", "-- SERVER-ONLY-MARKER rbxassetid://9 rbxassetid://8"),
        );
        let mut place = Vec::new();
        rbx_binary::to_writer(&mut place, &dom, &[sss]).unwrap();

        let mut o = ExportOptions::new(place.clone(), dir.join("out"), "My: Game");
        o.targets = Targets { game_file: true, solo: true, hub: true, client: true };
        o.universe_id = 77;
        o.pack_content = true;
        let report = export_with(&o, &|_| {}, &templates, &studio, &Public).unwrap();

        let client = package::read_from_exe(report.client_exe.as_ref().unwrap()).unwrap();
        assert_eq!(client.kind, PackageKind::ClientContent);
        assert!(client.files.keys().all(|k| k.starts_with("content/")));
        assert!(client.files.contains_key("content/content/fonts/f.ttf"));
        assert!(!client.files.keys().any(|k| k.contains("StudioContent")));
        assert!(client.files.values().all(|b| !b.windows(18).any(|w| w == b"SERVER-ONLY-MARKER")));

        assert_eq!(std::fs::read(report.hub_exe.as_ref().unwrap()).unwrap(), b"template");

        let game_path = report.game_file.as_ref().unwrap();
        assert_eq!(game_path.file_name().unwrap(), "My_ Game.rsgame");
        let game = package::read_from_exe(game_path).unwrap();
        assert_eq!(game.kind, PackageKind::Game);
        assert_eq!(game.files[PLACE_FILE], place);
        assert_eq!(game.config.game_id, "universe-77");
        // Fetch mode leaves the public asset to assetdelivery.
        assert!(game.files.contains_key("asset/8") && !game.files.contains_key("asset/9"));
        assert_eq!(report.assets_fetched_at_run_time, 1);

        let solo = package::read_from_exe(report.solo_exe.as_ref().unwrap()).unwrap();
        assert_eq!(solo.kind, PackageKind::Solo);
        assert_eq!(solo.config.asset_mode, AssetMode::Embedded);
        assert!(solo.files.contains_key("asset/8") && solo.files.contains_key("asset/9"));
        assert_eq!(solo.config.build_id, game.config.build_id);

        // By default no Studio file leaves this machine in a program.
        o.pack_content = false;
        let plain = export_with(&o, &|_| {}, &templates, &studio, &Public).unwrap();
        assert_eq!(std::fs::read(plain.client_exe.as_ref().unwrap()).unwrap(), b"template");
        let lean = package::read_from_exe(plain.solo_exe.as_ref().unwrap()).unwrap();
        assert!(!content::has_studio_content(&lean.files) && !lean.files.contains_key("content/content/fonts/f.ttf"));
        assert!(lean.files.contains_key("asset/8"));

        // The same game keeps its id and gets a new build id.
        o.targets = Targets { game_file: true, ..Targets::default() };
        export_with(&o, &|_| {}, &templates, &studio, &Public).unwrap();
        let again = package::read_from_exe(game_path).unwrap();
        assert_eq!(again.config.game_id, game.config.game_id);
        assert_ne!(again.config.build_id, game.config.build_id);

        o.max_servers = 0;
        assert!(check(&o).is_err());
        o.targets = Targets::default();
        assert!(check(&o).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
