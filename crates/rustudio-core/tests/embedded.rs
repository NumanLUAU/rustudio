//! An exported game's files come from memory. Its own test binary: the
//! installed files are process-wide.

use std::collections::HashMap;
use std::sync::Arc;

use rustudio_core::{assets, core_scripts, default_scripts, embedded, studio_vfs};

#[test]
fn studio_content_and_assets_come_from_memory() {
    let file = |k: &str, v: &str| (k.to_string(), Arc::new(v.as_bytes().to_vec()));
    embedded::install(HashMap::from([
        file("content/content/sounds/a.ogg", "sound"),
        file(&format!("content/{}", core_scripts::PATCH), "patch"),
        file("content/ExtraContent/scripts/PlayerScripts/x.lua", "return 1"),
        file("asset/77", "latest"),
        file("asset/77_v2", "old"),
    ]));
    let root = std::path::Path::new(studio_vfs::VFS_STUDIO_ROOT);
    assert_eq!(default_scripts::studio_dirs(), [root.to_path_buf()]);
    assert_eq!(core_scripts::patch_path(), Some(root.join(core_scripts::PATCH)));
    assert_eq!(core_scripts::builtin_plugins_dir(), None);
    assert!(assets::content_dir().starts_with(root));
    let bytes = |id: &str| assets::read_local_bytes(id, None).map(|b| b.to_vec());
    assert_eq!(bytes("rbxasset://sounds/a.ogg"), Some(b"sound".to_vec()));
    assert_eq!(assets::content_blocking("rbxassetid://77").unwrap().as_slice(), b"latest");
    assert_eq!(assets::content_blocking("rbxassetid://77?version=2").unwrap().as_slice(), b"old");
    assert_eq!(assets::public_cached(77).unwrap().as_slice(), b"latest");
    assert_eq!(assets::cached_bytes("rbxassetid://77?version=2", None), Some(b"old".to_vec()));
    // Nothing on the player's disk is reachable.
    let me = std::env::current_exe().unwrap();
    assert_eq!(assets::resolve(&format!("file://{}", me.display()), None), None);
    assert_eq!(assets::resolve(&me.display().to_string(), None), None);
}
