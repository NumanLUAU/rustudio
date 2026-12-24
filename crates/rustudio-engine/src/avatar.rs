//! The signed-in person's avatar for Play: rig type, body colours, scales,
//! classic clothing, face, accessories and layered clothing, from the
//! session's own avatar description (avatar.roblox.com/v1/avatar) and asset
//! delivery with the session. Signed out, the default body is used.

use rbx_dom_weak::types::{Content, ContentId, Enum, Ref, Variant};
use rbx_dom_weak::{ustr, InstanceBuilder, WeakDom};
use rustudio_account::avatar::{parse_avatar, AccessoryMeta, AvatarInfo};

use rustudio_core::assets::SharedClient;
use rustudio_core::doc;
use crate::rig::{BodyColors, Scales};

/// What a character should look like.
#[derive(Debug, Clone, Default)]
pub struct AvatarLook {
    pub user_id: u64,
    pub r15: bool,
    pub colors: BodyColors,
    pub scales: Scales,
    /// BodyProportionScale / BodyTypeScale (R15 part proportions).
    pub proportion: f32,
    pub body_type: f32,
    /// Clothing template / graphic content ids.
    pub shirt: Option<String>,
    pub pants: Option<String>,
    pub tshirt: Option<String>,
    pub face: Option<String>,
    /// Source asset ids for HumanoidDescription population (GetHumanoidDescriptionFromUserId).
    pub shirt_id: Option<u64>,
    pub pants_id: Option<u64>,
    pub tshirt_id: Option<u64>,
    pub face_id: Option<u64>,
    pub head_id: Option<u64>,
    pub body_part_ids: Vec<(String, u64)>,
    pub accessory_ids: Vec<(String, u64)>,
    /// Per-accessory refinement metadata (position, rotation, scale, order, puffiness),
    /// parallel to `accessories` / `accessory_ids`.
    pub accessory_meta: Vec<AccessoryMeta>,
    /// Accessory models (.rbxm bytes).
    pub accessories: Vec<Vec<u8>>,
    /// Body part packages (Torso / arms / legs: .rbxm bytes with R6
    /// CharacterMeshes and R15 MeshParts).
    pub body_parts: Vec<Vec<u8>>,
    /// The head package in each form a rig takes, since the rig Play builds
    /// follows the place, not the avatar's own type: the asset itself (R6:
    /// a SpecialMesh) and its `avatar_meshpart_head` form (R15: a Head
    /// MeshPart). Each rig picks the form it can wear.
    pub head: Vec<Vec<u8>>,
    /// Animation packages (Enum.AssetType name such as "IdleAnimation",
    /// asset id, .rbxm bytes): an `R15Anim` folder of StringValues named
    /// like the Animate script's slots (idle, walk, run, jump, fall, climb,
    /// swim, swimidle, mood) holding the Animations.
    pub animations: Vec<(String, u64, Vec<u8>)>,
    /// Equipped emotes: (name, emote asset id, wheel slot 1–8).
    pub emotes: Vec<(String, u64, u32)>,
    /// Equipped avatar spawn effect (`Enum.AssetType.SpawnEffect` = 97):
    /// `(asset_id, .rbxm bytes)`.
    pub spawn_effect: Option<(u64, Vec<u8>)>,
    /// Worn items rustudio can't show yet.
    pub skipped: Vec<String>,
}

/// A content property, under its classic name or the newer `…Content` twin
/// files are migrated to (e.g. ShirtTemplate → ShirtTemplateContent,
/// ShirtGraphic's Graphic → TextureContent).
fn content_of(dom: &WeakDom, class: &str, prop: &str) -> Option<String> {
    let i = dom.descendants().find(|i| i.class == class)?;
    std::iter::once(prop)
        .chain(doc::content_twin(prop))
        .find_map(|name| match i.properties.get(&ustr(name)) {
            Some(Variant::ContentId(c)) => Some(c.as_str().to_string()),
            Some(Variant::Content(c)) => c.as_uri().map(str::to_string),
            Some(Variant::String(s)) => Some(s.clone()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
}

fn decode_model(bytes: &[u8]) -> Result<WeakDom, String> {
    doc::Document::decode(bytes)
}

/// Enum.AssetType name for an id (from the bundled reflection database / API
/// dump). Normalizes Roblox's web API name `"AvatarSpawnEffect"` (id 97) to
/// the engine enum name `"SpawnEffect"`.
pub(crate) fn asset_type_name(info_name: &str, id: u32) -> String {
    if id == 97 || info_name == "AvatarSpawnEffect" || info_name == "SpawnEffect" {
        return "SpawnEffect".to_string();
    }
    if !info_name.is_empty() {
        return info_name.to_string();
    }
    doc::enum_item_name("AssetType", id).unwrap_or_default()
}

/// Body colours from avatar.roblox.com/v1/avatar's `bodyColors`, which
/// gives BrickColor numbers (headColorId …) rather than hex.
fn v1_colors(v: &serde_json::Value) -> Option<[[u8; 3]; 6]> {
    let c = v.get("bodyColors")?;
    let col = |k: &str| -> Option<[u8; 3]> {
        let n = c.get(k)?.as_u64()? as u16;
        let b = rbx_dom_weak::types::BrickColor::from_number(n)?.to_color3uint8();
        Some([b.r, b.g, b.b])
    };
    Some([
        col("headColorId")?,
        col("torsoColorId")?,
        col("leftArmColorId")?,
        col("rightArmColorId")?,
        col("leftLegColorId")?,
        col("rightLegColorId")?,
    ])
}

/// Enum.AssetType names of body part packages.
fn is_body_part(kind: &str) -> bool {
    matches!(kind, "Torso" | "LeftArm" | "RightArm" | "LeftLeg" | "RightLeg")
}

/// Enum.AssetType names of the animation packages an avatar wears (the
/// HumanoidDescription's …Animation properties).
pub fn is_animation_pack(kind: &str) -> bool {
    matches!(
        kind,
        "IdleAnimation"
            | "WalkAnimation"
            | "RunAnimation"
            | "JumpAnimation"
            | "FallAnimation"
            | "ClimbAnimation"
            | "SwimAnimation"
            | "MoodAnimation"
    )
}

/// Fetches and resolves the signed-in person's avatar (runs on a worker
/// thread): the session's own description, avatar.roblox.com/v1/avatar.
pub fn load(client: &SharedClient, log: &mut dyn FnMut(String)) -> Result<AvatarLook, String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (client, log);
        return Err("signed out".to_string());
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
    // As Studio does (sub_Studio): the avatar-fetch description for this
    // place, whose resolvedAvatarType is the rig Roblox resolved. A local
    // file has no place id, so place 0. Falls back to the session's own
    // avatar.roblox.com/v1/avatar.
    let (user_id, json) = {
        let guard = client.lock().map_err(|_| "account busy".to_string())?;
        let c = guard.as_ref().ok_or("signed out")?;
        let id = c.user_id();
        let fetched = c
            .session
            .get(&rustudio_account::avatar::avatar_fetch_url(0, id))
            .ok()
            .filter(|(status, _)| *status == 200)
            .and_then(|(_, text)| serde_json::from_str::<serde_json::Value>(&text).ok())
            .filter(|v| v.get("resolvedAvatarType").is_some());
        match fetched {
            Some(v) => {
                // `avatar-fetch` gives resolvedAvatarType + animationAssetIds + emotes,
                // but often omits per-accessory `meta` adjustments; merge `meta` from
                // fresh `v2/avatar/avatar` so Accessory Adjustment (position/rotation/scale)
                // stays in sync with avatar edits on Roblox.com.
                let mut merged = v;
                if let Ok(v2) = c.fetch_avatar_json_fresh().or_else(|_| c.avatar_json()) {
                    if let Some(v2_assets) = v2.get("assets").and_then(|a| a.as_array()) {
                        let meta_by_id: std::collections::HashMap<u64, serde_json::Value> = v2_assets
                            .iter()
                            .filter_map(|a| Some((a.get("id")?.as_u64()?, a.get("meta")?.clone())))
                            .collect();
                        if let Some(list) = merged.get_mut("assetAndAssetTypeIds").and_then(|a| a.as_array_mut()) {
                            for item in list.iter_mut() {
                                if item.get("meta").is_none() {
                                    if let Some(aid) = item.get("assetId").and_then(|x| x.as_u64()) {
                                        if let Some(m) = meta_by_id.get(&aid) {
                                            item["meta"] = m.clone();
                                        }
                                    }
                                }
                            }
                            // `avatar-fetch` is edge-cached and can lag behind recent avatar
                            // edits on Roblox.com; prefer the fresh authenticated `v2/avatar/avatar`
                            // SpawnEffect (assetTypeId 97) so switching or unequipping shows up right away.
                            list.retain(|item| item.get("assetTypeId").and_then(|x| x.as_u64()) != Some(97));
                            for a in v2_assets {
                                let at = a.get("assetType");
                                let is_spawn_fx = at.and_then(|t| t.get("id")).and_then(|x| x.as_u64()) == Some(97)
                                    || matches!(
                                        at.and_then(|t| t.get("name")).and_then(|x| x.as_str()),
                                        Some("AvatarSpawnEffect" | "SpawnEffect")
                                    );
                                if is_spawn_fx {
                                    if let Some(aid) = a.get("id").and_then(|x| x.as_u64()) {
                                        list.push(serde_json::json!({
                                            "assetId": aid,
                                            "assetTypeId": 97,
                                        }));
                                    }
                                }
                            }
                        }
                    }
                }
                (id, merged)
            }
            None => (
                id,
                c.fetch_avatar_json_fresh()
                    .or_else(|_| c.avatar_json())
                    .map_err(|e| e.to_string())?,
            ),
        }
    };
    let info = info_from_json(user_id, &json);
    log(format!(
        "Avatar of user {user_id}: {} with {} worn items",
        if info.r15 { "R15" } else { "R6" },
        info.assets.len()
    ));
    let mut look = look_from_info(client, user_id, &info, log)?;
    look.emotes = emotes_of(&json);
    if !look.emotes.is_empty() {
        log(format!(
            "Emotes: {}",
            look.emotes.iter().map(|e| e.0.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(look)
    }
}

/// Async avatar loader for `wasm32`: fetches the signed-in user's avatar
/// description (`avatar-fetch` with fallback to `v1/avatar`) and all worn
/// items via the same-origin Roblox proxy.
#[cfg(target_arch = "wasm32")]
pub async fn load_async(client: SharedClient) -> Result<(AvatarLook, Vec<String>), String> {
    let mut logs = Vec::new();
    let (user_id, session, client_copy) = {
        let guard = client.lock().map_err(|_| "account busy".to_string())?;
        let c = guard.as_ref().ok_or("signed out")?;
        let copy = rustudio_account::Client {
            config: c.config.clone(),
            session: c.session.downloader(),
            source: c.source,
        };
        (c.user_id(), c.session.downloader(), copy)
    };
    let fetch_url = rustudio_account::avatar::avatar_fetch_url(0, user_id);
    let fetched = match session.get_text_async(&fetch_url).await {
        Ok((200, text)) => serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .filter(|v| v.get("resolvedAvatarType").is_some()),
        _ => None,
    };
    let json = match fetched {
        Some(mut v) => {
            if let Ok(v2) = client_copy.avatar_json_async().await {
                if let Some(v2_assets) = v2.get("assets").and_then(|a| a.as_array()) {
                    let meta_by_id: std::collections::HashMap<u64, serde_json::Value> = v2_assets
                        .iter()
                        .filter_map(|a| Some((a.get("id")?.as_u64()?, a.get("meta")?.clone())))
                        .collect();
                    if let Some(list) = v.get_mut("assetAndAssetTypeIds").and_then(|a| a.as_array_mut()) {
                        for item in list {
                            if item.get("meta").is_none() {
                                if let Some(aid) = item.get("assetId").and_then(|x| x.as_u64()) {
                                    if let Some(m) = meta_by_id.get(&aid) {
                                        item["meta"] = m.clone();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            v
        }
        None => client_copy
            .avatar_json_async()
            .await
            .map_err(|e| e.to_string())?,
    };
    let info = info_from_json(user_id, &json);
    logs.push(format!(
        "Avatar of user {user_id}: {} with {} worn items",
        if info.r15 { "R15" } else { "R6" },
        info.assets.len()
    ));
    let c = info.colors;
    let mut look = AvatarLook {
        user_id,
        r15: info.r15,
        colors: BodyColors {
            head: c[0],
            torso: c[1],
            left_arm: c[2],
            right_arm: c[3],
            left_leg: c[4],
            right_leg: c[5],
        },
        scales: Scales {
            height: info.height,
            width: info.width,
            depth: info.depth,
            head: info.head,
            body_type: info.body_type,
            proportion: info.proportion,
        },
        proportion: info.proportion,
        body_type: info.body_type,
        shirt: None,
        pants: None,
        tshirt: None,
        face: None,
        shirt_id: None,
        pants_id: None,
        tshirt_id: None,
        face_id: None,
        head_id: None,
        body_part_ids: Vec::new(),
        accessory_ids: Vec::new(),
        accessory_meta: Vec::new(),
        accessories: Vec::new(),
        body_parts: Vec::new(),
        head: Vec::new(),
        animations: Vec::new(),
        emotes: emotes_of(&json),
        spawn_effect: None,
        skipped: Vec::new(),
    };
    let mut wanted_items: Vec<(usize, u64, String, String)> = Vec::new();
    for (idx, a) in info.assets.iter().enumerate() {
        let kind = asset_type_name(&a.type_name, a.type_id);
        let wanted = matches!(
            kind.as_str(),
            "Shirt" | "Pants" | "TShirt" | "Face" | "Hat" | "Head" | "DynamicHead" | "SpawnEffect"
        ) || is_body_part(&kind)
            || kind.ends_with("Accessory")
            || is_animation_pack(&kind);
        if !wanted {
            look.skipped.push(format!("{} ({kind})", a.name));
            continue;
        }
        wanted_items.push((idx, a.id, a.name.clone(), kind));
    }

    // Download all worn avatar items concurrently in parallel instead of
    // sequentially so sign-in avatar loading finishes in ~0.4s instead of ~5s.
    let (tx, rx) = std::sync::mpsc::channel::<(usize, u64, String, String, Result<Vec<u8>, String>, Option<Vec<u8>>)>();
    let expected = wanted_items.len();
    for (idx, id, name, kind) in wanted_items {
        let sess = session.clone();
        let tx = tx.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let bytes = match sess.download_asset_async(id, None).await {
                Ok(b) => Ok(b),
                Err(_) => rustudio_account::api::public_asset_async(id)
                    .await
                    .map_err(|e| e.to_string()),
            };
            let head_mp = if bytes.is_ok() && matches!(kind.as_str(), "Head" | "DynamicHead") {
                meshpart_head_async(&sess, id).await
            } else {
                None
            };
            let _ = tx.send((idx, id, name, kind, bytes, head_mp));
        });
    }
    drop(tx);

    let mut fetched = Vec::with_capacity(expected);
    while fetched.len() < expected {
        while let Ok(item) = rx.try_recv() {
            fetched.push(item);
        }
        if fetched.len() < expected {
            rustudio_core::studio_vfs::sleep_ms(10).await;
        }
    }
    fetched.sort_by_key(|(idx, ..)| *idx);

    let mut prefetch_ids: Vec<String> = Vec::new();
    let collect_dom_assets = |dom: &WeakDom, out: &mut Vec<String>| {
        for inst in dom.descendants() {
            for prop in ["MeshId", "TextureID", "TextureId", "Texture", "TextureContent", "ColorMap"] {
                if let Some(v) = inst.properties.get(&ustr(prop)) {
                    let s = match v {
                        Variant::ContentId(c) => Some(c.as_str()),
                        Variant::Content(c) => c.as_uri(),
                        Variant::String(s) => Some(s.as_str()),
                        _ => None,
                    };
                    if let Some(uri) = s.filter(|s| !s.is_empty()) {
                        out.push(uri.to_string());
                    }
                }
            }
        }
    };

    for (idx, id, name, kind, bytes_res, head_mp) in fetched {
        let bytes = match bytes_res {
            Ok(b) => b,
            Err(e) => {
                logs.push(format!("Avatar item {name} ({kind}) not downloaded: {e}"));
                continue;
            }
        };
        let dom = match decode_model(&bytes) {
            Ok(d) => d,
            Err(e) => {
                logs.push(format!("Avatar item {name} ({kind}) could not be read: {e}"));
                continue;
            }
        };
        match kind.as_str() {
            "Shirt" => {
                look.shirt = content_of(&dom, "Shirt", "ShirtTemplate");
                if let Some(u) = &look.shirt {
                    prefetch_ids.push(u.clone());
                }
                look.shirt_id = Some(id);
            }
            "Pants" => {
                look.pants = content_of(&dom, "Pants", "PantsTemplate");
                if let Some(u) = &look.pants {
                    prefetch_ids.push(u.clone());
                }
                look.pants_id = Some(id);
            }
            "TShirt" => {
                look.tshirt = content_of(&dom, "ShirtGraphic", "Graphic");
                if let Some(u) = &look.tshirt {
                    prefetch_ids.push(u.clone());
                }
                look.tshirt_id = Some(id);
            }
            "Face" => {
                look.face = content_of(&dom, "Decal", "Texture");
                if let Some(u) = &look.face {
                    prefetch_ids.push(u.clone());
                }
                look.face_id = Some(id);
            }
            "Head" | "DynamicHead" => {
                if let Some(mp) = head_mp {
                    if let Ok(mp_dom) = decode_model(&mp) {
                        collect_dom_assets(&mp_dom, &mut prefetch_ids);
                    }
                    look.head.push(mp);
                }
                collect_dom_assets(&dom, &mut prefetch_ids);
                look.head.push(bytes);
                look.head_id = Some(id);
            }
            k if is_body_part(k) => {
                collect_dom_assets(&dom, &mut prefetch_ids);
                look.body_parts.push(bytes);
                look.body_part_ids.push((kind, id));
            }
            k if is_animation_pack(k) => look.animations.push((kind, id, bytes)),
            "SpawnEffect" => {
                if look.spawn_effect.is_none() {
                    collect_dom_assets(&dom, &mut prefetch_ids);
                    look.spawn_effect = Some((id, bytes));
                }
            }
            _ => {
                collect_dom_assets(&dom, &mut prefetch_ids);
                look.accessories.push(bytes);
                look.accessory_ids.push((kind, id));
                look.accessory_meta
                    .push(info.assets.get(idx).map(|a| a.meta.clone()).unwrap_or_default());
            }
        }
    }

    // Also pre-warm the 15 default R15 body MeshParts + avatar textures/meshes in
    // the background so pressing Play shows the dressed character immediately.
    if let Some(rig_bytes) =
        rustudio_core::assets::read_studio_file("content/avatar/characterR15DynamicHeadV2.rbxm")
    {
        if let Ok(rig_dom) = decode_model(&rig_bytes) {
            collect_dom_assets(&rig_dom, &mut prefetch_ids);
        }
    }
    prefetch_ids.sort();
    prefetch_ids.dedup();
    if !prefetch_ids.is_empty() {
        for uri in prefetch_ids {
            wasm_bindgen_futures::spawn_local(async move {
                let _ = rustudio_core::assets::prefetch_content_async(&uri).await;
            });
        }
    }

    if !look.emotes.is_empty() {
        logs.push(format!(
            "Emotes: {}",
            look.emotes.iter().map(|e| e.0.as_str()).collect::<Vec<_>>().join(", ")
        ));
    }
    Ok((look, logs))
}

#[cfg(target_arch = "wasm32")]
async fn meshpart_head_async(
    session: &rustudio_account::Session,
    id: u64,
) -> Option<Vec<u8>> {
    let body = serde_json::json!([{
        "assetId": id,
        "requestId": "0",
        "assetFormat": "avatar_meshpart_head"
    }]);
    let (200, text) = session
        .post_json_async("https://assetdelivery.roblox.com/v1/assets/batch", &body)
        .await
        .ok()?
    else {
        return None;
    };
    let v = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    let loc = v.pointer("/0/location")?.as_str()?;
    let r = rustudio_account::web::web_http::rbx_fetch("GET", loc, None, None, None, None)
        .await
        .ok()?;
    if r.status != 200 || r.bytes.is_empty() {
        return None;
    }
    let mut bytes = r.bytes;
    if bytes.starts_with(&[0x1f, 0x8b]) {
        use std::io::Read;
        let mut out = Vec::new();
        if flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut out).is_ok() {
            bytes = out;
        }
    }
    decode_model(&bytes).ok().map(|_| bytes)
}

/// Equipped emotes from an avatar reply's `emotes`
/// ([{assetId, assetName, position}]).
pub fn emotes_of(json: &serde_json::Value) -> Vec<(String, u64, u32)> {
    json.get("emotes")
        .and_then(|e| e.as_array())
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some((
                e.get("assetName")?.as_str()?.to_string(),
                e.get("assetId")?.as_u64()?,
                e.get("position").and_then(|p| p.as_u64()).unwrap_or(0) as u32,
            ))
        })
        .collect()
}

/// The HumanoidDescription a spawned character's Humanoid carries for its
/// emotes (HumanoidDescription:GetEmotes / GetEquippedEmotes storage,
/// domains/avatar_desc.rs) and equipped spawn effect (`AvatarEffectDescription`).
pub fn emote_description(look: &AvatarLook) -> InstanceBuilder {
    let all = serde_json::Value::Array(
        look.emotes.iter().map(|(n, id, _)| serde_json::json!([n, [id]])).collect(),
    );
    let equipped = serde_json::Value::Array(
        look.emotes.iter().filter(|e| e.2 > 0).map(|(n, _, slot)| serde_json::json!([slot, n])).collect(),
    );
    let mut b = InstanceBuilder::new("HumanoidDescription")
        .with_name("HumanoidDescription")
        .with_property("EmotesDataInternal", Variant::String(all.to_string()))
        .with_property("EquippedEmotesDataInternal", Variant::String(equipped.to_string()));
    if let Some((id, _)) = look.spawn_effect {
        b = b.with_child(
            InstanceBuilder::new("AvatarEffectDescription")
                .with_name("AvatarEffectDescription")
                .with_property("AssetId", Variant::Int64(id as i64))
                .with_property("EffectType", Variant::Enum(Enum::from_u32(1))), // Enum.AvatarEffectType.Spawn
        );
    }
    b
}

/// Attribute Studio sets on every spawn-effect root attached to `HumanoidRootPart`.
pub const SPAWN_EFFECT_ATTR: &str = "RBX_spawnEffect";

/// Studio `isValidSpawnEffectRoot`:
/// - exact `ParticleEmitter` with 0 children, OR
/// - exact `Attachment` with >= 1 child, all of which are exact `ParticleEmitter`s with 0 children.
pub fn is_valid_spawn_effect_root(dom: &WeakDom, r: Ref) -> bool {
    let Some(inst) = dom.get_by_ref(r) else {
        return false;
    };
    if inst.class == "ParticleEmitter" {
        return inst.children().is_empty();
    }
    if inst.class == "Attachment" {
        let children = inst.children();
        if children.is_empty() {
            return false;
        }
        return children.iter().all(|&c| {
            dom.get_by_ref(c)
                .is_some_and(|ci| ci.class == "ParticleEmitter" && ci.children().is_empty())
        });
    }
    false
}

/// Studio `extractValidSpawnEffectInstances`:
/// For each top-level child of the loaded asset root, keeps it if
/// [`is_valid_spawn_effect_root`]; otherwise if it is neither `IsA("ParticleEmitter")`
/// nor `IsA("Attachment")` (e.g. a wrapper `Folder` or `Model`), unwraps one level
/// and keeps each direct child that satisfies [`is_valid_spawn_effect_root`].
pub fn extract_valid_spawn_effect_roots(dom: &WeakDom) -> Vec<Ref> {
    let mut out = Vec::new();
    for &top in dom.root().children() {
        if is_valid_spawn_effect_root(dom, top) {
            out.push(top);
        } else if let Some(inst) = dom.get_by_ref(top) {
            if !doc::is_a(&inst.class, "ParticleEmitter") && !doc::is_a(&inst.class, "Attachment") {
                for &child in inst.children() {
                    if is_valid_spawn_effect_root(dom, child) {
                        out.push(child);
                    }
                }
            }
        }
    }
    out
}

/// Studio `isSpawnEffectInstance`: attribute `RBX_spawnEffect == true`.
pub fn is_spawn_effect_instance(dom: &WeakDom, r: Ref) -> bool {
    let Some(inst) = dom.get_by_ref(r) else {
        return false;
    };
    match inst.properties.get(&ustr("Attributes")) {
        Some(Variant::Attributes(attrs)) => {
            matches!(attrs.get(SPAWN_EFFECT_ATTR), Some(Variant::Bool(true)))
        }
        _ => false,
    }
}

/// Studio `findHumanoidRootPart`: direct `BasePart` child named `HumanoidRootPart`.
fn find_hrp(doc: &doc::Document, model: Ref) -> Option<Ref> {
    let r = child_named(doc, model, "HumanoidRootPart")?;
    doc.class_of(r).filter(|c| doc::is_a(c, "BasePart")).map(|_| r)
}

/// Studio `setEmittersEnabled`:
/// sets `Enabled = enabled` on `root` (if `IsA("ParticleEmitter")`) and all
/// `IsA("ParticleEmitter")` descendants. Returns every modified `ParticleEmitter` ref.
pub fn set_spawn_effect_emitters_enabled(doc: &mut doc::Document, root: Ref, enabled: bool) -> Vec<Ref> {
    let emitters: Vec<Ref> = doc
        .dom
        .descendants_of(root)
        .filter(|i| doc::is_a(&i.class, "ParticleEmitter"))
        .map(|i| i.referent())
        .collect();
    for &em in &emitters {
        if let Some(i) = doc.dom.get_by_ref_mut(em) {
            i.properties.insert(ustr("Enabled"), Variant::Bool(enabled));
        }
        doc.mark_prop(em, ustr("Enabled"));
    }
    emitters
}

/// Studio `clearSpawnEffect`:
/// destroys every direct child of `HumanoidRootPart` tagged `RBX_spawnEffect = true`.
/// Returns `(destroyed_ref, hrp_ref)` for replication/notifications.
pub fn clear_spawn_effects(doc: &mut doc::Document, model: Ref) -> Vec<(Ref, Ref)> {
    let Some(hrp) = find_hrp(doc, model) else {
        return Vec::new();
    };
    let doomed: Vec<Ref> = doc
        .dom
        .get_by_ref(hrp)
        .map(|i| i.children().to_vec())
        .unwrap_or_default()
        .into_iter()
        .filter(|&c| is_spawn_effect_instance(&doc.dom, c))
        .collect();
    let mut removed = Vec::with_capacity(doomed.len());
    for c in doomed {
        doc.dom.destroy(c);
        doc.mark_tree(c);
        removed.push((c, hrp));
    }
    removed
}

/// Studio `applySpawnEffect` / `playAvatarEffectNow`:
/// clears existing `RBX_spawnEffect` children on `HumanoidRootPart`, decodes `bytes`,
/// extracts valid roots, tags each `RBX_spawnEffect = true`, sets all `ParticleEmitter`s
/// to `enabled`, and parents them to `HumanoidRootPart`. Returns attached root refs.
pub fn apply_spawn_effect_bytes(
    doc: &mut doc::Document,
    model: Ref,
    bytes: &[u8],
    enabled: bool,
) -> Vec<Ref> {
    let Some(hrp) = find_hrp(doc, model) else {
        return Vec::new();
    };
    let _ = clear_spawn_effects(doc, model);
    let Ok(mut tmp) = decode_model(bytes) else {
        return Vec::new();
    };
    let valid = extract_valid_spawn_effect_roots(&tmp);
    let mut attached = Vec::with_capacity(valid.len());
    for r in valid {
        tmp.transfer(r, &mut doc.dom, hrp);
        if let Some(inst) = doc.dom.get_by_ref_mut(r) {
            let mut attrs = match inst.properties.get(&ustr("Attributes")) {
                Some(Variant::Attributes(a)) => a.clone(),
                _ => rbx_dom_weak::types::Attributes::new(),
            };
            attrs.insert(SPAWN_EFFECT_ATTR.into(), Variant::Bool(true));
            inst.properties.insert(ustr("Attributes"), Variant::Attributes(attrs));
        }
        set_spawn_effect_emitters_enabled(doc, r, enabled);
        doc.mark_tree(r);
        attached.push(r);
    }
    attached
}

/// Studio `playSpawnEffect` guard:
/// true iff `model` has `Humanoid` -> `HumanoidDescription` -> `AvatarEffectDescription`
/// with `AssetId > 0`.
pub fn has_spawn_effect_description(doc: &doc::Document, model: Ref) -> bool {
    let Some(hum) = doc.dom.get_by_ref(model).and_then(|i| {
        i.children()
            .iter()
            .copied()
            .find(|&c| doc.class_of(c).is_some_and(|k| doc::is_a(&k, "Humanoid")))
    }) else {
        return false;
    };
    let Some(desc) = doc.dom.get_by_ref(hum).and_then(|i| {
        i.children()
            .iter()
            .copied()
            .find(|&c| doc.class_of(c).is_some_and(|k| doc::is_a(&k, "HumanoidDescription")))
    }) else {
        return false;
    };
    doc.dom.get_by_ref(desc).is_some_and(|i| {
        i.children().iter().any(|&c| {
            doc.class_of(c).is_some_and(|k| doc::is_a(&k, "AvatarEffectDescription"))
                && matches!(doc.prop(c, "AssetId"), Some(Variant::Int64(id)) if id > 0)
        })
    })
}

/// All direct children of `model.HumanoidRootPart` tagged `RBX_spawnEffect = true`.
pub fn spawn_effect_instances(doc: &doc::Document, model: Ref) -> Vec<Ref> {
    let Some(hrp) = find_hrp(doc, model) else {
        return Vec::new();
    };
    doc.dom
        .get_by_ref(hrp)
        .map(|i| i.children().to_vec())
        .unwrap_or_default()
        .into_iter()
        .filter(|&c| is_spawn_effect_instance(&doc.dom, c))
        .collect()
}

/// An avatar description from any of the avatar endpoints' JSON (BrickColor
/// ids win over hex colours when both are given, as before).
pub fn info_from_json(user_id: u64, json: &serde_json::Value) -> AvatarInfo {
    let mut info: AvatarInfo = parse_avatar(user_id, json);
    if let Some(c) = v1_colors(json) {
        info.colors = c;
    }
    info
}

/// Downloads a description's worn items into a look (worker thread).
pub fn look_from_info(
    client: &SharedClient,
    user_id: u64,
    info: &AvatarInfo,
    log: &mut dyn FnMut(String),
) -> Result<AvatarLook, String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (client, user_id, info, log);
        return Err("signed out".to_string());
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
    let c = info.colors;
    let mut look = AvatarLook {
        user_id,
        r15: info.r15,
        colors: BodyColors {
            head: c[0],
            torso: c[1],
            left_arm: c[2],
            right_arm: c[3],
            left_leg: c[4],
            right_leg: c[5],
        },
        scales: Scales {
            height: info.height,
            width: info.width,
            depth: info.depth,
            head: info.head,
            body_type: info.body_type,
            proportion: info.proportion,
        },
        proportion: info.proportion,
        body_type: info.body_type,
        shirt: None,
        pants: None,
        tshirt: None,
        face: None,
        shirt_id: None,
        pants_id: None,
        tshirt_id: None,
        face_id: None,
        head_id: None,
        body_part_ids: Vec::new(),
        accessory_ids: Vec::new(),
        accessory_meta: Vec::new(),
        accessories: Vec::new(),
        body_parts: Vec::new(),
        head: Vec::new(),
        animations: Vec::new(),
        emotes: Vec::new(),
        spawn_effect: None,
        skipped: Vec::new(),
    };
    for a in &info.assets {
        let kind = asset_type_name(&a.type_name, a.type_id);
        // Layered clothing (Jacket, Sweater, Shorts, DressSkirt, TShirt /
        // Shirt / Pants accessories, shoes) is an Accessory with a WrapLayer:
        // wrap.rs fits it onto R15 bodies.
        let wanted = matches!(
            kind.as_str(),
            "Shirt" | "Pants" | "TShirt" | "Face" | "Hat" | "Head" | "DynamicHead" | "SpawnEffect"
        ) || is_body_part(&kind)
            || kind.ends_with("Accessory")
            || is_animation_pack(&kind);
        if !wanted {
            look.skipped.push(format!("{} ({kind})", a.name));
            continue;
        }
        let bytes = {
            let mut guard = client.lock().map_err(|_| "account busy".to_string())?;
            // With no session (a game server) only public delivery is asked.
            let got = match guard.as_mut() {
                Some(c) => c.download_asset(a.id, None),
                None => rustudio_account::public_asset(a.id),
            };
            match got {
                Ok(b) => b,
                Err(e) => {
                    log(format!(
                        "Avatar item {} ({kind}) not downloaded: {e}",
                        a.name
                    ));
                    continue;
                }
            }
        };
        let dom = match decode_model(&bytes) {
            Ok(d) => d,
            Err(e) => {
                log(format!(
                    "Avatar item {} ({kind}) could not be read: {e}",
                    a.name
                ));
                continue;
            }
        };
        match kind.as_str() {
            "Shirt" => {
                look.shirt = content_of(&dom, "Shirt", "ShirtTemplate");
                look.shirt_id = Some(a.id);
            }
            "Pants" => {
                look.pants = content_of(&dom, "Pants", "PantsTemplate");
                look.pants_id = Some(a.id);
            }
            "TShirt" => {
                look.tshirt = content_of(&dom, "ShirtGraphic", "Graphic");
                look.tshirt_id = Some(a.id);
            }
            "Face" => {
                look.face = content_of(&dom, "Decal", "Texture");
                look.face_id = Some(a.id);
            }
            "Head" | "DynamicHead" => {
                look.head.extend(meshpart_head(client, a.id));
                look.head.push(bytes);
                look.head_id = Some(a.id);
            }
            k if is_body_part(k) => {
                look.body_parts.push(bytes);
                look.body_part_ids.push((kind.clone(), a.id));
            }
            k if is_animation_pack(k) => look.animations.push((kind.clone(), a.id, bytes)),
            "SpawnEffect" => {
                if look.spawn_effect.is_none() {
                    look.spawn_effect = Some((a.id, bytes));
                }
            }
            _ => {
                look.accessories.push(bytes);
                look.accessory_ids.push((kind.clone(), a.id));
                look.accessory_meta.push(a.meta.clone());
            }
        }
    }
    if !look.skipped.is_empty() {
        log(format!("Not shown yet: {}", look.skipped.join(", ")));
    }
    Ok(look)
    }
}

/// Puts a look's clothing, face and accessories on a character model.
pub fn dress(doc: &mut doc::Document, model: Ref, look: &AvatarLook) {
    let no_face = put_on_body(doc, model, look);
    {
        let add = |doc: &mut doc::Document, class: &str, prop: &str, id: &Option<String>| {
            if let Some(id) = id {
                doc.dom.insert(
                    model,
                    InstanceBuilder::new(class)
                        .with_name(class)
                        .with_property(prop, ContentId::from(id.clone())),
                );
            }
        };
        add(doc, "Shirt", "ShirtTemplate", &look.shirt);
        add(doc, "Pants", "PantsTemplate", &look.pants);
        add(doc, "ShirtGraphic", "Graphic", &look.tshirt);
        let face = look.face.as_ref().filter(|_| !no_face);
        if let (Some(face), Some(head)) = (face, doc.find_named(model, "Head")) {
            // A face the rig already has (Roblox's default) is replaced.
            if let Some(old) = doc.find_named(head, "face") {
                doc.dom.destroy(old);
            }
            doc.dom.insert(
                head,
                InstanceBuilder::new("Decal")
                    .with_name("face")
                    .with_property("Texture", Content::from(face.clone()))
                    .with_property("Face", Enum::from_u32(5)),
            );
        }
        let r15 = child_named(doc, model, "UpperTorso").is_some();
        let head_scale = if r15 {
            proportion_target("Head", look.proportion, look.body_type)
                * glam::Vec3::splat(look.scales.head)
        } else {
            glam::Vec3::ONE
        };
        for (acc_idx, bytes) in look.accessories.iter().enumerate() {
            let meta = look
                .accessory_meta
                .get(acc_idx)
                .cloned()
                .unwrap_or_default();
            let Ok(mut tmp) = decode_model(bytes) else {
                continue;
            };
            let roots: Vec<Ref> = tmp.root().children().to_vec();
            for r in roots {
                let is_acc = tmp
                    .get_by_ref(r)
                    .is_some_and(|i| doc::is_a(&i.class, "Accoutrement"));
                if !is_acc {
                    continue;
                }
                // Handles ride along with the body; they don't collide.
                let parts: Vec<Ref> = tmp
                    .descendants_of(r)
                    .filter(|i| doc::is_a(&i.class, "BasePart"))
                    .map(|i| i.referent())
                    .collect();
                for p in parts {
                    if let Some(i) = tmp.get_by_ref_mut(p) {
                        i.properties.insert(ustr("Anchored"), Variant::Bool(false));
                        i.properties
                            .insert(ustr("CanCollide"), Variant::Bool(false));
                    }
                }
                if meta.order.is_some() || meta.puffiness.is_some() {
                    let layers: Vec<Ref> = tmp
                        .descendants_of(r)
                        .filter(|i| i.class == "WrapLayer")
                        .map(|i| i.referent())
                        .collect();
                    for wl in layers {
                        if let Some(i) = tmp.get_by_ref_mut(wl) {
                            if let Some(o) = meta.order {
                                i.properties.insert(ustr("Order"), Variant::Int32(o as i32));
                            }
                            if let Some(p) = meta.puffiness {
                                i.properties
                                    .insert(ustr("Puffiness"), Variant::Float32(p.clamp(-1.0, 1.0)));
                            }
                        }
                    }
                }
                tmp.transfer(r, &mut doc.dom, model);
                weld_accessory_refined(&mut doc.dom, model, r, head_scale, &meta);
            }
        }
        doc.mark_tree(model);
    }
}

/// Whether the place lets players bring their own animation packs, as Game
/// Settings → Avatar → Animation sets it: AvatarSettings' animation rules
/// (AnimationPacksMode PlayerChoice 0, StandardR15 1, StandardR6 2) and the
/// legacy StarterPlayer.AllowCustomAnimations ("Standard" = false).
pub fn place_allows_animation_packs(doc: &doc::Document) -> bool {
    let root = doc.dom.root_ref();
    if let Some(sp) = doc.find_child(root, "StarterPlayer") {
        if matches!(doc.prop(sp, "AllowCustomAnimations"), Some(Variant::Bool(false))) {
            return false;
        }
    }
    let rules = doc.find_child(root, "AvatarSettings").and_then(|s| {
        doc.dom
            .descendants_of(s)
            .find(|i| i.class == "AvatarAnimationRules")
            .map(|i| i.referent())
    });
    match rules {
        Some(r) => rustudio_render::scene::enum_u32(doc.prop(r, "AnimationPacksMode")).unwrap_or(0) == 0,
        None => true,
    }
}

/// Puts the avatar's animation packages into the character's Animate
/// script, as Roblox's HumanoidDescription apply does: each package
/// StringValue (idle, walk, run, jump, fall, climb, swim, swimidle, mood)
/// replaces the children of the Animate StringValue of the same name with
/// its own Animations (and their Weight values). Slots the Animate script
/// doesn't have are left out, so a place's own Animate keeps its shape.
/// Returns the slots changed.
pub fn put_on_animations(doc: &mut doc::Document, model: Ref, look: &AvatarLook) -> Vec<String> {
    put_on_animation_packs(doc, model, &look.animations)
}

/// [`put_on_animations`] for any list of (AssetType name, id, .rbxm) packages.
pub fn put_on_animation_packs(doc: &mut doc::Document, model: Ref, packs: &[(String, u64, Vec<u8>)]) -> Vec<String> {
    let mut changed = Vec::new();
    let Some(animate) = child_named(doc, model, "Animate") else {
        return changed;
    };
    for (_, _, bytes) in packs {
        let Ok(mut pkg) = decode_model(bytes) else {
            continue;
        };
        let slots: Vec<(Ref, String)> = pkg
            .descendants()
            .filter(|i| i.class == "StringValue")
            .map(|i| (i.referent(), i.name.to_string()))
            .collect();
        for (sv, slot) in slots {
            let Some(dst) = child_named(doc, animate, &slot)
                .filter(|r| doc.dom.get_by_ref(*r).is_some_and(|i| i.class == "StringValue"))
            else {
                continue;
            };
            let anims: Vec<Ref> = pkg
                .get_by_ref(sv)
                .map(|i| i.children().to_vec())
                .unwrap_or_default()
                .into_iter()
                .filter(|c| pkg.get_by_ref(*c).is_some_and(|i| i.class == "Animation"))
                .collect();
            if anims.is_empty() {
                continue;
            }
            let old: Vec<Ref> = doc
                .dom
                .get_by_ref(dst)
                .map(|i| i.children().to_vec())
                .unwrap_or_default();
            for o in old {
                doc.dom.destroy(o);
            }
            for a in anims {
                pkg.transfer(a, &mut doc.dom, dst);
            }
            changed.push(slot);
        }
    }
    if !changed.is_empty() {
        doc.mark_tree(animate);
    }
    changed
}

/// A game's CustomClips: each listed Animate slot holds just these
/// animations (several idles share the slot, the first weighted 9 and the
/// alternates 1, like Animate's own idle). Returns the slots changed.
pub fn put_on_custom_clips(doc: &mut doc::Document, model: Ref, clips: &[(&str, Vec<u64>)]) -> Vec<String> {
    let mut changed = Vec::new();
    let Some(animate) = child_named(doc, model, "Animate") else {
        return changed;
    };
    for (slot, ids) in clips {
        let Some(sv) = child_named(doc, animate, slot) else { continue };
        let old: Vec<Ref> = doc.dom.get_by_ref(sv).map(|i| i.children().to_vec()).unwrap_or_default();
        // Keep the slot's own Animation names (WalkAnim, Animation1 …).
        let names: Vec<String> = old
            .iter()
            .filter_map(|o| doc.dom.get_by_ref(*o).filter(|i| i.class == "Animation").map(|i| i.name.to_string()))
            .collect();
        for o in old {
            doc.dom.destroy(o);
        }
        for (n, id) in ids.iter().enumerate() {
            let name = names.get(n).cloned().unwrap_or_else(|| format!("Animation{}", n + 1));
            let mut b = InstanceBuilder::new("Animation")
                .with_name(name)
                .with_property("AnimationId", ContentId::from(format!("rbxassetid://{id}")));
            if *slot == "idle" {
                b = b.with_child(
                    InstanceBuilder::new("NumberValue")
                        .with_name("Weight")
                        .with_property("Value", if n == 0 { 9.0f64 } else { 1.0f64 }),
                );
            }
            doc.dom.insert(sv, b);
        }
        changed.push(slot.to_string());
    }
    if !changed.is_empty() {
        doc.mark_tree(animate);
    }
    changed
}

/// Welds an accessory to the body as Roblox's Humanoid:AddAccessory does:
/// a Weld "AccessoryWeld" in the Handle (Part0 Handle, Part1 the body part,
/// C0 / C1 the matching attachments' CFrames), the Handle moved into
/// place. Models made by CreateHumanoidModelFromDescription carry these,
/// and display copies of them (Place A's lobby crew) are posed from their
/// joints alone. Legacy hats with no matching attachment go on the Head by
/// AttachmentPoint. A Handle that already has an AccessoryWeld is left be.
/// Infers an R15 character's Head scale factor from Humanoid scale
/// NumberValues (`HeadScale`, `BodyTypeScale`, `BodyProportionScale`),
/// falling back to `Head.Size / Head.OriginalSize`. Returns `Vec3::ONE` on R6.
fn head_scale_from_rig(dom: &WeakDom, model: Ref) -> glam::Vec3 {
    let kids = |r: Ref| -> &[Ref] { dom.get_by_ref(r).map(|i| i.children()).unwrap_or(&[]) };
    let child = |parent: Ref, name: &str| {
        kids(parent)
            .iter()
            .copied()
            .find(|c| dom.get_by_ref(*c).is_some_and(|i| i.name == name))
    };
    if child(model, "UpperTorso").is_none() {
        return glam::Vec3::ONE;
    }
    if let Some(hum) = kids(model)
        .iter()
        .copied()
        .find(|c| dom.get_by_ref(*c).is_some_and(|i| i.class == "Humanoid"))
    {
        let num = |name: &str| -> Option<f32> {
            let r = child(hum, name)?;
            match dom.get_by_ref(r)?.properties.get(&ustr("Value")) {
                Some(Variant::Float64(v)) if v.is_finite() => Some(*v as f32),
                Some(Variant::Float32(v)) if v.is_finite() => Some(*v),
                _ => None,
            }
        };
        let head = num("HeadScale");
        let body_type = num("BodyTypeScale");
        let proportion = num("BodyProportionScale");
        if head.is_some() || body_type.is_some() || proportion.is_some() {
            let target = proportion_target(
                "Head",
                proportion.unwrap_or(0.0),
                body_type.unwrap_or(0.0),
            );
            return target * glam::Vec3::splat(head.unwrap_or(1.0));
        }
    }
    if let Some(head) = child(model, "Head") {
        let v3 = |r: Ref, k: &str| match dom.get_by_ref(r)?.properties.get(&ustr(k)) {
            Some(Variant::Vector3(v)) => Some(glam::Vec3::new(v.x, v.y, v.z)),
            _ => None,
        };
        if let (Some(sz), Some(orig)) = (
            v3(head, "Size"),
            child(head, "OriginalSize").and_then(|o| v3(o, "Value")),
        ) {
            if orig.min_element() > 1e-4 {
                let ratio = sz / orig;
                if ratio.is_finite() && ratio.min_element() > 1e-4 {
                    return ratio;
                }
            }
        }
    }
    glam::Vec3::ONE
}

/// Scales a rigid (non-`WrapLayer`) accessory's Handle size, DataModelMesh
/// (`SpecialMesh` / `BlockMesh` / `CylinderMesh`) Scale & Offset, child
/// `Attachment` positions, and legacy `Accoutrement.AttachmentPoint` position
/// by `factor` (adjusted for the Handle's own `AvatarPartScaleType` if set).
fn scale_rigid_accessory_factor(dom: &mut WeakDom, acc: Ref, handle: Ref, factor: glam::Vec3) {
    let kids: Vec<Ref> = dom
        .get_by_ref(handle)
        .map(|i| i.children().to_vec())
        .unwrap_or_default();
    // Layered clothing (WrapLayer) deforms via cage, not rigid scaling.
    if kids
        .iter()
        .any(|c| dom.get_by_ref(*c).is_some_and(|i| i.class == "WrapLayer"))
    {
        return;
    }
    if !factor.is_finite()
        || factor.min_element() <= 1e-4
        || (factor - glam::Vec3::ONE).abs().max_element() < 1e-4
    {
        return;
    }
    let scale_v3 = |v: rbx_dom_weak::types::Vector3| {
        rbx_dom_weak::types::Vector3::new(v.x * factor.x, v.y * factor.y, v.z * factor.z)
    };
    // 1. Handle.Size (+ preserve OriginalSize if absent).
    let orig_size = dom
        .get_by_ref(handle)
        .and_then(|i| match i.properties.get(&ustr("Size")) {
            Some(Variant::Vector3(v)) => Some(*v),
            _ => None,
        });
    let has_orig_size = kids
        .iter()
        .any(|c| dom.get_by_ref(*c).is_some_and(|i| i.name == "OriginalSize"));
    if let Some(sz) = orig_size {
        if !has_orig_size {
            dom.insert(
                handle,
                InstanceBuilder::new("Vector3Value")
                    .with_name("OriginalSize")
                    .with_property("Value", Variant::Vector3(sz)),
            );
        }
        if let Some(i) = dom.get_by_ref_mut(handle) {
            i.properties
                .insert(ustr("Size"), Variant::Vector3(scale_v3(sz)));
        }
    }
    // 2. Child Attachments (positions) and DataModelMesh (Scale / Offset).
    for c in kids {
        let Some(class) = dom.get_by_ref(c).map(|i| i.class.to_string()) else {
            continue;
        };
        if class == "Attachment" {
            let cf = dom
                .get_by_ref(c)
                .and_then(|i| match i.properties.get(&ustr("CFrame")) {
                    Some(Variant::CFrame(cf)) => Some(*cf),
                    _ => None,
                });
            if let Some(mut cf) = cf {
                let has_orig = dom.get_by_ref(c).is_some_and(|i| {
                    i.children()
                        .iter()
                        .any(|k| dom.get_by_ref(*k).is_some_and(|ki| ki.name == "OriginalPosition"))
                });
                if !has_orig {
                    dom.insert(
                        c,
                        InstanceBuilder::new("Vector3Value")
                            .with_name("OriginalPosition")
                            .with_property("Value", Variant::Vector3(cf.position)),
                    );
                }
                cf.position = scale_v3(cf.position);
                if let Some(i) = dom.get_by_ref_mut(c) {
                    i.properties.insert(ustr("CFrame"), Variant::CFrame(cf));
                }
            }
        } else if doc::is_a(&class, "DataModelMesh") {
            if let Some(i) = dom.get_by_ref_mut(c) {
                let cur_scale = match i.properties.get(&ustr("Scale")) {
                    Some(Variant::Vector3(v)) => *v,
                    _ => rbx_dom_weak::types::Vector3::new(1.0, 1.0, 1.0),
                };
                i.properties
                    .insert(ustr("Scale"), Variant::Vector3(scale_v3(cur_scale)));
                if let Some(Variant::Vector3(off)) = i.properties.get(&ustr("Offset")).cloned() {
                    i.properties
                        .insert(ustr("Offset"), Variant::Vector3(scale_v3(off)));
                }
            }
        }
    }
    // 3. Legacy Accoutrement.AttachmentPoint (position).
    if let Some(i) = dom.get_by_ref_mut(acc) {
        if let Some(Variant::CFrame(mut ap)) = i.properties.get(&ustr("AttachmentPoint")).cloned() {
            ap.position = scale_v3(ap.position);
            i.properties
                .insert(ustr("AttachmentPoint"), Variant::CFrame(ap));
        }
    }
}

/// `MeshPart.InitialSize` is intentionally preserved so `Size / InitialSize`
/// scales the rendered mesh cleanly.
fn scale_rigid_accessory(dom: &mut WeakDom, acc: Ref, handle: Ref, head_factor: glam::Vec3) {
    let kids: Vec<Ref> = dom
        .get_by_ref(handle)
        .map(|i| i.children().to_vec())
        .unwrap_or_default();
    if kids
        .iter()
        .any(|c| dom.get_by_ref(*c).is_some_and(|i| i.class == "WrapLayer"))
    {
        return;
    }
    let scale_type = kids
        .iter()
        .find_map(|c| {
            let i = dom.get_by_ref(*c)?;
            (i.name == "AvatarPartScaleType").then(|| match i.properties.get(&ustr("Value")) {
                Some(Variant::String(v)) => v.clone(),
                _ => String::new(),
            })
        })
        .unwrap_or_default();
    let native = match (part_kind("Head"), scale_type.as_str()) {
        (Some(k), "ProportionsNormal") => glam::Vec3::from(NORMAL[k]),
        (Some(k), "ProportionsSlender") => glam::Vec3::from(SLENDER[k]),
        _ => glam::Vec3::ONE,
    };
    scale_rigid_accessory_factor(dom, acc, handle, head_factor / native);
}

fn refinement_scale(scale: [f32; 3]) -> glam::Vec3 {
    glam::Vec3::new(
        scale[0].clamp(0.1, 4.0),
        scale[1].clamp(0.1, 4.0),
        scale[2].clamp(0.1, 4.0),
    )
}

fn refinement_xform(meta: &AccessoryMeta) -> rustudio_core::math::Xform {
    let pos = glam::Vec3::from(meta.position);
    let rot = glam::Mat3::from_euler(
        glam::EulerRot::YXZ,
        meta.rotation[1].to_radians(),
        meta.rotation[0].to_radians(),
        meta.rotation[2].to_radians(),
    );
    rustudio_core::math::Xform {
        pos: if pos.is_finite() { pos } else { glam::Vec3::ZERO },
        rot: if rot.is_finite() { rot } else { glam::Mat3::IDENTITY },
    }
}

fn is_non_identity_refinement(meta: &AccessoryMeta) -> bool {
    meta.position.iter().any(|v| v.abs() > 1e-4) || meta.rotation.iter().any(|v| v.abs() > 1e-4)
}

pub fn weld_accessory(dom: &mut WeakDom, model: Ref, acc: Ref) {
    let head_scale = head_scale_from_rig(dom, model);
    weld_accessory_refined(dom, model, acc, head_scale, &AccessoryMeta::default());
}

pub fn weld_accessory_refined(
    dom: &mut WeakDom,
    model: Ref,
    acc: Ref,
    head_scale: glam::Vec3,
    meta: &AccessoryMeta,
) {
    use rustudio_core::math::Xform;
    let ident = Xform {
        pos: glam::Vec3::ZERO,
        rot: glam::Mat3::IDENTITY,
    };
    let compose = |a: &Xform, b: &Xform| Xform {
        pos: a.apply(b.pos),
        rot: a.rot * b.rot,
    };
    let kids = |dom: &WeakDom, r: Ref| -> Vec<Ref> {
        dom.get_by_ref(r).map(|i| i.children().to_vec()).unwrap_or_default()
    };
    let named = |dom: &WeakDom, r: Ref, name: &str| {
        kids(dom, r)
            .into_iter()
            .find(|c| dom.get_by_ref(*c).is_some_and(|i| i.name == name))
    };
    let cf = |dom: &WeakDom, r: Ref, k: &str| match dom.get_by_ref(r).and_then(|i| i.properties.get(&ustr(k))) {
        Some(Variant::CFrame(c)) => Xform::from_cframe(c),
        _ => ident,
    };
    let Some(handle) = named(dom, acc, "Handle")
        .filter(|h| dom.get_by_ref(*h).is_some_and(|i| doc::is_a(&i.class, "BasePart")))
    else {
        return;
    };
    if named(dom, handle, "AccessoryWeld").is_some() {
        return;
    }
    let body: Vec<Ref> = kids(dom, model)
        .into_iter()
        .filter(|c| dom.get_by_ref(*c).is_some_and(|i| doc::is_a(&i.class, "BasePart")))
        .collect();
    let att_named = |dom: &WeakDom, part: Ref, name: &str| {
        kids(dom, part).into_iter().find(|c| {
            dom.get_by_ref(*c)
                .is_some_and(|i| i.class == "Attachment" && i.name == name)
        })
    };
    // Identify target body part first so head-attached accessories are scaled
    // by HeadScale and per-accessory adjustment scale BEFORE reading C0 / AttachmentPoint.
    let matched: Option<(Ref, Option<(Ref, Ref)>)> = kids(dom, handle)
        .into_iter()
        .filter(|a| dom.get_by_ref(*a).is_some_and(|i| i.class == "Attachment"))
        .find_map(|a| {
            let name = dom.get_by_ref(a)?.name.clone();
            body.iter()
                .find_map(|p| att_named(dom, *p, &name).map(|b| (*p, Some((a, b)))))
        })
        .or_else(|| {
            let head = body
                .iter()
                .copied()
                .find(|p| doc_name(dom, *p) == Some("Head"))?;
            Some((head, None))
        });
    let Some((part, att_pair)) = matched else {
        return;
    };
    let is_layered = kids(dom, handle)
        .iter()
        .any(|c| dom.get_by_ref(*c).is_some_and(|i| i.class == "WrapLayer"));
    if doc_name(dom, part) == Some("Head") {
        scale_rigid_accessory(dom, acc, handle, head_scale);
    }
    if !is_layered {
        scale_rigid_accessory_factor(dom, acc, handle, refinement_scale(meta.scale));
    }
    let (c0, mut c1) = match att_pair {
        Some((a, b)) => (cf(dom, a, "CFrame"), cf(dom, b, "CFrame")),
        None => {
            let half = match dom.get_by_ref(part).and_then(|i| i.properties.get(&ustr("Size"))) {
                Some(Variant::Vector3(s)) => s.y / 2.0,
                _ => 0.5,
            };
            let c1 = Xform {
                pos: glam::Vec3::Y * half,
                rot: glam::Mat3::IDENTITY,
            };
            (cf(dom, acc, "AttachmentPoint"), c1)
        }
    };
    if !is_layered && is_non_identity_refinement(meta) {
        c1 = compose(&c1, &refinement_xform(meta));
    }
    let part_cf = cf(dom, part, "CFrame");
    let world = compose(&compose(&part_cf, &c1), &c0.inverse());
    if let Some(i) = dom.get_by_ref_mut(handle) {
        i.properties
            .insert(ustr("CFrame"), Variant::CFrame(world.to_cframe()));
    }
    dom.insert(
        handle,
        InstanceBuilder::new("Weld")
            .with_name("AccessoryWeld")
            .with_property("Part0", Variant::Ref(handle))
            .with_property("Part1", Variant::Ref(part))
            .with_property("C0", Variant::CFrame(c0.to_cframe()))
            .with_property("C1", Variant::CFrame(c1.to_cframe())),
    );
}

fn doc_name(dom: &WeakDom, r: Ref) -> Option<&str> {
    dom.get_by_ref(r).map(|i| i.name.as_str())
}

/// Holds an accessory the way Studio's description loader does: a
/// RigidConstraint "AccessoryRigidConstraint" in the Handle from its
/// attachment to the body attachment of the same name, the Handle placed
/// so the two coincide. Without a matching attachment: weld_accessory.
pub fn hold_accessory(dom: &mut WeakDom, model: Ref, acc: Ref) {
    hold_accessory_refined(dom, model, acc, &AccessoryMeta::default());
}

pub fn hold_accessory_refined(dom: &mut WeakDom, model: Ref, acc: Ref, meta: &AccessoryMeta) {
    use rustudio_core::math::Xform;
    let ident = Xform { pos: glam::Vec3::ZERO, rot: glam::Mat3::IDENTITY };
    let compose = |a: &Xform, b: &Xform| Xform {
        pos: a.apply(b.pos),
        rot: a.rot * b.rot,
    };
    let kids = |dom: &WeakDom, r: Ref| -> Vec<Ref> { dom.get_by_ref(r).map(|i| i.children().to_vec()).unwrap_or_default() };
    let cf = |dom: &WeakDom, r: Ref, k: &str| match dom.get_by_ref(r).and_then(|i| i.properties.get(&ustr(k))) {
        Some(Variant::CFrame(c)) => Xform::from_cframe(c),
        _ => ident,
    };
    let Some(handle) = kids(dom, acc).into_iter().find(|c| {
        dom.get_by_ref(*c).is_some_and(|i| i.name == "Handle" && doc::is_a(&i.class, "BasePart"))
    }) else {
        return;
    };
    let body: Vec<Ref> = kids(dom, model)
        .into_iter()
        .filter(|c| dom.get_by_ref(*c).is_some_and(|i| doc::is_a(&i.class, "BasePart")) && *c != handle)
        .collect();
    let found = kids(dom, handle)
        .into_iter()
        .filter(|a| dom.get_by_ref(*a).is_some_and(|i| i.class == "Attachment"))
        .find_map(|a| {
            let name = dom.get_by_ref(a)?.name.clone();
            body.iter().find_map(|p| {
                kids(dom, *p)
                    .into_iter()
                    .find(|b| dom.get_by_ref(*b).is_some_and(|i| i.class == "Attachment" && i.name == name))
                    .map(|b| (*p, a, b))
            })
        });
    let Some((part, a0, a1)) = found else {
        let head_scale = head_scale_from_rig(dom, model);
        weld_accessory_refined(dom, model, acc, head_scale, meta);
        return;
    };
    let is_layered = kids(dom, handle)
        .iter()
        .any(|c| dom.get_by_ref(*c).is_some_and(|i| i.class == "WrapLayer"));
    if !is_layered {
        let head_scale = if dom.get_by_ref(part).is_some_and(|i| i.name == "Head") {
            head_scale_from_rig(dom, model)
        } else {
            glam::Vec3::ONE
        };
        let s = refinement_scale(meta.scale) * head_scale;
        scale_rigid_accessory_factor(dom, acc, handle, s);
    }
    let mut c0 = cf(dom, a0, "CFrame");
    if !is_layered && is_non_identity_refinement(meta) {
        // RigidConstraint solves `world_handle * c0 == world_body * c1`.
        // Shifting the handle's own attachment `c0 -> c0 * offset^-1` yields
        // `world_handle = world_body * c1 * offset * c0^-1` without mutating
        // the shared body attachment `a1`.
        c0 = compose(&c0, &refinement_xform(meta).inverse());
        if let Some(i) = dom.get_by_ref_mut(a0) {
            i.properties.insert(ustr("CFrame"), Variant::CFrame(c0.to_cframe()));
        }
    }
    let (c1, part_cf) = (cf(dom, a1, "CFrame"), cf(dom, part, "CFrame"));
    let at = part_cf.apply(c1.pos);
    let rot = part_cf.rot * c1.rot * c0.rot.transpose();
    let world = Xform { pos: at - rot * c0.pos, rot };
    if let Some(i) = dom.get_by_ref_mut(handle) {
        i.properties.insert(ustr("CFrame"), Variant::CFrame(world.to_cframe()));
    }
    dom.insert(
        handle,
        InstanceBuilder::new("RigidConstraint")
            .with_name("AccessoryRigidConstraint")
            .with_property("Attachment0", Variant::Ref(a0))
            .with_property("Attachment1", Variant::Ref(a1)),
    );
}

/// A direct child by name.
fn child_named(doc: &doc::Document, parent: Ref, name: &str) -> Option<Ref> {
    doc.dom
        .get_by_ref(parent)?
        .children()
        .iter()
        .copied()
        .find(|c| doc.dom.get_by_ref(*c).is_some_and(|i| i.name == name))
}

/// An accessory as Studio's avatar loader gets it: asset delivery's
/// `avatar_meshpart_accessory` form (a hat's Part + SpecialMesh handle comes
/// back as a MeshPart handle, as in Studio's CreateHumanoidModelFromDescription),
/// asked anonymously and cached; None when that form isn't served.
pub fn meshpart_accessory(id: u64) -> Option<Vec<u8>> {
    asset_in_format(id, "avatar_meshpart_accessory")
}

/// An asset in one of asset delivery's `assetFormat`s
/// (`avatar_meshpart_accessory`, `avatar_meshpart_head`), asked anonymously
/// and cached as `assets/{id}_{format}.bin`; None when that form isn't served.
pub fn asset_in_format(id: u64, format: &str) -> Option<Vec<u8>> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (id, format);
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
    use std::io::Read;
    let cache = rustudio_core::assets::cache_dir().join(format!("assets/{id}_{format}.bin"));
    if let Ok(b) = std::fs::read(&cache) {
        if !b.is_empty() {
            return Some(b);
        }
    }
    let agent = rustudio_account::api::agent();
    let body = serde_json::json!([{ "assetId": id, "requestId": "0", "assetFormat": format }]).to_string();
    let mut r = agent
        .post("https://assetdelivery.roblox.com/v1/assets/batch")
        .header("Content-Type", "application/json")
        .send(body.as_str())
        .ok()?;
    let text = r.body_mut().read_to_string().ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let loc = v.pointer("/0/location")?.as_str()?.to_string();
    let mut r = agent.get(&loc).header("Accept-Encoding", "gzip").call().ok()?;
    let mut bytes = Vec::new();
    r.body_mut().with_config().limit(64 << 20).reader().read_to_end(&mut bytes).ok()?;
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut out).ok()?;
        bytes = out;
    }
    decode_model(&bytes).ok()?;
    if let Some(dir) = cache.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&cache, &bytes);
    Some(bytes)
    }
}

/// A head asset's R15 form. Served plainly, a head asset is its legacy R6
/// form (a SpecialMesh, "NoFace" on a dynamic head); R15 characters wear
/// its MeshPart head, which asset delivery hands out for `assetFormat:
/// avatar_meshpart_head` (as Studio's avatar loader asks): a MeshPart
/// "Head" with its mesh, texture, FaceControls and cage. Disk-cached.
fn meshpart_head(client: &SharedClient, id: u64) -> Option<Vec<u8>> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (client, id);
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
    let cache = rustudio_core::assets::cache_dir().join(format!("assets/{id}_avatar_meshpart_head.bin"));
    if let Ok(b) = std::fs::read(&cache) {
        if !b.is_empty() {
            return Some(b);
        }
    }
    if client.lock().ok().is_some_and(|c| c.is_none()) {
        return asset_in_format(id, "avatar_meshpart_head");
    }
    let fetched = (|| {
        let guard = client.lock().ok()?;
        let s = &guard.as_ref()?.session;
        let body = serde_json::json!([{
            "assetId": id, "requestId": "0", "assetFormat": "avatar_meshpart_head"
        }])
        .to_string();
        let (status, text) = s
            .post_csrf(
                "https://assetdelivery.roblox.com/v1/assets/batch",
                "application/json",
                body.as_bytes(),
            )
            .ok()?;
        if status != 200 {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        let loc = v.pointer("/0/location")?.as_str()?.to_string();
        let (status, bytes) = s.fetch_bytes(&loc, false).ok()?;
        (status == 200 && decode_model(&bytes).is_ok()).then_some(bytes)
    })()?;
    if let Some(dir) = cache.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&cache, &fetched);
    Some(fetched)
    }
}

/// A MeshPart head package (the `avatar_meshpart_head` form) onto an R15
/// character's Head: its mesh, texture, size, attachments and cage, and its
/// FaceControls. True when the head paints its own face (a dynamic head,
/// one with FaceControls), so no classic face decal goes on it.
fn put_on_r15_head(
    doc: &mut doc::Document,
    pkg: &mut WeakDom,
    src: Ref,
    head: Ref,
    look: &AvatarLook,
) -> bool {
    let face_controls: Option<Ref> = pkg.get_by_ref(src).and_then(|i| {
        i.children()
            .iter()
            .copied()
            .find(|c| pkg.get_by_ref(*c).is_some_and(|i| i.class == "FaceControls"))
    });
    // The head's own children that give way: the old FaceControls, and a
    // default face decal when the new head has its own face. Cleared before
    // `put_on_r15_part` so a facial Decal carried by the head package survives.
    let old: Vec<Ref> = doc
        .dom
        .get_by_ref(head)
        .map(|h| h.children().to_vec())
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            doc.dom.get_by_ref(*c).is_some_and(|i| {
                i.class == "FaceControls"
                    || (face_controls.is_some() && i.class == "Decal" && i.name == "face")
            })
        })
        .collect();
    for o in old {
        doc.dom.destroy(o);
    }
    put_on_r15_part(doc, pkg, src, head, look);
    if let Some(fc) = face_controls {
        pkg.transfer(fc, &mut doc.dom, head);
    }
    face_controls.is_some()
}

/// Swaps the character's body parts for the avatar's body part packages
/// and head, as Roblox does: R6 gets each package's CharacterMesh (and the
/// head's SpecialMesh); R15 parts take the package MeshPart's mesh, size,
/// attachments and cage, then the joints are re-seated. True when the head
/// carries no face of its own (a dynamic head's "NoFace" tag).
fn put_on_body(doc: &mut doc::Document, model: Ref, look: &AvatarLook) -> bool {
    put_on_body_packages(doc, model, look.body_parts.iter().chain(look.head.iter()).map(Vec::as_slice), look)
}

/// `put_on_body` for any packages (.rbxm bytes: body part packages, a head
/// asset in its plain and `avatar_meshpart_head` forms); `look` gives the R15
/// parts their scales and proportions.
pub fn put_on_body_packages<'a>(doc: &mut doc::Document, model: Ref, packages: impl Iterator<Item = &'a [u8]>, look: &AvatarLook) -> bool {
    let r6 = child_named(doc, model, "Torso").is_some();
    let r15 = child_named(doc, model, "UpperTorso").is_some();
    let mut no_face = false;
    let mut changed_r15 = false;
    for bytes in packages {
        let Ok(mut pkg) = decode_model(bytes) else {
            continue;
        };
        let root = pkg.root_ref();
        let folder = |pkg: &WeakDom, name: &str| {
            pkg.get_by_ref(root)?
                .children()
                .iter()
                .copied()
                .find(|c| pkg.get_by_ref(*c).is_some_and(|i| i.name == name && i.class == "Folder"))
        };
        if r6 {
            // Body parts: the R6 folder's CharacterMeshes, replacing any
            // the character has for the same BodyPart.
            if let Some(f) = folder(&pkg, "R6") {
                let meshes: Vec<Ref> = pkg
                    .get_by_ref(f)
                    .map(|i| i.children().to_vec())
                    .unwrap_or_default();
                for cm in meshes {
                    let Some(part) = pkg
                        .get_by_ref(cm)
                        .filter(|i| i.class == "CharacterMesh")
                        .map(|i| i.properties.get(&ustr("BodyPart")).cloned())
                    else {
                        continue;
                    };
                    let old: Vec<Ref> = doc
                        .dom
                        .get_by_ref(model)
                        .map(|m| m.children().to_vec())
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|c| {
                            doc.dom.get_by_ref(*c).is_some_and(|i| {
                                i.class == "CharacterMesh"
                                    && i.properties.get(&ustr("BodyPart")).cloned() == part
                            })
                        })
                        .collect();
                    for o in old {
                        doc.dom.destroy(o);
                    }
                    pkg.transfer(cm, &mut doc.dom, model);
                }
            }
            // A head: its SpecialMesh replaces the Head's mesh.
            let special = pkg.get_by_ref(root).and_then(|i| {
                i.children()
                    .iter()
                    .copied()
                    .find(|c| pkg.get_by_ref(*c).is_some_and(|i| i.class == "SpecialMesh"))
            });
            if let (Some(sm), Some(head)) = (special, child_named(doc, model, "Head")) {
                let old: Vec<Ref> = doc
                    .dom
                    .get_by_ref(head)
                    .map(|h| h.children().to_vec())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| {
                        doc.dom
                            .get_by_ref(*c)
                            .is_some_and(|i| doc::is_a(&i.class, "DataModelMesh"))
                    })
                    .collect();
                for o in old {
                    doc.dom.destroy(o);
                }
                let tagged_no_face = pkg.get_by_ref(sm).is_some_and(|i| {
                    matches!(i.properties.get(&ustr("Tags")),
                        Some(Variant::Tags(t)) if t.iter().any(|t| t == "NoFace"))
                });
                if tagged_no_face {
                    no_face = true;
                    if let Some(face) = child_named(doc, head, "face") {
                        doc.dom.destroy(face);
                    }
                }
                pkg.transfer(sm, &mut doc.dom, head);
            }
        }
        if r15 {
            // A MeshPart head package: a "Head" MeshPart at the root.
            let mesh_head = pkg.get_by_ref(root).and_then(|i| {
                i.children().iter().copied().find(|c| {
                    pkg.get_by_ref(*c)
                        .is_some_and(|i| i.class == "MeshPart" && i.name == "Head")
                })
            });
            if let (Some(src), Some(head)) = (mesh_head, child_named(doc, model, "Head")) {
                no_face |= put_on_r15_head(doc, &mut pkg, src, head, look);
                changed_r15 = true;
                continue;
            }
            // Studio's order (avatar_apply.luau, measured): artist intent first.
            let Some(f) = ["R15ArtistIntent", "R15Fixed", "R15"]
                .iter()
                .find_map(|n| folder(&pkg, n))
            else {
                continue;
            };
            let parts: Vec<Ref> = pkg
                .get_by_ref(f)
                .map(|i| i.children().to_vec())
                .unwrap_or_default();
            for p in parts {
                let Some(src) = pkg.get_by_ref(p).filter(|i| i.class == "MeshPart") else {
                    continue;
                };
                let Some(dst) = child_named(doc, model, &src.name) else {
                    continue;
                };
                put_on_r15_part(doc, &mut pkg, p, dst, look);
                changed_r15 = true;
            }
        }
    }
    // Parts the packages didn't replace are Classic: the character was
    // built with the body type's proportions already (rig::apply_r15_scales,
    // from look.scales).
    if changed_r15 {
        crate::rig::reseat_r15_joints(&mut doc.dom, model);
    }
    no_face
}

use crate::rig::{part_kind, proportion_target, PROPORTIONS_NORMAL as NORMAL, PROPORTIONS_SLENDER as SLENDER};

/// A package part's size factor: the target proportions over the part's
/// own scale type's, times width / height / depth (head scale for the head).
fn part_factor(name: &str, scale_type: &str, look: &AvatarLook) -> glam::Vec3 {
    let target = proportion_target(name, look.proportion, look.body_type);
    let native = match (part_kind(name), scale_type) {
        (Some(k), "ProportionsNormal") => glam::Vec3::from(NORMAL[k]),
        (Some(k), "ProportionsSlender") => glam::Vec3::from(SLENDER[k]),
        _ => glam::Vec3::ONE,
    };
    let s = &look.scales;
    let hwd = if name == "Head" { glam::Vec3::splat(s.head) } else { glam::Vec3::new(s.width, s.height, s.depth) };
    target / native * hwd
}

/// One R15 package MeshPart onto the character's part of the same name.
fn put_on_r15_part(
    doc: &mut doc::Document,
    pkg: &mut WeakDom,
    src: Ref,
    dst: Ref,
    look: &AvatarLook,
) {
    use glam::Vec3;
    let Some(s) = pkg.get_by_ref(src) else { return };
    let name = s.name.to_string();
    // The package's own scale type: its sizes are native to it.
    let scale_type = s
        .children()
        .iter()
        .find_map(|c| {
            let i = pkg.get_by_ref(*c)?;
            (i.name == "AvatarPartScaleType").then(|| match i.properties.get(&ustr("Value")) {
                Some(Variant::String(v)) => v.clone(),
                _ => String::new(),
            })
        })
        .unwrap_or_default();
    let factor = part_factor(&name, &scale_type, look);
    let scale = |v: rbx_dom_weak::types::Vector3| {
        let v = Vec3::new(v.x, v.y, v.z) * factor;
        rbx_dom_weak::types::Vector3::new(v.x, v.y, v.z)
    };
    let native_size = match s.properties.get(&ustr("Size")) {
        Some(Variant::Vector3(v)) => Some(*v),
        _ => None,
    };
    let props: Vec<(&str, Option<Variant>)> = [
        "MeshId",
        "MeshContent",
        "TextureID",
        "TextureContent",
        "InitialSize",
        "DoubleSided",
        "RenderFidelity",
    ]
    .iter()
    .map(|k| (*k, s.properties.get(&ustr(k)).cloned()))
    .collect();
    let size = match s.properties.get(&ustr("Size")) {
        Some(Variant::Vector3(v)) => Some(scale(*v)),
        _ => None,
    };
    let kids: Vec<Ref> = s.children().to_vec();
    if let Some(d) = doc.dom.get_by_ref_mut(dst) {
        for (k, v) in props {
            match v {
                Some(v) => d.properties.insert(ustr(k), v),
                None => d.properties.remove(&ustr(k)),
            };
        }
        if let Some(size) = size {
            d.properties.insert(ustr("Size"), Variant::Vector3(size));
        }
    }
    // OriginalSize / OriginalPosition keep the unscaled asset values (what
    // the scale values multiply), and the part keeps its scale type.
    if let (Some(native), Some(o)) = (native_size, child_named(doc, dst, "OriginalSize")) {
        if let Some(i) = doc.dom.get_by_ref_mut(o) {
            i.properties.insert(ustr("Value"), Variant::Vector3(native));
        }
    }
    if let Some(old) = child_named(doc, dst, "AvatarPartScaleType") {
        doc.dom.destroy(old);
    }
    if !scale_type.is_empty() {
        doc.dom.insert(
            dst,
            InstanceBuilder::new("StringValue")
                .with_name("AvatarPartScaleType")
                .with_property("Value", Variant::String(scale_type.clone())),
        );
    }
    // The package's part replaces the old one whole, cage and PBR material
    // included: a part whose package has no WrapTarget or SurfaceAppearance
    // keeps neither (Headless Head's avatar_meshpart_head form is a MeshPart
    // with attachments only, and a new head without SurfaceAppearance must not
    // inherit the default head's SurfaceAppearance).
    let old_replaced: Vec<Ref> = doc
        .dom
        .get_by_ref(dst)
        .map(|i| i.children().to_vec())
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            doc.dom
                .get_by_ref(*c)
                .is_some_and(|i| i.class == "WrapTarget" || i.class == "SurfaceAppearance")
        })
        .collect();
    for o in old_replaced {
        doc.dom.destroy(o);
    }
    for k in kids {
        let Some(ki) = pkg.get_by_ref(k) else { continue };
        match ki.class.as_str() {
            // The package's attachment frames (rig joints, accessories).
            "Attachment" => {
                let Some(Variant::CFrame(mut cf)) = ki.properties.get(&ustr("CFrame")).cloned()
                else {
                    continue;
                };
                let native_pos = cf.position;
                cf.position = scale(cf.position);
                let Some(a) = child_named(doc, dst, &ki.name) else {
                    pkg.transfer(k, &mut doc.dom, dst);
                    if let Some(i) = doc.dom.get_by_ref_mut(k) {
                        i.properties.insert(ustr("CFrame"), Variant::CFrame(cf));
                    }
                    continue;
                };
                if let Some(i) = doc.dom.get_by_ref_mut(a) {
                    i.properties.insert(ustr("CFrame"), Variant::CFrame(cf));
                }
                if let Some(o) = child_named(doc, a, "OriginalPosition") {
                    if let Some(i) = doc.dom.get_by_ref_mut(o) {
                        i.properties.insert(ustr("Value"), Variant::Vector3(native_pos));
                    }
                }
            }
            // The cage layered clothing fits to.
            "WrapTarget" => pkg.transfer(k, &mut doc.dom, dst),
            // PBR material maps (e.g. dynamic head facial textures).
            "SurfaceAppearance" => pkg.transfer(k, &mut doc.dom, dst),
            // Facial decals carried by head packages.
            "Decal" => {
                if let Some(old) = child_named(doc, dst, &ki.name)
                    .filter(|c| doc.dom.get_by_ref(*c).is_some_and(|i| i.class == "Decal"))
                {
                    doc.dom.destroy(old);
                }
                pkg.transfer(k, &mut doc.dom, dst);
            }
            // Skinned mesh rig bones (e.g. dynamic head facial rig).
            "Bone" => {
                if let Some(old) = child_named(doc, dst, &ki.name)
                    .filter(|c| doc.dom.get_by_ref(*c).is_some_and(|i| i.class == "Bone"))
                {
                    doc.dom.destroy(old);
                }
                pkg.transfer(k, &mut doc.dom, dst);
                let bone_refs: Vec<Ref> = doc
                    .dom
                    .descendants_of(k)
                    .filter(|i| i.class == "Bone")
                    .map(|i| i.referent())
                    .collect();
                for br in bone_refs {
                    if let Some(bi) = doc.dom.get_by_ref_mut(br) {
                        if let Some(Variant::CFrame(mut cf)) = bi.properties.get(&ustr("CFrame")).cloned() {
                            cf.position = scale(cf.position);
                            bi.properties.insert(ustr("CFrame"), Variant::CFrame(cf));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_clothing_template_from_a_model() {
        let dom = WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(
                InstanceBuilder::new("Shirt")
                    .with_name("Shirt")
                    .with_property(
                        "ShirtTemplate",
                        ContentId::from("http://www.roblox.com/asset/?id=123"),
                    ),
            ),
        );
        let mut bytes = Vec::new();
        rbx_binary::to_writer(&mut bytes, &dom, dom.root().children()).unwrap();
        let back = decode_model(&bytes).unwrap();
        assert_eq!(
            content_of(&back, "Shirt", "ShirtTemplate").as_deref(),
            Some("http://www.roblox.com/asset/?id=123")
        );
    }

    #[test]
    fn animation_pack_replaces_animate_slot() {
        // A package as the catalog serves it: R15Anim/idle/Animation1+2.
        let pkg = WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(
                InstanceBuilder::new("Folder").with_name("R15Anim").with_child(
                    InstanceBuilder::new("StringValue")
                        .with_name("idle")
                        .with_child(
                            InstanceBuilder::new("Animation")
                                .with_name("Animation1")
                                .with_property("AnimationId", ContentId::from("rbxassetid://11"))
                                .with_child(
                                    InstanceBuilder::new("NumberValue")
                                        .with_name("Weight")
                                        .with_property("Value", 9.0f64),
                                ),
                        )
                        .with_child(
                            InstanceBuilder::new("Animation")
                                .with_name("Animation2")
                                .with_property("AnimationId", ContentId::from("rbxassetid://12")),
                        ),
                ),
            ),
        );
        let mut bytes = Vec::new();
        rbx_binary::to_writer(&mut bytes, &pkg, pkg.root().children()).unwrap();
        let mut d = doc::Document::empty();
        let root = d.dom.root_ref();
        let ch = d.dom.insert(root, InstanceBuilder::new("Model").with_name("Player"));
        let animate = d.dom.insert(ch, InstanceBuilder::new("LocalScript").with_name("Animate"));
        let idle = d.dom.insert(animate, InstanceBuilder::new("StringValue").with_name("idle"));
        d.dom.insert(idle, InstanceBuilder::new("Animation").with_name("Animation1"));
        let walk = d.dom.insert(animate, InstanceBuilder::new("StringValue").with_name("walk"));
        d.dom.insert(walk, InstanceBuilder::new("Animation").with_name("WalkAnim"));
        let look = AvatarLook {
            user_id: 1,
            r15: true,
            colors: BodyColors::default(),
            scales: Scales::default(),
            proportion: 0.0,
            body_type: 0.0,
            shirt: None,
            pants: None,
            tshirt: None,
            face: None,
            shirt_id: None,
            pants_id: None,
            tshirt_id: None,
            face_id: None,
            head_id: None,
            body_part_ids: Vec::new(),
            accessory_ids: Vec::new(),
            accessory_meta: Vec::new(),
            accessories: Vec::new(),
            body_parts: Vec::new(),
            head: Vec::new(),
            animations: vec![("IdleAnimation".into(), 5, bytes)],
            emotes: Vec::new(),
            spawn_effect: None,
            skipped: Vec::new(),
        };
        assert_eq!(put_on_animations(&mut d, ch, &look), vec!["idle".to_string()]);
        let names = |r: Ref| -> Vec<String> {
            d.dom.get_by_ref(r).unwrap().children().iter().map(|c| d.dom.get_by_ref(*c).unwrap().name.to_string()).collect()
        };
        assert_eq!(names(idle), vec!["Animation1", "Animation2"]);
        assert_eq!(names(walk), vec!["WalkAnim"]);
        let a1 = d.dom.get_by_ref(idle).unwrap().children()[0];
        assert_eq!(names(a1), vec!["Weight"]);
    }

    /// An R6 avatar wearing Headless Head (15093053680) in a place that
    /// spawns R15: the R15 rig wears the head's MeshPart form, as asset
    /// delivery's `avatar_meshpart_head` form has it (mesh 6686307858, no
    /// texture, FaceControls or WrapTarget), not the default dynamic head.
    #[test]
    fn an_r15_rig_wears_the_meshpart_head_of_an_r6_avatar() {
        let encode = |dom: &WeakDom| {
            let mut b = Vec::new();
            rbx_binary::to_writer(&mut b, dom, dom.root().children()).unwrap();
            b
        };
        let headless = "rbxassetid://6686307858";
        let meshpart_form = WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(
                InstanceBuilder::new("MeshPart")
                    .with_name("Head")
                    .with_property("MeshContent", Content::from(headless.to_string()))
                    .with_property("Size", rbx_dom_weak::types::Vector3::new(1.0, 1.0, 1.0))
                    .with_child(
                        InstanceBuilder::new("Attachment")
                            .with_name("FaceFrontAttachment")
                            .with_property(
                                "CFrame",
                                rbx_dom_weak::types::CFrame::new(
                                    rbx_dom_weak::types::Vector3::new(0.0, 0.0, -0.6),
                                    rbx_dom_weak::types::Matrix3::identity(),
                                ),
                            ),
                    ),
            ),
        );
        let legacy_form = WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(
                InstanceBuilder::new("SpecialMesh")
                    .with_name("Mesh")
                    .with_property("MeshId", ContentId::from("http://www.roblox.com/asset/?id=134079402")),
            ),
        );
        let mut d = doc::Document::empty();
        let root = d.dom.root_ref();
        let ch = d.dom.insert(root, InstanceBuilder::new("Model").with_name("Player"));
        d.dom.insert(ch, InstanceBuilder::new("MeshPart").with_name("UpperTorso"));
        let head = d.dom.insert(
            ch,
            InstanceBuilder::new("MeshPart")
                .with_name("Head")
                .with_property("MeshId", ContentId::from("rbxassetid://123480233606534"))
                .with_property("TextureID", ContentId::from("rbxassetid://111092388570647"))
                .with_child(InstanceBuilder::new("FaceControls").with_name("FaceControls"))
                .with_child(InstanceBuilder::new("WrapTarget").with_name("HeadWrapTarget"))
                .with_child(InstanceBuilder::new("Attachment").with_name("FaceFrontAttachment")),
        );
        let look = AvatarLook {
            user_id: 1,
            r15: false,
            colors: BodyColors::default(),
            scales: Scales::default(),
            proportion: 0.0,
            body_type: 0.0,
            shirt: None,
            pants: None,
            tshirt: None,
            face: None,
            shirt_id: None,
            pants_id: None,
            tshirt_id: None,
            face_id: None,
            head_id: Some(15093053680),
            body_part_ids: Vec::new(),
            accessory_ids: Vec::new(),
            accessory_meta: Vec::new(),
            accessories: Vec::new(),
            body_parts: Vec::new(),
            head: vec![encode(&meshpart_form), encode(&legacy_form)],
            animations: Vec::new(),
            emotes: Vec::new(),
            spawn_effect: None,
            skipped: Vec::new(),
        };
        assert!(!put_on_body(&mut d, ch, &look), "Headless Head brings no face of its own");
        let h = d.dom.get_by_ref(head).unwrap();
        assert!(
            matches!(h.properties.get(&ustr("MeshContent")), Some(Variant::Content(c)) if c.as_uri() == Some(headless))
        );
        assert!(h.properties.get(&ustr("MeshId")).is_none());
        assert!(h.properties.get(&ustr("TextureID")).is_none());
        let kids: Vec<String> = h.children().iter().map(|c| d.dom.get_by_ref(*c).unwrap().class.to_string()).collect();
        assert_eq!(kids, vec!["Attachment"], "no FaceControls, WrapTarget or SpecialMesh left on the head");
    }

    #[test]
    fn dynamic_head_transfers_facial_decal_and_clears_old_surface_appearance() {
        let encode = |dom: &WeakDom| {
            let mut b = Vec::new();
            rbx_binary::to_writer(&mut b, dom, dom.root().children()).unwrap();
            b
        };
        let pkg = WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(
                InstanceBuilder::new("MeshPart")
                    .with_name("Head")
                    .with_property("MeshId", ContentId::from("rbxassetid://9001"))
                    .with_property("Size", rbx_dom_weak::types::Vector3::new(1.0, 1.0, 1.0))
                    .with_child(InstanceBuilder::new("FaceControls").with_name("FaceControls"))
                    .with_child(
                        InstanceBuilder::new("Decal")
                            .with_name("face")
                            .with_property("Texture", ContentId::from("rbxassetid://9002"))
                            .with_property("Face", Enum::from_u32(5)),
                    ),
            ),
        );
        let mut d = doc::Document::empty();
        let root = d.dom.root_ref();
        let ch = d.dom.insert(root, InstanceBuilder::new("Model").with_name("Player"));
        d.dom.insert(ch, InstanceBuilder::new("MeshPart").with_name("UpperTorso"));
        let head = d.dom.insert(
            ch,
            InstanceBuilder::new("MeshPart")
                .with_name("Head")
                .with_child(
                    InstanceBuilder::new("SurfaceAppearance")
                        .with_name("SurfaceAppearance")
                        .with_property("ColorMap", ContentId::from("rbxassetid://1111")),
                )
                .with_child(
                    InstanceBuilder::new("Decal")
                        .with_name("face")
                        .with_property("Texture", ContentId::from("rbxassetid://2222")),
                ),
        );
        let look = AvatarLook {
            r15: true,
            head: vec![encode(&pkg)],
            ..Default::default()
        };
        assert!(put_on_body(&mut d, ch, &look));
        let h = d.dom.get_by_ref(head).unwrap();
        let classes: Vec<String> = h
            .children()
            .iter()
            .map(|c| d.dom.get_by_ref(*c).unwrap().class.to_string())
            .collect();
        assert!(!classes.contains(&"SurfaceAppearance".to_string()), "old SurfaceAppearance must be removed");
        assert!(classes.contains(&"FaceControls".to_string()));
        let decal_ref = h
            .children()
            .iter()
            .copied()
            .find(|c| d.dom.get_by_ref(*c).is_some_and(|i| i.class == "Decal"))
            .expect("package facial Decal must be transferred");
        let decal_tex = doc::content_string(d.prop(decal_ref, "Texture"))
            .or_else(|| doc::content_string(d.prop(decal_ref, "TextureContent")));
        assert_eq!(decal_tex.as_deref(), Some("rbxassetid://9002"));
    }

    #[test]
    fn head_scale_propagates_to_rigid_head_accessories_only() {
        use rbx_dom_weak::types::{CFrame, Matrix3, Vector3};
        use crate::rig::{build_default, BodyColors, RigType, Scales};

        let mut doc = doc::Document::new_place();
        let ws = doc.workspace().unwrap();
        let scales = Scales { head: 1.5, body_type: 0.0, proportion: 0.0, ..Scales::default() };
        let m = doc.dom.insert(
            ws,
            build_default(
                "Bacon",
                RigType::R15,
                &BodyColors::default(),
                &scales,
                InstanceBuilder::new("Humanoid")
                    .with_name("Humanoid")
                    .with_child(
                        InstanceBuilder::new("NumberValue")
                            .with_name("HeadScale")
                            .with_property("Value", 1.5f64),
                    ),
            ),
        );

        let acc = doc.dom.insert(m, InstanceBuilder::new("Accessory").with_name("PalHair"));
        let handle = doc.dom.insert(
            acc,
            InstanceBuilder::new("Part")
                .with_name("Handle")
                .with_property("Size", Vector3::new(1.0, 2.0, 1.0)),
        );
        let mesh = doc.dom.insert(
            handle,
            InstanceBuilder::new("SpecialMesh")
                .with_name("Mesh")
                .with_property("Scale", Vector3::new(1.0, 1.0, 1.0))
                .with_property("Offset", Vector3::new(0.0, 0.2, 0.0)),
        );
        let att = doc.dom.insert(
            handle,
            InstanceBuilder::new("Attachment")
                .with_name("HairAttachment")
                .with_property(
                    "CFrame",
                    CFrame::new(Vector3::new(0.0, 0.4, 0.0), Matrix3::identity()),
                ),
        );

        let layered = doc.dom.insert(m, InstanceBuilder::new("Accessory").with_name("WrapHair"));
        let l_handle = doc.dom.insert(
            layered,
            InstanceBuilder::new("MeshPart")
                .with_name("Handle")
                .with_property("Size", Vector3::new(1.0, 1.0, 1.0)),
        );
        doc.dom.insert(l_handle, InstanceBuilder::new("WrapLayer").with_name("WrapLayer"));
        doc.dom.insert(
            l_handle,
            InstanceBuilder::new("Attachment")
                .with_name("HairAttachment")
                .with_property(
                    "CFrame",
                    CFrame::new(Vector3::new(0.0, 0.4, 0.0), Matrix3::identity()),
                ),
        );

        weld_accessory(&mut doc.dom, m, acc);
        weld_accessory(&mut doc.dom, m, layered);

        let v3 = |r: Ref, k: &str| match doc.dom.get_by_ref(r).unwrap().properties.get(&ustr(k)) {
            Some(Variant::Vector3(v)) => glam::Vec3::new(v.x, v.y, v.z),
            _ => panic!("missing {k}"),
        };
        assert!((v3(handle, "Size") - glam::Vec3::new(1.5, 3.0, 1.5)).length() < 1e-4);
        assert!((v3(mesh, "Scale") - glam::Vec3::splat(1.5)).length() < 1e-4);
        assert!((v3(mesh, "Offset") - glam::Vec3::new(0.0, 0.3, 0.0)).length() < 1e-4);
        let att_pos = match doc.dom.get_by_ref(att).unwrap().properties.get(&ustr("CFrame")) {
            Some(Variant::CFrame(c)) => glam::Vec3::new(c.position.x, c.position.y, c.position.z),
            _ => panic!("missing Attachment CFrame"),
        };
        assert!((att_pos - glam::Vec3::new(0.0, 0.6, 0.0)).length() < 1e-4);
        assert!((v3(l_handle, "Size") - glam::Vec3::ONE).length() < 1e-4);
    }

    #[test]
    fn accessory_meta_position_rotation_scale_applies_to_weld_and_rigid_constraint() {
        use rbx_dom_weak::types::{CFrame, Matrix3, Vector3};
        use crate::rig::{build_default, BodyColors, RigType, Scales};

        let mut doc = doc::Document::new_place();
        let ws = doc.workspace().unwrap();
        let m = doc.dom.insert(
            ws,
            build_default(
                "Bacon",
                RigType::R15,
                &BodyColors::default(),
                &Scales::default(),
                InstanceBuilder::new("Humanoid").with_name("Humanoid"),
            ),
        );

        let head = child_named(&doc, m, "Head").unwrap();
        let body_att = doc
            .dom
            .get_by_ref(head)
            .unwrap()
            .children()
            .iter()
            .copied()
            .find(|c| doc.dom.get_by_ref(*c).is_some_and(|i| i.name == "HatAttachment"))
            .unwrap();
        let body_att_before = match doc.dom.get_by_ref(body_att).unwrap().properties.get(&ustr("CFrame")) {
            Some(Variant::CFrame(c)) => rustudio_core::math::Xform::from_cframe(c),
            _ => panic!("missing HatAttachment"),
        };

        let meta = AccessoryMeta {
            position: [0.2, 0.5, -0.1],
            rotation: [0.0, 90.0, 0.0],
            scale: [1.5, 2.0, 0.5],
            order: None,
            puffiness: None,
        };

        // 1. RigidConstraint path (R15 HumanoidDescription / hold_accessory_refined)
        let acc1 = doc.dom.insert(m, InstanceBuilder::new("Accessory").with_name("HeldHat"));
        let h1 = doc.dom.insert(
            acc1,
            InstanceBuilder::new("Part")
                .with_name("Handle")
                .with_property("Size", Vector3::new(1.0, 1.0, 2.0)),
        );
        let a1 = doc.dom.insert(
            h1,
            InstanceBuilder::new("Attachment")
                .with_name("HatAttachment")
                .with_property("CFrame", CFrame::new(Vector3::new(0.0, -0.5, 0.0), Matrix3::identity())),
        );
        hold_accessory_refined(&mut doc.dom, m, acc1, &meta);

        // 2. Weld path (dress / weld_accessory_refined)
        let acc2 = doc.dom.insert(m, InstanceBuilder::new("Accessory").with_name("WeldedHat"));
        let h2 = doc.dom.insert(
            acc2,
            InstanceBuilder::new("Part")
                .with_name("Handle")
                .with_property("Size", Vector3::new(1.0, 1.0, 2.0)),
        );
        doc.dom.insert(
            h2,
            InstanceBuilder::new("Attachment")
                .with_name("HatAttachment")
                .with_property("CFrame", CFrame::new(Vector3::new(0.0, -0.5, 0.0), Matrix3::identity())),
        );
        weld_accessory_refined(&mut doc.dom, m, acc2, glam::Vec3::ONE, &meta);

        let v3 = |r: Ref, k: &str| match doc.dom.get_by_ref(r).unwrap().properties.get(&ustr(k)) {
            Some(Variant::Vector3(v)) => glam::Vec3::new(v.x, v.y, v.z),
            _ => panic!("missing {k}"),
        };
        let cf = |r: Ref, k: &str| match doc.dom.get_by_ref(r).unwrap().properties.get(&ustr(k)) {
            Some(Variant::CFrame(c)) => rustudio_core::math::Xform::from_cframe(c),
            _ => panic!("missing {k}"),
        };

        // Both paths scale Handle.Size identically by meta.scale.
        assert!((v3(h1, "Size") - glam::Vec3::new(1.5, 2.0, 1.0)).length() < 1e-4);
        assert!((v3(h2, "Size") - glam::Vec3::new(1.5, 2.0, 1.0)).length() < 1e-4);

        // Both paths produce the exact same final Handle world CFrame!
        let w1 = cf(h1, "CFrame");
        let w2 = cf(h2, "CFrame");
        assert!((w1.pos - w2.pos).length() < 1e-4, "pos mismatch: {:?} vs {:?}", w1.pos, w2.pos);
        for col in 0..3 {
            assert!(
                (w1.rot.col(col) - w2.rot.col(col)).length() < 1e-4,
                "rot mismatch col {col}: {:?} vs {:?}",
                w1.rot.col(col),
                w2.rot.col(col)
            );
        }

        // RigidConstraint satisfies `world_handle * c0 == world_head * c1` without mutating HatAttachment on Head.
        let body_att_after = cf(body_att, "CFrame");
        assert!((body_att_after.pos - body_att_before.pos).length() < 1e-5);
        let head_cf = cf(head, "CFrame");
        let a1_cf = cf(a1, "CFrame");
        let lhs = w1.apply(a1_cf.pos);
        let rhs = head_cf.apply(body_att_after.pos);
        assert!((lhs - rhs).length() < 1e-4, "RigidConstraint mismatch: {lhs:?} vs {rhs:?}");
    }

    #[test]
    fn spawn_effect_validation_matches_studio_rules() {
        assert_eq!(asset_type_name("AvatarSpawnEffect", 97), "SpawnEffect");
        assert_eq!(asset_type_name("", 97), "SpawnEffect");
        assert_eq!(asset_type_name("SpawnEffect", 0), "SpawnEffect");

        // Studio 0.750 spawn-effect root validation:
        // - Direct leaf ParticleEmitter: valid
        // - Direct ParticleEmitter with child: invalid
        // - Direct Attachment with leaf ParticleEmitters: valid
        // - Empty Attachment or Attachment with non-ParticleEmitter child: invalid
        // - Folder wrapper unwrapped 1 level (exact Sunring topology: Folder -> 2 Attachments -> 4 ParticleEmitters): valid
        // - Nested Folder -> Folder -> ParticleEmitter: invalid (only unwraps 1 level)
        let dom = WeakDom::new(
            InstanceBuilder::new("DataModel")
                .with_child(InstanceBuilder::new("ParticleEmitter").with_name("DirectLeaf"))
                .with_child(
                    InstanceBuilder::new("ParticleEmitter")
                        .with_name("NonLeafEmitter")
                        .with_child(InstanceBuilder::new("Folder").with_name("BadChild")),
                )
                .with_child(InstanceBuilder::new("Attachment").with_name("EmptyAtt"))
                .with_child(
                    InstanceBuilder::new("Attachment")
                        .with_name("MixedAtt")
                        .with_child(InstanceBuilder::new("ParticleEmitter").with_name("Ok"))
                        .with_child(InstanceBuilder::new("PointLight").with_name("NotEmitter")),
                )
                .with_child(
                    InstanceBuilder::new("Folder")
                        .with_name("Godrays")
                        .with_child(
                            InstanceBuilder::new("Attachment")
                                .with_name("Att1")
                                .with_child(InstanceBuilder::new("ParticleEmitter").with_name("Swirl"))
                                .with_child(InstanceBuilder::new("ParticleEmitter").with_name("Godrays")),
                        )
                        .with_child(
                            InstanceBuilder::new("Attachment")
                                .with_name("Att2")
                                .with_child(InstanceBuilder::new("ParticleEmitter").with_name("Embers")),
                        )
                        .with_child(
                            InstanceBuilder::new("Folder")
                                .with_name("TooDeep")
                                .with_child(InstanceBuilder::new("ParticleEmitter").with_name("Ignored")),
                        ),
                ),
        );
        let names: Vec<String> = extract_valid_spawn_effect_roots(&dom)
            .into_iter()
            .map(|r| dom.get_by_ref(r).unwrap().name.to_string())
            .collect();
        assert_eq!(names, vec!["DirectLeaf", "Att1", "Att2"]);
    }
}
