//! Play sessions, the game viewport and the standalone player.

pub mod account;
#[cfg(not(target_arch = "wasm32"))]
pub mod asset_report;
pub mod device_view;
pub mod edit_audio;
mod editor_edits;
pub mod emote_wheel;
pub mod game;
pub mod game_view;
pub mod keys;
pub mod luau_eval;
#[cfg(not(target_arch = "wasm32"))]
pub mod offscreen;
pub mod pixel_inspect;
pub mod play;
#[cfg(not(target_arch = "wasm32"))]
mod play_link;
#[cfg(not(target_arch = "wasm32"))]
pub mod play_teleport;
pub mod touch;
#[cfg(not(target_arch = "wasm32"))]
mod play_worker;
#[cfg(not(target_arch = "wasm32"))]
mod gamepad;
mod virtual_pad;
#[cfg(not(target_arch = "wasm32"))]
pub mod player_app;
#[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
pub mod standalone;
pub mod profiler_counters;
#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
pub mod reshade;
#[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
pub mod studio_prompt;
#[cfg(not(target_arch = "wasm32"))]
pub mod run_harness;

#[cfg(target_arch = "wasm32")]
mod wasm_stubs;
#[cfg(target_arch = "wasm32")]
pub use wasm_stubs::{
    asset_report, gamepad, offscreen, play_teleport, play_worker, player_app, run_harness,
};
