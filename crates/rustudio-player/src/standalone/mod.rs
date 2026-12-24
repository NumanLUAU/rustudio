//! Standalone games: the hub, the player client and the single-player export.

pub mod client;
mod instance;
pub mod server;
mod server_gui;
mod session;
mod setup;
pub mod solo;
pub mod store;
mod supervisor;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustudio_standalone::package::{AssetMode, GameConfig, PLACE_FILE};
use serde::{de::DeserializeOwned, Serialize};

use crate::play_link::Link;

/// An exported game never touches a Roblox session: not the player's and not
/// the operator's. Every lookup the engine could make is pointed at nothing.
/// Call before any other thread starts.
fn isolate_environment() {
    for name in [
        "RUSTUDIO_ACCOUNT_ID",
        "RUSTUDIO_CONTENT_DIR",
        "RUSTUDIO_STUDIO_DIR",
        "RUSTUDIO_LOCAL_ASSETS",
        "RUSTUDIO_LIVE_DATA",
        "RUSTUDIO_SCRATCH_UNIVERSE",
    ] {
        std::env::remove_var(name);
    }
    // A path below the executable file itself can never exist.
    let nowhere = std::env::current_exe().unwrap_or_default().join("no-roblox-session");
    std::env::set_var("RUSTUDIO_COOKIE_FILE", nowhere);
    std::env::set_var("RUSTUDIO_NO_SESSION", "1");
    std::env::set_var("RUSTUDIO_NO_KEYRING", "1");
    std::env::set_var("RUSTUDIO_LOCAL_DATASTORE", "1");
}

/// Installs the packed content (never the place) and starts the engine.
fn start_engine(config: &GameConfig, files: BTreeMap<String, Vec<u8>>) {
    if config.asset_mode == AssetMode::Embedded {
        std::env::set_var("RUSTUDIO_OFFLINE", "1");
    }
    let files: HashMap<_, _> = files
        .into_iter()
        .filter(|(name, _)| name != PLACE_FILE)
        .map(|(name, bytes)| (name, Arc::new(bytes)))
        .collect();
    rustudio_core::embedded::install(files);
    let _ = rustudio_engine::runtime::process_start();
    rustudio_engine::runtime::luau_flags();
    rustudio_render::matpack::init_from_env();
    rustudio_core::rustudio_settings::init(false);
}

fn send<T: Serialize>(link: &Link, message: &T) -> Result<(), String> {
    link.send(serde_json::to_vec(message).map_err(|e| e.to_string())?, false)
}

/// Waits for the next message of type `T`. Anything else is skipped: on a game
/// link a replication datagram can overtake `Entered`.
fn receive<T: DeserializeOwned>(link: &Link, timeout: Duration) -> Result<T, String> {
    let until = Instant::now() + timeout;
    loop {
        match link.recv()? {
            Some(bytes) => {
                if let Ok(message) = serde_json::from_slice(&bytes) {
                    return Ok(message);
                }
            }
            None if Instant::now() >= until => return Err("the server did not answer in time".into()),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}
