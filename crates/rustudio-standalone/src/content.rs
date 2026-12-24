//! The Studio files a game reads, gathered from the exporting machine's
//! Studio folder into "content/<path under that folder>".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rustudio_core::default_scripts;

/// Folders of the Studio install a running game reads. Editor-only files
/// (plugins, ribbon icons, StudioContent) stay out.
const FOLDERS: &[&str] = &[
    "content/avatar",
    "content/configs",
    "content/fonts",
    "content/models",
    "content/sky",
    "content/sounds",
    "content/textures",
    "PlatformContent/pc/textures",
    "PlatformContent/pc/terrain",
    "PlatformContent/pc/fonts",
    "ExtraContent/scripts",
    "ExtraContent/models",
    "ExtraContent/textures",
    "ExtraContent/LuaPackages",
];
const FILES: &[&str] = &["ReflectionMetadata.xml"];

/// Without these there is no player script and no CoreGui.
const REQUIRED: &[&str] = &[
    "ExtraContent/scripts/PlayerScripts",
    "ExtraContent/models/DataModelPatch/DataModelPatch.rbxm",
];

/// The installed or chosen Studio folder.
pub fn studio_folder(progress: &dyn Fn(&str)) -> Result<PathBuf, String> {
    progress("Reading the Roblox Studio folder");
    default_scripts::studio_dirs()
        .into_iter()
        .find(|d| REQUIRED.iter().all(|r| d.join(r).exists()))
        .ok_or_else(|| {
            "no Roblox Studio folder was found: install Roblox Studio, or choose its folder when rustudio asks".into()
        })
}

/// Whether `files` already hold the Studio content a game needs.
pub fn has_studio_content(files: &BTreeMap<String, Vec<u8>>) -> bool {
    REQUIRED.iter().filter(|r| r.contains('.')).all(|r| files.contains_key(&format!("content/{r}")))
}

/// Adds every file under `studio` that a game needs.
pub fn pack(studio: &Path, files: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    if let Some(missing) = REQUIRED.iter().find(|r| !studio.join(r).exists()) {
        return Err(format!("{}: missing {missing}", studio.display()));
    }
    for folder in FOLDERS {
        walk(&studio.join(folder), folder, files)?;
    }
    for name in FILES {
        let path = studio.join(name);
        if path.is_file() {
            files.insert(format!("content/{name}"), read(&path)?);
        }
    }
    // The death sound rustudio plays for the retired uuhhh.mp3.
    let oof = rustudio_core::studio_content::classic_oof();
    if oof.is_file() {
        files.insert("content/classic-sounds/uuhhh.mp3".into(), read(&oof)?);
    }
    Ok(())
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn walk(dir: &Path, rel: &str, files: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        if name.starts_with('.') {
            continue;
        }
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let rel = format!("{rel}/{name}");
        if kind.is_dir() {
            walk(&entry.path(), &rel, files)?;
        } else if entry.path().is_file() {
            files.insert(format!("content/{rel}"), read(&entry.path())?);
        }
    }
    Ok(())
}
