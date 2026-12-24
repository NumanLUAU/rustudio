//! `ProceduralModel` engine runtime (`ProceduralBehaviorSchedulerService`).
//!
//! Matches Roblox Studio's C++ `ProceduralModel` execution lifecycle:
//! - Guards against running inside an `Actor` or without a `ModuleScript` `Generator`.
//! - Compiles `Generator.Source` fresh with its own `script` environment (so edits
//!   to `Generator.Source` always take effect without stale `require` caching).
//! - Validates return table `{ OnGenerate: function, Attributes?: { [string]: AttrValue } }`.
//! - Builds `parameters = { Size = Size / Model:GetScale(), Attributes = ..., Pause = fn }`.
//! - Calls `OnGenerate(parameters, targetContainer)` into a fresh `GeneratedFolder` named
//!   `"Generated"`, verifies 0 return values, auto-populates missing default attributes,
//!   and atomically swaps the previous `GeneratedFolder` child.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use glam::Vec3;
use mlua::{Function, Lua, MultiValue, Table, Value};
use rbx_dom_weak::types::{Attributes, Ref, Variant, Vector3 as RbxVec3};
use rbx_dom_weak::{ustr, InstanceBuilder};

use super::util::*;
use crate::ltypes::*;
use crate::runtime::*;

thread_local! {
    /// Last `GenerationError` per `(document_id, ProceduralModel ref)`.
    static GEN_ERRORS: RefCell<HashMap<(u64, Ref), String>> = RefCell::new(HashMap::new());
    /// Active evaluation guard to prevent infinite re-entrancy when `OnGenerate`
    /// mutates attributes or properties on its own `ProceduralModel`.
    static EVALUATING: RefCell<HashSet<(u64, Ref)>> = RefCell::new(HashSet::new());
}

/// Returns the current `GenerationError` string for a `ProceduralModel`.
pub fn generation_error(doc_id: u64, r: Ref) -> String {
    GEN_ERRORS.with(|m| m.borrow().get(&(doc_id, r)).cloned().unwrap_or_default())
}

fn set_error(doc_id: u64, r: Ref, msg: impl Into<String>) {
    let s = msg.into();
    GEN_ERRORS.with(|m| {
        let mut map = m.borrow_mut();
        if s.is_empty() {
            map.remove(&(doc_id, r));
        } else {
            map.insert((doc_id, r), s);
        }
    });
}

/// Clears cached `ProceduralModel` state for a finished document.
pub fn clear_doc(doc_id: u64) {
    GEN_ERRORS.with(|m| m.borrow_mut().retain(|(id, _), _| *id != doc_id));
    EVALUATING.with(|s| s.borrow_mut().retain(|(id, _)| *id != doc_id));
}

struct EvalGuard(u64, Ref);
impl Drop for EvalGuard {
    fn drop(&mut self) {
        EVALUATING.with(|s| {
            s.borrow_mut().remove(&(self.0, self.1));
        });
    }
}

/// Evaluates a `ProceduralModel`'s `Generator` `ModuleScript`, validates its return
/// table, runs `OnGenerate(parameters, targetContainer)`, and atomically swaps its
/// `GeneratedFolder` child. Returns `Ok(true)` on success, `Ok(false)` when skipped
/// or when a recoverable generation error was recorded in `GenerationError`.
pub fn evaluate(lua: &Lua, this: Ref) -> mlua::Result<bool> {
    let (doc_id, inside_dm, model_name, in_actor, gen_ref, raw_size, scale, existing_attrs) = {
        let w = world(lua)?;
        let d = w.d();
        let doc_id = d.id;
        let Some(inst) = d.dom.get_by_ref(this) else {
            return Ok(false);
        };
        if inst.class.as_str() != "ProceduralModel" {
            return Ok(false);
        }
        let model_name = inst.name.clone();
        let inside_dm = d.is_ancestor(d.dom.root_ref(), this);
        let mut cur = inst.parent();
        let mut in_actor = false;
        while let Some(anc) = d.dom.get_by_ref(cur) {
            if anc.class.as_str() == "Actor" {
                in_actor = true;
                break;
            }
            if anc.parent().is_none() || cur == d.dom.root_ref() {
                break;
            }
            cur = anc.parent();
        }
        let gen_ref = match d.prop(this, "Generator") {
            Some(Variant::Ref(r)) if r.is_some() => Some(r),
            _ => None,
        };
        let raw_size = match d.prop(this, "Size") {
            Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
            _ => Vec3::ZERO,
        };
        let scale = rustudio_render::scene::f32_of(d.prop(this, "Scale")).unwrap_or(1.0);
        let existing_attrs = match d.prop(this, "Attributes") {
            Some(Variant::Attributes(a)) => a,
            _ => Attributes::new(),
        };
        (
            doc_id,
            inside_dm,
            model_name,
            in_actor,
            gen_ref,
            raw_size,
            scale,
            existing_attrs,
        )
    };

    if !inside_dm {
        return Ok(false);
    }

    // Prevent re-entrant evaluation loops.
    let entered = EVALUATING.with(|s| s.borrow_mut().insert((doc_id, this)));
    if !entered {
        return Ok(false);
    }
    let _guard = EvalGuard(doc_id, this);

    if in_actor {
        set_error(
            doc_id,
            this,
            format!("ProceduralModel cannot evaluate inside of an Actor ({model_name}) yet."),
        );
        return Ok(false);
    }

    let Some(gen_ref) = gen_ref else {
        set_error(doc_id, this, "");
        return Ok(false);
    };

    let (is_mod, source, chunk_name) = {
        let w = world(lua)?;
        let d = w.d();
        match d.dom.get_by_ref(gen_ref) {
            Some(i) if i.class.as_str() == "ModuleScript" => {
                let src = match d.prop(gen_ref, "Source") {
                    Some(Variant::String(s)) => s,
                    _ => String::new(),
                };
                (true, src, w.full_name(gen_ref).replace('\0', ""))
            }
            _ => (false, String::new(), String::new()),
        }
    };
    if !is_mod {
        set_error(doc_id, this, "");
        return Ok(false);
    }

    // Compile the Generator ModuleScript fresh so source edits always take effect.
    let env = crate::globals_parity::new_env_in(lua, Some(inst_value(lua, gen_ref)?), None)?;
    crate::runtime::domains::script_env(lua, gen_ref, &env)?;
    let chunk_label = format!("={chunk_name}");
    let untrusted = world(lua)?.untrusted_server;
    let loaded = match crate::runtime::text_if(lua.load(&source), untrusted)
        .set_name(chunk_label.clone())
        .set_environment(env.clone())
        .into_function()
    {
        Ok(f) => Ok(f),
        Err(err) if crate::bytecode_cache::is_out_of_local_registers_error(&err) => {
            match crate::bytecode_cache::compile_o2_fallback(&source) {
                Some(b) => lua
                    .load(&b[..])
                    .set_mode(mlua::chunk::ChunkMode::Binary)
                    .set_name(chunk_label)
                    .set_environment(env)
                    .into_function(),
                None => Err(err),
            }
        }
        Err(err) => Err(err),
    };
    let loader_fn = match loaded {
        Ok(f) => f,
        Err(e) => {
            set_error(doc_id, this, format!("Generator compile error: {e}"));
            return Ok(false);
        }
    };

    let mod_ret = match loader_fn.call::<MultiValue>(()) {
        Ok(vals) => vals.into_iter().next().unwrap_or(Value::Nil),
        Err(e) => {
            set_error(doc_id, this, format!("Generator module error: {e}"));
            return Ok(false);
        }
    };

    // Validate module return table.
    let Value::Table(mod_tbl) = mod_ret else {
        set_error(
            doc_id,
            this,
            "Invalid Generator module setup: ProceduralModel implementation should return a table",
        );
        return Ok(false);
    };
    let on_generate = match mod_tbl.get::<Value>("OnGenerate") {
        Ok(Value::Function(f)) => f,
        Ok(Value::Nil) => {
            set_error(
                doc_id,
                this,
                "Invalid Generator module setup: ProceduralModel implementation did not include an OnGenerate function",
            );
            return Ok(false);
        }
        _ => {
            set_error(
                doc_id,
                this,
                "Invalid Generator module setup: ProceduralModel OnGenerate isn't a function",
            );
            return Ok(false);
        }
    };

    let mut default_attrs: Vec<(String, Variant)> = Vec::new();
    match mod_tbl.get::<Value>("Attributes") {
        Ok(Value::Nil) => {}
        Ok(Value::Table(attr_tbl)) => {
            for pair in attr_tbl.pairs::<Value, Value>() {
                let Ok((k, v)) = pair else {
                    set_error(doc_id, this, "Invalid Generator module setup");
                    return Ok(false);
                };
                let Value::String(ks) = k else {
                    set_error(
                        doc_id,
                        this,
                        "Invalid Generator module setup: ProceduralModel Attributes contains a non-string key",
                    );
                    return Ok(false);
                };
                let key_str = ks.to_string_lossy();
                match attribute_value(&v) {
                    Ok(Some(var)) => default_attrs.push((key_str, var)),
                    _ => {
                        set_error(
                            doc_id,
                            this,
                            format!(
                                "Invalid Generator module setup: ProceduralModel Attributes.{key_str} does not contain a valid attribute value."
                            ),
                        );
                        return Ok(false);
                    }
                }
            }
        }
        _ => {
            set_error(
                doc_id,
                this,
                "Invalid Generator module setup: ProceduralModel Attributes isn't a table",
            );
            return Ok(false);
        }
    }

    // Build `parameters` table.
    let params_tbl = lua.create_table()?;
    let attrs_tbl = lua.create_table()?;
    for (k, v) in existing_attrs.iter() {
        let lv = variant_to_lua(lua, v, None)?;
        attrs_tbl.set(k.as_str(), lv)?;
    }
    let mut missing_defaults: Vec<(String, Variant)> = Vec::new();
    for (k, v) in &default_attrs {
        if existing_attrs.get(k.as_str()).is_none() {
            let lv = variant_to_lua(lua, v, None)?;
            attrs_tbl.set(k.as_str(), lv)?;
            missing_defaults.push((k.clone(), v.clone()));
        }
    }
    let eff_scale = if scale.is_finite() && scale > 1e-6 {
        scale
    } else {
        1.0
    };
    let unscaled_size = raw_size * (1.0 / eff_scale);
    let pause_fn = lua.create_function(|_, ()| Ok(()))?;
    params_tbl.set("Attributes", attrs_tbl)?;
    params_tbl.set("Size", vec3(lua, unscaled_size)?)?;
    params_tbl.set("Pause", pause_fn)?;

    // Create fresh unparented `GeneratedFolder` (`Name = "Generated"`) directly in the DOM
    // (GeneratedFolder is NotCreatable via Instance.new in Luau, just like Studio C++).
    let target_ref = {
        let mut w = world(lua)?;
        let r = w.dm().dom.insert(
            Ref::none(),
            InstanceBuilder::new("GeneratedFolder").with_name("Generated"),
        );
        w.structure_changed = true;
        r
    };
    let target_val = inst_value(lua, target_ref)?;

    // Invoke `OnGenerate(parameters, targetContainer)`.
    let call_res = on_generate.call::<MultiValue>((params_tbl, target_val));
    match call_res {
        Err(e) => {
            discard_container(lua, target_ref);
            set_error(doc_id, this, format!("{e}"));
            return Ok(false);
        }
        Ok(rets) if !rets.is_empty() => {
            discard_container(lua, target_ref);
            set_error(
                doc_id,
                this,
                format!(
                    "OnGenerate returned {} values, it must return none.",
                    rets.len()
                ),
            );
            return Ok(false);
        }
        Ok(_) => {}
    }

    // Success: auto-populate missing default attributes onto `this`.
    if !missing_defaults.is_empty() {
        let mut merged = {
            let w = world(lua)?;
            match w.d().prop(this, "Attributes") {
                Some(Variant::Attributes(a)) => a,
                _ => Attributes::new(),
            }
        };
        for (k, v) in missing_defaults {
            if merged.get(k.as_str()).is_none() {
                merged.insert(k, v);
            }
        }
        let _ = store_prop(lua, this, "Attributes", Variant::Attributes(merged));
    }

    // Atomically swap out any previous `GeneratedFolder` children with `target_ref`.
    let old_generated: Vec<Ref> = {
        let w = world(lua)?;
        let d = w.d();
        d.dom
            .get_by_ref(this)
            .map(|i| {
                i.children()
                    .iter()
                    .copied()
                    .filter(|&c| {
                        d.dom
                            .get_by_ref(c)
                            .is_some_and(|ci| ci.class.as_str() == "GeneratedFolder")
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    for old in old_generated {
        if old != target_ref {
            discard_container(lua, old);
        }
    }
    // Reparent `target_ref` under `this`.
    let target_inst = inst_value(lua, target_ref)?;
    let this_inst = inst_value(lua, this)?;
    let set_parent: Function = lua.load("return function(child, parent) child.Parent = parent end").eval()?;
    if let Err(e) = set_parent.call::<()>((target_inst, this_inst)) {
        discard_container(lua, target_ref);
        set_error(doc_id, this, format!("Failed to attach Generated folder: {e}"));
        return Ok(false);
    }

    set_error(doc_id, this, "");
    Ok(true)
}

fn discard_container(lua: &Lua, r: Ref) {
    if let Ok(val) = inst_value(lua, r) {
        if let Ok(destroy) = lua.load("return function(inst) pcall(function() inst:Destroy() end) end").eval::<Function>() {
            let _ = destroy.call::<()>(val);
        }
    }
}

/// Evaluates a `ProceduralModel` from host Rust code inside an active `Runtime`.
pub fn evaluate_in_runtime(rt: &Runtime, r: Ref) -> Result<bool, String> {
    let ok = evaluate(&rt.lua, r).map_err(|e| e.to_string())?;
    rt.dispatch();
    Ok(ok)
}

pub fn call(
    lua: &Lua,
    name: &str,
    this: Ref,
    class: &str,
    _args: &MultiValue,
) -> Option<mlua::Result<MultiValue>> {
    if class != "ProceduralModel" {
        return None;
    }
    Some(match name {
        "ForceGeneration" => evaluate(lua, this).and_then(|ok| one(Value::Boolean(ok))),
        "WaitForGenerationAsync" => (|| {
            let (doc_id, inside, has_gen, has_folder) = {
                let w = world(lua)?;
                let d = w.d();
                let inside = d.is_ancestor(d.dom.root_ref(), this);
                let has_gen = matches!(d.prop(this, "Generator"), Some(Variant::Ref(r)) if r.is_some());
                let has_folder = d
                    .dom
                    .get_by_ref(this)
                    .is_some_and(|i| {
                        i.children().iter().any(|&c| {
                            d.dom
                                .get_by_ref(c)
                                .is_some_and(|ci| ci.class.as_str() == "GeneratedFolder")
                        })
                    });
                (d.id, inside, has_gen, has_folder)
            };
            if !inside {
                return Err(rt_err(
                    "ProceduralModel outside the DataModel will not generate, can't wait for generation.",
                ));
            }
            if has_gen && !has_folder {
                let ok = evaluate(lua, this)?;
                one(Value::Boolean(ok))
            } else {
                one(Value::Boolean(generation_error(doc_id, this).is_empty()))
            }
        })(),
        _ => return None,
    })
}

pub fn prop_get(lua: &Lua, r: Ref, class: &str, key: &str) -> mlua::Result<Option<Value>> {
    if class != "ProceduralModel" {
        return Ok(None);
    }
    match key {
        "GenerationError" => {
            let doc_id = world(lua)?.d().id;
            let err = generation_error(doc_id, r);
            Ok(Some(Value::String(lua.create_string(&err)?)))
        }
        _ => Ok(None),
    }
}

pub fn newindex(lua: &Lua, r: Ref, class: &str, key: &str, value: &Value) -> mlua::Result<bool> {
    if class != "ProceduralModel" {
        return Ok(false);
    }
    match key {
        "Generator" => {
            let gen_ref = match value {
                Value::Nil => Ref::none(),
                v => {
                    let Some(ir) = opt_inst(v) else {
                        return Err(rt_err(format!(
                            "Unable to assign property Generator. Object expected, got {}",
                            v.type_name()
                        )));
                    };
                    ir
                }
            };
            store_prop(lua, r, "Generator", Variant::Ref(gen_ref))?;
            let _ = evaluate(lua, r);
            Ok(true)
        }
        "Size" => {
            let v = ud::<LVector3>(value).map(|v| v.0).ok_or_else(|| {
                rt_err(format!(
                    "Unable to assign property Size. Vector3 expected, got {}",
                    value.type_name()
                ))
            })?;
            store_prop(
                lua,
                r,
                "Size",
                Variant::Vector3(RbxVec3::new(v.x, v.y, v.z)),
            )?;
            let has_gen = {
                let w = world(lua)?;
                matches!(w.d().prop(r, "Generator"), Some(Variant::Ref(g)) if g.is_some())
            };
            if has_gen {
                let _ = evaluate(lua, r);
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub fn write_acts(class: &str, key: &str) -> bool {
    class == "ProceduralModel" && matches!(key, "Generator" | "Size")
}

/// Inserts a `ProceduralModel` + `ProceduralGeneration` `ModuleScript` + `Dependencies`
/// directly into a `Document` (without needing a running VM yet).
pub fn insert_procedural_model_tree(
    doc: &mut rustudio_core::doc::Document,
    parent: Ref,
    name: &str,
    size: Option<Vec3>,
    attributes: Attributes,
    generator_source: &str,
    dependencies: &[(String, String)],
) -> (Ref, Ref) {
    let mut pm = InstanceBuilder::new("ProceduralModel").with_name(name);
    if let Some(sz) = size {
        pm.add_property(ustr("Size"), Variant::Vector3(RbxVec3::new(sz.x, sz.y, sz.z)));
    }
    if !attributes.iter().next().is_none() {
        pm.add_property(ustr("Attributes"), Variant::Attributes(attributes));
    }
    let pm_ref = doc.insert(parent, pm);

    let mut gen_mod = InstanceBuilder::new("ModuleScript").with_name("ProceduralGeneration");
    gen_mod.add_property(ustr("Source"), Variant::String(generator_source.to_string()));
    let gen_ref = doc.insert(pm_ref, gen_mod);

    if !dependencies.is_empty() {
        let deps_folder = doc.insert(gen_ref, InstanceBuilder::new("Folder").with_name("Dependencies"));
        for (mod_name, src) in dependencies {
            let mut dep = InstanceBuilder::new("ModuleScript").with_name(mod_name);
            dep.add_property(ustr("Source"), Variant::String(src.clone()));
            doc.insert(deps_folder, dep);
        }
    }

    doc.set_props(
        "Assign ProceduralModel.Generator",
        vec![(pm_ref, ustr("Generator"), Variant::Ref(gen_ref))],
        None,
    );
    (pm_ref, gen_ref)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustudio_core::doc::Document;

    #[test]
    fn procedural_model_generates_and_regenerates_atomically() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let pm = d.dom.insert(
            ws,
            InstanceBuilder::new("ProceduralModel")
                .with_name("Crate")
                .with_property("Size", Variant::Vector3(RbxVec3::new(6.0, 4.0, 6.0))),
        );
        let gen = d.dom.insert(
            pm,
            InstanceBuilder::new("ModuleScript")
                .with_name("ProceduralGeneration")
                .with_property(
                    "Source",
                    r#"
local M = {}
M.Attributes = { Color = Color3.fromRGB(200, 120, 60), Planks = 4 }
M.OnGenerate = function(params, target)
    local p = Instance.new("Part")
    p.Name = "Body_" .. tostring(params.Attributes.Planks)
    p.Size = params.Size
    p.Color = params.Attributes.Color
    p.Anchored = true
    p.Parent = target
end
return M
"#
                    .to_string(),
                ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.lua
            .load(
                r#"
local pm = workspace:FindFirstChild("Crate")
local gen = pm:FindFirstChild("ProceduralGeneration")
pm.Generator = gen
assert(pm.GenerationError == "", "unexpected error: " .. pm.GenerationError)
local folder = pm:FindFirstChild("Generated")
assert(folder and folder.ClassName == "GeneratedFolder", "missing GeneratedFolder")
local body = folder:FindFirstChild("Body_4")
assert(body and body.Size == Vector3.new(6, 4, 6), "unexpected part size")
assert(pm:GetAttribute("Planks") == 4, "default attribute should auto-populate")

-- Update attribute and regenerate
pm:SetAttribute("Planks", 8)
pm.Size = Vector3.new(10, 5, 10)
assert(pm.GenerationError == "", "regen error: " .. pm.GenerationError)
local folder2 = pm:FindFirstChild("Generated")
assert(folder2:FindFirstChild("Body_8") ~= nil, "should have regenerated with new attribute")
assert(folder2:FindFirstChild("Body_4") == nil, "old generated folder should be replaced")
assert(folder2:FindFirstChild("Body_8").Size == Vector3.new(10, 5, 10))
"#,
            )
            .exec()
            .unwrap();
        let _ = (pm, gen);
        rt.leave();
    }

    #[test]
    fn procedural_model_rejects_bad_return_values_and_actor_ancestors() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let pm = d
            .dom
            .insert(ws, InstanceBuilder::new("ProceduralModel").with_name("Bad"));
        let gen = d.dom.insert(
            pm,
            InstanceBuilder::new("ModuleScript")
                .with_name("Gen")
                .with_property(
                    "Source",
                    "return { OnGenerate = function() return 42 end }".to_string(),
                ),
        );
        let rt = Runtime::new().unwrap();
        rt.enter(World::new(d, RunMode::Run));
        rt.bind_globals().unwrap();
        rt.lua
            .load(
                r#"
local pm = workspace.Bad
pm.Generator = pm.Gen
assert(string.find(pm.GenerationError, "returned 1 values", 1, true) ~= nil, pm.GenerationError)
assert(pm:FindFirstChild("Generated") == nil)

local actor = Instance.new("Actor")
actor.Parent = workspace
pm.Parent = actor
local ok = pm:ForceGeneration()
assert(ok == false)
assert(string.find(pm.GenerationError, "inside of an Actor", 1, true) ~= nil, pm.GenerationError)
"#,
            )
            .exec()
            .unwrap();
        let _ = (pm, gen);
        rt.leave();
    }
}
