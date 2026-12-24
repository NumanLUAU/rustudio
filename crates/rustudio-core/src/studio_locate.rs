//! Finds a Roblox Studio folder on this computer, and remembers one the
//! person pointed at when none was found.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// What a chosen folder must hold, as a real Studio install does.
const WANTED: &[&str] = &["content", "ExtraContent", "StudioContent", "ReflectionMetadata.xml"];
/// Without these there are no player scripts and no CoreScripts.
const SCRIPTS: &[&str] = &[
    "ExtraContent/scripts/PlayerScripts",
    "ExtraContent/models/DataModelPatch/DataModelPatch.rbxm",
];

fn missing(dir: &Path) -> Vec<&'static str> {
    WANTED.iter().chain(SCRIPTS).copied().filter(|p| !dir.join(p).exists()).collect()
}

pub fn is_studio(dir: &Path) -> bool {
    missing(dir).is_empty()
}

/// The complete Studio folders directly inside `versions`, newest first.
fn versions_in(versions: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(versions) else { return Vec::new() };
    let mut found: Vec<(Option<SystemTime>, PathBuf)> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_studio(p))
        .map(|p| (std::fs::metadata(&p).and_then(|m| m.modified()).ok(), p))
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, p)| p).collect()
}

/// Studio installs under Windows' program folders: Roblox's own installer and
/// launchers such as Bloxstrap, Fishstrap and Froststrap, which all keep a
/// `Versions` folder.
fn windows_installs() -> Vec<PathBuf> {
    if !cfg!(target_os = "windows") {
        return Vec::new();
    }
    let mut versions = Vec::new();
    for var in ["LOCALAPPDATA", "ProgramFiles(x86)", "ProgramFiles"] {
        let Some(root) = std::env::var_os(var).map(PathBuf::from) else { continue };
        versions.push(root.join("Roblox/Versions"));
        if var == "LOCALAPPDATA" {
            if let Ok(entries) = std::fs::read_dir(&root) {
                versions.extend(entries.filter_map(|e| e.ok()).map(|e| e.path().join("Versions")));
            }
        }
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in versions {
        for found in versions_in(&dir) {
            if !out.contains(&found) {
                out.push(found);
            }
        }
    }
    out.sort_by_key(|p| std::cmp::Reverse(std::fs::metadata(p).and_then(|m| m.modified()).ok()));
    out
}

static CACHE: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);

/// Installed Studio folders, newest first. Scanned once per process.
pub fn installs() -> Vec<PathBuf> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get_or_insert_with(|| crate::paths::installed_studio().into_iter().chain(windows_installs()).collect())
        .clone()
}

fn choice_file() -> PathBuf {
    crate::paths::data().join("rustudio/studio-folder.txt")
}

/// The folder the person picked earlier, while it is still complete.
pub fn chosen() -> Option<PathBuf> {
    let text = std::fs::read_to_string(choice_file()).ok()?;
    let dir = PathBuf::from(text.trim());
    is_studio(&dir).then_some(dir)
}

/// The Studio folder `picked` means: itself, or the newest one inside it when
/// a `Versions` folder or its parent was picked.
pub fn check(picked: &Path) -> Result<PathBuf, String> {
    if is_studio(picked) {
        return Ok(picked.to_path_buf());
    }
    if let Some(found) = versions_in(picked).into_iter().chain(versions_in(&picked.join("Versions"))).next() {
        return Ok(found);
    }
    Err(format!(
        "{} is not a Roblox Studio folder. It is missing: {}",
        picked.display(),
        missing(picked).join(", ")
    ))
}

/// Checks `picked` and remembers it for every rustudio program.
pub fn choose(picked: &Path) -> Result<PathBuf, String> {
    let dir = check(picked)?;
    let file = choice_file();
    let at = |e: std::io::Error| format!("{}: {e}", file.display());
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(at)?;
    }
    std::fs::write(&file, dir.to_string_lossy().as_bytes()).map_err(at)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(dir: &Path) {
        for sub in ["content", "StudioContent", "ExtraContent/scripts/PlayerScripts", "ExtraContent/models/DataModelPatch"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("ReflectionMetadata.xml"), "x").unwrap();
        std::fs::write(dir.join("ExtraContent/models/DataModelPatch/DataModelPatch.rbxm"), "x").unwrap();
    }

    #[test]
    fn accepts_a_studio_folder_or_its_parent_and_names_what_is_missing() {
        let root = std::env::temp_dir().join(format!("rustudio-locate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let studio = root.join("Versions/version-a");
        fake(&studio);
        assert_eq!(check(&studio).unwrap(), studio);
        assert_eq!(check(&root).unwrap(), studio);
        assert_eq!(check(&root.join("Versions")).unwrap(), studio);
        std::fs::remove_dir_all(studio.join("StudioContent")).unwrap();
        assert!(check(&studio).unwrap_err().contains("StudioContent"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// For checking detection on a real machine: `-- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn prints_this_machines_studio_folders() {
        for dir in installs() {
            println!("{}", dir.display());
        }
        println!("used: {:?}", crate::default_scripts::studio_dir());
    }
}
