//! Compiled scripts kept by source: a Play session compiles every
//! ModuleScript the server and the client each require, and a place with
//! data modules of tens of megabytes (a large ported place: 150 MB of
//! Luau, one module 47 MB) spent seconds compiling the same text twice per
//! Play and again on every run. Bytecode of sources over MIN_MEMORY is kept
//! for the process; over MIN_DISK (on Android: 4 KB) also in
//! <cache>/bytecode/, keyed by the source and the compiler (settings and
//! its output for a probe). RUSTUDIO_NO_BYTECODE_CACHE=1 turns it off.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

/// (1 KB: a Play compiles most ModuleScripts twice, once a side; below
/// this the hash costs what the compiler does.)
const MIN_MEMORY: usize = 1024;
/// On a phone every launch is a cold process and the compiler is slower
/// (a fighting game's 685 scripts, 7 MB of Luau, compiled again each
/// launch otherwise): nearly everything the memory cache keeps goes to
/// disk too (a few MB, one file a script, in the app's cache directory).
const MIN_DISK: usize = if cfg!(any(target_os = "android", target_os = "ios")) { 4 * 1024 } else { 256 * 1024 };
/// Bytecode held in memory at most (later sources compile as before).
const MEMORY_CAP: usize = if cfg!(any(target_os = "android", target_os = "ios", target_arch = "wasm32")) { 128 * 1024 * 1024 } else { 768 * 1024 * 1024 };

fn memory_cap() -> usize {
    if cfg!(target_os = "ios") && rustudio_core::platform::ios_is_low_ram() {
        32 * 1024 * 1024
    } else {
        MEMORY_CAP
    }
}

/// Luau optimization level: Studio on desktop compiles at `-O1` (no inlining)
/// so Output stack traces and the Script Profiler preserve every frame; mobile
/// builds use `-O2` for higher script throughput on ARM CPUs.
const OPT_LEVEL: u8 = if cfg!(any(target_os = "android", target_os = "ios")) { 2 } else { 1 };

/// Builds a Luau compiler with Studio's options at the given optimization level.
pub fn compiler_with_opt(opt_level: u8) -> mlua::chunk::Compiler {
    mlua::chunk::Compiler::new()
        .set_optimization_level(opt_level)
        .set_debug_level(1)
        .set_vector_ctor("Vector3.new")
        .set_vector_type("Vector3")
        // (Roblox's list. Imports now resolve when a script loads (vendor
        // lvmload.cpp resolveImportSafe), so chains through these, which
        // scripts change, must stay run-time lookups: `_G.Config` set by
        // another script after this one loaded.)
        .set_mutable_globals(["Game", "Workspace", "_G", "game", "plugin", "script", "shared", "workspace"])
}

/// The compiler every script runs through: Studio's options (runtime.rs
/// Runtime::new explains each).
pub fn compiler() -> mlua::chunk::Compiler {
    compiler_with_opt(OPT_LEVEL)
}

/// The compiler while a VM's own library installs. That Luau is the same text
/// in every VM (a Play makes three, and an Actor one each), and compiling it
/// was most of what a VM cost to make: here it compiles once a run.
pub fn library_compiler() -> mlua::chunk::Compiler {
    static MEMO: LazyLock<mlua::chunk::BytecodeMemo> =
        LazyLock::new(|| mlua::chunk::BytecodeMemo::new(rustudio_core::mech::LIBRARY_BYTECODE_LIMIT));
    compiler().set_memo(MEMO.clone())
}

/// True when a compile error is Luau's per-function 200-local register limit.
pub fn is_out_of_local_registers_error(err: &mlua::Error) -> bool {
    matches!(err, mlua::Error::SyntaxError { message, .. } if message.contains("Out of local registers"))
}

/// True when the script's leading hot-comment header explicitly sets
/// `--!optimize 0` or `--!optimize 1` (matching Luau's header hot-comment scan).
pub fn has_explicit_optimize_below_2(source: &str) -> bool {
    let mut rest = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut explicit: Option<i32> = None;
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        let Some(after_dashes) = rest.strip_prefix("--") else {
            break;
        };
        // Skip block comments `--[=[ ... ]=]` in the header if present.
        if let Some(after_bracket) = after_dashes.strip_prefix('[') {
            let eqs = after_bracket.bytes().take_while(|&b| b == b'=').count();
            if after_bracket.as_bytes().get(eqs) == Some(&b'[') {
                let body = &after_bracket[eqs + 1..];
                let mut close = String::with_capacity(eqs + 2);
                close.push(']');
                for _ in 0..eqs {
                    close.push('=');
                }
                close.push(']');
                match body.find(&close) {
                    Some(pos) => {
                        rest = &body[pos + close.len()..];
                        continue;
                    }
                    None => break,
                }
            }
        }
        let line_end = after_dashes.find('\n').unwrap_or(after_dashes.len());
        let line = after_dashes[..line_end].trim_end_matches('\r');
        if let Some(hc) = line.strip_prefix('!') {
            let hc = hc.trim_end_matches([' ', '\t']);
            if let Some(arg) = hc.strip_prefix("optimize ") {
                let s = arg.trim_start_matches([' ', '\t']);
                let (neg, digits) = if let Some(d) = s.strip_prefix('-') {
                    (true, d)
                } else if let Some(d) = s.strip_prefix('+') {
                    (false, d)
                } else {
                    (false, s)
                };
                let n: i32 = digits
                    .bytes()
                    .take_while(|b| b.is_ascii_digit())
                    .fold(0i32, |acc, b| acc.saturating_mul(10).saturating_add(i32::from(b - b'0')));
                let val = if neg { -n } else { n };
                explicit = Some(val.clamp(0, 2));
            }
        }
        rest = &after_dashes[line_end..];
    }
    explicit.is_some_and(|v| v < 2)
}

/// Compiles `source` at the default optimization level (`-O1` on desktop),
/// retrying at `-O2` if compilation hits the 200-local register limit and
/// the script did not explicitly request `--!optimize 0` / `--!optimize 1`.
pub fn compile_source(source: &str) -> mlua::Result<Vec<u8>> {
    match compiler().compile(source) {
        Ok(b) => Ok(b),
        Err(err)
            if OPT_LEVEL < 2
                && is_out_of_local_registers_error(&err)
                && !has_explicit_optimize_below_2(source) =>
        {
            compiler_with_opt(2).compile(source)
        }
        Err(err) => Err(err),
    }
}

/// Retries compiling `source` at `-O2` after an `-O1` `"Out of local registers"`
/// error when no explicit `--!optimize 0/1` header directive is present.
pub fn compile_o2_fallback(source: &str) -> Option<Vec<u8>> {
    if OPT_LEVEL >= 2 || has_explicit_optimize_below_2(source) {
        return None;
    }
    compiler_with_opt(2)
        .compile(source)
        .ok()
        .filter(|b| b.first().is_some_and(|&v| v != 0))
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTUDIO_NO_BYTECODE_CACHE").is_none_or(|v| v == "0"))
}

/// What the bytecode depends on besides the source: the compiler settings
/// and the compiler itself, fingerprinted by its output for a probe chunk
/// (a Luau update that changes code generation or the bytecode version
/// changes it; rebuilding rustudio alone does not).
fn salt() -> &'static [u8] {
    static SALT: OnceLock<Vec<u8>> = OnceLock::new();
    SALT.get_or_init(|| {
        const PROBE: &str = r##"local t = {1, 2.5, "s", true, nil, x = {y = vector.create(1, 2, 3)}, [10] = -0.0}
local function f(a, ...) local s = `{a}:{select("#", ...)}` for i, v in ipairs(t) do s ..= tostring(v) end return s, #t end
local v = Vector3.new(1, 2, 3) local g = game:GetService("Workspace") workspace.Name = script.Name
return f(1, 2, 3), math.floor(v.X // 2) % 3, (if t[1] then 1 else 2) + bit32.band(7, 3), string.format("%d", 4)"##;
        let mut h = blake3::Hasher::new();
        h.update(if OPT_LEVEL == 2 {
            b"rustudio bytecode 3|O2 D1 Vector3.new Vector3 mutable globals _G|"
        } else {
            b"rustudio bytecode 2|O1 D1 Vector3.new Vector3 mutable globals _G|"
        });
        h.update(&compiler().compile(PROBE).unwrap_or_default());
        h.finalize().as_bytes().to_vec()
    })
}

struct Memory {
    map: HashMap<[u8; 32], Arc<Vec<u8>>>,
    bytes: usize,
}

fn memory() -> &'static Mutex<Memory> {
    static M: OnceLock<Mutex<Memory>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(Memory { map: HashMap::new(), bytes: 0 }))
}

fn dir() -> PathBuf {
    rustudio_core::assets::cache_dir().join("bytecode")
}

/// Bytecode for a script's source, compiled once per process (and kept on
/// disk for big sources). None: compile it the usual way (small, a syntax
/// error, or the cache is off).
pub fn get(source: &str) -> Option<Arc<Vec<u8>>> {
    // (A Source holding bytecode already is loaded as such by mlua.)
    if !enabled() || source.len() < MIN_MEMORY || source.as_bytes()[0] < 0x09 {
        return None;
    }
    let mut h = blake3::Hasher::new();
    h.update(salt());
    h.update(source.as_bytes());
    let key: [u8; 32] = *h.finalize().as_bytes();
    if let Some(b) = memory().lock().ok()?.map.get(&key) {
        return Some(b.clone());
    }
    // An exported game leaves no compiled scripts on disk.
    let disk = !cfg!(target_arch = "wasm32") && source.len() >= MIN_DISK && !rustudio_core::embedded::active();
    let file = disk.then(|| {
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        dir().join(format!("{hex}.luauc"))
    });
    let from_disk = file
        .as_ref()
        .and_then(|f| std::fs::read(f).ok())
        .filter(|b| b.first().is_some_and(|v| *v != 0));
    let bytes = match from_disk {
        Some(b) => b,
        None => {
            // A failed compile (or Luau's error bytecode, first byte 0) goes
            // the usual way, for the usual message.
            let b = compile_source(source).ok().filter(|b| b.first().is_some_and(|v| *v != 0))?;
            if let Some(file) = file {
                let _ = std::fs::create_dir_all(dir());
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let tmp = file.with_extension(format!("tmp{}", std::process::id()));
                    if std::fs::write(&tmp, &b).is_ok() {
                        let _ = std::fs::rename(&tmp, &file);
                    }
                }
            }
            b
        }
    };
    let b = Arc::new(bytes);
    if let Ok(mut m) = memory().lock() {
        if m.bytes + b.len() <= memory_cap() {
            m.bytes += b.len();
            m.map.insert(key, b.clone());
        }
    }
    Some(b)
}

/// Drops the in-memory bytecode cache (disk cache entries remain intact).
/// Used under mobile memory pressure / Android suspend.
pub fn clear_memory() {
    if let Ok(mut m) = memory().lock() {
        m.map.clear();
        m.map.shrink_to_fit();
        m.bytes = 0;
    }
}

/// Compiles all cache-eligible scripts in `doc` on a low-priority background
/// thread so pressing Play hits warm bytecode instead of compiling on startup.
pub fn prewarm_doc(doc: &rustudio_core::doc::Document) {
    if cfg!(target_arch = "wasm32") || !enabled() {
        return;
    }
    let mut sources: Vec<String> = Vec::new();
    for inst in doc.dom.descendants() {
        if !matches!(inst.class.as_str(), "Script" | "LocalScript" | "ModuleScript") {
            continue;
        }
        if let Some(rbx_dom_weak::types::Variant::String(src)) = doc.prop(inst.referent(), "Source") {
            if src.len() >= MIN_MEMORY && src.as_bytes()[0] >= 0x09 {
                sources.push(src.clone());
            }
        }
    }
    if sources.is_empty() {
        return;
    }
    static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let my_gen = GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    let _ = std::thread::Builder::new()
        .name("luau-prewarm".into())
        .spawn(move || {
            for src in sources {
                if GEN.load(std::sync::atomic::Ordering::Acquire) != my_gen {
                    break;
                }
                let _ = get(&src);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn o2_compiler_caches_and_clears_memory() {
        let mut src = String::from("local sum = 0\n");
        for i in 0..140 {
            src.push_str(&format!("sum += {i}\n"));
        }
        src.push_str("return sum\n");
        assert!(src.len() >= MIN_MEMORY);
        let b1 = get(&src).expect("should compile and cache");
        let b2 = get(&src).expect("should hit memory cache");
        assert!(Arc::ptr_eq(&b1, &b2));
        clear_memory();
        let b3 = get(&src).expect("should recompile after clear_memory");
        assert_eq!(&*b1, &*b3);
    }

    #[test]
    fn o2_fallback_on_out_of_local_registers_and_respects_explicit_directive() {
        crate::runtime::luau_flags();
        // 1 foldable builtin local (`Vector3.new`) + 200 live locals = 201 at -O1, 200 at -O2.
        // (`script` is in mutable_globals so `#script.Name` stays a runtime read at -O2.)
        let mut body = String::from("local v = Vector3.new(0, 3, 0)\n");
        for i in 1..=200 {
            body.push_str(&format!("local a{i} = #script.Name\n"));
        }
        body.push_str("_G.out = v.Y\n");
        for i in 1..=200 {
            body.push_str(&format!("_G.out += a{i}\n"));
        }
        body.push_str("return _G.out\n");

        // Confirm -O1 alone hits the 200-local limit.
        let o1_err = compiler_with_opt(1)
            .compile(&body)
            .expect_err("201 locals must overflow at -O1");
        assert!(
            is_out_of_local_registers_error(&o1_err),
            "expected Out of local registers at -O1, got: {o1_err}"
        );

        // Without an explicit --!optimize directive, compile_source & cache succeed via -O2 fallback.
        assert!(!has_explicit_optimize_below_2(&body));
        let compiled = compile_source(&body).expect("should retry at -O2 and compile");
        assert_ne!(compiled.first(), Some(&0));
        let cached = get(&body).expect("cache should store -O2 fallback bytecode");
        assert_eq!(&*cached, &compiled);

        // Execute through Runtime::compile_script (both cached and uncached paths).
        let mut doc = rustudio_core::doc::Document::new_place();
        let root = doc.dom.root_ref();
        let rs = doc.find_child(root, "ReplicatedStorage").unwrap();
        let m_auto = doc.dom.insert(
            rs,
            rbx_dom_weak::InstanceBuilder::new("ModuleScript")
                .with_name("AutoFallback")
                .with_property("Source", body.clone()),
        );
        let explicit_o1 = format!("--!optimize 1\n{body}");
        assert!(has_explicit_optimize_below_2(&explicit_o1));
        assert!(compile_source(&explicit_o1).is_err(), "explicit --!optimize 1 must not be overridden");
        let m_o1 = doc.dom.insert(
            rs,
            rbx_dom_weak::InstanceBuilder::new("ModuleScript")
                .with_name("ExplicitO1")
                .with_property("Source", explicit_o1),
        );
        let rt = crate::runtime::Runtime::new().unwrap();
        let mut w = crate::runtime::World::new(doc, crate::runtime::RunMode::Play);
        w.side = crate::runtime::Side::Server;
        rt.enter(w);
        rt.bind_globals().unwrap();
        let _ = (m_auto, m_o1);
        rt.lua
            .load(
                r#"
                    local rs = game:GetService("ReplicatedStorage")
                    local val = require(rs.AutoFallback)
                    assert(val == 2403, "expected 2403, got " .. tostring(val))
                    local ok = pcall(require, rs.ExplicitO1)
                    assert(not ok, "explicit --!optimize 1 module must still fail to compile")
                "#,
            )
            .exec()
            .unwrap();
        let _ = rt.leave();
    }

    #[test]
    fn a_library_compiles_once_and_the_same() {
        let memo = mlua::chunk::BytecodeMemo::new(4096);
        let source = "local n = 0 return function() n += 1 return n end";
        let plain = compiler().compile(source).unwrap();
        for _ in 0..2 {
            assert_eq!(compiler().set_memo(memo.clone()).compile(source).unwrap(), plain);
        }
        assert!(compiler().set_memo(memo.clone()).compile("local =").is_err());
        // One too big for what is left still compiles.
        let long = "a = 1\n".repeat(4096);
        assert_eq!(compiler().set_memo(memo).compile(&long).unwrap(), compiler().compile(&long).unwrap());
    }
}
