//! Files packed into an exported game, held in memory so they never reach disk.
//!
//! Keys are "content/<path under the Studio folder, forward slashes>",
//! "asset/<id>" and "asset/<id>_v<version>".

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

static FILES: OnceLock<HashMap<String, Arc<Vec<u8>>>> = OnceLock::new();

/// Set once at start by an exported game. The editor never calls it.
pub fn install(files: HashMap<String, Arc<Vec<u8>>>) {
    let _ = FILES.set(files);
}

pub fn active() -> bool {
    FILES.get().is_some()
}

pub fn get(key: &str) -> Option<Arc<Vec<u8>>> {
    FILES.get()?.get(key).cloned()
}

pub fn keys() -> impl Iterator<Item = &'static str> {
    FILES.get().into_iter().flat_map(|m| m.keys().map(String::as_str))
}
