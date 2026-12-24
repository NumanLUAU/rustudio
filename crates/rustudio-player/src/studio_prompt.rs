//! Asks for the Studio folder when none is installed where rustudio looks.

use std::path::PathBuf;

use rustudio_core::{default_scripts, studio_locate};

const ASK: &str = "Roblox Studio was not found on this computer.\n\n\
    Choose the folder of a Roblox Studio install: the one holding content, ExtraContent, \
    StudioContent and ReflectionMetadata.xml.";

/// The Studio folder to use. None when the person cancels.
pub fn ensure() -> Option<PathBuf> {
    if let Some(dir) = default_scripts::studio_dir() {
        return Some(dir);
    }
    let mut text = ASK.to_string();
    loop {
        let answer = rfd::MessageDialog::new()
            .set_title("Roblox Studio folder")
            .set_description(&text)
            .set_level(rfd::MessageLevel::Warning)
            .set_buttons(rfd::MessageButtons::OkCancel)
            .show();
        if answer != rfd::MessageDialogResult::Ok {
            return None;
        }
        let picked = rfd::FileDialog::new().set_title("Roblox Studio folder").pick_folder()?;
        match studio_locate::choose(&picked) {
            Ok(dir) => return Some(dir),
            Err(e) => text = format!("{e}\n\n{ASK}"),
        }
    }
}
