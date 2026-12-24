//! The single-player export end to end: package a place onto the real
//! executable, play it without a window twice, and check that DataStores and
//! BindToClose kept the data. Needs a Roblox Studio folder on this machine:
//! `cargo test -p rustudio-player --test solo_persistence -- --ignored`
#![cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]

use std::collections::BTreeMap;
use std::process::Command;

use rustudio_standalone::package::{self, AssetMode, GameConfig, Package, PackageKind, PLACE_FILE};

const SCRIPT: &str = r#"
local store = game:GetService("DataStoreService"):GetDataStore("smoke")
local runs = (store:GetAsync("runs") or 0) + 1
store:SetAsync("runs", runs)
print("RUNS", runs, "GAMEID", game.GameId)
print("CLOSED_BEFORE", store:GetAsync("closed"))
game:GetService("Players").PlayerAdded:Connect(function(p)
    task.wait(1)
    print("NAMED", p.Name, p.DisplayName, p.UserId)
end)
game:BindToClose(function()
    task.wait(0.5)
    store:SetAsync("closed", runs)
    print("CLOSING", runs)
end)
"#;

fn place() -> Vec<u8> {
    format!(
        r#"<roblox version="4"><Item class="ServerScriptService" referent="a"><Properties><string name="Name">ServerScriptService</string></Properties><Item class="Script" referent="b"><Properties><string name="Name">Save</string><ProtectedString name="Source"><![CDATA[{SCRIPT}]]></ProtectedString></Properties></Item></Item></roblox>"#
    )
    .into_bytes()
}

#[test]
#[ignore = "needs a Roblox Studio folder and several minutes"]
fn saved_data_survives_a_restart() {
    let dir = std::env::temp_dir().join(format!("rustudio-solo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join(format!("game{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_rustudio-game-solo"), &exe).unwrap();

    // No Studio content in the package: the game reads this computer's Studio.
    let mut files = BTreeMap::new();
    files.insert(PLACE_FILE.to_string(), place());
    let config = GameConfig {
        game_id: "smoke".into(),
        game_name: "Smoke".into(),
        build_id: "1".into(),
        place_id: 0,
        universe_id: 0,
        creator_id: 0,
        creator_type: "User".into(),
        max_players: 1,
        max_servers: 1,
        asset_mode: AssetMode::Embedded,
    };
    package::append_to_exe(&exe, &Package { kind: PackageKind::Solo, config, files }).unwrap();

    let play = |args: &[&str]| {
        let out = Command::new(&exe)
            .arg("--data")
            .arg(dir.join("data"))
            .args(["--smoke", "8"])
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        println!("{text}\n{}", String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{}", out.status);
        text
    };
    let first = play(&["--name", "Tester"]);
    assert!(first.contains("RUNS 1 GAMEID 0"));
    assert!(first.contains("CLOSED_BEFORE nil"));
    assert!(first.contains("NAMED Tester Tester 1"));
    assert!(first.contains("CLOSING 1"));
    // The name and both writes are still there in a new process.
    let second = play(&[]);
    assert!(second.contains("RUNS 2 GAMEID 0"));
    assert!(second.contains("CLOSED_BEFORE 1"));
    assert!(second.contains("NAMED Tester Tester 1"));
    // Set to try the window by hand on the same executable and data.
    if std::env::var_os("RUSTUDIO_KEEP_SOLO").is_some() {
        println!("kept {}", dir.display());
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
