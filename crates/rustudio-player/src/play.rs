//! Play (F5), Run (F8) and Stop (Shift+F5).
//!
//! Play runs two DataModels like a Roblox test session: the **server** (a
//! deep copy of the edit DataModel, running Scripts and physics) and one
//! **client** (a replicated copy without ServerStorage / ServerScriptService
//! contents, running LocalScripts). Server changes stream to the client
//! every frame; client changes stay local, except the character, which the
//! client owns (its movement is written to both sides). Remotes carry calls
//! across. Run (F8) is the server alone. Stop restores the edit DataModel.
//!
//! While a session runs, the editor shows one side (`showing`); the other
//! waits in `other_doc`. Each tick puts the server in front, works, and puts
//! the chosen side back.

use std::collections::{HashMap, HashSet};

use glam::{Mat3, Vec3};
use mlua::Value;
use rbx_dom_weak::types::{Ref, Variant};
use rbx_dom_weak::{ustr, InstanceBuilder, TreeOrder};

use crate::editor_edits::{apply_doc_edits, take_doc_edits, EditorEdit};
use crate::game::{Game, GameHost};
use rustudio_render::camera::{Camera, CameraMode};
use rustudio_core::doc::{self, Document};
use rustudio_core::log::Level;
use rustudio_engine::gui::{GuiArg, GuiEvent};
use rustudio_engine::ltypes::LEnumItem;
use rustudio_core::math::Xform;
use rustudio_core::mech;
use rustudio_physics::physics::{CharBody, Physics, PhysicsFrame, PhysicsJob, StepResult};
use rustudio_engine::replicate::{self, RepMap};
use rustudio_core::body::State;
use rustudio_engine::runtime::PlayTouch;
use rustudio_engine::rig::{self, Rig, RigType};
use rustudio_engine::runtime::signal_timing::SignalMode;
use rustudio_engine::runtime::domains::world::part as world_part;
use rustudio_engine::runtime::ext::QueryParts;
use rustudio_engine::runtime::{PlayerSignal, RemoteKind, RepOp, RunMode, Runtime, Side, World};
use rustudio_render::scene::f32_of;

#[cfg(not(target_arch = "wasm32"))]
#[path = "play_network.rs"]
pub(crate) mod network;

/// Who an admitted player is, as the server verified it.
#[derive(Clone, Debug)]
pub struct PlayerIdentity {
    pub user_id: i64,
    pub name: String,
    pub display_name: String,
}
#[path = "play_game.rs"]
pub mod game;
#[path = "play_drag.rs"]
mod drag_input;
#[path = "play_humanoid.rs"]
mod hum_glue;
#[path = "play_npc.rs"]
mod npc;
#[path = "play_fixed_sim.rs"]
mod fixed_sim_loop;
#[path = "play_sa_physics.rs"]
mod sa_physics;
#[cfg(test)]
#[path = "play_authority_tests.rs"]
mod authority_tests;
#[cfg(test)]
#[path = "play_server_character_tests.rs"]
mod server_character_tests;
#[cfg(test)]
#[path = "play_stitch_tests.rs"]
mod stitch_tests;
#[cfg(test)]
#[path = "play_rollback_tests.rs"]
mod rollback_tests;
#[cfg(test)]
#[path = "play_multi_client_tests.rs"]
mod multi_client_tests;

/// Resolves simulated `(s2c_lag_s, c2s_lag_s)` one-way latency in seconds.
/// `--rtt MS` / `RUSTUDIO_RTT_MS` takes precedence (symmetric `RTT / 2`);
/// otherwise Studio's `NetworkSettings` (`IncomingReplicationLag` plus
/// `InboundNetworkMinDelayMs` / `OutboundNetworkMinDelayMs`) apply.
fn configured_network_lag() -> (f64, f64) {
    let cli_one_way = rustudio_core::rustudio_settings::one_way_lag_s();
    if cli_one_way > 0.0 {
        return (cli_one_way, cli_one_way);
    }
    let clamp_pos = |v: f64| if v.is_finite() && v > 0.0 { v } else { 0.0 };
    let incoming_lag = clamp_pos(rustudio_engine::runtime::domains::settings_host::num(
        "NetworkSettings",
        "IncomingReplicationLag",
        0.0,
    ));
    let inbound_ms = clamp_pos(rustudio_engine::runtime::domains::settings_host::num(
        "NetworkSettings",
        "InboundNetworkMinDelayMs",
        0.0,
    ));
    let outbound_ms = clamp_pos(rustudio_engine::runtime::domains::settings_host::num(
        "NetworkSettings",
        "OutboundNetworkMinDelayMs",
        0.0,
    ));
    (incoming_lag + inbound_ms / 1000.0, outbound_ms / 1000.0)
}

/// The player's character (refs are server-side).
pub struct Character {
    pub model: Ref,
    /// How many instances the character model held when the rig's attached
    /// parts were last worked out (play_humanoid.rs `ensure_hum_body`; MAX:
    /// not yet).
    pub accessories_seen: usize,
    /// Server Humanoid.FloorMaterial as last written (Enum.Material value).
    pub floor_material: u32,
    /// Owning client Humanoid.FloorMaterial as last written (Enum.Material value).
    pub client_floor_material: u32,
    pub humanoid: Ref,
    pub rig: Rig,
    /// `rig::joints_key` when `rig` was read: a new key reads it again
    /// (play_humanoid.rs `ensure_hum_body`).
    pub rig_key: u64,
    pub rig_type: RigType,
    pub body: CharBody,
    /// HumanoidRootPart centre above the capsule centre.
    root_lift: f32,
    pub yaw: f32,
    /// Velocity last frame (studs/s): what AssemblyLinearVelocity reports.
    pub velocity: Vec3,
    pub dead: bool,
    touching: HashSet<Ref>,
    touch_pairs: rustc_hash::FxHashSet<(Ref, Ref)>,
    /// What it touched when the seats last looked (a Seat sits whoever
    /// starts touching it, not whoever stands on it).
    seat_seen: HashSet<Ref>,
    pub state: State,
    /// Monotonic counter incremented whenever `state` transitions, echoed back
    /// by parallel/networked guests so stale pre-jump velocity writes are fenced.
    pub state_sim_gen: u64,
    /// A jump was asked for this step (Humanoid.Jump set by the controls).
    pub jump_request: bool,
    landed_for: f32,
    last_speed: f32,
    /// Where the controller last put the HumanoidRootPart (a script moving
    /// it elsewhere teleports the character).
    last_root: Option<Xform>,
    /// The server copy's HumanoidRootPart.Anchored last frame, and whether
    /// the server anchored it this frame (`root_anchored`).
    server_anchored: bool,
    server_anchor_fresh: bool,
    /// Its parts (server refs) the owning client has joined into an anchored
    /// assembly of its own (`pose_client_rejoined`): the body's pose is not
    /// written to their client copies.
    client_rejoined: HashSet<Ref>,
    /// The Seat / VehicleSeat it sits in (server ref).
    pub seat: Option<Ref>,
    /// The client copy's Humanoid.Sit last frame (the client owns its
    /// character: a LocalScript setting Sit = false gets up).
    client_sit: bool,
    /// What Studio's Humanoid controller knows of the body (round 22).
    pub shape: rustudio_physics::physics::HumShape,
    /// The last frame was a floating mode (swim, climb, mover, seat).
    hum_mode_left: bool,
    /// A wall the body was pushed into last frame (its outward normal):
    /// AutoRotate turns the body flush against it, as Studio's does.
    wall: Option<Vec3>,
    /// The root's forward tilt (radians, negative = looking down): a
    /// swimming Humanoid lies flat (Studio's root looks down while it swims).
    pitch: f32,
    /// Seconds before it may sit again after leaving a seat.
    seat_cooldown: f32,
    /// FallingDown / GettingUp / Ragdoll / Physics asked for by ChangeState.
    forced: Option<State>,
    /// Time in the forced state.
    forced_for: f32,
    /// Climbing / Swimming speed last reported (their events fire on change).
    last_move_speed: f32,
    /// The ladder sensor's last result (hit normal) and the updates left
    /// before FindLadder runs again (see `ladder_interval`).
    ladder: Option<Vec3>,
    ladder_wait: u8,
    /// Studio's Humanoid controller state (the dynamic body, play_humanoid.rs).
    dynamic: hum_glue::HumDyn,
    /// Parts welded onto the body after it spawned (play_npc.rs `npc_journal`):
    /// taken out of the loose simulation while they hang from it.
    pub(crate) carried: HashSet<Ref>,
}

/// FindLadder's period in a state, state dispatch : Running (and Landed,
/// Jumping) Studio → 2, Climbing and Freefall Studio → 0.
pub fn ladder_interval(state: State) -> u8 {
    if matches!(state, State::Climbing | State::Freefall) { 0 } else { 2 }
}

// The host's filtered client deliberately has no running LocalScripts.
// Preserve explicit signals there instead of inferring them from tree edits
// (stream-out and respawn can both remove a character from Workspace).
fn player_signal(rt: &Runtime, owner: Ref, signal: PlayerSignal, arg: Ref) {
    if let Some(mut w) = rt.world_mut() {
        if let Some(peer) = w.play_peer.as_mut() {
            peer.lifecycle.push((owner, signal, arg));
        }
    }
    rt.fire(owner, signal.name(), vec![rt.inst(arg)]);
}

/// `parent`'s first child named `name`.
fn named_child(doc: &Document, parent: Ref, name: &str) -> Option<Ref> {
    doc.dom.get_by_ref(parent)?.children().iter().copied().find(|&c| doc.dom.get_by_ref(c).is_some_and(|i| i.name == name))
}

/// How far a model's HumanoidRootPart is above the lowest point of its
/// parts' boxes, as the model stands.
fn model_root_above_lowest(doc: &Document, model: Ref) -> Option<f32> {
    let root = doc.find_named(model, "HumanoidRootPart")?;
    let root_y = match doc.prop(root, "CFrame") {
        Some(Variant::CFrame(c)) => c.position.y,
        _ => return None,
    };
    let mut lowest = f32::INFINITY;
    for i in doc.dom.descendants_of(model) {
        if !doc::is_a(&i.class, "BasePart") {
            continue;
        }
        let (Some(Variant::CFrame(c)), Some(Variant::Vector3(size))) = (doc.prop(i.referent(), "CFrame"), doc.prop(i.referent(), "Size")) else {
            continue;
        };
        let m = c.orientation;
        let half = (m.y.x.abs() * size.x + m.y.y.abs() * size.y + m.y.z.abs() * size.z) * 0.5;
        lowest = lowest.min(c.position.y - half);
    }
    lowest.is_finite().then(|| root_y - lowest)
}

/// The capsule height whose root (`y + root_lift`, as the pose adds it)
/// lands on `root_y` exactly in float32.
fn body_y_for_root(root_y: f32, root_lift: f32) -> f32 {
    let step = |y: f32, up: bool| {
        let b = y.to_bits();
        f32::from_bits(if (y >= 0.0) == up { b + 1 } else { b - 1 })
    };
    let mut y = root_y - root_lift;
    for _ in 0..8 {
        let r = y + root_lift;
        if r == root_y {
            break;
        }
        y = step(y, r < root_y);
    }
    y
}

/// A change of seat this frame: Humanoid.Seated(active, seat).
#[derive(Clone)]
struct SeatChange {
    active: bool,
    seat: Option<Ref>,
}

/// Which input decided the Play character's rig.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RigSource {
    /// The R15 / R6 picker in the test bar (an explicit choice wins).
    Picker,
    /// StarterPlayer.GameSettingsAvatar.
    Place,
    /// The signed-in person's avatar (playerAvatarType).
    Avatar,
    /// Nothing chose: rustudio's default.
    Default,
}

impl RigSource {
    pub fn label(self) -> &'static str {
        match self {
            RigSource::Picker => "picker",
            RigSource::Place => "place setting",
            RigSource::Avatar => "avatar",
            RigSource::Default => "default",
        }
    }
}

/// One side's runtime and (while not entered) its World.
pub struct SideState {
    pub runtime: Runtime,
    pub(crate) world: Option<World>,
}

impl SideState {
    /// `f` on this side's World, entered or not.
    fn with_world<R>(&self, f: impl FnOnce(&World) -> R) -> Option<R> {
        match &self.world {
            Some(w) => Some(f(w)),
            None => self.runtime.world_mut().map(|w| f(&w)),
        }
    }
}

/// Physics is present during the simulation phases. While a worker owns it,
/// the editor and player viewport use the last published documents instead.
pub struct PlayPhysics(Option<Box<Physics>>);

impl PlayPhysics {
    /// Completed world steps of the live physics, or `None` while it is in flight.
    pub fn sim_steps(&self) -> Option<u64> {
        self.0.as_deref().map(|p| p.steps)
    }
}

impl std::ops::Deref for PlayPhysics {
    type Target = Physics;
    fn deref(&self) -> &Physics {
        self.0.as_deref().expect("physics is in flight")
    }
}

impl std::ops::DerefMut for PlayPhysics {
    fn deref_mut(&mut self) -> &mut Physics {
        self.0.as_deref_mut().expect("physics is in flight")
    }
}

/// Builds an identity `Ref -> Ref` map for `Workspace` and all its descendants,
/// used for seamless scene rekeying when Server reused Edit's refs in place.
pub(crate) fn workspace_identity_rekey(doc: &Document) -> rustc_hash::FxHashMap<Ref, Ref> {
    let mut map = rustc_hash::FxHashMap::default();
    if let Some(ws) = doc.workspace() {
        map.insert(ws, ws);
        for inst in doc.dom.descendants_of(ws) {
            let r = inst.referent();
            map.insert(r, r);
        }
    }
    map
}

impl PlaySession {
    /// Character/tool exclusions used by the mouse query during presentation.
    pub(super) fn physics_skip(&self) -> &rustc_hash::FxHashSet<Ref> {
        match &self.pending_frame {
            Some(pending) => &pending.skip,
            None => self.presentation.as_ref().map_or_else(|| &self.physics.skip, |view| &view.skip),
        }
    }

    /// Sets parity/runtime flags (`RunService:IsStudio()`, `FFlagEnableLoadModule`)
    /// across the server and every connected client's `World`.
    pub fn set_world_flags(&mut self, is_studio: bool, load_module_enabled: bool, display_command_as_4: bool) {
        let apply = |s: &mut SideState| {
            if let Some(w) = s.world.as_mut() {
                w.is_studio = is_studio;
                w.load_module_enabled = load_module_enabled;
                w.display_command_as_4 = display_command_as_4;
            } else if let Some(mut w) = s.runtime.world_mut() {
                w.is_studio = is_studio;
                w.load_module_enabled = load_module_enabled;
                w.display_command_as_4 = display_command_as_4;
            }
        };
        if let Some(s) = self.server.as_mut() {
            apply(s);
        }
        if let Some(c) = self.client.as_mut() {
            apply(c);
        }
        for slot in self.client_slots.iter_mut().flatten() {
            if let Some(c) = slot.side.as_mut() {
                apply(c);
            }
        }
    }

    /// (server, client) Luau VM heap bytes for mobile memory diagnostics.
    pub(crate) fn lua_memory_bytes(&self) -> (usize, usize) {
        let srv = self.server.as_ref().map_or(0, |x| x.runtime.lua.used_memory());
        let mut cli = self.client.as_ref().map_or(0, |x| x.runtime.lua.used_memory());
        for slot in &self.client_slots {
            if let Some(c) = slot.as_ref().and_then(|s| s.side.as_ref()) {
                cli = cli.saturating_add(c.runtime.lua.used_memory());
            }
        }
        (srv, cli)
    }

    /// (client_orphans, client_destroyed, client_lua_slots, client_phys_fixed)
    /// for iOS Jetsam diagnostics.
    pub(crate) fn play_diag_counts(&self) -> (usize, usize, usize, usize) {
        let (orph, dest, slots) = self
            .client
            .as_ref()
            .map(|c| {
                let (o, d) = c
                    .with_world(|w| (w.orphans.len(), w.destroyed.len()))
                    .unwrap_or((0, 0));
                (o, d, c.runtime.lua_slots())
            })
            .unwrap_or((0, 0, 0));
        let cphys = self
            .client_sim
            .physics()
            .map_or(0, |p| p.counts().1);
        (orph, dest, slots, cphys)
    }
}

struct PlayFrameInput {
    mode: RunMode,
    dt: f32,
    realtime: bool,
    /// Per-client `(client_idx, HumFrameOut)` for every alive player character
    /// stepped this frame (0 entries in Run, 1 in Play Solo, up to N in multi-client).
    humanoids: Vec<(usize, hum_glue::HumFrameOut)>,
    local_input_edge: bool,
    /// Fixed simulation: the simulation frames this rendered frame ran (None
    /// in a classic place; play_fixed_sim.rs).
    sim_frames: Option<u32>,
    /// What the world steps of this frame's earlier simulation frames did
    /// (run inline before the last one).
    earlier: StepResult,
}

pub(crate) struct PlayKeys {
    focused: bool,
    keys: HashSet<String>,
    pub(crate) began: Vec<(String, bool)>,
    pub(crate) ended: Vec<(String, bool)>,
    perf_stats_toggle: bool,
}

pub(crate) struct PlayKeyboard {
    focused: bool,
    blocked: bool,
    textbox: bool,
    modifiers: egui::Modifiers,
    shift_tapped: bool,
    perf_stats_toggle: bool,
    no_ui: bool,
    shift: bool,
}

impl PlayKeyboard {
    pub(crate) fn unfocused() -> Self {
        Self {
            focused: false,
            blocked: false,
            textbox: false,
            modifiers: egui::Modifiers::NONE,
            shift_tapped: false,
            perf_stats_toggle: false,
            no_ui: false,
            shift: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn focused() -> Self {
        Self { focused: true, ..Self::unfocused() }
    }

    /// This frame's one-shot taps: shift-lock, then the stats toggle.
    pub(crate) fn taps(&self) -> (bool, bool) {
        (self.shift_tapped, self.perf_stats_toggle)
    }

    /// Adds taps of earlier frames that no step saw.
    pub(crate) fn add_taps(&mut self, (shift, perf): (bool, bool)) {
        self.shift_tapped |= shift;
        self.perf_stats_toggle |= perf;
    }

    /// Copies held focus/modifier flags without copying one-shot edge taps.
    pub(crate) fn copy_held_from(&mut self, other: &Self) {
        self.focused = other.focused;
        self.blocked = other.blocked;
        self.textbox = other.textbox;
        self.modifiers = other.modifiers;
        self.no_ui = other.no_ui;
        self.shift = other.shift;
    }

    pub(crate) fn read(ctx: &egui::Context, textbox: bool, no_ui: bool, shift: bool) -> Self {
        let (focused, modifiers, shift_tapped, perf_stats_toggle) = ctx.input(|i| {
            let taps = rustudio_engine::mouse_lock::shift_taps(false, &i.raw.events, i.modifiers.shift);
            let perf = i.raw.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: egui::Key::F7,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } if modifiers.ctrl && modifiers.shift
                )
            });
            (i.focused, i.modifiers, taps > 0, perf)
        });
        Self {
            focused,
            blocked: ctx.egui_wants_keyboard_input(),
            textbox,
            modifiers,
            shift_tapped,
            perf_stats_toggle,
            no_ui,
            shift,
        }
    }
}

struct PendingPlayFrame {
    input: PlayFrameInput,
    job: Option<PhysicsJob>,
    ready: Option<PhysicsFrame>,
    deferred_dt: f32,
    skip: rustc_hash::FxHashSet<Ref>,
}

/// Per-client humanoid transition events collected in `finish_server_phase`
/// and delivered to the server and each client.
#[derive(Clone)]
struct HumPhaseEvents {
    client_idx: usize,
    state_changes: Vec<(State, State)>,
    seat_change: Option<SeatChange>,
    move_event: Option<(&'static str, f32)>,
    running_speed: Option<f32>,
    floor_notifications: Vec<u64>,
    humanoid_server: Option<Ref>,
    seat_server: Option<Ref>,
}

impl HumPhaseEvents {
    /// The server seated the character: a client hears it as its copy of
    /// the seat's weld and SeatPart arrive (`ClientArrival`).
    fn server_seated(&self) -> bool {
        self.seat_change.as_ref().is_some_and(|c| c.active)
    }

    /// The character stood up from its seat on its own client (a jump): its
    /// SeatPart and Sit are the client's first, then its events (REE
    /// loopback/seat_replication "Changed SeatPart part=nil ... Changed Sit
    /// ... Seated false").
    fn client_stood(&self) -> bool {
        self.seat_change.as_ref().is_some_and(|c| !c.active)
    }

    fn fire(&self, rt: &Runtime, h: Option<Ref>, seat: Option<Ref>, client: bool) {
        let Some(h) = h else { return };
        // The server and each client can be standing on different surfaces.
        if !self.floor_notifications.is_empty()
            && rt.world_mut().is_some_and(|w| self.floor_notifications.contains(&w.d().id))
        {
            rt.notify_prop(h, "FloorMaterial");
        }
        let seated = |active: bool| {
            let part = if active { seat.map(|s| rt.inst(s)).unwrap_or(Value::Nil) } else { Value::Nil };
            rt.fire(h, "Seated", vec![Value::Boolean(active), part]);
        };
        let mut seat_fired = false;
        // A move's own events, the old state's leaving one before the new
        // state's entering one, then StateChanged (REE humanoid_jump
        // "Jumping (false) / FreeFalling (true) / StateChanged
        // (Jumping,Freefall)"; loopback/seat_replication "Seated true ... /
        // State Running Seated").
        for &(old, new) in &self.state_changes {
            let item = |s: State| {
                LEnumItem::from_name("HumanoidStateType", s.enum_name())
                    .and_then(|i| rustudio_engine::ltypes::enum_value(&rt.lua, i).ok())
                    .unwrap_or(Value::Nil)
            };
            // A player's Humanoid dies once on each side, whichever side
            // noticed first (its owner, or the server when a script sets Health
            // = 0). It already reads Dead in Died, which fires just before
            // StateChanged (measured in Studio Play 2026-12-22: "HealthChanged
            // 0, Died state=Dead, StateChanged Running>Dead" on the server and
            // the client, for a script's Health on either side, ChangeState and
            // a fall).
            if new == State::Dead {
                let first = rt.world_mut().is_some_and(|mut w| {
                    w.humanoid_states.insert(h, new.enum_name());
                    w.died_told.insert(h)
                });
                if !first {
                    continue;
                }
            }
            for (s, on) in [(old, false), (new, true)] {
                match s {
                    State::Dead if on => rt.fire(h, "Died", vec![]),
                    State::Jumping => rt.fire(h, "Jumping", vec![Value::Boolean(on)]),
                    State::Freefall => rt.fire(h, "FreeFalling", vec![Value::Boolean(on)]),
                    // The (active) events of held states: true on entering,
                    // false on leaving (Humanoid.FallingDown / GettingUp / Ragdoll).
                    State::FallingDown | State::GettingUp | State::Ragdoll => {
                        rt.fire(h, s.enum_name(), vec![Value::Boolean(on)])
                    }
                    // PlatformStanding reaches the client (its Animate) from
                    // the state; the side whose script set PlatformStand got it
                    // then (runtime_ext). A test place sets it on the server.
                    State::PlatformStanding if client => rt.fire(h, "PlatformStanding", vec![Value::Boolean(on)]),
                    State::Seated if self.seat_change.as_ref().is_some_and(|c| c.active == on) && !seat_fired => {
                        seated(on);
                        seat_fired = true;
                    }
                    _ => {}
                }
            }
            rt.fire(h, "StateChanged", vec![item(old), item(new)]);
        }
        if let (Some(c), false) = (&self.seat_change, seat_fired) {
            seated(c.active);
        }
        if let Some((ev, sp)) = self.move_event {
            rt.fire(h, ev, vec![Value::Number(sp as f64)]);
        }
        if let Some(sp) = self.running_speed {
            rt.fire(h, "Running", vec![Value::Number(sp as f64)]);
        }
    }
}

/// What the server half of a finished Play tick hands its client half
/// (play.rs `finish_server_phase` / `finish_client_phase`).
pub(crate) struct ServerPhase {
    mode: RunMode,
    dt: f32,
    realtime: bool,
    part_touches: Vec<PlayTouch>,
    client_only: HashSet<Ref>,
    velocities: rustc_hash::FxHashMap<Ref, Vec3>,
    state_names: HashMap<Ref, &'static str>,
    npc_events: Vec<npc::NpcEvent>,
    /// Per-client humanoid transition events (one per stepped player character).
    hum_events: Vec<HumPhaseEvents>,
    server_out: (Vec<Ref>, Vec<Ref>),
    sim_frames: Option<u32>,
}

impl ServerPhase {
    fn fire_npc_list(events: &[npc::NpcEvent], rt: &Runtime, map: Option<&rustudio_core::RefMap>) {
        let m = |r: Ref| match map {
            Some(m) => m.get(&r).copied(),
            None => Some(r),
        };
        let fire_state_ev = |h: Ref, s: State, enter: bool, seat: Option<Ref>| {
            match s {
                State::Running => rt.fire(h, "Running", vec![Value::Number(0.0)]),
                State::Jumping => rt.fire(h, "Jumping", vec![Value::Boolean(enter)]),
                State::Freefall => rt.fire(h, "FreeFalling", vec![Value::Boolean(enter)]),
                State::FallingDown => rt.fire(h, "FallingDown", vec![Value::Boolean(enter)]),
                State::GettingUp => rt.fire(h, "GettingUp", vec![Value::Boolean(enter)]),
                State::Ragdoll | State::Physics => rt.fire(h, "Ragdoll", vec![Value::Boolean(enter)]),
                State::Seated => {
                    let part = if enter {
                        seat.and_then(|r| m(r)).map(|r| rt.inst(r)).unwrap_or(Value::Nil)
                    } else {
                        Value::Nil
                    };
                    rt.fire(h, "Seated", vec![Value::Boolean(enter), part]);
                }
                State::PlatformStanding => rt.fire(h, "PlatformStanding", vec![Value::Boolean(enter)]),
                State::Swimming => rt.fire(h, "Swimming", vec![Value::Number(0.0)]),
                State::Climbing => rt.fire(h, "Climbing", vec![Value::Number(0.0)]),
                // (a client's copy dies with the server's: Died there too;
                // and leaving Dead fires it again: REE server/humanoid_states
                // "Dead to Running")
                State::Dead => rt.fire(h, "Died", vec![]),
                _ => {}
            }
        };
        for e in events {
            match e {
                npc::NpcEvent::Prop(h, prop) => {
                    if let Some(h) = m(*h) {
                        if let Ok(s) = rt.lua.create_string(*prop) {
                            rt.fire(h, "Changed", vec![Value::String(s)]);
                        }
                    }
                }
                npc::NpcEvent::State(h, old, new, seat) => {
                    let Some(h) = m(*h) else { continue };
                    if let Some(mut w) = rt.world_mut() {
                        w.humanoid_states.insert(h, new.enum_name());
                    }
                    let item = |s: State| {
                        LEnumItem::from_name("HumanoidStateType", s.enum_name())
                            .and_then(|e| rustudio_engine::ltypes::enum_value(&rt.lua, e).ok())
                            .unwrap_or(Value::Nil)
                    };
                    fire_state_ev(h, *old, false, None);
                    fire_state_ev(h, *new, true, *seat);
                    // (Running to Running: a new rig's birth step, from
                    // RunningNoPhysics: play_npc.rs `born`)
                    let from = if old == new && *old == State::Running {
                        LEnumItem::from_name("HumanoidStateType", "RunningNoPhysics")
                            .and_then(|e| rustudio_engine::ltypes::enum_value(&rt.lua, e).ok())
                            .unwrap_or(Value::Nil)
                    } else {
                        item(*old)
                    };
                    rt.fire(h, "StateChanged", vec![from, item(*new)]);
                }
                npc::NpcEvent::Running(h, sp) => {
                    if let Some(h) = m(*h) {
                        rt.fire(h, "Running", vec![Value::Number(*sp as f64)]);
                    }
                }
                npc::NpcEvent::Move(h, ev, sp) => {
                    if let Some(h) = m(*h) {
                        rt.fire(h, ev, vec![Value::Number(*sp as f64)]);
                    }
                }
            }
        }
    }

    fn fire_npcs_list(events: &[npc::NpcEvent], rt: &Runtime, map: Option<&rustudio_core::RefMap>) {
        use rustudio_engine::runtime::PlayNpcEvent;
        if events.is_empty() {
            return;
        }
        if let Some(ids) = map {
            if let Some(mut w) = rt.world_mut() {
                if let Some(peer) = w.play_peer.as_mut() {
                    peer.npc_events.extend(events.iter().filter_map(|ev| {
                        Some(match *ev {
                            npc::NpcEvent::State(h, old, new, seat) => {
                                PlayNpcEvent::State(*ids.get(&h)?, old, new, seat.and_then(|r| ids.get(&r).copied()))
                            }
                            npc::NpcEvent::Running(h, speed) => PlayNpcEvent::Move(*ids.get(&h)?, State::Running, speed),
                            npc::NpcEvent::Move(h, name, speed) => PlayNpcEvent::Move(*ids.get(&h)?, State::from_name(name)?, speed),
                            npc::NpcEvent::Prop(..) => return None,
                        })
                    }));
                    return;
                }
            }
        }
        Self::fire_npc_list(events, rt, map);
    }

    fn fire_touches(&self, rt: &Runtime, map: Option<&rustudio_core::RefMap>) {
        let m = |r: Ref| match map {
            Some(m) => m.get(&r).copied().or_else(|| self.client_only.contains(&r).then_some(r)),
            None => (!self.client_only.contains(&r)).then_some(r),
        };
        if self.part_touches.is_empty() {
            return;
        }
        let network = map.is_some() && rt.world_mut().is_some_and(|w| w.play_peer.is_some());
        for &touch in &self.part_touches {
            let ev = if touch.began { "Touched" } else { "TouchEnded" };
            if let (Some(a), Some(b)) = (m(touch.a), m(touch.b)) {
                if network {
                    if let Some(mut w) = rt.world_mut() {
                        let hears = |r| w.touch_refs.contains(&r) || (touch.began
                            && rustudio_engine::rig::touch_humanoid(w.d(), r)
                                .is_some_and(|h| w.touch_refs.contains(&h)));
                        if !w.touch_refs.is_empty() && (hears(a) || hears(b)) {
                            if let Some(peer) = &mut w.play_peer {
                                peer.touches.push(PlayTouch { a, b, ..touch });
                            }
                        }
                    }
                    continue;
                }
                if !rt.world_mut().is_some_and(|w| w.d().exists(a) && w.d().exists(b)) {
                    continue;
                }
                rt.fire(a, ev, vec![rt.inst(b)]);
                rt.fire(b, ev, vec![rt.inst(a)]);
                if touch.began {
                    rustudio_engine::rig::fire_humanoid_touched(rt, a, b);
                    rustudio_engine::runtime::domains::world::misc::flag_captured(rt, a, b);
                    if touch.character == map.is_some() {
                        rt.fire(a, "LocalSimulationTouched", vec![rt.inst(b)]);
                    }
                    if map.is_none() {
                        rt.fire(b, "LocalSimulationTouched", vec![rt.inst(a)]);
                    }
                } else {
                    rt.fire(a, "StoppedTouching", vec![rt.inst(b)]);
                    rt.fire(b, "StoppedTouching", vec![rt.inst(a)]);
                }
            }
        }
    }

    fn fire_humanoid_all(&self, rt: &Runtime, map: Option<&rustudio_core::RefMap>, client: bool) {
        Self::fire_humanoid_list(self.hum_events.iter(), rt, map, client);
    }

    fn fire_humanoid_list<'a>(
        events: impl Iterator<Item = &'a HumPhaseEvents>,
        rt: &Runtime,
        map: Option<&rustudio_core::RefMap>,
        client: bool,
    ) {
        let m = |r: Ref| match map {
            Some(m) => m.get(&r).copied(),
            None => Some(r),
        };
        for ev in events {
            let h = ev.humanoid_server.and_then(&m);
            let seat = ev.seat_server.and_then(&m);
            if client && (!ev.state_changes.is_empty() || ev.seat_change.is_some()
                || ev.move_event.is_some() || ev.running_speed.is_some())
            {
                if let (Some(humanoid), Some(mut w)) = (h, rt.world_mut()) {
                    if let Some(peer) = w.play_peer.as_mut() {
                        peer.hum_events.push(rustudio_engine::runtime::PlayHumanoidEvent {
                            humanoid,
                            changes: ev.state_changes.clone(),
                            seat: ev.seat_change.as_ref().map(|c| (c.active, seat)),
                            movement: ev.move_event.and_then(|(name, speed)| Some((State::from_name(name)?, speed))),
                            running: ev.running_speed,
                        });
                    }
                }
            }
            if client && ev.client_stood() {
                if let Some(h) = h {
                    if let (Ok(seat_part), Ok(sit)) = (rt.lua.create_string("SeatPart"), rt.lua.create_string("Sit")) {
                        rt.spawn_global("__rs_set_raw", vec![rt.inst(h), Value::String(seat_part), Value::Nil]);
                        rt.spawn_global("__rs_set_raw", vec![rt.inst(h), Value::String(sit), Value::Boolean(false)]);
                    }
                }
            }
            ev.fire(rt, h, seat, client);
        }
    }
}

/// What a client hears of the server's frame through what arrives from it:
/// the copies of the server's NPCs change state and end their walks, and a
/// seating the server made shows, once the frame's changes are there, at
/// the client's receive point (`receive_point`; REE loopback/
/// humanoid_replication "== anchored here / anchored MoveToFinished (true)",
/// seat_replication "added SeatWeld ... Seated true ... State Running Seated").
#[derive(Default)]
pub(crate) struct ClientArrival {
    pub(crate) idx: usize,
    hums: Vec<HumPhaseEvents>,
    npcs: Vec<npc::NpcEvent>,
    /// A server Humanoid's walk that ended, and whether it reached its goal.
    pub(crate) walks: Vec<(Ref, bool)>,
    /// Server tools the server unequipped (`fire_unequipped`).
    pub(crate) unequips: Vec<Ref>,
}

/// Per-client state parked in `PlaySession::client_slots` for inactive clients
/// in multi-client Play (`client_count > 1`). The active client (`active_client`)
/// always resides directly in `PlaySession`'s live fields so single-client Play
/// Solo has zero overhead and multi-client code swaps slots in O(1).
pub(super) struct ClientSlot {
    side: Option<SideState>,
    doc: Option<Document>,
    map: RepMap,
    character: Option<Character>,
    player: Ref,
    initial_spawn_frames: Option<u8>,
    join_pending: Option<CoreScriptsLoad>,
    respawn_at: Option<f64>,
    handover: HashMap<Ref, rustudio_physics::physics::hum_body::Handover>,
    keys_prev: HashSet<String>,
    keys_processed: HashSet<String>,
    client_joints: rustudio_physics::client_joints::ClientJoints,
    client_sim: rustudio_physics::physics::client::ClientSim,
    client_touches: Vec<(Ref, Ref, bool)>,
    game: game::GameState,
    spawns: u32,
    state_sim_gen: u64,
    clock_started: bool,
    mouse_delta: glam::Vec2,
    mouse_moved: bool,
    mouse_move_processed: bool,
    wheel: Vec<f32>,
    wheel_processed: bool,
    mouse_behavior: u32,
    mouse_icon: bool,
    cursor_image: Option<String>,
    camera_relative: bool,
    camera_scriptable: bool,
    vehicle_keys: Option<(Ref, f32, f32)>,
    gui_character: Option<Ref>,
    owner_sent: HashMap<(Ref, &'static str), Variant>,
    own_client: std::cell::RefCell<Option<((u64, usize, u64), rustc_hash::FxHashSet<Ref>)>>,
    client_tag: String,
    sa_input_queue: std::collections::VecDeque<(u64, rustudio_engine::input_stream::InputFrame)>,
    sa_client_inputs: std::collections::VecDeque<(u64, rustudio_engine::input_stream::InputFrame)>,
    sa_server_snapshots: std::collections::VecDeque<fixed_sim_loop::ServerAuthFrame>,
    sa_physics: Option<Box<sa_physics::ClientPhysics>>,
    sa_pre_physics_cframes: HashMap<Ref, rustudio_core::math::Xform>,
    sa_client_frame: u64,
    sa_confirmed_frame: u64,
    sa_stepped: bool,
    bg_accum_dt: f32,
    bg_stepped: bool,
    full_quality: bool,
}

/// UI-thread state for one Client tab/window in multi-window "Server & Clients"
/// mode (`PlaySession.multi_window`).
pub use crate::play_worker::PlayView;

pub struct ClientWindowState {
    /// Stable monotonic client identity (`1`, `2`, `3`, …) surviving other
    /// clients disconnecting so GPU targets, egui tab/window IDs, and snapshot
    /// receivers stay pinned to the same player.
    pub client_id: u64,
    pub name: String,
    pub open: bool,
    pub focus_requested: bool,
    /// When true, this Client stays at full quality & frame rate even when
    /// unfocused (bypassing background throttling and low-res preview scaling).
    pub full_quality: bool,
    pub receiver: rustudio_render::snapshot::SnapshotReceiver,
    /// Snapshot source used only in single-threaded / WASM multi-window mode.
    pub(crate) direct_source: rustudio_render::snapshot::SnapshotSource,
    pub doc: Document,
    /// `doc.selection` as this client's own DataModel last heard it.
    pub(crate) sent_selection: Vec<Ref>,
    pub cam: Camera,
    /// Per-window 3D scene cache synced from `win.doc` so each Client window
    /// renders its own client-side parts, `LocalScript` visibility/movement,
    /// `LocalTransparencyModifier`, lighting, and highlights rather than the
    /// Server DataModel's 3D scene.
    pub scene: rustudio_render::scene::Scene,
    pub draw_cache: crate::game_view::DrawCache,
    pub draws_asset_gen: u64,
    /// Per-window ViewportFrame scene + draw cache synced from `win.doc` so
    /// `ViewportFrame`s in `win.gui` render independently of the main viewport
    /// and other Client windows.
    pub vf_scene: rustudio_render::scene::Scene,
    pub vf_draw_cache: crate::game_view::DrawCache,
    pub vf_draws_asset_gen: u64,
    pub lights: rustudio_render::lighting::LightCache,
    pub highlight_index: Option<rustudio_core::doc::ClassIndex>,
    pub forcefield_index: Option<rustudio_core::doc::ClassIndex>,
    pub gui: rustudio_engine::gui::Gui,
    /// Collected 3D adornments for this Client window's active frame
    /// (`SelectionBox`, `SelectionSphere`, `SurfaceSelection`, depth-tested
    /// `HandleAdornment`s synced from `win.doc`), reused across frames.
    pub(crate) frame_adorn: Vec<rustudio_render::adorn::AdornDraw>,
    /// Dedicated per-window 3D effects state (ParticleEmitters, Beams, Trails)
    /// so each Client camera simulates and renders its own particles without
    /// cross-camera culling or cache thrashing against Server or other Clients.
    pub effects: rustudio_render::effects::Effects,
    pub effects_accum_dt: f32,
    pub bg_render_accum_s: f32,
    pub painted_frames: u32,
    pub last_paint_size: [u32; 2],
    pub last_paint_ppp: f32,
    pub phys: crate::keys::PhysicalKeys,
    pub mouse_behavior: u32,
    pub mouse_icon: bool,
    pub cursor_image: Option<String>,
    pub clickable: bool,
    pub kicked: Option<String>,
    pub core_scripts_active: bool,
    pub chat_on: bool,
    pub topbar_inset: Option<rustudio_engine::ltypes::LRect>,
    pub flashes: Vec<game::Flash>,
    pub has_character: bool,
    /// Latest `PlayView` published by this Client (Escape menu Settings,
    /// hotbar, topbar, Backpack/Emotes toggles).
    pub view: Option<PlayView>,
    pub viewport_rect: egui::Rect,
    pub viewport_layer: Option<egui::LayerId>,
    pub viewport_widget_id: Option<egui::Id>,
    pub game_grab: Option<crate::game_view::LookGrab>,
    pub cursor_hidden: bool,
    pub grab_use_confined: bool,
    pub(crate) world_mouse: game::WorldMouseButtons,
    pub(crate) pending_keyboard: Option<PlayKeyboard>,
    pub pending_input: game::PlayInput,
    pub pending_gui_events: Vec<GuiEvent>,
    pub pending_gui_layout_delta: rustudio_engine::gui::GuiLayoutDelta,
    pub pending_mouse_delta: glam::Vec2,
    pub pending_mouse_moved: bool,
    pub pending_mouse_move_processed: bool,
    pub pending_uis_mouse: Vec<(u8, bool, bool)>,
    pub pending_touch_input: Vec<(crate::touch::TouchEvent, bool)>,
    pub pending_wheel: Vec<f32>,
    pub pending_wheel_processed: bool,
    pub pending_key_taps: Vec<(egui::Key, bool)>,
    pub pending_active: bool,
    /// True when this Client window is docked inside the main root OS window
    /// (as opposed to a popped-out secondary OS window with its own context).
    pub on_root_window: bool,
    /// `Game::frame_no` on which `pre_capture_focused_client_input` already
    /// ingested keyboard events for this window before `play_tick`.
    pub pre_captured_frame: u64,
    /// `Game::frame_no` on which `pre_capture_focused_client_input` already
    /// accumulated locked mouse deltas for this window before `play_tick`.
    pub pre_captured_mouse_frame: u64,
    /// `Game::frame_no` on which `pre_capture_focused_client_input` already
    /// ingested mouse button events for this window before `play_tick`.
    pub pre_captured_buttons_frame: u64,
    /// `Game::frame_no` on which `pre_capture_focused_client_input` already
    /// ingested scroll wheel events for this window before `play_tick`.
    pub pre_captured_wheel_frame: u64,
    /// Key taps recorded during `pre_capture_focused_client_input` and reused
    /// by `render_client_window_opts` later in the same frame for Escape/menu/hotbar.
    pub pre_captured_taps: Vec<egui::Key>,
    /// Tracks whether a multi-touch `LongPress` latched `Button1Down` in this
    /// client window so GUI-ended touches, menu-open, or focus loss release it.
    pub touch_tool_latched: bool,
}

impl ClientWindowState {
    pub fn new(client_id: u64, name: String) -> Self {
        Self {
            client_id,
            name,
            open: true,
            focus_requested: false,
            full_quality: false,
            receiver: rustudio_render::snapshot::SnapshotReceiver::default(),
            direct_source: rustudio_render::snapshot::SnapshotSource::default(),
            doc: Document::empty(),
            sent_selection: Vec::new(),
            cam: Camera::default(),
            scene: rustudio_render::scene::Scene::default(),
            draw_cache: crate::game_view::DrawCache::default(),
            draws_asset_gen: 0,
            vf_scene: rustudio_render::scene::Scene::viewport_frames(),
            vf_draw_cache: crate::game_view::DrawCache::default(),
            vf_draws_asset_gen: 0,
            lights: rustudio_render::lighting::LightCache::default(),
            highlight_index: None,
            forcefield_index: None,
            gui: rustudio_engine::gui::Gui::default(),
            frame_adorn: Vec::new(),
            effects: rustudio_render::effects::Effects::default(),
            effects_accum_dt: 0.0,
            bg_render_accum_s: 0.0,
            painted_frames: 0,
            last_paint_size: [0, 0],
            last_paint_ppp: 0.0,
            phys: crate::keys::PhysicalKeys::default(),
            mouse_behavior: 0,
            mouse_icon: true,
            cursor_image: None,
            clickable: false,
            kicked: None,
            core_scripts_active: false,
            chat_on: true,
            topbar_inset: None,
            flashes: Vec::new(),
            has_character: false,
            view: None,
            viewport_rect: egui::Rect::NOTHING,
            viewport_layer: None,
            viewport_widget_id: None,
            game_grab: None,
            cursor_hidden: false,
            grab_use_confined: !rustudio_engine::mouse_lock::platform_locks(),
            world_mouse: game::WorldMouseButtons::default(),
            pending_keyboard: None,
            pending_input: game::PlayInput::default(),
            pending_gui_events: Vec::new(),
            pending_gui_layout_delta: Default::default(),
            pending_mouse_delta: glam::Vec2::ZERO,
            pending_mouse_moved: false,
            pending_mouse_move_processed: false,
            pending_uis_mouse: Vec::new(),
            pending_touch_input: Vec::new(),
            pending_wheel: Vec::new(),
            pending_wheel_processed: false,
            pending_key_taps: Vec::new(),
            pending_active: false,
            on_root_window: true,
            pre_captured_frame: u64::MAX,
            pre_captured_mouse_frame: u64::MAX,
            pre_captured_buttons_frame: u64::MAX,
            pre_captured_wheel_frame: u64::MAX,
            pre_captured_taps: Vec::new(),
            touch_tool_latched: false,
        }
    }

    /// Marks this detached Client OS window closed and drops any held/pending input.
    pub fn close_window(&mut self) {
        self.open = false;
        self.phys.clear();
        self.pending_keyboard = None;
        self.pending_touch_input.clear();
        self.pre_captured_taps.clear();
        self.game_grab = None;
        self.cursor_hidden = false;
    }
}

/// Default placement hint for newly created `Tab::PlayClient(cid)` tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayClientDefaultPlacement {
    /// Play Solo (F5): dock beside `Tab::Viewport` in the main viewport tab
    /// strip and focus it immediately.
    DockedBesideViewport,
    /// Server & Clients: follow the user's `PlayClientOpenMode` preference.
    UserPreference,
}

/// The Enum.CloseReason a Studio Stop gives BindToClose callbacks.
const CLOSE_REASON: &str = "DeveloperShutdown";

pub struct PlaySession {
    pub mode: RunMode,
    /// Stop has begun closing the session the way Studio does: the clients
    /// left, and the server runs its BindToClose callbacks (since this instant).
    pub(crate) closing: Option<rustudio_core::time::Instant>,
    /// The close finished (every BindToClose returned, or the shutdown
    /// deadline passed): the session can be torn down.
    pub(crate) close_done: bool,
    /// When its DataModels are next looked at for `Game::own_tables`.
    own_tables_at: Option<rustudio_core::time::Instant>,
    /// The settings this session plays with: Workspace.AuthorityMode Server
    /// forces its five on (rustudio_core::authority), set once at Play start.
    pub authority: rustudio_core::authority::Effective,
    /// The fixed simulation's clock (rustudio_core::fixed_sim), with
    /// `authority.fixed_simulation`.
    pub fixed: Option<rustudio_core::fixed_sim::FixedSim>,
    /// Server Authority simulated network latency in 60 Hz simulation frames
    /// (default 0 in Play Solo; configurable via `Game::set_sa_latency_frames`
    /// or `RUSTUDIO_SA_LATENCY_FRAMES` env var).
    pub sa_latency_frames: u32,
    /// Delayed client-to-server input frames when `sa_latency_frames > 0`:
    /// `(deliver_at_frame, InputFrame)`.
    pub(super) sa_input_queue: std::collections::VecDeque<(u64, rustudio_engine::input_stream::InputFrame)>,
    /// Client input history for replay during Aurora resimulation (`frame -> InputFrame`).
    pub(super) sa_client_inputs: std::collections::VecDeque<(u64, rustudio_engine::input_stream::InputFrame)>,
    /// Delayed server authoritative snapshots when `sa_latency_frames > 0`
    /// so client at `client_frame` compares against server state from exact
    /// `server_frame = client_frame - sa_latency_frames`.
    sa_server_snapshots: std::collections::VecDeque<fixed_sim_loop::ServerAuthFrame>,
    sa_physics: Option<Box<sa_physics::ClientPhysics>>,
    /// Server pre-physics CFrames of predicted BaseParts on the latest sim frame
    /// (so single-process 0-latency Play Solo distinguishes shared physics motion
    /// from script/state mispredictions).
    pub(super) sa_pre_physics_cframes: HashMap<Ref, rustudio_core::math::Xform>,
    /// Last simulation frame stepped on the client under Server Authority.
    pub sa_client_frame: u64,
    /// Last simulation frame confirmed by the server under Server Authority.
    pub sa_confirmed_frame: u64,
    /// Whether at least one Server Authority simulation frame has stepped.
    pub(super) sa_stepped: bool,
    /// Place content loads only Roblox content while this session lives
    /// (assets::place_content_allowed).
    _scripts_running: Option<rustudio_core::assets::ScriptsRunning>,
    pub(super) saved_doc: Option<Document>,
    pub(super) spilled_saved_blobs: Option<rustudio_core::doc::SpilledBlobs>,
    /// `edit_ref -> server_ref` map when `server_doc` was cloned via `clone_for_play_mapped`.
    pub(crate) edit_to_server: Option<rustc_hash::FxHashMap<Ref, Ref>>,
    /// True when `server_doc` reused Edit's refs in place (PlayWorker zero-copy startup).
    pub(crate) server_is_edit_identity: bool,
    /// `displayed_ref -> edit_ref` map maintained on the main thread so Stop Play
    /// rekeys seamlessly back to `saved_doc`.
    pub(crate) current_to_edit: Option<rustc_hash::FxHashMap<Ref, Ref>>,
    /// True while the currently displayed Play mirror uses identical refs to `saved_doc`.
    pub(crate) current_is_edit_identity: bool,
    saved_cam: Camera,
    /// Preserved Server viewport camera across single-window Server ↔ Client switches.
    pub(crate) server_cam: Camera,
    saved_sel: Vec<Ref>,
    /// The shown document's selection as its live DataModel last heard it.
    pub(crate) sent_selection: Vec<Ref>,
    server: Option<SideState>,
    pub(crate) client: Option<SideState>,
    pub(super) presentation: Option<crate::play_worker::PlayView>,
    /// The DataModel not shown in the editor right now.
    pub(crate) other_doc: Option<Document>,
    /// Which DataModel the editor shows (Explorer, Properties, viewport).
    pub showing: Side,
    pub map: RepMap,
    /// Server-shared Workspace streaming spatial/hierarchy index reused by
    /// every joining client's `RepMap` when `StreamingEnabled` is active.
    streaming_index: Option<replicate::SharedStreamingIndex>,
    streaming_batch_id: u64,
    /// Prefix of `server.world.rep` already applied to `streaming_index`
    /// during a mid-tick `add_play_slot`, so `replicate_to_clients` applies
    /// every op to `streaming_index` exactly once.
    streaming_rep_cursor: usize,
    pub physics: PlayPhysics,
    /// Last observed completed physics step count, retained while async physics
    /// is in flight so `SimRateCounter` does not drop to `None` mid-tick.
    pub(crate) last_sim_steps: Option<u64>,
    pending_frame: Option<PendingPlayFrame>,
    /// A tick whose server half the gameplay worker already ran while it
    /// waited for the display boundary (`play_worker_idle`), with the
    /// elapsed time its step deferred.
    server_phase: Option<(ServerPhase, f32)>,
    /// Server revision and sum of all client touch revisions. The sum
    /// grows independently of slot swaps. Removing a slot invalidates it.
    touch_seen: Option<(u64, u64)>,
    /// Incremental index of SpawnLocations and Tools for `sync_touch_interest`.
    touch_index: rustudio_core::doc::ClassIndex,
    pub character: Option<Character>,
    /// The Player instance (server ref).
    pub player: Ref,
    initial_spawn_frames: Option<u8>,
    /// The local player's join, held until the server has run
    /// `mech::PLAY_JOIN_DELAY_S` (with the client's CoreScripts to start).
    join_pending: Option<CoreScriptsLoad>,
    respawn_at: Option<f64>,
    /// Spawn-protection ForceFields created from SpawnLocation.Duration: (server ref, expire time).
    spawn_forcefields: Vec<(Ref, f64)>,
    /// Active avatar spawn effects waiting for `SPAWN_EFFECT_LIFETIME_S` disable.
    spawn_effects_disable: Vec<(Ref, f64)>,
    /// Active avatar spawn effects waiting for `SPAWN_EFFECT_LIFETIME_S + SPAWN_EFFECT_DESTROY_DELAY_S` Debris destroy.
    spawn_effects_destroy: Vec<(Ref, f64)>,
    /// The dead character's parts the server took over (lane DEATH): server part → the
    /// client copy's interpolation buffer (physics::hum_body::Handover).
    handover: HashMap<Ref, rustudio_physics::physics::hum_body::Handover>,
    pub time: f64,
    keys_prev: HashSet<String>,
    /// The driver's key throttle / steer last written to its seat.
    vehicle_keys: Option<(Ref, f32, f32)>,
    /// Keys whose InputBegan was game-processed (pressed into a TextBox):
    /// their InputEnded is too.
    keys_processed: HashSet<String>,
    /// The OS window had focus last frame (UserInputService.WindowFocused).
    window_focused: bool,
    /// Joystick devices seen (sorted names; slot i = Enum.UserInputType.Gamepad(i+1))
    /// and when they were last scanned.
    gamepads: crate::gamepad::Gamepads,
    /// The Device Simulator's virtual controller (keys as a gamepad) and
    /// the gamepad input it made since the last gamepad poll.
    pub(crate) virtual_pad: crate::virtual_pad::VirtualPad,
    pad_inputs: Vec<crate::gamepad::Input>,
    /// When the instance collector last ran (`collect_garbage`), and parts the
    /// engine itself took out of the tree (fallen) for it to free.
    gc_at: f64,
    /// The last pass stopped at mech::GC_PASS_MS with candidates left.
    gc_more: bool,
    engine_orphans: Vec<Ref>,
    /// RUSTUDIO_MEMSTATS: when the last line was printed, and frames since.
    memstats_at: f64,
    memstats_frames: u32,
    memstats_worst: f32,
    /// Places the parts of assemblies only the client has.
    client_joints: rustudio_physics::client_joints::ClientJoints,
    /// Places the parts of server-side AnimationController / anchored Humanoid rigs.
    server_joints: rustudio_physics::client_joints::ClientJoints,
    /// The client DataModel's own simulation (crates/rustudio-physics/src/physics_client.rs).
    client_sim: rustudio_physics::physics::client::ClientSim,
    /// Set by `ClientCharSim::pre_sim_step` when `client_sim` already stepped
    /// between `PreSimulation` and `PostSimulation`, avoiding a double step in
    /// `p6e_client_physics`.
    pub(super) client_sim_stepped_pre: bool,
    /// Touch changes between the client world's parts (client refs), fired on
    /// the client in its next script phase: Studio fires Touched where the
    /// part is simulated, so a LocalScript's clones (a pot lid and
    /// ingredients) touch on their client.
    client_touches: Vec<(Ref, Ref, bool)>,
    /// Deaths from `kill_character` (a server script's Health = 0, a fall, an
    /// explosion) that no state step has reported yet. They go out with the
    /// next frame's events.
    deaths: Vec<HumPhaseEvents>,
    /// Humanoid state transitions so far (shown in Output, read by the self-test).
    pub state_log: Vec<String>,
    /// Clicks, chat, tools, sounds and other in-game interaction.
    pub game: game::GameState,
    /// Mouse motion (pixels) and wheel notches over the game view since last frame.
    pub mouse_delta: glam::Vec2,
    /// Characters spawned so far (the first one keeps the joining Backpack).
    pub spawns: u32,
    /// Monotonic counter across all characters spawned for this client slot,
    /// incremented on each spawn and humanoid state transition so causal
    /// velocity fencing stays strictly monotonic across respawns.
    pub state_sim_gen: u64,
    /// Whether this client's game clock has started: its first frame after
    /// it joined does not move it, so a client's time() runs a frame behind
    /// its server's (REE loopback/server_time "time(): client below the
    /// server's true"; distributed_game_time).
    pub clock_started: bool,
    pub mouse_moved: bool,
    pub mouse_move_processed: bool,
    /// Wheel events since the last frame, in notches each.
    pub wheel: Vec<f32>,
    pub wheel_processed: bool,
    /// The client's UserInputService.MouseBehavior (0 Default, 1 LockCenter,
    /// 2 LockCurrentPosition) and MouseIconEnabled, read after its scripts ran.
    pub mouse_behavior: u32,
    pub mouse_icon: bool,
    /// The client's CurrentCamera is Scriptable: a right press then doesn't
    /// start the engine's right-mouse pan (game_view `update_game_mouse`).
    pub camera_scriptable: bool,
    /// The game's cursor image: UserInputService.MouseIcon, else the
    /// PlayerMouse's Icon (None = the system arrow).
    pub cursor_image: Option<String>,
    /// UserGameSettings.RotationType is CameraRelative (shift-lock, first person).
    pub camera_relative: bool,
    /// The other Humanoids in Workspace (NPCs), driven like the player's
    /// with the dynamic Humanoid (play_npc.rs).
    pub(crate) npcs: npc::Npcs,
    /// The client refs of the physics skip set (play_game.rs `own_parts`),
    /// with the fingerprint of the set and map sizes it was mapped from.
    pub(crate) own_client: std::cell::RefCell<Option<((u64, usize, u64), rustc_hash::FxHashSet<Ref>)>>,
    /// The model the client last saw as its Player.Character (server ref)
    /// (`reset_client_player_gui`).
    gui_character: Option<Ref>,
    /// The owner-sent properties' client values last seen
    /// (`replicate_owner_props`): (server ref, property) → value.
    owner_sent: HashMap<(Ref, &'static str), Variant>,
    /// Number of clients in this session (`0` for Run, `1` for Play Solo,
    /// `1..=8` for Server & Clients).
    pub client_count: usize,
    /// A client script's Humanoid:EquipTool / UnequipTools on its way to
    /// the server: it arrives at the server's receive point, behind the
    /// remotes the client sent before it (`receive_point`). The client slot
    /// and the server's tool (None: unequip).
    pub(crate) server_equips: Vec<(usize, Option<Ref>, bool)>,
    /// The server's replication of a client's own tool moves it took
    /// (`server_equip`): the client slot and the positions in the server's
    /// waiting ops. That client has made the moves, and its grip, already and
    /// takes none of them back; the others do (REE services/tools.rs "A
    /// client's own tools").
    pub(crate) own_tool_moves: Vec<(usize, std::ops::Range<usize>)>,
    /// The server's frame as each client hears it at its receive point
    /// (`ClientArrival`).
    pub(crate) arrivals: Vec<ClientArrival>,
    /// Client slot currently loaded into `PlaySession`'s live per-client fields.
    pub active_client: usize,
    /// Client slot currently displayed/controlled when `showing == Side::Client`.
    pub viewed_client: usize,
    /// True when started via "Server & Clients" (`Player1`..`PlayerN` with negative UserIds).
    pub multi_client: bool,
    /// True on desktop Studio when each Client (`Player1`..`PlayerN`) renders in
    /// its own native OS window while the main Studio window stays on Server.
    pub multi_window: bool,
    /// Which Client window currently owns keyboard/mouse/audio focus in
    /// `multi_window` mode (`None` when the main Server window is focused).
    pub focused_client: Option<usize>,
    /// Last `focused_client` observed by `drain_direct_client_window_inputs` in
    /// single-threaded / WASM multi-window mode, so focus transitions release
    /// held keys on the previous client, update `viewed_client`, and re-sync audio.
    direct_focused_client: Option<usize>,
    /// Which Client DataModel Explorer & Properties inspect in `multi_window`
    /// mode (`None` = Server; main 3D viewport always stays on Server).
    pub inspected_client: Option<usize>,
    /// UI-thread state for each Client window (`0..client_count`).
    pub client_windows: Vec<ClientWindowState>,
    /// Output tag for the currently active client (`"Client"` for Play Solo,
    /// `"Player1"`/`"Player2"`/... for multi-client).
    pub client_tag: String,
    /// Stable monotonic ID per connected client slot (`1`, `2`, `3`, …).
    pub client_ids: Vec<u64>,
    /// Next player number to assign when a client joins via "Add Client".
    pub next_client_number: usize,
    /// Player names per client slot (used in multi-client mode).
    pub client_names: Vec<String>,
    /// Player UserIds per client slot (used in multi-client mode: -1, -2, ...).
    pub client_user_ids: Vec<i64>,
    /// Inactive client slots (`client_slots[active_client]` is always `None`).
    pub(super) client_slots: Vec<Option<ClientSlot>>,
    /// Accumulated dt while this client is an unfocused background window in
    /// interactive `multi_window` mode (flushed on its next paced step).
    pub(crate) bg_accum_dt: f32,
    /// True when the active client stepped its client Lua/sim on the current tick.
    pub(crate) bg_stepped: bool,
    /// True when the active client is pinned to full quality / full frame rate.
    pub(crate) full_quality: bool,
    /// True when the Server viewport is pinned to full quality / full frame rate
    /// even while a Client window is focused.
    pub server_full_quality: bool,
    /// Default Full Quality (HQ) flag applied to newly joined clients in this session.
    pub default_full_quality: bool,
    /// Frame index on which an unfocused background viewport (Server or Client)
    /// already rendered 3D, capping background 3D refreshes to at most 1 per frame.
    pub(crate) bg_3d_rendered_frame: u64,
    /// Accumulated wall time (s) since the background Server viewport last rendered 3D.
    pub(crate) bg_server_accum_s: f32,
    /// Last `Account::avatar_revision` applied to this session's server/client worlds.
    avatar_revision: u64,
    /// True once the local player has moved their character (avoids mid-gameplay
    /// respawn disruption if an avatar refresh completes late).
    player_moved: bool,
    /// Explicit local-audio audible flag on a `LocalClientWorker` guest (`None`
    /// for in-process / host sessions).
    pub(crate) guest_audible_override: Option<bool>,
    /// Legacy server `GuiButton` clicks captured on a Guest during
    /// `finish_one_client` to forward via `ToHost::Action`.
    pub(crate) pending_guest_gui_buttons: Vec<(Ref, bool, Vec<f64>)>,
    /// Set on a dedicated server (play_network_dedicated.rs).
    dedicated: Option<Box<network::dedicated::Session>>,
}

/// `VehicleSeat.Throttle` / `Steer` for a ThrottleFloat / SteerFloat: the
/// float rounded half away from zero, clamped to ±1 (the ints are views of
/// the floats) [verified: matches Roblox].
pub(crate) fn vehicle_seat_int(f: f32) -> i32 {
    if f.abs() >= 0.5 {
        f.signum() as i32
    } else {
        0
    }
}

impl PlaySession {
    /// What the editor changed in the Client windows' documents, by client id.
    pub(crate) fn take_client_window_edits(&mut self) -> Vec<(u64, Vec<EditorEdit>)> {
        if !self.multi_window {
            return Vec::new();
        }
        self.client_windows
            .iter_mut()
            .filter_map(|win| {
                let edits = take_doc_edits(&mut win.doc, &mut win.sent_selection);
                (!edits.is_empty()).then_some((win.client_id, edits))
            })
            .collect()
    }

    pub(super) fn new(mode: RunMode, saved_doc: Document, saved_cam: Camera, saved_sel: Vec<Ref>) -> Self {
        Self {
            npcs: Default::default(),
            own_client: Default::default(),
            own_tables_at: None,
            gui_character: None,
            owner_sent: HashMap::new(),
            mode,
            authority: Default::default(),
            fixed: None,
            sa_latency_frames: fixed_sim_loop::supported_latency(
                std::env::var("RUSTUDIO_SA_LATENCY_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
            ),
            sa_input_queue: std::collections::VecDeque::new(),
            sa_client_inputs: std::collections::VecDeque::new(),
            sa_server_snapshots: std::collections::VecDeque::new(),
            sa_physics: None,
            sa_pre_physics_cframes: HashMap::default(),
            sa_client_frame: 0,
            sa_confirmed_frame: 0,
            sa_stepped: false,
            _scripts_running: None,
            saved_doc: Some(saved_doc),
            spilled_saved_blobs: None,
            edit_to_server: None,
            server_is_edit_identity: false,
            current_to_edit: None,
            current_is_edit_identity: false,
            server_cam: saved_cam.clone(),
            saved_cam,
            saved_sel,
            sent_selection: Vec::new(),
            server: None,
            client: None,
            presentation: None,
            other_doc: None,
            showing: Side::Server,
            map: Default::default(),
            streaming_index: None,
            streaming_batch_id: 0,
            streaming_rep_cursor: 0,
            physics: PlayPhysics(None),
            last_sim_steps: None,
            pending_frame: None,
            closing: None,
            close_done: false,
            server_phase: None,
            touch_seen: None,
            touch_index: rustudio_core::doc::ClassIndex::new(rustudio_core::doc::Reader::TouchInterest),
            character: None,
            player: Ref::none(),
            initial_spawn_frames: None,
            join_pending: None,
            respawn_at: None,
            spawn_forcefields: Vec::new(),
            spawn_effects_disable: Vec::new(),
            spawn_effects_destroy: Vec::new(),
            handover: HashMap::default(),
            time: 0.0,
            keys_prev: HashSet::new(),
            vehicle_keys: None,
            keys_processed: HashSet::new(),
            window_focused: true,
            gamepads: Default::default(),
            virtual_pad: Default::default(),
            pad_inputs: Vec::new(),
            gc_at: 0.0,
            gc_more: false,
            engine_orphans: Vec::new(),
            memstats_at: 0.0,
            memstats_frames: 0,
            memstats_worst: 0.0,
            client_joints: Default::default(),
            server_joints: Default::default(),
            client_sim: Default::default(),
            client_sim_stepped_pre: false,
            client_touches: Vec::new(),
            deaths: Vec::new(),
            state_log: Vec::new(),
            game: Default::default(),
            mouse_delta: glam::Vec2::ZERO,
            spawns: 0,
            state_sim_gen: 0,
            clock_started: false,
            mouse_moved: false,
            mouse_move_processed: false,
            wheel: Vec::new(),
            wheel_processed: false,
            mouse_behavior: 0,
            mouse_icon: true,
            camera_scriptable: false,
            cursor_image: None,
            camera_relative: false,
            client_count: if mode == RunMode::Play { 1 } else { 0 },
            server_equips: Vec::new(),
            own_tool_moves: Vec::new(),
            arrivals: Vec::new(),
            active_client: 0,
            viewed_client: 0,
            multi_client: false,
            multi_window: false,
            focused_client: None,
            direct_focused_client: None,
            inspected_client: None,
            client_windows: Vec::new(),
            client_tag: "Client".to_string(),
            client_ids: Vec::new(),
            next_client_number: 1,
            client_names: Vec::new(),
            client_user_ids: Vec::new(),
            client_slots: Vec::new(),
            bg_accum_dt: 0.0,
            bg_stepped: true,
            full_quality: false,
            server_full_quality: false,
            default_full_quality: false,
            bg_3d_rendered_frame: u64::MAX,
            bg_server_accum_s: 0.0,
            avatar_revision: 0,
            player_moved: false,
            guest_audible_override: None,
            pending_guest_gui_buttons: Vec::new(),
            dedicated: None,
        }
    }

    /// Whether client `id` has been kicked.
    fn client_kicked(&self, id: u64) -> bool {
        match self.client_ids.iter().position(|&c| c == id) {
            Some(i) if i == self.active_client => self.game.kicked.is_some(),
            Some(i) => self.client_slots.get(i).and_then(|s| s.as_ref()).is_some_and(|s| s.game.kicked.is_some()),
            None => false,
        }
    }

    /// The active client's admitted identity (dedicated servers).
    fn admitted(&self) -> Option<&PlayerIdentity> {
        self.dedicated.as_ref()?.identity(*self.client_ids.get(self.active_client)?)
    }

    /// Drops the worker-side `saved_doc`'s heavy `WeakDom` while keeping its
    /// lightweight place metadata (`cloud`/`path`/`kind`/`title`) for teleports.
    /// The main thread owns the real `saved_doc` restored on Stop.
    pub(crate) fn discard_worker_saved_dom(&mut self) {
        self.spilled_saved_blobs = None;
        if let Some(d) = self.saved_doc.as_mut() {
            let mut stub = Document::placeholder();
            stub.title = d.title.clone();
            stub.kind = d.kind;
            stub.path = d.path.clone();
            stub.cloud = d.cloud.clone();
            *d = stub;
        }
    }

    /// Swaps client slot `target` into `PlaySession`'s live per-client fields
    /// in O(1). Must ONLY be called while `server_front()` is active (so
    /// `self.other_doc` holds `active_client`'s `Document`).
    pub(super) fn swap_client(&mut self, target: usize) {
        if target == self.active_client || target >= self.client_slots.len() {
            return;
        }
        let prev = self.active_client;
        let incoming = self.client_slots[target]
            .take()
            .expect("inactive client slot must be populated");
        let outgoing = ClientSlot {
            side: std::mem::replace(&mut self.client, incoming.side),
            doc: std::mem::replace(&mut self.other_doc, incoming.doc),
            map: std::mem::replace(&mut self.map, incoming.map),
            character: std::mem::replace(&mut self.character, incoming.character),
            player: std::mem::replace(&mut self.player, incoming.player),
            initial_spawn_frames: std::mem::replace(
                &mut self.initial_spawn_frames,
                incoming.initial_spawn_frames,
            ),
            join_pending: std::mem::replace(&mut self.join_pending, incoming.join_pending),
            respawn_at: std::mem::replace(&mut self.respawn_at, incoming.respawn_at),
            handover: std::mem::replace(&mut self.handover, incoming.handover),
            keys_prev: std::mem::replace(&mut self.keys_prev, incoming.keys_prev),
            keys_processed: std::mem::replace(&mut self.keys_processed, incoming.keys_processed),
            client_joints: std::mem::replace(&mut self.client_joints, incoming.client_joints),
            client_sim: std::mem::replace(&mut self.client_sim, incoming.client_sim),
            client_touches: std::mem::replace(&mut self.client_touches, incoming.client_touches),
            game: std::mem::replace(&mut self.game, incoming.game),
            spawns: std::mem::replace(&mut self.spawns, incoming.spawns),
            state_sim_gen: std::mem::replace(&mut self.state_sim_gen, incoming.state_sim_gen),
            clock_started: std::mem::replace(&mut self.clock_started, incoming.clock_started),
            mouse_delta: std::mem::replace(&mut self.mouse_delta, incoming.mouse_delta),
            mouse_moved: std::mem::replace(&mut self.mouse_moved, incoming.mouse_moved),
            mouse_move_processed: std::mem::replace(
                &mut self.mouse_move_processed,
                incoming.mouse_move_processed,
            ),
            wheel: std::mem::replace(&mut self.wheel, incoming.wheel),
            wheel_processed: std::mem::replace(&mut self.wheel_processed, incoming.wheel_processed),
            mouse_behavior: std::mem::replace(&mut self.mouse_behavior, incoming.mouse_behavior),
            mouse_icon: std::mem::replace(&mut self.mouse_icon, incoming.mouse_icon),
            cursor_image: std::mem::replace(&mut self.cursor_image, incoming.cursor_image),
            camera_relative: std::mem::replace(&mut self.camera_relative, incoming.camera_relative),
            camera_scriptable: std::mem::replace(&mut self.camera_scriptable, incoming.camera_scriptable),
            vehicle_keys: std::mem::replace(&mut self.vehicle_keys, incoming.vehicle_keys),
            gui_character: std::mem::replace(&mut self.gui_character, incoming.gui_character),
            owner_sent: std::mem::replace(&mut self.owner_sent, incoming.owner_sent),
            own_client: std::mem::replace(&mut self.own_client, incoming.own_client),
            client_tag: std::mem::replace(&mut self.client_tag, incoming.client_tag),
            sa_input_queue: std::mem::replace(&mut self.sa_input_queue, incoming.sa_input_queue),
            sa_client_inputs: std::mem::replace(
                &mut self.sa_client_inputs,
                incoming.sa_client_inputs,
            ),
            sa_server_snapshots: std::mem::replace(
                &mut self.sa_server_snapshots,
                incoming.sa_server_snapshots,
            ),
            sa_physics: std::mem::replace(&mut self.sa_physics, incoming.sa_physics),
            sa_pre_physics_cframes: std::mem::replace(
                &mut self.sa_pre_physics_cframes,
                incoming.sa_pre_physics_cframes,
            ),
            sa_client_frame: std::mem::replace(&mut self.sa_client_frame, incoming.sa_client_frame),
            sa_confirmed_frame: std::mem::replace(
                &mut self.sa_confirmed_frame,
                incoming.sa_confirmed_frame,
            ),
            sa_stepped: std::mem::replace(&mut self.sa_stepped, incoming.sa_stepped),
            bg_accum_dt: std::mem::replace(&mut self.bg_accum_dt, incoming.bg_accum_dt),
            bg_stepped: std::mem::replace(&mut self.bg_stepped, incoming.bg_stepped),
            full_quality: std::mem::replace(&mut self.full_quality, incoming.full_quality),
        };
        self.client_slots[prev] = Some(outgoing);
        self.active_client = target;
    }

    /// Label for client `idx` (`"Player1"`, `"Player2"`, ... in multi-client,
    /// `"Client"` in single-client Play Solo).
    pub fn client_label(&self, idx: usize) -> String {
        if self.multi_client {
            self.client_names
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("Player{}", idx + 1))
        } else {
            "Client".to_string()
        }
    }

    /// NetworkOwnerJob runs independently of Luau property reads. Only
    /// clients that actually received a root can simulate that assembly.
    fn refresh_network_owners(&mut self, doc: &Document) {
        if self.authority.server || self.mode != RunMode::Play || self.client_count == 0 {
            return;
        }
        let Some(w) = self.server.as_mut().and_then(|s| s.world.as_mut()) else { return };
        let map = |player| {
            if player == self.player {
                Some(&self.map)
            } else {
                self.client_slots.iter().flatten().find(|c| c.player == player).map(|c| &c.map)
            }
        };
        w.network_owners.update(
            doc, &self.physics, self.time,
            |p| map(p).filter(|m| !m.gameplay_paused()).map(RepMap::revision),
            |p, root| map(p).is_some_and(|m| !m.gameplay_paused() && m.s2c.contains_key(&root)),
        );
    }

    fn follow_clients(&mut self, doc: &Document) {
        if self.authority.server || self.client_count == 0 {
            return;
        }
        let Some(w) = self.server.as_ref().and_then(|s| s.world.as_ref()) else { return };
        let solo = self.client_count == 1;
        let mut follow = |player: Ref, map: &RepMap, client: &mut Document| {
            if !solo && w.network_owners.is_empty() {
                // Ignore changes made while no assembly was delegated.
                client.discard_marks_for(doc::Reader::ClientPhysics);
                return;
            }
            self.physics.follow_client_input(doc, client, &map.c2s, solo, |r| {
                player.is_some() && w.network_owners.owner(r) == player
            });
        };
        let active_proxy = self
            .client
            .as_ref()
            .and_then(|c| c.world.as_ref())
            .is_some_and(|w| w.play_peer.is_some());
        if let Some(client) = self.other_doc.as_mut() {
            if active_proxy {
                client.discard_marks_for(doc::Reader::ClientPhysics);
            } else {
                follow(self.player, &self.map, client);
            }
        }
        for slot in self.client_slots.iter_mut().flatten() {
            let slot_proxy = slot
                .side
                .as_ref()
                .and_then(|c| c.world.as_ref())
                .is_some_and(|w| w.play_peer.is_some());
            if let Some(client) = slot.doc.as_mut() {
                if slot_proxy {
                    client.discard_marks_for(doc::Reader::ClientPhysics);
                } else {
                    follow(slot.player, &slot.map, client);
                }
            }
        }
    }

    /// All player character model refs across every client slot (active + parked).
    pub(super) fn all_player_character_models(&self) -> Vec<Ref> {
        let mut out = Vec::with_capacity(self.client_count.max(1));
        if let Some(c) = &self.character {
            out.push(c.model);
        }
        for slot in self.client_slots.iter().flatten() {
            if let Some(c) = &slot.character {
                out.push(c.model);
            }
        }
        out
    }

    /// Manual network owner for `part`'s assembly (resolved via its ownership root),
    /// if a server script explicitly called `SetNetworkOwner`.
    pub(super) fn part_manual_owner(&self, doc: &Document, part: Ref) -> Option<Ref> {
        let owners = self.server.as_ref().and_then(|s| s.world.as_ref()).map(|w| &w.network_owners)?;
        let own_root = rustudio_engine::runtime::domains::world::part::with_graph(doc, |g| g.ownership_root(doc, part));
        owners
            .manual(own_root)
            .or_else(|| (own_root != part).then(|| owners.manual(part)).flatten())
    }

    /// Whether the active client's character is simulated by the server rather
    /// than by its client: either Server Authority mode or an explicit
    /// `SetNetworkOwner(nil)` (or another non-local manual owner) on its root.
    pub(super) fn character_server_owned(&self, doc: &Document) -> bool {
        if self.authority.server {
            return true;
        }
        let Some(root) = self.character.as_ref().map(|c| c.rig.root) else {
            return false;
        };
        self.part_manual_owner(doc, root).is_some_and(|owner| owner != self.player)
    }

    /// All alive player character `(model, root)` pairs across every client slot.
    pub(super) fn all_alive_player_characters(&self) -> Vec<(Ref, Ref)> {
        let mut out = Vec::with_capacity(self.client_count.max(1));
        if let Some(c) = self.character.as_ref().filter(|c| !c.dead) {
            out.push((c.model, c.rig.root));
        }
        for slot in self.client_slots.iter().flatten() {
            if let Some(c) = slot.character.as_ref().filter(|c| !c.dead) {
                out.push((c.model, c.rig.root));
            }
        }
        out
    }

    /// All player refs across every client slot.
    pub(super) fn all_players(&self) -> Vec<Ref> {
        let mut out = Vec::with_capacity(self.client_count.max(1));
        if self.player.is_some() {
            out.push(self.player);
        }
        for slot in self.client_slots.iter().flatten() {
            if slot.player.is_some() {
                out.push(slot.player);
            }
        }
        out
    }

    /// Finds the client slot index whose server `Player` ref is `player`.
    pub(super) fn client_of_player(&self, player: Ref) -> Option<usize> {
        if player.is_none() {
            return None;
        }
        if self.player == player {
            return Some(self.active_client);
        }
        for (i, slot) in self.client_slots.iter().enumerate() {
            if let Some(s) = slot {
                if s.player == player {
                    return Some(i);
                }
            }
        }
        None
    }

    /// Finds the client slot index whose character `Humanoid` server ref is `humanoid`.
    pub(super) fn client_of_humanoid(&self, humanoid: Ref) -> Option<usize> {
        if humanoid.is_none() {
            return None;
        }
        if self.character.as_ref().is_some_and(|c| c.humanoid == humanoid) {
            return Some(self.active_client);
        }
        for (i, slot) in self.client_slots.iter().enumerate() {
            if let Some(s) = slot {
                if s.character.as_ref().is_some_and(|c| c.humanoid == humanoid) {
                    return Some(i);
                }
            }
        }
        None
    }

    /// Whether any client slot still has a pending join.
    pub(super) fn any_join_pending(&self) -> bool {
        self.join_pending.is_some()
            || self
                .client_slots
                .iter()
                .flatten()
                .any(|slot| slot.join_pending.is_some())
    }

    /// Whether any client slot has a pending leave or shutdown request.
    pub(super) fn any_shutdown_requested(&self) -> bool {
        if self.game.leave_request
            || self
                .server
                .as_ref()
                .and_then(|vm| vm.world.as_ref())
                .is_some_and(|w| w.shutdown_requested)
            || self
                .client
                .as_ref()
                .and_then(|vm| vm.world.as_ref())
                .is_some_and(|w| w.shutdown_requested)
        {
            return true;
        }
        self.client_slots.iter().flatten().any(|slot| {
            slot.game.leave_request
                || slot
                    .side
                    .as_ref()
                    .and_then(|vm| vm.world.as_ref())
                    .is_some_and(|w| w.shutdown_requested)
        })
    }

    /// Writes a pose (server refs) to all OTHER (parked) clients' DataModels
    /// that have received the assembly's `asm_root` (`AssemblyRootPart`),
    /// matching Studio physics replication gating.
    pub(super) fn write_pose_to_other_clients(&mut self, pose: &[(Ref, Xform)], asm_root: Ref) {
        for slot in self.client_slots.iter_mut().flatten() {
            if !slot.map.s2c.contains_key(&asm_root) {
                continue;
            }
            if let Some(cd) = slot.doc.as_mut() {
                rig::write_pose(cd, pose, Some(&slot.map.s2c));
            }
        }
    }

    /// Writes a pose (server refs) to ALL clients' DataModels (active + parked)
    /// that have received the assembly's `asm_root` (`AssemblyRootPart`),
    /// matching Studio physics replication gating.
    pub(super) fn write_pose_to_all_clients(&mut self, pose: &[(Ref, Xform)], asm_root: Ref) {
        if self.map.s2c.contains_key(&asm_root) {
            if let Some(cd) = self.other_doc.as_mut() {
                rig::write_pose(cd, pose, Some(&self.map.s2c));
            }
        }
        self.write_pose_to_other_clients(pose, asm_root);
    }

    /// Writes a property directly to the owning client's copy of `server_ref`
    /// (used for `NotReplicated` per-side properties like `Humanoid.FloorMaterial`).
    pub(super) fn write_prop_to_client(&mut self, server_ref: Ref, prop: &str, val: Variant) {
        let key = ustr(prop);
        if let (Some(c), Some(cdoc)) = (self.map.s2c.get(&server_ref).copied(), self.other_doc.as_mut()) {
            if let Some(inst) = cdoc.dom.get_by_ref_mut(c) {
                inst.properties.insert(key, val);
            }
            cdoc.mark_prop(c, key);
        }
    }

    /// Writes a replicated property directly to ALL clients' copies of `server_ref`.
    #[allow(dead_code)]
    pub(super) fn write_prop_to_all_clients(&mut self, server_ref: Ref, prop: &str, val: Variant) {
        let key = ustr(prop);
        if let (Some(c), Some(cdoc)) = (self.map.s2c.get(&server_ref).copied(), self.other_doc.as_mut()) {
            if let Some(inst) = cdoc.dom.get_by_ref_mut(c) {
                inst.properties.insert(key, val.clone());
            }
            cdoc.mark_prop(c, key);
        }
        for slot in self.client_slots.iter_mut().flatten() {
            if let (Some(c), Some(cdoc)) = (slot.map.s2c.get(&server_ref).copied(), slot.doc.as_mut()) {
                if let Some(inst) = cdoc.dom.get_by_ref_mut(c) {
                    inst.properties.insert(key, val.clone());
                }
                cdoc.mark_prop(c, key);
            }
        }
    }

    /// Applies the global View > Mute state across all active and parked
    /// client audio instances.
    pub fn set_muted(&mut self, on: bool) {
        self.game.set_muted(on);
        for slot in self.client_slots.iter_mut().flatten() {
            slot.game.set_muted(on);
        }
    }

    /// Borrows client `idx`'s `Document` between frames (when `self.doc` is
    /// the shown DataModel).
    pub fn client_doc<'a>(&'a self, idx: usize, front_doc: &'a Document) -> Option<&'a Document> {
        if idx >= self.client_count {
            return None;
        }
        if idx == self.active_client {
            if self.showing == Side::Client {
                Some(front_doc)
            } else {
                self.other_doc.as_ref()
            }
        } else {
            self.client_slots.get(idx)?.as_ref()?.doc.as_ref()
        }
    }

    /// The server side's collector counts while its runtime isn't entered:
    /// (unparented instances watched, instances freed so far, instances with
    /// a Lua slot). The self-test's `gc` step reads these.
    pub fn gc_counts(&self) -> (usize, u64, usize) {
        let Some(server) = self.server.as_ref() else { return (0, 0, 0) };
        let (orphans, freed) = server
            .world
            .as_ref()
            .map(|w| (w.orphans.len(), w.freed))
            .unwrap_or_default();
        (orphans, freed, server.runtime.lua_slots())
    }

    /// The id of the DataModel not shown (the server's while the client is).
    pub fn other_doc_id(&self) -> Option<u64> {
        self.other_doc.as_ref().map(|d| d.id)
    }
}

/// KeyCode names for the keys the play session reports to scripts. `all`
/// (no-UI runs, where the editor reserves no key) adds the keys the editor
/// keeps for itself or never reported: F5–F15, Slash.
fn key_name(k: egui::Key, all: bool) -> Option<&'static str> {
    use egui::Key::*;
    if all {
        match k {
            F5 => return Some("F5"),
            F6 => return Some("F6"),
            F7 => return Some("F7"),
            F8 => return Some("F8"),
            F9 => return Some("F9"),
            F10 => return Some("F10"),
            F11 => return Some("F11"),
            F12 => return Some("F12"),
            F13 => return Some("F13"),
            F14 => return Some("F14"),
            F15 => return Some("F15"),
            Slash => return Some("Slash"),
            _ => {}
        }
    }
    Some(match k {
        A => "A",
        B => "B",
        C => "C",
        D => "D",
        E => "E",
        F => "F",
        G => "G",
        H => "H",
        I => "I",
        J => "J",
        K => "K",
        L => "L",
        M => "M",
        N => "N",
        O => "O",
        P => "P",
        Q => "Q",
        R => "R",
        S => "S",
        T => "T",
        U => "U",
        V => "V",
        W => "W",
        X => "X",
        Y => "Y",
        Z => "Z",
        Space => "Space",
        ArrowUp => "Up",
        ArrowDown => "Down",
        ArrowLeft => "Left",
        ArrowRight => "Right",
        Num0 => "Zero",
        Num1 => "One",
        Num2 => "Two",
        Num3 => "Three",
        Num4 => "Four",
        Num5 => "Five",
        Num6 => "Six",
        Num7 => "Seven",
        Num8 => "Eight",
        Num9 => "Nine",
        Enter => "Return",
        Tab => "Tab",
        Escape => "Escape",
        Backspace => "Backspace",
        Delete => "Delete",
        F1 => "F1",
        F2 => "F2",
        F3 => "F3",
        F4 => "F4",
        Comma => "Comma",
        Period => "Period",
        Slash => "Slash",
        Minus => "Minus",
        Equals => "Equals",
        Semicolon => "Semicolon",
        Quote => "Quote",
        OpenBracket => "LeftBracket",
        CloseBracket => "RightBracket",
        Backslash => "BackSlash",
        Backtick => "Backquote",
        PageUp => "PageUp",
        PageDown => "PageDown",
        Home => "Home",
        End => "End",
        Insert => "Insert",
        _ => return None,
    })
}

/// PostSimulation's deltaTime: the rendered frame's in a classic place; under
/// fixed simulation the simulation frames' (k / 60), and none when the
/// frame ran none (Studio 0.749).
fn post_simulation_dt(sim_frames: Option<u32>, dt: f32) -> Option<f64> {
    match sim_frames {
        None => Some(f64::from(dt)),
        Some(0) => None,
        Some(k) => Some(f64::from(k) / rustudio_core::mech::SIM_HZ),
    }
}

/// Runs the three at once when it `is_worth` two threads, else one by one.
fn at_once<A: Send, B: Send, C>(
    is_worth: bool,
    a: impl FnOnce() -> A + Send,
    b: impl FnOnce() -> B + Send,
    here: impl FnOnce() -> C,
) -> (A, B, C) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = is_worth;
        (a(), b(), here())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if !is_worth {
            return (a(), b(), here());
        }
        std::thread::scope(|scope| {
            let (a, b) = (scope.spawn(a), scope.spawn(b));
            let here = here();
            fn made<T>(by: std::thread::ScopedJoinHandle<'_, T>) -> T {
                by.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            }
            (made(a), made(b), here)
        })
    }
}

/// What the GUI and the scripts share about a session, as it starts and ends.
pub(crate) fn reset_gui_share() {
    let mut sh = rustudio_engine::gui::share();
    sh.core_menu_open = false;
    sh.selection_visible = false;
    sh.ui_nav_toggle_disabled = false;
    sh.fullscreen_req = None;
    sh.microprofiler_req = None;
    sh.saved_quality = None;
}

/// The ids a session's DataModel has. A place opened from Roblox plays with
/// its real ones, as in Studio (an unpublished one keeps 0: runtime_ext's
/// DataModel defaults).
pub(crate) fn set_place_ids(doc: &mut Document, live_ids: Option<(u64, u64)>) {
    use rbx_dom_weak::types::Enum;
    let cloud = doc.cloud.clone();
    let root = doc.dom.root_ref();
    let Some(i) = doc.dom.get_by_ref_mut(root) else { return };
    if let Some(o) = cloud {
        i.properties.insert(ustr("PlaceId"), Variant::Int64(o.place_id as i64));
        i.properties.insert(ustr("GameId"), Variant::Int64(o.universe_id as i64));
        i.properties.insert(ustr("CreatorId"), Variant::Int64(o.creator_id as i64));
        i.properties.insert(
            ustr("CreatorType"),
            Variant::Enum(Enum::from_u32(o.creator_type.enum_value())),
        );
        i.properties.insert(ustr("PlaceVersion"), Variant::Int32(o.version as i32));
    }
    // Direct live joins have no REST CloudOrigin. Their session still
    // supplies the published identity required by game initialization.
    if let Some((universe, place)) = live_ids {
        i.properties.insert(ustr("PlaceId"), Variant::Int64(place as i64));
        i.properties.insert(ustr("GameId"), Variant::Int64(universe as i64));
    }
}

/// A Player of a session on `doc`'s place, with nothing in it. `account`:
/// the signed-in account it is, when it is one.
fn new_player(doc: &Document, name: String, display_name: String, user_id: i64, account: Option<u64>) -> InstanceBuilder {
    let mut player = InstanceBuilder::new("Player")
        .with_name(name)
        .with_property("DisplayName", display_name)
        .with_property("UserId", user_id);
    // Signed in (single-client Play): the account's AccountAge, verified badge and membership,
    // as a signed-in Studio's Play gives its local player (players_chat).
    if let Some(uid) = account.map(|uid| uid as i64) {
        let id = rustudio_engine::runtime::domains::players_chat::account_identity(uid, std::time::Duration::ZERO);
        if let Some(id) = id {
            player = player
                .with_property("AccountAge", Variant::Int32(id.account_age))
                .with_property("HasVerifiedBadge", id.verified)
                // Enum.MembershipType: None 0, Premium 4.
                .with_property(
                    "MembershipType",
                    Variant::Enum(rbx_dom_weak::types::Enum::from_u32(if id.premium { 4 } else { 0 })),
                )
                .with_property("CharacterAppearanceId", Variant::Int64(uid));
        }
    }
    // The Player takes StarterPlayer's camera and control settings (Roblox docs, StarterPlayer).
    if let Some(sp) = doc.find_child(doc.dom.root_ref(), "StarterPlayer") {
        for (from, to) in mech::STARTER_PLAYER_TO_PLAYER {
            if let Some(v) = doc.prop(sp, from) {
                player = player.with_property(*to, v);
            }
        }
    }
    player
}

fn new_side(mode: RunMode, side: Side, peer: bool, signal_mode: SignalMode) -> Result<SideState, String> {
    let runtime = Runtime::new()?;
    runtime
        .install_side()
        .map_err(|e| rustudio_engine::runtime::describe_error(&e))?;
    rustudio_core::load_trace::mark("runtime: side installed");
    // --fixed-dt: this side's math.random / Random.new seeds, not the
    // VM's address and the time (crates/rustudio-core/src/sim_clock.rs).
    rustudio_engine::lua_bridge::seed_vm(&runtime.lua, if side == Side::Server { 1 } else { 2 });
    let mut world = World::new(Document::empty(), mode);
    world.doc = None;
    world.side = side;
    world.client_joined = side != Side::Client;
    world.has_peer = peer;
    if side == Side::Client && mode == RunMode::Play {
        world.loading_scripts = Some(Vec::new());
    }
    world.signal_mode = signal_mode;
    Ok(SideState {
        runtime,
        world: Some(world),
    })
}

impl Game {
    pub fn is_playing(&self) -> bool {
        self.play.is_some()
    }

    /// Runs a full Luau garbage collection pass + orphan DOM sweep on any active
    /// Play VMs to reclaim transient script allocations and destroyed zone parts
    /// under iOS/mobile memory pressure. Must be called outside a play tick
    /// (when the shown document is in `self.doc`).
    pub fn trim_play_memory(&mut self) {
        let can_gc = self
            .play
            .as_ref()
            .is_some_and(|s| s.presentation.is_none() && s.server.is_some());
        if !can_gc {
            return;
        }
        self.server_front();
        self.trim_play_memory_server_front();
        self.shown_front();
    }

    /// Same as [`Self::trim_play_memory`], assuming `self.server_front()` is
    /// already active (e.g. inside `tick_play`).
    fn trim_play_memory_server_front(&mut self) {
        let can_gc = self
            .play
            .as_ref()
            .is_some_and(|s| s.presentation.is_none() && s.server.is_some());
        if !can_gc {
            return;
        }
        let (client_count, viewed_client, pinned_players, pinned_models) = self
            .play
            .as_ref()
            .map(|s| {
                (
                    s.client_count,
                    s.viewed_client,
                    s.all_players().into_iter().collect::<HashSet<Ref>>(),
                    s.all_player_character_models().into_iter().collect::<HashSet<Ref>>(),
                )
            })
            .unwrap_or_default();
        let mut more = false;
        self.with_side(Side::Server, |rt, _, map| {
            rt.gc_collect();
            for _ in 0..4 {
                let freed = rt.collect(
                    &|r| pinned_players.contains(&r) || pinned_models.contains(&r) || map.s2c.contains_key(&r),
                    60_000,
                );
                map.forget_collected_server(&freed);
                let cut = rt.world_mut().is_some_and(|w| w.gc_cut);
                if !cut {
                    return;
                }
            }
            more = true;
        });
        for idx in 0..client_count {
            self.swap_client(idx);
            self.with_side(Side::Client, |rt, _, map| {
                rt.gc_collect();
                for _ in 0..4 {
                    let freed = rt.collect(&|r| map.client_pinned(r), 60_000);
                    map.forget_collected_client(&freed);
                    let cut = rt.world_mut().is_some_and(|w| w.gc_cut);
                    if !cut {
                        return;
                    }
                }
                more = true;
            });
        }
        if client_count > 0 {
            self.swap_client(viewed_client);
        }
        if more {
            if let Some(s) = self.play.as_mut() {
                s.gc_more = true;
            }
        }
    }

    /// The edit document Play keeps while it runs (the plugin host's).
    /// The edit document Play keeps aside while it runs.
    pub fn play_saved_doc(&self) -> Option<&Document> {
        self.play.as_ref()?.saved_doc.as_ref()
    }

    pub fn play_saved_doc_mut(&mut self) -> Option<&mut Document> {
        self.play.as_mut()?.saved_doc.as_mut()
    }

    /// True when multi-client Play is running with detached OS Client windows
    /// (Main Studio window = Server; Clients 0..N-1 = separate OS windows).
    pub fn is_multi_window(&self) -> bool {
        self.play.as_ref().is_some_and(|s| s.multi_window)
    }

    /// Returns which client index currently receives live keyboard/mouse/audio
    /// focus (`None` when the Server window is focused or in Run mode).
    pub fn focused_play_client(&self) -> Option<usize> {
        let s = self.play.as_ref()?;
        if s.mode != RunMode::Play || s.client_count == 0 {
            return None;
        }
        if s.multi_window {
            s.focused_client.filter(|&i| i < s.client_count)
        } else if s.showing == Side::Client {
            Some(s.viewed_client.min(s.client_count - 1))
        } else {
            None
        }
    }

    /// Updates which Client OS window owns focus in `multi_window` mode
    /// (`None` when the main Server window is focused). Must be called on the
    /// live simulation `Game` (worker or direct).
    pub(crate) fn set_focused_client(&mut self, next: Option<usize>) {
        let Some((client_count, old)) = self
            .play
            .as_ref()
            .filter(|s| s.multi_window)
            .map(|s| (s.client_count, s.focused_client))
        else {
            return;
        };
        let next = next.filter(|&i| i < client_count);
        if old == next {
            return;
        }
        self.server_front();
        if let Some(old_idx) = old {
            self.release_client_keys(old_idx);
        }
        if let Some(s) = self.play.as_mut() {
            s.showing = Side::Server;
            s.focused_client = next;
            s.direct_focused_client = next;
            if let Some(idx) = next {
                s.viewed_client = idx;
            }
        }
        self.sync_audio_mutes();
        self.shown_front();
    }

    /// Releases any held keys on client `idx` (requires `server_front()` active)
    /// so losing focus to Server or another Client never leaves it walking.
    fn release_client_keys(&mut self, idx: usize) {
        self.swap_client(idx);
        let released: Vec<(String, bool)> = self
            .play
            .as_mut()
            .map(|s| {
                let prev = std::mem::take(&mut s.keys_prev);
                let proc_set = std::mem::take(&mut s.keys_processed);
                s.mouse_delta = glam::Vec2::ZERO;
                s.mouse_moved = false;
                s.wheel.clear();
                prev.into_iter()
                    .map(|k| {
                        let p = proc_set.contains(&k);
                        (k, p)
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !released.is_empty() {
            self.with_side(Side::Client, |rt, _, _| {
                if let Some(mut w) = rt.world_mut() {
                    w.keys_down.clear();
                }
                for (k, processed) in released {
                    let s = |x: &str| Value::String(rt.lua.create_string(x).expect("lua string"));
                    rt.spawn_global(
                        "__rs_input_event",
                        vec![
                            s("End"),
                            s("Keyboard"),
                            s(&k),
                            Value::Number(0.0),
                            Value::Number(0.0),
                            Value::Number(0.0),
                            Value::Number(0.0),
                            Value::Number(0.0),
                            Value::Boolean(processed),
                            Value::Number(0.0),
                        ],
                    );
                }
                rt.dispatch();
            });
        }
    }

    /// Other characters' pose LOD for a client: Roblox's animation LOD
    /// (`client_joints::lod_stride`), except in fixed-step runs (every rig
    /// every frame, deterministic) and for a multi-window Play's unfocused
    /// background client.
    fn client_lod(fixed_dt: bool, multi_window: bool, focused: bool) -> rustudio_physics::client_joints::Lod {
        use rustudio_physics::client_joints::Lod;
        match (fixed_dt, multi_window && !focused) {
            (true, _) => Lod::Off,
            (false, true) => Lod::Background,
            (false, false) => Lod::Roblox,
        }
    }

    /// A client's `Workspace.CurrentCamera` (or its `Camera`).
    fn doc_camera(cd: &Document) -> Option<Ref> {
        let ws = cd.workspace()?;
        match cd.prop(ws, "CurrentCamera") {
            Some(Variant::Ref(r)) if cd.exists(r) => Some(r),
            _ => cd.find_child(ws, "Camera"),
        }
    }

    /// The camera other characters' animation LOD measures from: the shown
    /// client's camera (its CFrame and FieldOfView) over the viewport.
    pub(super) fn lod_view(&self) -> Option<rustudio_physics::client_joints::LodView> {
        let cd = self.play.as_ref()?.other_doc.as_ref()?;
        let cam = Self::doc_camera(cd)?;
        let xf = rustudio_render::scene::xform_of(cd, cam)?;
        let fov = f32_of(cd.prop(cam, "FieldOfView")).unwrap_or(mech::FOV_DEG);
        let r = self.viewport_rect;
        Some(rustudio_physics::client_joints::LodView {
            pos: xf.pos,
            rot: xf.rot,
            fov_y: fov.to_radians(),
            aspect_hw: if r.width() > 0.0 { r.height() / r.width() } else { 9.0 / 16.0 },
        })
    }

    /// Reads a client's `Workspace.CurrentCamera` into a render `Camera`.
    pub(crate) fn camera_from_doc(cd: &Document) -> Option<Camera> {
        let cam = Self::doc_camera(cd)?;
        let xf = rustudio_render::scene::xform_of(cd, cam)?;
        let fov = f32_of(cd.prop(cam, "FieldOfView")).unwrap_or(mech::FOV_DEG);
        let ortho = (rustudio_render::scene::enum_u32(cd.prop(cam, "ProjectionType")) == Some(1)).then(|| {
            (
                f32_of(cd.prop(cam, "OrthographicSize")).unwrap_or(35.0),
                rustudio_render::scene::enum_u32(cd.prop(cam, "OrthographicMode")).unwrap_or(0),
            )
        });
        let stretch = f32_of(cd.prop(cam, "ViewStretch")).unwrap_or(1.0);
        let fov_mode = rustudio_render::scene::enum_u32(cd.prop(cam, "FieldOfViewMode")).unwrap_or(0);
        let mut out = Camera::default();
        out.ortho = ortho;
        out.stretch = stretch;
        out.fov_mode = fov_mode;
        let look = -xf.rot.z_axis;
        out.pos = xf.pos;
        out.set_rotation(xf.rot);
        out.focus = xf.pos + look * 10.0;
        out.fov_deg = fov;
        out.mode = CameraMode::Fly;
        Some(out)
    }

    /// True while the editor shows the client of a Play session: mouse and
    /// keys go to the game's scripts.
    pub fn play_game_input(&self) -> bool {
        self.play.as_ref().is_some_and(|p| {
            p.mode == RunMode::Play && p.showing == Side::Client && !p.multi_window
        })
    }

    /// True while a Play session drives a character.
    pub fn play_has_character(&self) -> bool {
        self.play.as_ref().is_some_and(|p| {
            p.mode == RunMode::Play && p.presentation.as_ref().map_or_else(
                || p.character.as_ref().is_some_and(|c| !c.dead), |p| p.has_character,
            )
        })
    }

    /// Puts the server DataModel in `self.doc` (the active/viewed client one in `other_doc`).
    pub(super) fn server_front(&mut self) {
        if let Some(s) = self.play.as_mut() {
            if s.showing == Side::Client {
                if let Some(other) = s.other_doc.as_mut() {
                    std::mem::swap(&mut self.doc, other);
                }
            }
        }
    }

    /// Undoes `server_front`, restoring `viewed_client` into the active slot
    /// first so `self.doc` always shows the user's selected Server or Client.
    pub(super) fn shown_front(&mut self) {
        if let Some(s) = self.play.as_mut() {
            let v = s.viewed_client;
            s.swap_client(v);
            if s.showing == Side::Client {
                if let Some(other) = s.other_doc.as_mut() {
                    std::mem::swap(&mut self.doc, other);
                }
            }
        }
    }

    /// Swaps client slot `idx` into `PlaySession`'s active fields (requires
    /// `server_front()` to be active).
    pub(super) fn swap_client(&mut self, idx: usize) {
        if let Some(s) = self.play.as_mut() {
            s.swap_client(idx);
        }
    }

    /// Switches the editor between the server's and the client's DataModel.
    pub fn show_play_side(&mut self, side: Side, host: &mut dyn GameHost) {
        let client_idx = self.play.as_ref().map(|s| s.viewed_client).unwrap_or(0);
        self.show_play_target(side, client_idx, host);
    }

    /// Switches the editor to a specific client's DataModel (`0..client_count`).
    pub fn show_play_client(&mut self, client_idx: usize, host: &mut dyn GameHost) {
        self.show_play_target(Side::Client, client_idx, host);
    }

    /// Switches the editor to `Server` or `Client(client_idx)`.
    pub fn show_play_target(&mut self, side: Side, client_idx: usize, host: &mut dyn GameHost) {
        if self.play_thread.is_some() {
            self.show_worker_target(side, client_idx, host);
            return;
        }
        let Some((client_count, old_showing, old_client, multi_window)) = self
            .play
            .as_ref()
            .map(|s| (s.client_count, s.showing, s.viewed_client, s.multi_window))
        else {
            return;
        };
        if client_count == 0 || (multi_window && side == Side::Client) {
            return;
        }
        let target_client = client_idx.min(client_count.saturating_sub(1));
        if old_showing == side && (side == Side::Server || old_client == target_client) {
            return;
        }
        if old_showing == Side::Server && side == Side::Client {
            if let Some(s) = self.play.as_mut() {
                s.server_cam = self.cam.clone();
            }
        }
        self.server_front();
        // Release any keys held on the previously focused client so switching to
        // Server view (or another client) never leaves that character walking.
        if old_showing == Side::Client && (side == Side::Server || target_client != old_client) {
            self.release_client_keys(old_client);
        }
        if let Some(s) = self.play.as_mut() {
            s.showing = side;
            if side == Side::Client {
                s.viewed_client = target_client;
            }
        }
        self.sync_audio_mutes();
        self.shown_front();
        if old_showing == Side::Client && side == Side::Server {
            if let Some(cam) = self.play.as_ref().map(|s| s.server_cam.clone()) {
                self.cam = cam;
            }
        }
        self.doc.selection.clear();
        let _ = self.doc.marks_for(rustudio_core::doc::Reader::RenderSnapshot);
        self.scene = rustudio_render::scene::Scene::default();
        host.document_changed(&self.doc);
    }

    /// In non-threaded Play (`RUSTUDIO_PLAY_WORKER=0` / `--fixed-dt`), the
    /// editor mutates `self.doc` directly between frames. Forward those marks
    /// into replication and Luau `.Changed` signals so Server/Client edits
    /// behave identically to threaded Play. Client windows show copies: what
    /// was changed there goes to that client's own DataModel.
    fn flush_direct_editor_edits(&mut self) {
        let client_edits = self.play.as_mut().map(PlaySession::take_client_window_edits).unwrap_or_default();
        self.apply_client_window_edits(client_edits);
        let Some(showing) = self.play.as_ref().map(|s| s.showing) else {
            return;
        };
        if self.play.as_ref().is_some_and(|s| s.sent_selection != self.doc.selection) {
            let selection = self.doc.selection.clone();
            self.with_play_side(showing, |rt, _, _| apply_doc_edits(rt, vec![EditorEdit::Select(selection)]));
            self.note_shown_selection();
        }
        let marks = self.doc.marks_for(rustudio_core::doc::Reader::RenderSnapshot);
        let rustudio_core::doc::Marks::Some(marks) = marks else {
            return;
        };
        if marks.is_empty() {
            return;
        }
        let mut seen_props = rustc_hash::FxHashSet::default();
        let mut seen_tree = rustc_hash::FxHashSet::default();
        let mut prop_changes: Vec<(Ref, rbx_dom_weak::Ustr)> = Vec::new();
        let mut tree_changes: Vec<(Ref, bool)> = Vec::new();
        for mark in marks {
            match mark {
                rustudio_core::doc::Mark::Prop(r, key) if seen_props.insert((r, key)) => {
                    prop_changes.push((r, key));
                }
                rustudio_core::doc::Mark::Tree(r) if seen_tree.insert(r) => {
                    tree_changes.push((r, self.doc.exists(r)));
                }
                _ => {}
            }
        }
        if prop_changes.is_empty() && tree_changes.is_empty() {
            return;
        }
        if showing == Side::Server {
            for &(r, key) in &prop_changes {
                if key == "Name" {
                    self.record(RepOp::Name(r));
                } else {
                    self.record(RepOp::Prop(r, key.to_string()));
                }
            }
            for &(r, exists) in &tree_changes {
                if exists {
                    self.record(RepOp::Parent(r));
                } else {
                    self.record(RepOp::Destroy(r));
                }
            }
        }
        self.server_front();
        self.with_side(showing, |rt, _, _| {
            for &(r, key) in &prop_changes {
                rt.notify_prop(r, key.as_str());
            }
            rt.dispatch();
        });
        self.shown_front();
    }

    /// The shown DataModel knows its selection (a plugin in it may just have
    /// changed it itself).
    fn note_shown_selection(&mut self) {
        if let Some(s) = self.play.as_mut().filter(|s| s.sent_selection != self.doc.selection) {
            s.sent_selection.clone_from(&self.doc.selection);
        }
    }

    /// Applies Client windows' edits (`(client_id, edits)`) to those clients.
    pub(crate) fn apply_client_window_edits(&mut self, client_edits: Vec<(u64, Vec<EditorEdit>)>) {
        if client_edits.is_empty() {
            return;
        }
        self.server_front();
        let prev = self.play.as_ref().map_or(0, |s| s.active_client);
        for (cid, edits) in client_edits {
            let idx = self
                .play
                .as_ref()
                .and_then(|s| s.client_ids.iter().position(|&id| id == cid));
            if let Some(idx) = idx {
                self.swap_client(idx);
                self.with_side(Side::Client, |rt, _, _| apply_doc_edits(rt, edits));
            }
        }
        self.swap_client(prev);
        self.shown_front();
    }

    /// Runs `f` with one side's runtime entered (its DataModel lent to Lua).
    /// `peer` is the other side's DataModel. Must be called with the server
    /// in front. Output is tagged with the side.
    pub(crate) fn with_side<R>(
        &mut self,
        side: Side,
        f: impl FnOnce(&Runtime, Option<&Document>, &mut RepMap) -> R,
    ) -> Option<R> {
        self.with_side_physics(side, |rt, peer, map, _| f(rt, peer, map))
    }

    /// Runs `f` with the client runtime entered and direct mutable access to
    /// `ClientJoints` plus `(player, is_guest_classic)` so the pre-`Character + 1`
    /// render-step hook can apply `CameraRelative` yaw and re-pose welded
    /// assemblies without leaving the client runtime.
    fn with_client_and_joints<R>(
        &mut self,
        f: impl FnOnce(
            &Runtime,
            Option<&Document>,
            &mut RepMap,
            &mut rustudio_physics::client_joints::ClientJoints,
            Ref,
            bool,
        ) -> R,
    ) -> Option<R> {
        let s = self.play.as_mut()?;
        let guest_yaw_sync = s.server.is_none() && !s.authority.server;
        let player = s.player;
        let c = s.client.as_mut()?;
        let mut w = c.world.take()?;
        w.doc = Some(s.other_doc.take()?);
        c.runtime.enter(w);
        let r = f(&c.runtime, Some(&self.doc), &mut s.map, &mut s.client_joints, player, guest_yaw_sync);
        let mut w = c.runtime.leave();
        s.other_doc = w.doc.take();
        let out = std::mem::take(&mut w.output);
        c.world = Some(w);
        let tag = self
            .play
            .as_ref()
            .map(|s| s.client_tag.clone())
            .unwrap_or_else(|| "Client".to_string());
        let in_session = self.play.is_some();
        for (level, text) in out {
            if in_session {
                self.push_log(level, format!("[{tag}] {text}"));
            } else {
                self.push_log(level, text);
            }
        }
        Some(r)
    }

    fn with_side_physics<R>(
        &mut self,
        side: Side,
        f: impl FnOnce(&Runtime, Option<&Document>, &mut RepMap, Option<&Physics>) -> R,
    ) -> Option<R> {
        let s = self.play.as_mut()?;
        let (result, output) = match side {
            Side::Server => {
                let server = s.server.as_mut()?;
                let mut w = server.world.take()?;
                w.doc = Some(std::mem::replace(&mut self.doc, Document::placeholder()));
                server.runtime.enter(w);
                let r = f(&server.runtime, s.other_doc.as_ref(), &mut s.map, s.physics.0.as_deref());
                let mut w = server.runtime.leave();
                self.doc = w.doc.take().expect("server document returned");
                let out = std::mem::take(&mut w.output);
                server.world = Some(w);
                (r, out)
            }
            Side::Client => {
                let c = s.client.as_mut()?;
                let mut w = c.world.take()?;
                w.doc = Some(s.other_doc.take()?);
                c.runtime.enter(w);
                let r = f(&c.runtime, Some(&self.doc), &mut s.map, s.physics.0.as_deref());
                let mut w = c.runtime.leave();
                s.other_doc = w.doc.take();
                let out = std::mem::take(&mut w.output);
                c.world = Some(w);
                (r, out)
            }
        };
        let tag = match side {
            Side::Server => "Server".to_string(),
            Side::Client => self
                .play
                .as_ref()
                .map(|s| s.client_tag.clone())
                .unwrap_or_else(|| "Client".to_string()),
        };
        // Run has only a server, and Studio still marks its lines Server
        // (the green bar).
        let in_session = self.play.is_some();
        for (level, text) in output {
            if in_session {
                self.push_log(level, format!("[{tag}] {text}"));
            } else {
                self.push_log(level, text);
            }
        }
        Some(result)
    }

    fn server_world(&mut self) -> Option<&mut World> {
        self.play.as_mut()?.server.as_mut()?.world.as_mut()
    }

    fn client_world(&mut self) -> Option<&mut World> {
        self.play.as_mut()?.client.as_mut()?.world.as_mut()
    }

    fn record(&mut self, op: RepOp) {
        if let Some(w) = self.server_world() {
            w.record(op);
        }
    }

    pub fn start_play(&mut self, mode: RunMode, host: &mut dyn GameHost, clear_output: bool, live_ids: Option<(u64, u64)>) {
        let count = if mode == RunMode::Play { 1 } else { 0 };
        self.start_play_with_clients(mode, count, false, None, None, host, clear_output, live_ids);
    }

    /// Starts a Local Server + `client_count` Players test session (Studio's
    /// "Server & Clients", 0..=8 clients: `Player1`..`PlayerN`, `UserId -1..-N`).
    pub fn start_play_multi(
        &mut self,
        client_count: usize,
        host: &mut dyn GameHost,
        clear_output: bool,
        live_ids: Option<(u64, u64)>,
    ) {
        let count = client_count.min(8);
        self.start_play_with_clients(RunMode::Play, count, true, None, None, host, clear_output, live_ids);
    }

    /// Starts Play Solo (`multi_client = false`, preserving signed-in account,
    /// avatar + 3 s refresh respawn, and `play_here`) with `0` in-process client
    /// VMs, ready for a single parallel `LocalClientWorker` slot.
    pub(crate) fn start_play_solo_hosted(
        &mut self,
        mode: RunMode,
        host: &mut dyn GameHost,
        clear_output: bool,
        live_ids: Option<(u64, u64)>,
    ) {
        self.start_play_with_clients(
            mode,
            0,
            false,
            Some(1),
            None,
            host,
            clear_output,
            live_ids,
        );
    }

    /// Starts a Local Server with `0` in-process client VMs for parallel
    /// `LocalClientWorker` threads, reporting the true `announced_clients`
    /// count in the startup banner.
    pub(crate) fn start_play_multi_hosted(
        &mut self,
        announced_clients: usize,
        host: &mut dyn GameHost,
        clear_output: bool,
        live_ids: Option<(u64, u64)>,
    ) {
        self.start_play_with_clients(
            RunMode::Play,
            0,
            true,
            Some(announced_clients),
            None,
            host,
            clear_output,
            live_ids,
        );
    }

    /// Starts a Local Server + multi-client session with explicit `UserId`s
    /// (e.g. `1..=N` for multi-client parity harnesses).
    pub fn start_play_multi_with_user_ids(
        &mut self,
        user_ids: &[i64],
        host: &mut dyn GameHost,
        clear_output: bool,
        live_ids: Option<(u64, u64)>,
    ) {
        let count = user_ids.len().min(8);
        self.start_play_with_clients(RunMode::Play, count, true, None, Some(&user_ids[..count]), host, clear_output, live_ids);
    }

    #[allow(clippy::too_many_arguments)]
    fn start_play_with_clients(
        &mut self,
        mode: RunMode,
        client_count: usize,
        multi_client: bool,
        announced_clients: Option<usize>,
        custom_user_ids: Option<&[i64]>,
        host: &mut dyn GameHost,
        clear_output: bool,
        live_ids: Option<(u64, u64)>,
    ) {
        if self.play.is_some() {
            return;
        }
        self.edit_audio.stop_playback();
        // (a hosted start's clients are on their way already, with what their
        // saved settings put here: `spawn_play_worker_common` reset it)
        if announced_clients.is_none() {
            reset_gui_share();
        }
        // Enable (or disable) disk-persisted UserGameSettings BEFORE creating
        // the Server/Client runtimes so `domains::services::install` hydrates
        // `user-game-settings.json` (SavedQualityLevel, ControlMode, etc.) on
        // the very first Play session.
        rustudio_engine::runtime::domains::services::set_keep_game_settings(self.keep_game_settings);
        rustudio_core::load_trace::mark("play: start asked");
        rustudio_core::log::reset_play_log_mirror();
        // A play-testing teleport plays its destination instead of the edit
        // document, and its player arrives with the teleport's data.
        let teleport = self.teleport_to.take();
        rustudio_engine::play_teleport::clear_request();
        rustudio_engine::play_teleport::set_in_flight(false);
        rustudio_engine::play_teleport::set_arrival(teleport.as_ref().map(|t| t.arrival.clone()));
        // A teleport's destination plays with its own ids (not a Team Create
        // session's); the first Play records where the session began.
        let live_ids = match &teleport {
            Some(t) => Some((t.universe_id, t.place_id)),
            None => {
                self.play_origin = live_ids;
                live_ids
            }
        };
        // rustudio's per-session physics options (solver, spin guard, client
        // link): RUSTUDIO_* env, else the saved option, read once per Play.
        let solver = rustudio_core::rustudio_settings::latch_for_play();
        // Studio Settings > Output > Clear Output On Start, for runs a person
        // drives (harness logs and --log keep everything).
        if clear_output {
            self.log.clear();
            self.log_cleared = true;
            self.log_drained = 0;
        }
        // The local player is the signed-in account (identity and avatar),
        // as in Studio: a session check still running at Play is waited for.
        if mode == RunMode::Play && !multi_client {
            // Wait for the signed-in user's avatar before scripts start, even
            // when CharacterAutoLoads is false: scripts commonly call
            // Players:GetHumanoidDescriptionFromUserId in PlayerAdded for lobby
            // or class-preview rigs.
            for (level, text) in self.account.settle_for_play(std::time::Duration::from_secs(20), true) {
                self.push_log(level, text);
            }
        }
        let two = mode == RunMode::Play && (client_count > 0 || multi_client || announced_clients.is_some());
        // From before any script runs until the session ends: no local files
        // as place content (assets::place_content_allowed).
        let scripts_running = rustudio_core::assets::ScriptsRunning::new();
        // Cloud data stays in memory for any published place but the
        // scratch experience (domains::data::local_mode_for).
        let universe = live_ids
            .map(|(u, _)| u)
            .or_else(|| self.doc.cloud.as_ref().map(|o| o.universe_id))
            .unwrap_or(0);
        rustudio_engine::runtime::domains::data::PLAY_UNIVERSE
            .store(universe, std::sync::atomic::Ordering::Relaxed);
        let local_data = rustudio_engine::runtime::domains::data::local_mode_for(universe);
        if local_data && universe != 0 && !rustudio_engine::runtime::domains::data::has_local_backend() {
            let reason = if rustudio_core::experience_security::studio_access_to_apis_allowed_for(universe) == Some(false) {
                "Enable Studio Access to API Services is off in Experience Settings"
            } else {
                "Studio Settings > rustudio > Use live DataStores or Experience Settings > Security > Enable Studio Access to API Services uses its real data"
            };
            self.push_log(
                rustudio_core::log::Level::Warn,
                format!(
                    "DataStores, MemoryStores and Messaging stay in memory for this Play \
                     (universe {universe}: {reason})"
                ),
            );
        } else if !local_data && universe != 0 && !rustudio_engine::runtime::domains::data::has_local_backend() {
            self.info("DataStores: live");
        }
        let play_doc = teleport.as_ref().map_or(&self.doc, |destination| &destination.doc);
        let signal_mode = SignalMode::of(play_doc);
        let authority = rustudio_core::authority::effective(play_doc);
        let mut server = match new_side(mode, Side::Server, two, signal_mode) {
            Ok(s) => s,
            Err(e) => {
                self.error(format!("Could not start the Luau runtime: {e}"));
                return;
            }
        };
        let mut client_sides: Vec<SideState> = Vec::with_capacity(client_count);
        for idx in 0..client_count {
            match new_side(mode, Side::Client, true, signal_mode) {
                Ok(c) => {
                    // Distinct deterministic random seed per client VM in --fixed-dt runs.
                    rustudio_engine::lua_bridge::seed_vm(&c.runtime.lua, 2 + idx as u64);
                    client_sides.push(c);
                }
                Err(e) => {
                    self.error(format!("Could not start client {} runtime: {e}", idx + 1));
                    return;
                }
            }
        }
        rustudio_core::load_trace::mark("play: runtimes made");
        // Start account identity fetch early so create_player never blocks on HTTP.
        if !multi_client {
            if let Some(uid) = self.account.user_id() {
                rustudio_engine::runtime::domains::players_chat::prefetch_account_identity(uid as i64);
            }
        }
        // (the destination stands in for the edit document until the
        // session's copy is made; the edit document is what Stop brings back)
        let mut edit_doc = teleport.map(|t| std::mem::replace(&mut self.doc, t.doc));
        let is_teleport = edit_doc.is_some();
        let base_title = self.doc.title.clone();
        let label = if two { "Play" } else { "Run" };
        let (mut server_doc, edit_to_server, server_is_edit_identity) = if self.is_play_worker_game {
            // The PlayWorker already received an independent COW copy of the
            // edit document and discards its own `saved_doc` right after
            // startup, so reuse it in place: avoids cloning 200k+ instances a
            // second time and preserves exact Ref identity for Edit → Server.
            let taken = std::mem::replace(&mut self.doc, Document::placeholder());
            (
                taken.into_play_doc(format!("{base_title} ({label}: Server)")),
                None,
                !is_teleport,
            )
        } else {
            let (doc, map) = self
                .doc
                .clone_for_play_mapped(format!("{base_title} ({label}: Server)"));
            (doc, (!is_teleport).then_some(map), false)
        };
        // On iOS/Android, spill the paused edit document's property payloads to
        // app-private persistent storage (`paths::state()`, never `paths::cache()`
        // which Android's OS cache cleaner can sweep mid-Play) before client_doc,
        // Physics, and Luau VMs allocate, while keeping every instance & Ref
        // intact for Team Create. Skip inside `PlayWorker` where the worker's
        // `saved_doc` DOM is immediately discarded after startup.
        #[cfg(any(target_os = "ios", target_os = "android"))]
        let spilled_saved_blobs = if !self.is_play_worker_game {
            static SPILL_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
            let seq = SPILL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let spill_path = rustudio_core::paths::state()
                .join(format!("play-saved-doc-{}-{seq}.spill", std::process::id()));
            let doc_to_spill = edit_doc.as_mut().unwrap_or(&mut self.doc);
            if doc_to_spill.dom.len() > 2000 {
                match doc_to_spill.spill_heavy_blobs(&spill_path) {
                    Ok(s) => {
                        rustudio_core::platform::log_memory(&format!(
                            "play: spilled {} MiB of saved_doc blobs ({} props, kept {})",
                            s.total_bytes >> 20,
                            s.spilled_props,
                            s.kept_props,
                        ));
                        Some(s)
                    }
                    Err(e) => {
                        rustudio_core::platform::log_memory(&format!("play: failed to spill saved_doc blobs: {e}"));
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        let spilled_saved_blobs: Option<rustudio_core::doc::SpilledBlobs> = None;
        rustudio_core::platform::log_memory("play: after server_doc + spill");
        // Roblox's default PlayerModule, PlayerScriptsLoader and
        // RbxCharacterSounds join StarterPlayerScripts, as Studio does.
        // Every Roblox DataModel has these services, even when the file
        // doesn't list them (a place saved with only a Workspace).
        // Workspace (with Terrain and a CurrentCamera) and the other services
        // exist before any script runs, as in every Roblox DataModel.
        server_doc.ensure_services();
        // Players starts empty, as in Studio's Play: a live Team Create
        // DataModel holds the collaborators' Player objects (a live Place A session:
        // Players.testuser1), and copied along they were a phantom first
        // player that Place A's match spawned and placed instead of the real one.
        if let Some(players) = server_doc.find_child(server_doc.dom.root_ref(), "Players") {
            let stale: Vec<_> = server_doc
                .dom
                .get_by_ref(players)
                .map(|i| i.children().to_vec())
                .unwrap_or_default()
                .into_iter()
                .filter(|c| server_doc.dom.get_by_ref(*c).is_some_and(|i| i.class == "Player"))
                .collect();
            for c in stale {
                server_doc.dom.destroy(c);
            }
        }
        set_place_ids(&mut server_doc, live_ids);
        rustudio_core::load_trace::mark("play: server DataModel copied");
        let mut defaults = if two && self.default_player_scripts {
            match rustudio_core::default_scripts::insert_player_scripts(&mut server_doc) {
                Ok(added) => added,
                Err(error) => {
                    self.error(format!("Could not load Studio PlayerModule for Play: {error}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        match rustudio_core::default_scripts::insert_platform_libraries(&mut server_doc) {
            Ok(libs) => defaults.extend(libs),
            Err(error) => {
                self.warn(format!("Could not load Roblox PlatformLibraries for Play: {error}"));
            }
        }
        // Tools saved in an NPC's hand: gripped as the session's DataModel loads (Handle
        // CanCollide false, tool_grip.rs), before the client's copy is made from it.
        rustudio_engine::tool_grip::grip_at_load(&mut server_doc);
        // Ensure RobloxReplicatedStorage + version RemoteFunctions exist before
        // initial_client so SettingsHub's GetServerVersionBlocking() maps 1:1.
        if two && rustudio_core::rustudio_settings::core_scripts() {
            let root = server_doc.dom.root_ref();
            let rrs = server_doc
                .find_child(root, "RobloxReplicatedStorage")
                .unwrap_or_else(|| {
                    server_doc
                        .dom
                        .insert(root, InstanceBuilder::new("RobloxReplicatedStorage").with_name("RobloxReplicatedStorage"))
                });
            for rf_name in ["GetServerVersion", "GetServerChannel"] {
                if server_doc.find_child(rrs, rf_name).is_none() {
                    server_doc
                        .dom
                        .insert(rrs, InstanceBuilder::new("RemoteFunction").with_name(rf_name));
                }
            }
        }
        let client_ids: Vec<u64> = if multi_client {
            (0..client_count).map(|i| (i + 1) as u64).collect()
        } else if client_count > 0 {
            vec![1]
        } else {
            Vec::new()
        };
        // Clients joined with given user ids (headless, no account) are all
        // named "Player", as Roblox names such a client (REE
        // tools/parity/expected/loopback/clients_relay.txt "me 2 Player",
        // clients_wire.txt); a local test's are Player1..PlayerN.
        let client_names: Vec<String> = if multi_client {
            if custom_user_ids.is_some() {
                vec!["Player".to_string(); client_count]
            } else {
                (0..client_count).map(|i| format!("Player{}", i + 1)).collect()
            }
        } else {
            Vec::new()
        };
        let client_user_ids: Vec<i64> = if let Some(ids) = custom_user_ids {
            ids.to_vec()
        } else if multi_client {
            (0..client_count).map(|i| -(i as i64 + 1)).collect()
        } else {
            Vec::new()
        };
        rustudio_engine::runtime::domains::world::part::make_explicit_surface_joints_in_doc(&mut server_doc);
        let streams = two && replicate::streaming_enabled(&server_doc);
        let mut streaming_index =
            (streams && client_count > 0).then(|| replicate::StreamingIndex::shared(&server_doc));
        let mut client_docs: Vec<(Document, RepMap, CoreScriptsLoad)> = Vec::with_capacity(client_count);
        for idx in 0..client_count {
            let tag = if multi_client {
                client_names[idx].as_str()
            } else {
                "Client"
            };
            let (mut cdoc, mut map) = replicate::initial_client_for_with_index(
                &server_doc,
                format!("{base_title} ({label}: {tag})"),
                None,
                streaming_index.clone(),
            );
            // (until its player joins, every player's private containers are
            // another's: the clients join one a frame, step_join)
            map.for_player = Some(Ref::none());
            let (s2c_lag, c2s_lag) = configured_network_lag();
            if s2c_lag > 0.0 || c2s_lag > 0.0 {
                map.set_network_lag(s2c_lag, c2s_lag);
            }
            rustudio_engine::runtime::domains::services::populate_starting_tree(&mut cdoc, Side::Client);
            let cs = init_client_core_scripts(&mut cdoc);
            client_docs.push((cdoc, map, cs));
        }
        rustudio_engine::runtime::domains::services::populate_starting_tree(&mut server_doc, Side::Server);
        for (cdoc, map, _) in &mut client_docs {
            replicate::pair_starting_services(&server_doc, cdoc, map);
        }
        rustudio_core::load_trace::mark("play: client DataModel replicated");
        #[cfg(any(target_os = "ios", target_os = "android"))]
        rustudio_core::heap::trim();
        let saved_sel = std::mem::take(&mut edit_doc.as_mut().unwrap_or(&mut self.doc).selection);
        let saved_doc = std::mem::replace(&mut self.doc, server_doc);
        let saved_doc = edit_doc.take().unwrap_or(saved_doc);
        let (mut physics, query_parts) = {
            // (what changes from here on is read after)
            self.doc.discard_marks_for(doc::Reader::Query);
            let _ = self.doc.take_graph_marks_slice();
            let read_only = || Document::from_play_dom(self.doc.dom.clone(), String::new());
            let (for_joints, for_queries) = (read_only(), read_only());
            let needs_index = streams && streaming_index.is_none();
            let (joints, query_parts, physics) = at_once(
                self.doc.dom.len() >= mech::PLAY_BUILDS_APART,
                move || {
                    let graph = world_part::joint_graph(&for_joints);
                    let index = needs_index.then(|| replicate::StreamingIndex::shared_with_joints(&for_joints, &graph));
                    (graph, index)
                },
                move || QueryParts::of(&for_queries),
                || Physics::new(&mut self.doc),
            );
            let (graph, index) = joints;
            world_part::adopt_graph(&self.doc, graph);
            streaming_index = streaming_index.or(index);
            (physics, query_parts)
        };
        physics.set_terrain_focus(Some(self.play_here.unwrap_or(self.cam.pos)));
        rustudio_core::load_trace::mark("play: physics built");
        self.info(format!("Physics solver: {}", solver.name()));
        // One collision-group table for the session: the server's scripts
        // set it, the client's queries and the physics read it. It starts
        // as the place's (a client's: as its server replicated them).
        let (s2c_lag, c2s_lag) = configured_network_lag();
        let simulated_rtt = s2c_lag + c2s_lag;
        if s2c_lag > 0.0 || c2s_lag > 0.0 {
            self.info(format!(
                "Simulated network latency: RTT {:.1} ms (s2c {:.1} ms, c2s {:.1} ms)",
                (s2c_lag + c2s_lag) * 1000.0,
                s2c_lag * 1000.0,
                c2s_lag * 1000.0,
            ));
        }
        let groups = rustudio_core::collision_groups::shared_from_place(&self.doc);
        let avatar = if multi_client { None } else { self.account.avatar().cloned() };
        let avatar_revision = if multi_client { 0 } else { self.account.avatar_revision() };
        let configure_world = |w: &mut World| {
            w.groups = groups.clone();
            w.avatar = avatar.clone();
            w.authority = authority;
            w.sim.fixed = authority.fixed_simulation;
            w.network_ping = simulated_rtt;
            // The session's first replication phase runs before
            // finish_client_phase can set this: a client World that thinks
            // it is fixed-step drains the whole join/streaming backlog
            // unbudgeted in one frame (a multi-second Play freeze).
            w.realtime = self.fixed_dt.is_none();
        };
        if let Some(w) = server.world.as_mut() {
            configure_world(w);
        }
        for c in &mut client_sides {
            if let Some(w) = c.world.as_mut() {
                configure_world(w);
            }
        }
        physics.groups = groups;
        physics.set_fixed_step(authority.fixed_simulation);
        let mut sides_it = client_sides.into_iter();
        let mut docs_it = client_docs.into_iter();
        let first_client = sides_it.next();
        let (first_doc, first_map, first_core_scripts) = match docs_it.next() {
            Some((d, m, cs)) => (Some(d), m, Some(cs)),
            None => (None, RepMap::default(), None),
        };
        let mut client_slots: Vec<Option<ClientSlot>> = Vec::with_capacity(client_count);
        if client_count > 0 {
            client_slots.push(None); // slot 0 lives directly in PlaySession fields
        }
        for (idx, (side, (doc, map, cs))) in sides_it.zip(docs_it).enumerate() {
            let slot_idx = idx + 1;
            client_slots.push(Some(ClientSlot {
                side: Some(side),
                doc: Some(doc),
                map,
                character: None,
                player: Ref::none(),
                initial_spawn_frames: None,
                join_pending: Some(cs),
                respawn_at: None,
                handover: HashMap::default(),
                keys_prev: HashSet::new(),
                keys_processed: HashSet::new(),
                client_joints: Default::default(),
                client_sim: Default::default(),
                client_touches: Vec::new(),
                game: Default::default(),
                spawns: 0,
                state_sim_gen: 0,
                clock_started: false,
                mouse_delta: glam::Vec2::ZERO,
                mouse_moved: false,
                mouse_move_processed: false,
                wheel: Vec::new(),
                wheel_processed: false,
                mouse_behavior: 0,
                mouse_icon: true,
                cursor_image: None,
                camera_relative: false,
                camera_scriptable: false,
                vehicle_keys: None,
                gui_character: None,
                owner_sent: HashMap::new(),
                own_client: Default::default(),
                client_tag: if multi_client {
                    client_names[slot_idx].clone()
                } else {
                    "Client".to_string()
                },
                sa_input_queue: std::collections::VecDeque::new(),
                sa_client_inputs: std::collections::VecDeque::new(),
                sa_server_snapshots: std::collections::VecDeque::new(),
                sa_physics: None,
                sa_pre_physics_cframes: HashMap::default(),
                sa_client_frame: 0,
                sa_confirmed_frame: 0,
                sa_stepped: false,
                bg_accum_dt: 0.0,
                bg_stepped: true,
                full_quality: false,
            }));
        }
        let first_tag = if multi_client && !client_names.is_empty() {
            client_names[0].clone()
        } else {
            "Client".to_string()
        };
        self.play = Some(PlaySession {
            _scripts_running: Some(scripts_running),
            spilled_saved_blobs,
            edit_to_server,
            server_is_edit_identity,
            server: Some(server),
            client: first_client,
            other_doc: first_doc,
            map: first_map,
            streaming_index,
            join_pending: first_core_scripts,
            physics: PlayPhysics(Some(Box::new(physics))),
            gamepads: if two { crate::gamepad::Gamepads::new() } else { Default::default() },
            authority,
            fixed: authority.fixed_simulation.then(rustudio_core::fixed_sim::FixedSim::default),
            client_count,
            server_equips: Vec::new(),
            own_tool_moves: Vec::new(),
            arrivals: Vec::new(),
            active_client: 0,
            viewed_client: 0,
            multi_client,
            client_tag: first_tag,
            client_ids,
            next_client_number: client_count + 1,
            client_names,
            client_user_ids,
            client_slots,
            avatar_revision,
            ..PlaySession::new(mode, saved_doc, self.cam.clone(), saved_sel)
        });
        self.add_chat_stub();
        // The menu's settings from earlier playtests (volume, camera
        // sensitivity, inverted): onto the mixer now, and onto the client's
        // UserGameSettings on its first tick.
        if self.keep_game_settings {
            let saved = rustudio_core::game_settings::load();
            if let Some(v) = saved.volume {
                rustudio_engine::audio::set_master_global(v);
            }
            for idx in 0..client_count {
                self.swap_client(idx);
                if let Some(s) = self.play.as_mut() {
                    s.game.menu.lua.extend(saved.client_lua());
                }
            }
            self.swap_client(0);
        }
        if !defaults.is_empty() {
            self.info(format!(
                "Default player scripts from Studio: {}",
                defaults.join(", ")
            ));
        }
        if !self.is_play_worker_game {
            let rekey = self.play.as_ref().and_then(|s| s.edit_to_server.clone());
            if let Some(saved) = self.play.as_mut().and_then(|s| s.saved_doc.take()) {
                if let Some(map) = rekey.as_ref() {
                    if let Some(s) = self.play.as_mut() {
                        s.current_to_edit = Some(map.iter().map(|(&e, &sv)| (sv, e)).collect());
                        s.current_is_edit_identity = false;
                    }
                }
                let saved = self.apply_rekeyed_document(saved, rekey, true, host);
                if let Some(s) = self.play.as_mut() {
                    s.saved_doc = saved;
                }
            } else {
                self.scene = rustudio_render::scene::Scene::default();
                host.document_changed(&self.doc);
            }
        } else {
            self.scene = rustudio_render::scene::Scene::default();
            host.document_changed(&self.doc);
        }
        let msg = if multi_client {
            let shown_clients = announced_clients.unwrap_or(client_count);
            format!(
                "▶ Server & Clients: 1 server and {shown_clients} {} running; switch views in the top bar, Shift+F5 to stop",
                if shown_clients == 1 { "client" } else { "clients" }
            )
        } else {
            match mode {
                RunMode::Play => "▶ Play: a server and a client are running; WASD + Space to move, Shift+F5 to stop".to_string(),
                RunMode::Run => "▶ Run: server scripts and physics running (no client, no character), Shift+F5 to stop".to_string(),
                RunMode::Edit => String::new(),
            }
        };
        if !msg.is_empty() {
            self.info(msg);
        }

        let bind = |rt: &Runtime, _: Option<&Document>, _: &mut RepMap| {
            if let Err(e) = rt.bind_globals().and_then(|()| {
                rustudio_engine::runtime::domains::services::wrap_post_bind(&rt.lua)
            }) {
                if let Some(mut w) = rt.world_mut() {
                    w.output
                        .push((Level::Error, rustudio_engine::runtime::describe_error(&e)));
                }
            }
        };
        self.with_side(Side::Server, bind);
        for idx in 0..client_count {
            self.swap_client(idx);
            self.with_side(Side::Client, bind);
        }
        rustudio_core::load_trace::mark("play: globals bound");
        // Studio loads every plugin again in the Play server and client
        // DataModels (measured: each copy runs with IsEdit false).
        self.with_side(Side::Server, |rt, _, _| host.load_plugins(rt));
        for idx in 0..client_count {
            self.swap_client(idx);
            self.with_side(Side::Client, |rt, _, _| host.load_plugins(rt));
        }
        self.swap_client(0);
        self.with_side(Side::Server, |rt, _, _| {
            rt.set_query_parts(query_parts);
            rt.warm_queries();
        });
        rustudio_core::load_trace::mark("play: server queries warmed");
        // Server scripts start first, as on a real server; the player joins
        // after (so Players:GetPlayers() is empty when they start).
        let server_scripts = self.server_scripts(None);
        self.with_side(Side::Server, |rt, _, _| {
            for r in server_scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
        rustudio_core::load_trace::mark("play: server scripts started");
        if two {
            if mech::PLAY_JOIN_DELAY_S <= 0.0 {
                self.step_join(host);
            }
        }
        self.start_autoplay_sounds();
        #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
        if rustudio_core::rustudio_settings::mobile_ui() {
            self.with_side(Side::Server, |rt, _, _| rt.gc_collect());
            for idx in 0..client_count {
                self.swap_client(idx);
                self.with_side(Side::Client, |rt, _, _| rt.gc_collect());
            }
            self.swap_client(0);
        }
        rustudio_core::load_trace::mark("play: DataModels running");
    }

    /// The local player(s) join a Play session once the server has run
    /// `mech::PLAY_JOIN_DELAY_S` of game time: the server makes the Player
    /// (PlayerAdded), then its client starts its scripts. The server lets one
    /// client in a frame, in slot order, as a real session's clients join one
    /// after another (REE tools/parity/expected/loopback/starting_replicators.txt:
    /// the first player's PlayerAdded runs before the next connection opens;
    /// clients_order.txt: a later client lists the earlier players after its own).
    fn step_join(&mut self, host: &mut dyn GameHost) {
        let due = self
            .play
            .as_ref()
            .is_some_and(|s| s.any_join_pending() && s.time >= mech::PLAY_JOIN_DELAY_S);
        if !due {
            return;
        }
        let client_count = self.play.as_ref().map_or(0, |s| s.client_count);
        if client_count == 0 {
            return;
        }
        // The server's DataModel in front while the players are made (the
        // editor may be showing a client's), then the shown one again.
        self.server_front();
        {
            let mut joining: Vec<(usize, Ref, Vec<Ref>, CoreScriptsLoad)> = Vec::new();
            // Pass 1: create the joining Player on the server and bind its
            // client's RepMap.for_player BEFORE replicating so other players'
            // PlayerGui / Backpack / StarterGear are filtered from the start.
            for idx in 0..client_count {
                if !joining.is_empty() {
                    break;
                }
                self.swap_client(idx);
                // A dedicated server's player waits for its avatar.
                if let Some(s) = self.play.as_mut() {
                    if let (Some(d), Some(&id), true) = (s.dedicated.as_mut(), s.client_ids.get(idx), s.join_pending.is_some()) {
                        if !d.ready(id) {
                            continue;
                        }
                    }
                }
                let Some(core_scripts) = self.play.as_mut().and_then(|s| s.join_pending.take()) else {
                    continue;
                };
                let connection = self.open_server_connection();
                self.create_player();
                if self.play.as_ref().is_some_and(|s| s.map.streaming()) {
                    let (position, _, _) = self.character_spawn_point();
                    if let Some(s) = &mut self.play {
                        s.map.set_streaming_spawn(position);
                    }
                }
                let player = self
                    .play
                    .as_ref()
                    .map(|p| p.player)
                    .unwrap_or_else(Ref::none);
                if let Some(s) = self.play.as_mut() {
                    s.map.for_player = Some(player);
                }
                // (its replicator's GetPlayer answers the player from now on)
                self.with_side(Side::Server, |rt, _, _| {
                    if let Some(mut c) = rt.lua.app_data_mut::<rustudio_engine::runtime::domains::services::Connections>() {
                        if let Some(c) = c.0.iter_mut().find(|c| c.replicator == connection) {
                            c.player = player;
                        }
                    }
                });
                // Tool scripts run from the player's Backpack, and legacy
                // Scripts from its PlayerGui too (Place B Newer's StarterGui
                // "version" label: Studio shows "server version: 0").
                let backpack: Vec<Ref> = ["Backpack", "PlayerGui"]
                    .iter()
                    .filter_map(|c| self.doc.find_child(player, c))
                    .flat_map(|f| self.server_scripts(Some(f)))
                    .collect();
                joining.push((idx, player, backpack, core_scripts));
            }
            if joining.is_empty() {
                self.shown_front();
                return;
            }
            // Pass 2: establish all joining Players and their containers in the
            // join snapshot across every client. Server PlayerAdded writes arrive
            // through the next replication phase, after clients start PlayerScripts.
            self.replicate_now();
            // The joining client lists its own Player first, then the players
            // in the game before it, newest first (those after it come in
            // later: REE tools/parity/expected/loopback/clients_relay.txt
            // "client2: players 2,1,3", "client3: players 3,2,1").
            let listed: Vec<Ref> = match self.doc.find_child(self.doc.dom.root_ref(), "Players") {
                Some(ps) => self
                    .doc
                    .dom
                    .get_by_ref(ps)
                    .map(|i| i.children().iter().copied().filter(|c| self.doc.class_of(*c).is_some_and(|k| k == "Player")).collect())
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            let ranks = self
                .with_side(Side::Server, |rt, _, _| rt.world_mut().map(|w| w.rep_ranks.clone()))
                .flatten()
                .unwrap_or_default();
            for &(idx, own, _, _) in &joining {
                self.swap_client(idx);
                if let Some(s) = self.play.as_mut() {
                    s.map.joined = true;
                }
                if !ranks.is_empty() {
                    self.with_side(Side::Client, |rt, server, map| {
                        if let (Some(server), Some(mut w)) = (server, rt.world_mut()) {
                            replicate::join_order(&ranks, server, w.dm(), map);
                        }
                    });
                }
                let Some(at) = listed.iter().position(|&p| p == own).filter(|_| listed.len() > 1) else {
                    continue;
                };
                let order: Vec<Ref> = std::iter::once(listed[at])
                    .chain(listed[..at].iter().rev().copied())
                    .chain(listed[at + 1..].iter().copied())
                    .collect();
                self.with_side(Side::Client, |rt, _, map| {
                    let copies: Vec<Ref> = order.iter().filter_map(|s| map.s2c.get(s).copied()).collect();
                    if let Some(mut w) = rt.world_mut() {
                        let d = w.dm();
                        let Some(ps) = copies.first().and_then(|r| d.dom.get_by_ref(*r)).map(|i| i.parent()) else {
                            return;
                        };
                        for r in copies {
                            d.dom.transfer_within(r, ps);
                        }
                        d.mark_tree(ps);
                    }
                });
            }
            // Pass 3: fire Players.PlayerAdded and start Backpack/PlayerGui server scripts.
            let players = self.doc.find_child(self.doc.dom.root_ref(), "Players");
            for &(_, player, ref backpack, _) in &joining {
                let joined = self.doc.dom.descendants_of(player).map(|i| i.referent()).collect();
                let assigned_team = match self.doc.prop(player, "Team") {
                    Some(Variant::Ref(t)) if t.is_some() => Some(t),
                    _ => None,
                };
                let bp = backpack.clone();
                self.with_side(Side::Server, |rt, _, _| {
                    if let Some(p) = players {
                        if let Some(team) = assigned_team {
                            rt.fire(team, "PlayerAdded", vec![rt.inst(player)]);
                        }
                        rt.fire(p, "PlayerAdded", vec![rt.inst(player)]);
                        rt.notify_parent(player, Ref::none(), p, joined);
                    }
                    for r in bp {
                        rt.start_collected(r);
                    }
                    rt.dispatch();
                });
            }
            // For late-joining players, fire Players.PlayerAdded on all already-joined
            // clients so their LocalScripts (leaderboards, nametags, etc.) see the join.
            if let Some(ps) = players {
                for other_idx in 0..client_count {
                    if joining.iter().any(|(ji, _, _, _)| *ji == other_idx) {
                        continue;
                    }
                    self.swap_client(other_idx);
                    if self.play.as_ref().is_some_and(|s| s.join_pending.is_some()) {
                        continue;
                    }
                    let cps = self.play.as_ref().and_then(|s| s.map.s2c.get(&ps).copied());
                    let Some(cps) = cps else { continue };
                    for &(_, player, _, _) in &joining {
                        let cp = self.play.as_ref().and_then(|s| s.map.s2c.get(&player).copied());
                        if let Some(cp) = cp {
                            self.with_side(Side::Client, |rt, _, _| {
                                player_signal(rt, cps, PlayerSignal::PlayerAdded, cp);
                                rt.dispatch();
                            });
                        }
                    }
                }
            }
            rustudio_core::load_trace::mark("play: player added");
            // Pass 4: set up each client's LocalPlayer, PlayerScripts, CoreScripts,
            // and initial character spawn countdown.
            let auto_loads = self.character_auto_loads();
            for (idx, _, _, core_scripts) in joining {
                self.swap_client(idx);
                self.with_side(Side::Client, |rt, _, _| rt.warm_queries());
                rustudio_core::load_trace::mark("play: client queries warmed");
                self.setup_client_player(core_scripts);
                if auto_loads {
                    let player = self.play.as_ref().map_or_else(Ref::none, |s| s.player);
                    let frames = if self.offline_appearance(player) { mech::NO_WEB_JOIN_APPEARANCE_FRAMES } else { 6 };
                    if let Some(s) = self.play.as_mut() {
                        s.initial_spawn_frames = Some(frames);
                        s.map.set_streaming_await_character(true);
                    }
                }
            }
            // The clients' CoreScripts start synchronously here, between
            // two server frames. Re-anchor server timer wall clocks so
            // server waits do not burst-fire on the next frame.
            self.with_side(Side::Server, |rt, _, _| rt.reset_timer_walls());
            rustudio_core::load_trace::mark("play: client player set up");
            if !auto_loads {
                self.info("No character: Players.CharacterAutoLoads is false (a script's Player:LoadCharacter spawns one)");
            }
        }
        self.shown_front();
        // Studio shows the client's view while playing, except in multi-window
        // Server & Clients mode where the main Studio window stays on Server
        // and each Client renders in its own OS window.
        if self.play_shows_client && !self.is_multi_window() {
            self.show_play_side(Side::Client, host);
        }
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            self.trim_play_memory();
            rustudio_core::heap::trim();
        }
    }

    /// Synchronizes the shared `StreamingIndex` with any unflushed server
    /// `RepOp`s before `add_play_slot` snapshots `self.doc` for a joining
    /// client. When no clients exist yet, startup ops are drained (the joining
    /// client copies post-script `self.doc` directly); when clients already
    /// exist, only the unapplied suffix is forwarded and recorded in
    /// `streaming_rep_cursor` so `replicate_to_clients` never double-applies.
    fn sync_streaming_index_for_join(&mut self) {
        let Some((idx, client_count, cursor)) = self.play.as_ref().and_then(|s| {
            Some((s.streaming_index.clone()?, s.client_count, s.streaming_rep_cursor))
        }) else {
            return;
        };
        if client_count == 0 {
            let ops = match self.server_world() {
                Some(w) => {
                    w.destroyed_trees.clear();
                    std::mem::take(&mut w.rep)
                }
                None => return,
            };
            if let Some(s) = self.play.as_mut() {
                s.streaming_rep_cursor = 0;
                if !ops.is_empty() {
                    s.streaming_batch_id = s.streaming_batch_id.wrapping_add(1);
                    let bid = s.streaming_batch_id;
                    idx.lock().unwrap().apply_ops(&self.doc, Some(bid), &ops);
                }
            }
        } else {
            let (ops_len, pending_ops) = match self.server_world() {
                Some(w) => {
                    let len = w.rep.len();
                    let start = cursor.min(len);
                    (len, w.rep[start..].to_vec())
                }
                None => return,
            };
            if let Some(s) = self.play.as_mut() {
                s.streaming_rep_cursor = ops_len;
                if !pending_ops.is_empty() {
                    s.streaming_batch_id = s.streaming_batch_id.wrapping_add(1);
                    let bid = s.streaming_batch_id;
                    idx.lock().unwrap().apply_ops(&self.doc, Some(bid), &pending_ops);
                }
            }
        }
    }

    /// Late-joins a new client (`Player{K}`, `UserId -K`) into a running
    /// multi-client ("Server & Clients") session, up to 8 concurrent clients.
    /// Returns the new client's slot index on success.
    pub fn add_play_client(&mut self, host: &mut dyn GameHost) -> Option<usize> {
        self.add_play_slot(host, false)
    }

    pub(crate) fn add_play_slot(&mut self, host: &mut dyn GameHost, remote: bool) -> Option<usize> {
        if self.play_thread.is_some() {
            return self.add_worker_client(host);
        }
        let Some((multi_client, client_count, authority, prev_active, time)) = self.play.as_ref().map(|s| {
            (s.multi_client, s.client_count, s.authority, s.active_client, s.time)
        }) else {
            return None;
        };
        let cap = self.play.as_ref().and_then(|s| s.dedicated.as_ref()).map_or(8, |d| d.max_players);
        if (!multi_client && !(remote && client_count == 0)) || client_count >= cap {
            return None;
        }
        self.server_front();
        let signal_mode = SignalMode::of(&self.doc);
        let groups = self
            .server_world()
            .map(|w| w.groups.clone())
            .unwrap_or_else(|| rustudio_core::collision_groups::shared_from_place(&self.doc));
        rustudio_engine::runtime::domains::services::set_keep_game_settings(self.keep_game_settings);
        let mut side = match new_side(RunMode::Play, Side::Client, true, signal_mode) {
            Ok(c) => c,
            Err(e) => {
                self.shown_front();
                self.error(format!("Could not start new client runtime: {e}"));
                return None;
            }
        };
        let (player_num, client_id, name, user_id, tag) = if multi_client {
            let s = self.play.as_mut().expect("playing");
            let num = s.next_client_number.max(1);
            s.next_client_number = num + 1;
            let (name, user_id) = s
                .dedicated
                .as_mut()
                .and_then(|d| d.bind(num as u64))
                .unwrap_or_else(|| (format!("Player{num}"), -(num as i64)));
            (num, num as u64, name.clone(), user_id, name)
        } else {
            let s = self.play.as_mut().expect("playing");
            s.next_client_number = 2;
            (1, 1u64, self.player_name(), self.player_user_id(), "Client".to_string())
        };
        rustudio_engine::lua_bridge::seed_vm(&side.runtime.lua, 2 + client_id);
        let (s2c_lag, c2s_lag) = configured_network_lag();
        let simulated_rtt = s2c_lag + c2s_lag;
        if let Some(w) = side.world.as_mut() {
            w.groups = groups;
            w.avatar = if multi_client { None } else { self.account.avatar().cloned() };
            w.authority = authority;
            w.sim.fixed = authority.fixed_simulation;
            w.network_ping = simulated_rtt;
            w.realtime = self.fixed_dt.is_none();
        }
        // Filter out all existing players' private containers (PlayerGui,
        // Backpack, StarterGear, PlayerScripts) from the late-join snapshot.
        self.sync_streaming_index_for_join();
        let base_title = self
            .doc
            .title
            .strip_suffix(" (Play: Server)")
            .unwrap_or(&self.doc.title);
        let shared_index = self.play.as_ref().and_then(|s| s.streaming_index.clone());
        let (mut cdoc, mut map) = replicate::initial_client_for_with_index(
            &self.doc,
            format!("{base_title} (Play: {tag})"),
            Some(Ref::none()),
            shared_index,
        );
        if s2c_lag > 0.0 || c2s_lag > 0.0 {
            map.set_network_lag(s2c_lag, c2s_lag);
        }
        let cs = if remote {
            map.retain_for_guest();
            side.world.as_mut()?.play_peer = Some(Box::default());
            None
        } else {
            init_client_core_scripts(&mut cdoc)
        };
        let new_idx = client_count;
        if let Some(s) = self.play.as_mut() {
            if client_count == 0 {
                s.client = Some(side);
                s.other_doc = Some(cdoc);
                s.map = map;
                s.character = None;
                s.player = Ref::none();
                s.initial_spawn_frames = None;
                s.join_pending = Some(cs);
                s.respawn_at = None;
                s.handover.clear();
                s.keys_prev.clear();
                s.keys_processed.clear();
                s.client_joints = Default::default();
                s.client_sim = Default::default();
                s.client_touches.clear();
                s.game = Default::default();
                s.spawns = 0;
                s.mouse_delta = glam::Vec2::ZERO;
                s.mouse_moved = false;
                s.mouse_move_processed = false;
                s.wheel.clear();
                s.wheel_processed = false;
                s.mouse_behavior = 0;
                s.mouse_icon = true;
                s.cursor_image = None;
                s.camera_relative = false;
                s.camera_scriptable = false;
                s.vehicle_keys = None;
                s.gui_character = None;
                s.owner_sent.clear();
                s.own_client = Default::default();
                s.client_tag = name.clone();
                s.sa_input_queue.clear();
                s.sa_client_inputs.clear();
                s.sa_server_snapshots.clear();
                s.sa_physics = None;
                s.sa_pre_physics_cframes.clear();
                s.sa_client_frame = 0;
                s.sa_confirmed_frame = 0;
                s.sa_stepped = false;
                s.bg_accum_dt = 0.0;
                s.bg_stepped = true;
                s.full_quality = s.default_full_quality;
                s.client_slots.clear();
                s.client_slots.push(None);
                s.active_client = 0;
                s.viewed_client = 0;
            } else {
                s.client_slots.push(Some(ClientSlot {
                    side: Some(side),
                    doc: Some(cdoc),
                    map,
                    character: None,
                    player: Ref::none(),
                    initial_spawn_frames: None,
                    join_pending: Some(cs),
                    respawn_at: None,
                    handover: HashMap::default(),
                    keys_prev: HashSet::new(),
                    keys_processed: HashSet::new(),
                    client_joints: Default::default(),
                    client_sim: Default::default(),
                    client_touches: Vec::new(),
                    game: Default::default(),
                    spawns: 0,
                    state_sim_gen: 0,
                    clock_started: false,
                    mouse_delta: glam::Vec2::ZERO,
                    mouse_moved: false,
                    mouse_move_processed: false,
                    wheel: Vec::new(),
                    wheel_processed: false,
                    mouse_behavior: 0,
                    mouse_icon: true,
                    cursor_image: None,
                    camera_relative: false,
                    camera_scriptable: false,
                    vehicle_keys: None,
                    gui_character: None,
                    owner_sent: HashMap::new(),
                    own_client: Default::default(),
                    client_tag: name.clone(),
                    sa_input_queue: std::collections::VecDeque::new(),
                    sa_client_inputs: std::collections::VecDeque::new(),
                    sa_server_snapshots: std::collections::VecDeque::new(),
                    sa_physics: None,
                    sa_pre_physics_cframes: HashMap::default(),
                    sa_client_frame: 0,
                    sa_confirmed_frame: 0,
                    sa_stepped: false,
                    bg_accum_dt: 0.0,
                    bg_stepped: true,
                    full_quality: s.default_full_quality,
                }));
            }
            s.client_ids.push(client_id);
            s.client_names.push(name.clone());
            s.client_user_ids.push(user_id);
            s.client_count += 1;
            if s.multi_window {
                s.focused_client = Some(new_idx);
            }
        }
        self.swap_client(new_idx);
        self.with_side(Side::Client, |rt, _, _| {
            if let Err(e) = rt.bind_globals().and_then(|()| {
                rustudio_engine::runtime::domains::services::wrap_post_bind(&rt.lua)
            }) {
                if let Some(mut w) = rt.world_mut() {
                    w.output
                        .push((Level::Error, rustudio_engine::runtime::describe_error(&e)));
                }
            }
        });
        if !remote {
            self.with_side(Side::Client, |rt, _, _| host.load_plugins(rt));
        }
        if self.keep_game_settings {
            let saved = rustudio_core::game_settings::load();
            if let Some(s) = self.play.as_mut() {
                s.game.menu.lua.extend(saved.client_lua());
            }
        }
        if client_count > 0 {
            self.swap_client(prev_active);
        }
        self.shown_front();
        if time >= mech::PLAY_JOIN_DELAY_S {
            self.step_join(host);
        }
        self.server_front();
        self.sync_audio_mutes();
        self.shown_front();
        if self.render_state.is_some() && self.is_multi_window() {
            self.sync_direct_client_windows();
        }
        self.info(format!("▶ {name} joined (UserId {user_id}, slot {player_num})"));
        Some(new_idx)
    }

    /// Disconnects a single client slot (`0..client_count`) from a running
    /// multi-client ("Server & Clients") session, firing `CharacterRemoving`,
    /// `Players.PlayerRemoving`, releasing `NetworkOwnership`, failing any
    /// pending `InvokeClient` calls, and replicating the removal to surviving
    /// clients.
    pub fn remove_play_client(&mut self, idx: usize, host: &mut dyn GameHost) -> bool {
        if self.play_thread.is_some() {
            return self.remove_worker_client(idx, host);
        }
        let Some((multi_client, client_count, multi_window)) = self
            .play
            .as_ref()
            .map(|s| (s.multi_client, s.client_count, s.multi_window))
        else {
            return false;
        };
        if !multi_client || idx >= client_count {
            return false;
        }
        self.wait_for_play_physics();
        if let Some(s) = self.play.as_mut() {
            s.pending_frame = None;
            s.server_phase = None;
        }
        self.server_front();
        self.swap_client(idx);
        let (player, char_model, name, removed_client_id) = match self.play.as_ref() {
            Some(s) => (
                s.player,
                s.character.as_ref().map(|c| c.model),
                s.client_label(idx),
                s.client_ids.get(idx).copied().unwrap_or(0),
            ),
            None => return false,
        };
        // A player who leaves mid drag lets go first.
        #[cfg(not(target_arch = "wasm32"))]
        self.apply_peer_drag_end();
        // 1. Unload client plugins and stop departing client's audio.
        self.with_side(Side::Client, |rt, _, _| host.unload_plugins(rt));
        self.stop_active_client_sounds();
        // 2. CharacterRemoving + destroy character on server.
        if let Some(model) = char_model {
            if self.doc.exists(model) {
                self.fire_character_removing(model);
                if player.is_some() && self.doc.exists(player) {
                    if let Some(p) = self.doc.dom.get_by_ref_mut(player) {
                        p.properties.insert(ustr("Character"), Variant::Ref(Ref::none()));
                    }
                    self.doc.mark_prop(player, ustr("Character"));
                }
                self.with_side(Side::Server, |rt, _, _| {
                    rt.apply_parent(model, Ref::none());
                    rt.dispatch();
                });
                self.with_side(Side::Server, |rt, _, _| {
                    rt.apply_destroy(model);
                    rt.dispatch();
                });
            }
        }
        // 3. Fire Players.PlayerRemoving on Server and all surviving clients.
        let players_svc = self.doc.find_child(self.doc.dom.root_ref(), "Players");
        if let Some(ps) = players_svc {
            if player.is_some() && self.doc.exists(player) {
                self.with_side(Side::Server, |rt, _, _| {
                    rt.fire(ps, "PlayerRemoving", vec![rt.inst(player)]);
                    rt.dispatch();
                });
                for other_idx in 0..client_count {
                    if other_idx == idx {
                        continue;
                    }
                    self.swap_client(other_idx);
                    let cps = self.play.as_ref().and_then(|s| s.map.s2c.get(&ps).copied());
                    let cp = self.play.as_ref().and_then(|s| s.map.s2c.get(&player).copied());
                    if let (Some(cps), Some(cp)) = (cps, cp) {
                        self.with_side(Side::Client, |rt, _, _| {
                            player_signal(rt, cps, PlayerSignal::PlayerRemoving, cp);
                            rt.dispatch();
                        });
                    }
                }
                self.swap_client(idx);
            }
        }
        // 4. Fail pending InvokeClient coroutines targeting this player & release NetworkOwnership.
        if player.is_some() {
            self.with_side(Side::Server, |rt, _, _| {
                rt.fail_invokes_for_player(player, "Player disconnected");
                rt.dispatch();
            });
            let now = self.play.as_ref().map_or(0.0, |s| s.time);
            if let Some(w) = self.server_world() {
                w.player_pings.remove(&player);
                w.network_owners.leave(player, now);
            }
        }
        // 5. Destroy Player on Server.
        if player.is_some() && self.doc.exists(player) {
            self.with_side(Side::Server, |rt, _, _| {
                rt.apply_parent(player, Ref::none());
                rt.dispatch();
            });
            self.with_side(Side::Server, |rt, _, _| {
                rt.apply_destroy(player);
                rt.dispatch();
            });
        }
        // 6. Drop slot `idx` from PlaySession.
        if let Some(s) = self.play.as_mut() {
            if let Some(doc) = &s.other_doc {
                rustudio_physics::physics::live::retire_document(doc.id);
            }
            s.touch_seen = None;
        }
        if client_count == 1 {
            if let Some(s) = self.play.as_mut() {
                s.client = None;
                s.other_doc = None;
                s.map = RepMap::default();
                s.character = None;
                s.player = Ref::none();
                s.initial_spawn_frames = None;
                s.join_pending = None;
                s.respawn_at = None;
                s.handover.clear();
                s.keys_prev.clear();
                s.keys_processed.clear();
                s.client_joints = Default::default();
                s.client_sim = Default::default();
                s.client_touches.clear();
                s.game = Default::default();
                s.spawns = 0;
                s.mouse_delta = glam::Vec2::ZERO;
                s.mouse_moved = false;
                s.mouse_move_processed = false;
                s.wheel.clear();
                s.wheel_processed = false;
                s.mouse_behavior = 0;
                s.mouse_icon = true;
                s.cursor_image = None;
                s.camera_relative = false;
                s.camera_scriptable = false;
                s.vehicle_keys = None;
                s.gui_character = None;
                s.owner_sent.clear();
                s.own_client = Default::default();
                s.sa_input_queue.clear();
                s.sa_client_inputs.clear();
                s.sa_server_snapshots.clear();
                s.sa_physics = None;
                s.sa_pre_physics_cframes.clear();
                s.sa_client_frame = 0;
                s.sa_confirmed_frame = 0;
                s.sa_stepped = false;
                s.bg_accum_dt = 0.0;
                s.bg_stepped = true;
                s.full_quality = s.default_full_quality;
                s.client_slots.clear();
                s.client_ids.clear();
                s.client_names.clear();
                s.client_user_ids.clear();
                if let Some(r) = self.renderer.as_mut() {
                    for win in &mut s.client_windows {
                        win.draw_cache.forget_skin_slots(r);
                    }
                }
                s.client_windows.clear();
                s.client_count = 0;
                s.active_client = 0;
                s.viewed_client = 0;
                s.focused_client = None;
                s.inspected_client = None;
                s.showing = Side::Server;
            }
        } else {
            let keep = if idx == 0 { 1 } else { 0 };
            self.swap_client(keep);
            if let Some(s) = self.play.as_mut() {
                s.client_slots.remove(idx);
                if idx < s.client_ids.len() {
                    s.client_ids.remove(idx);
                }
                if idx < s.client_names.len() {
                    s.client_names.remove(idx);
                }
                if idx < s.client_user_ids.len() {
                    s.client_user_ids.remove(idx);
                }
                let mut removed_win = None;
                if idx < s.client_windows.len() {
                    removed_win = Some(s.client_windows.remove(idx));
                }
                if let (Some(mut win), Some(r)) = (removed_win, self.renderer.as_mut()) {
                    win.draw_cache.forget_skin_slots(r);
                }
                s.client_count -= 1;
                if s.active_client > idx {
                    s.active_client -= 1;
                }
                if s.viewed_client == idx {
                    s.viewed_client = s.viewed_client.min(s.client_count - 1);
                } else if s.viewed_client > idx {
                    s.viewed_client -= 1;
                }
                s.focused_client = match s.focused_client {
                    Some(f) if f == idx => None,
                    Some(f) if f > idx => Some(f - 1),
                    other => other,
                };
                s.inspected_client = match s.inspected_client {
                    Some(i) if i == idx => None,
                    Some(i) if i > idx => Some(i - 1),
                    other => other,
                };
            }
        }
        if removed_client_id != 0 {
            if let (Some(r), Some(rs)) = (self.renderer.as_mut(), self.render_state.as_ref()) {
                r.drop_extra_viewport(rs, removed_client_id);
            }
        }
        // 7. Replicate the server removals immediately to surviving clients.
        self.replicate_now();
        self.sync_audio_mutes();
        self.shown_front();
        if !multi_window && self.play.as_ref().is_some_and(|s| s.client_count == 0) {
            self.scene = rustudio_render::scene::Scene::default();
            host.document_changed(&self.doc);
        }
        self.info(format!("■ {name} disconnected"));
        true
    }

    /// In multi-client sessions (`client_count > 1`), completes a kicked
    /// player's leave: it leaves Players as any leaving player does
    /// (players_chat.rs player_leaving: CharacterRemoving, PlayerRemoving,
    /// the waiting `InvokeClient` calls failing, the other clients'
    /// PlayerRemoving with their copy of the move).
    fn finalize_kicked_multi_clients(&mut self) {
        let Some((client_count, prev_active)) = self.play.as_ref().map(|s| (s.client_count, s.active_client)) else {
            return;
        };
        if client_count <= 1 {
            return;
        }
        let mut to_remove: Vec<(usize, Ref, String)> = Vec::new();
        for idx in 0..client_count {
            self.swap_client(idx);
            let kicked_still_parented = self.play.as_ref().and_then(|s| {
                if s.game.kicked.is_none() || s.player.is_none() {
                    return None;
                }
                let inst = self.doc.dom.get_by_ref(s.player)?;
                if inst.parent().is_some() {
                    Some((idx, s.player, inst.name.clone()))
                } else {
                    None
                }
            });
            if let Some(item) = kicked_still_parented {
                to_remove.push(item);
            }
        }
        if to_remove.is_empty() {
            self.swap_client(prev_active);
            return;
        }
        for (_, player, pname) in to_remove {
            // The leave: PlayerRemoving, the waiting InvokeClient calls fail,
            // and the Player leaves Players, its handlers running after, so
            // they find it out of GetPlayers (REE
            // tools/parity/expected/loopback/clients_leave.txt "server:
            // removing 2 players 2").
            // (the leave as any leaving player's: players_chat.rs
            // player_leaving; its waiting InvokeClient calls fail at the
            // replication below)
            let listed = self.doc.exists(player);
            self.with_side(Side::Server, |rt, _, _| {
                if listed {
                    if let Err(e) = rustudio_engine::runtime::set_parent(&rt.lua, player, Ref::none()) {
                        rt.report_error(&e);
                    }
                } else {
                    rt.fail_invokes_for_player(player, &format!("Player {pname} disconnected during remote call"));
                }
                rt.dispatch();
            });
            // (the other clients' PlayerRemoving comes with their copy of the
            // move: `World::players_leaving`)
            self.close_server_connection(player);
        }
        self.swap_client(prev_active);
        self.replicate();
    }

    /// For tests (unit and integration): Play, run the server alone for the
    /// frames of `mech::PLAY_JOIN_DELAY_S`, then join the local player, so a
    /// test starts from the state just after the join (between frames).
    #[doc(hidden)]
    pub fn start_play_joined(&mut self) {
        self.start_play(RunMode::Play, &mut (), false, None);
        self.finish_join_for_tests();
    }

    /// For tests: start a multi-client session (`client_count` players:
    /// `Player1`..`PlayerN`, `UserId -1..-N`), run the server until
    /// `PLAY_JOIN_DELAY_S`, and join all clients.
    #[doc(hidden)]
    pub fn start_play_multi_joined(&mut self, client_count: usize) {
        self.start_play_multi(client_count, &mut (), false, None);
        self.finish_join_for_tests();
    }

    /// For tests/harnesses: start a multi-client session with explicit `UserId`s
    /// (e.g. `1..=N`), run until `PLAY_JOIN_DELAY_S`, and join all clients.
    #[doc(hidden)]
    pub fn start_play_multi_joined_with_user_ids(&mut self, user_ids: &[i64]) {
        self.start_play_multi_with_user_ids(user_ids, &mut (), false, None);
        self.finish_join_for_tests();
    }

    fn finish_join_for_tests(&mut self) {
        let ctx = egui::Context::default();
        for _ in 0..600 {
            let Some(s) = self.play.as_ref() else { return };
            if !s.any_join_pending() {
                return;
            }
            if s.time >= mech::PLAY_JOIN_DELAY_S {
                self.step_join(&mut ());
                // (one client a frame: the rest join on the frames that follow)
                if !self.play.as_ref().is_some_and(|s| s.any_join_pending()) {
                    return;
                }
            }
            self.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        panic!("the player never joined");
    }

    /// Player.CharacterRemoving (on server and every client) just before the
    /// old character goes, as Roblox does on respawn and LoadCharacter.
    fn fire_character_removing(&mut self, model: Ref) {
        let Some((player, count, active)) = self.play.as_ref().map(|s| (s.player, s.client_count, s.active_client)) else {
            return;
        };
        if player.is_some() {
            self.with_side(Side::Server, |rt, _, _| {
                rt.fire(player, "CharacterRemoving", vec![rt.inst(model)]);
                rt.dispatch();
            });
        }
        for idx in 0..count {
            self.swap_client(idx);
            let (cplayer, cmodel) = match self.play.as_ref() {
                Some(s) => (s.map.s2c.get(&player).copied(), s.map.s2c.get(&model).copied()),
                None => (None, None),
            };
            if let (Some(cp), Some(cm)) = (cplayer, cmodel) {
                self.with_side(Side::Client, |rt, _, _| {
                    player_signal(rt, cp, PlayerSignal::CharacterRemoving, cm);
                    rt.dispatch();
                });
            }
        }
        self.swap_client(active);
    }

    /// The active client's player leaves the server, as in Roblox:
    /// CharacterRemoving and the character goes, PlayerRemoving(player, reason),
    /// then the Player leaves Players.
    pub(crate) fn player_leaves(&mut self, reason: &str) {
        let Some(player) = self.play.as_ref().map(|s| s.player).filter(|p| p.is_some()) else {
            return;
        };
        // (a script's character may have no Humanoid for the session to drive)
        let model = match self.doc.prop(player, "Character") {
            Some(Variant::Ref(m)) if self.doc.exists(m) => Some(m),
            _ => self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model),
        };
        if let Some(m) = model {
            self.fire_character_removing(m);
        }
        let players = self.doc.find_child(self.doc.dom.root_ref(), "Players");
        self.with_side(Side::Server, |rt, _, _| {
            if let Some(ps) = players {
                let reason = rt
                    .lua
                    .load(format!("return Enum.PlayerExitReason.{reason}"))
                    .eval::<Value>()
                    .unwrap_or(Value::Nil);
                rt.fire(ps, "PlayerRemoving", vec![rt.inst(player), reason]);
                rt.dispatch();
            }
        });
        // (as the engine's own moves, like `remove_play_client`: a script's
        // Parent write is a leave itself and would fire both events again)
        if let Some(p) = self.doc.dom.get_by_ref_mut(player) {
            p.properties.insert(ustr("Character"), Variant::Ref(Ref::none()));
        }
        self.doc.mark_prop(player, ustr("Character"));
        let model = model.filter(|&m| self.doc.exists(m));
        self.with_side(Side::Server, |rt, _, _| {
            if let Some(m) = model {
                rt.apply_parent(m, Ref::none());
                rt.apply_destroy(m);
            }
            rt.fail_invokes_for_player(player, "Player disconnected");
            rt.apply_parent(player, Ref::none());
            rt.dispatch();
        });
        self.close_server_connection(player);
        let now = self.play.as_ref().map_or(0.0, |s| s.time);
        if let Some(w) = self.server_world() {
            w.network_owners.leave(player, now);
        }
        // The session stops driving the character it no longer has.
        if let Some(s) = self.play.as_mut() {
            s.character = None;
        }
    }

    /// Players.PlayerRemoving when Play stops (all players leave the server),
    /// with one dispatch so handlers run before the session goes.
    fn fire_player_removing(&mut self) {
        let Some((players, all_players, count)) = self.play.as_ref().map(|s| {
            let root = self.doc.dom.root_ref();
            (self.doc.find_child(root, "Players"), s.all_players(), s.client_count)
        }) else {
            return;
        };
        if let Some(ps) = players {
            // Skip players already kicked (whose PlayerRemoving already fired on kick).
            let kicked_players: std::collections::HashSet<Ref> = self
                .play
                .as_ref()
                .map(|s| {
                    let mut set = std::collections::HashSet::new();
                    if s.game.kicked.is_some() {
                        set.insert(s.player);
                    }
                    for slot in s.client_slots.iter().flatten() {
                        if slot.game.kicked.is_some() {
                            set.insert(slot.player);
                        }
                    }
                    set
                })
                .unwrap_or_default();
            for &player in &all_players {
                // (with other clients a kick's PlayerRemoving comes at the
                // leave, which takes the Player out of Players)
                let fired = kicked_players.contains(&player)
                    && (count <= 1 || self.doc.dom.get_by_ref(player).map(|i| i.parent()) != Some(ps));
                if fired {
                    continue;
                }
                self.with_side(Side::Server, |rt, _, _| {
                    rt.fire(ps, "PlayerRemoving", vec![rt.inst(player)]);
                    rt.dispatch();
                });
            }
            for idx in 0..count {
                self.swap_client(idx);
                let cplayers = self.play.as_ref().and_then(|s| s.map.s2c.get(&ps).copied());
                let Some(cps) = cplayers else { continue };
                for &player in &all_players {
                    if kicked_players.contains(&player) {
                        continue;
                    }
                    let cplayer = self.play.as_ref().and_then(|s| s.map.s2c.get(&player).copied());
                    if let Some(cp) = cplayer {
                        self.with_side(Side::Client, |rt, _, _| {
                            player_signal(rt, cps, PlayerSignal::PlayerRemoving, cp);
                            rt.dispatch();
                        });
                    }
                }
            }
        }
    }

    /// Roblox's shutdown deadline: BindToClose callbacks get this long before
    /// the server stops anyway (OnCloseTimeoutInSeconds' default).
    pub const CLOSE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

    /// Whether Stop has begun closing the session (and is waiting on it).
    pub fn is_closing(&self) -> bool {
        self.play.as_ref().is_some_and(|s| s.closing.is_some())
    }

    /// Whether a begun close has finished and the session can end.
    pub fn close_finished(&self) -> bool {
        self.play.as_ref().is_some_and(|s| s.closing.is_some() && s.close_done)
    }

    /// Begins Studio's Stop: the clients leave (PlayerRemoving, client scripts
    /// stop stepping), then server BindToClose callbacks run while the server
    /// keeps stepping until they return or `CLOSE_DEADLINE` passes.
    pub(crate) fn begin_close(&mut self, _host: &mut dyn GameHost) {
        if self.play.as_ref().is_none_or(|s| s.closing.is_some()) {
            return;
        }
        if self.play.is_some() {
            self.wait_for_play_physics();
        }
        self.server_front();
        // Studio closes clients first: each active non-kicked player leaves.
        let count = self.play.as_ref().map_or(0, |s| s.client_count);
        for idx in 0..count {
            self.swap_client(idx);
            let already_kicked = self.play.as_ref().is_some_and(|s| s.game.kicked.is_some());
            if !already_kicked {
                self.player_leaves("Unknown");
            }
        }
        self.with_side(Side::Server, |rt, _, _| {
            if let Err(e) = rustudio_engine::runtime::begin_close(&rt.lua, CLOSE_REASON) {
                rt.report_error(&e);
            }
            rt.dispatch();
        });
        self.shown_front();
        if let Some(s) = self.play.as_mut() {
            s.closing = Some(rustudio_core::time::Instant::now());
        }
        self.update_close_state();
        if !self.close_finished() {
            self.info("Stopping: the server is running its BindToClose callbacks (Stop again to end now)");
        }
    }

    /// After a step while closing: done once no BindToClose callback is
    /// still running, or at the shutdown deadline.
    pub(crate) fn update_close_state(&mut self) {
        let Some(since) = self.play.as_ref().filter(|s| !s.close_done).and_then(|s| s.closing) else {
            return;
        };
        let pending = self
            .with_play_side(Side::Server, |rt, _, _| rustudio_engine::runtime::close_pending(&rt.lua))
            .unwrap_or(false);
        let late = since.elapsed() >= Self::CLOSE_DEADLINE;
        if pending && late {
            self.warn("Cancelling remaining scheduled operations due to shutdown deadline being reached");
        }
        if !pending || late {
            if let Some(s) = self.play.as_mut() {
                s.close_done = true;
            }
        }
    }

    pub fn stop_play(&mut self, host: &mut dyn GameHost) {
        self.stop_play_now(host)
    }

    /// Stop as Studio's Stop button: begins the close (see begin_close); a
    /// Stop while closing ends the session now.
    pub fn request_stop(&mut self, host: &mut dyn GameHost) {
        if !self.is_playing() {
            return;
        }
        rustudio_core::load_trace::mark("session: Stop asked");
        if self.is_closing() || self.teleport_to.is_some() || self.fixed_dt.is_some() {
            return self.stop_play_now(host);
        }
        if self.play_thread.is_some() {
            self.begin_close_worker();
            if let Some(s) = self.play.as_mut() {
                s.closing = Some(rustudio_core::time::Instant::now());
            }
        } else {
            self.begin_close(host);
        }
    }

    /// Destroys server instances whose time is over, as Debris does. Like a
    /// script's Destroy it leaves them, and what scripts put inside, usable
    /// for whoever still holds them.
    fn engine_destroy(&mut self, mut over: Vec<Ref>) {
        over.retain(|r| self.doc.exists(*r));
        if over.is_empty() {
            return;
        }
        self.with_side(Side::Server, |rt, _, _| {
            for r in over {
                rt.apply_destroy(r);
            }
            rt.dispatch();
        });
    }

    /// The in-game menu's Leave (or the kick dialog's, or `game:Shutdown()`):
    /// closes the session as Stop does, so its BindToClose callbacks run, and
    /// ends it once they have. True when this step is over.
    pub(crate) fn leave_step(&mut self, host: &mut dyn GameHost) -> bool {
        let began = !self.is_closing();
        if began {
            self.request_stop(host);
        }
        if self.close_finished() {
            self.stop_play(host);
        }
        began || !self.is_playing()
    }

    /// Ends the session at once (a forced Stop, a finished close, teleports,
    /// self-tests): scripts' threads end with it.
    pub fn stop_play_now(&mut self, host: &mut dyn GameHost) {
        #[cfg(target_arch = "wasm32")]
        crate::game_view::web_release_any_pointer_lock();
        self.cancel_play_start();
        rustudio_core::load_trace::mark("session: ending");
        // (a teleport ends this session to start the destination's)
        let teleporting = self.teleport_to.is_some() || std::mem::take(&mut self.quiet_stop);
        if teleporting {
            self.quiet_stop = true;
        }
        self.stop_play_worker();
        rustudio_core::load_trace::mark("session: server stopped");
        self.quiet_stop = false;
        if let (Some(r), Some(rs)) = (self.renderer.as_mut(), self.render_state.as_ref()) {
            if let Some(s) = self.play.as_mut() {
                for win in &mut s.client_windows {
                    win.draw_cache.forget_skin_slots(r);
                }
            }
            r.clear_extra_displays(rs);
        }
        // A TextBox focused in Play (the chat bar) doesn't keep the
        // editor's keyboard after the session ends.
        self.gui.drop_focus();
        // Restore the editor camera's projection from the edit document.
        self.apply_camera_projection_from_doc();
        if self.play.is_some() {
            self.wait_for_play_physics();
            if let Some(s) = self.play.as_mut() {
                s.pending_frame = None;
                s.server_phase = None;
            }
            self.server_front();
            // (A close already told the server the players left.)
            if self.play.as_ref().is_some_and(|s| s.closing.is_none()) {
                self.fire_player_removing();
            }
            // The Play DataModels' plugin copies unload with them, the
            // clients' first (measured in Studio: PlayClient, then PlayServer).
            let count = self.play.as_ref().map_or(0, |s| s.client_count);
            for idx in 0..count {
                self.swap_client(idx);
                self.with_side(Side::Client, |rt, _, _| host.unload_plugins(rt));
            }
            self.with_side(Side::Server, |rt, _, _| host.unload_plugins(rt));
        }
        rustudio_core::telemetry::flush();
        self.stop_all_sounds();
        // (a worker's session may end after the next one has begun: whoever
        // stopped it, or starts another, does this)
        if !self.is_play_worker_game {
            reset_gui_share();
        }
        self.cam.basis = None;
        let Some(mut s) = self.play.take() else {
            return;
        };
        // All clients have finished their final callbacks. Release both
        // live documents and the parked clients, leaving the edit world alone.
        for doc in std::iter::once(&self.doc)
            .chain(s.other_doc.as_ref())
            .chain(s.client_slots.iter().flatten().filter_map(|slot| slot.doc.as_ref()))
            .chain(s.client_windows.iter().map(|win| &win.doc))
        {
            rustudio_physics::physics::live::retire_document(doc.id);
            rustudio_engine::gui::clear_styled_doc(doc.id);
            rustudio_engine::runtime::domains::world::misc::clear_wireframe_doc(doc.id);
        }
        let saved_doc = s.saved_doc.take();
        let spilled_saved_blobs = s.spilled_saved_blobs.take();
        let saved_sel = std::mem::take(&mut s.saved_sel);
        let saved_cam = s.saved_cam.clone();
        let had_presentation = s.presentation.is_some();
        let play_time = s.time;
        let rekey_to_edit = if !teleporting && !self.is_play_worker_game {
            if s.current_is_edit_identity {
                Some(workspace_identity_rekey(&self.doc))
            } else {
                s.current_to_edit.take()
            }
        } else {
            None
        };
        // Drop Play's Server/Client DataModels, Luau VMs, and Physics FIRST so
        // RAM is freed before restoring spilled edit blobs on iOS.
        if self.is_play_worker_game {
            s._scripts_running = None;
            self.ended_play = Some(Box::new(s));
        } else {
            egui_wgpu::prewarm::drop_later(s.client_windows.drain(..).map(|win| win.doc).collect::<Vec<_>>());
            drop(s);
        }
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            rustudio_physics::physics::clear_all_caches();
            rustudio_core::mesh_bvh::clear_cache();
            rustudio_core::assets::clear_mesh_triangles_cache();
            rustudio_engine::gui::clear_measured_cache();
            rustudio_core::heap::trim();
        }
        let old_play_doc = if let Some(mut d) = saved_doc {
            if let Some(spill) = spilled_saved_blobs {
                d.restore_heavy_blobs(spill);
            }
            Some(std::mem::replace(&mut self.doc, d))
        } else {
            None
        };
        rustudio_core::platform::log_memory("play: after stop_play restore");
        self.edit_audio.stop_playback();
        self.doc.discard_marks_for(doc::Reader::EditAudio);
        self.doc.selection = saved_sel;
        self.cam = saved_cam;
        if let Some(old_doc) = old_play_doc {
            self.apply_rekeyed_document(old_doc, rekey_to_edit, false, host);
        } else {
            self.scene = rustudio_render::scene::Scene::default();
            host.document_changed(&self.doc);
        }
        rustudio_core::load_trace::mark("session: edit state back");
        if !teleporting {
            rustudio_engine::play_teleport::clear_request();
            rustudio_engine::play_teleport::set_in_flight(false);
        }
        if !had_presentation && !teleporting {
            self.info(format!(
                "■ Stopped after {:.1} s; the edit DataModel is back as it was",
                play_time
            ));
        }
    }

    /// Server Scripts to start: under Workspace and ServerScriptService
    /// (Legacy / Server RunContext), or within `under` only.
    fn server_scripts(&self, under: Option<Ref>) -> Vec<Ref> {
        let d = &self.doc;
        let root = d.dom.root_ref();
        let run_context = |r: Ref| rustudio_render::scene::enum_u32(d.prop(r, "RunContext"));
        let runs_here = |r: &Ref| run_context(*r) != Some(2) && script_enabled(d, *r);
        if let Some(under) = under {
            let scripts = d.dom.descendants_of(under).filter(|i| i.class == "Script").map(|i| i.referent());
            return scripts.filter(runs_here).collect();
        }
        // The scripts of each service, in the order of its descendants.
        let mut by_service: HashMap<Ref, Vec<Ref>> = HashMap::new();
        for r in d.dom.find_classes(root, TreeOrder::ByLevel, &[], |class| class == "Script") {
            if let Some(service) = d.dom.ancestors_of(r).find(|i| i.parent() == root) {
                by_service.entry(service.referent()).or_default().push(r);
            }
        }
        let mut of_service = |name: &str| d.find_child(root, name).and_then(|s| by_service.remove(&s)).unwrap_or_default();
        let mut out = Vec::new();
        for name in ["Workspace", "ServerScriptService"] {
            out.extend(of_service(name).into_iter().filter(runs_here));
        }
        // RunContext Server Scripts run wherever they are (Studio's own
        // StarterPlayer.PlayerModule.InputSetup; a game's in ReplicatedStorage),
        // but not as templates in a container that copies them to players.
        for name in ["ReplicatedStorage", "ReplicatedFirst", "StarterPlayer", "StarterGui", "StarterPack", "ServerStorage", "Lighting", "SoundService", "Teams", "Chat", "TextChatService", "Players"] {
            out.extend(of_service(name).into_iter().filter(|&r| run_context(r) == Some(1) && script_enabled(d, r)));
        }
        out
    }

    /// The active player's name: in multi-client mode `"Player1"`..`"PlayerN"`,
    /// otherwise the signed-in account's (or offline Studio's `"Player"`).
    pub fn player_name(&self) -> String {
        if let Some(s) = self.play.as_ref().filter(|s| s.multi_client) {
            return s.client_label(s.active_client);
        }
        self.account.names().map_or_else(|| mech::PLAYER_NAME.to_string(), |n| n.0)
    }

    fn player_display_name(&self) -> String {
        if let Some(s) = self.play.as_ref().filter(|s| s.multi_client) {
            return s.admitted().map_or_else(|| s.client_label(s.active_client), |p| p.display_name.clone());
        }
        self.account.names().map_or_else(|| mech::PLAYER_NAME.to_string(), |n| n.1)
    }

    fn player_user_id(&self) -> i64 {
        if let Some(s) = self.play.as_ref().filter(|s| s.multi_client) {
            return s
                .client_user_ids
                .get(s.active_client)
                .copied()
                .unwrap_or(-(s.active_client as i64 + 1));
        }
        self.account.user_id().unwrap_or(1) as i64
    }

    /// What client `idx` of a session on the edit document's place starts on
    /// before the server has it (`network::EarlyPlace`).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn early_place(&self, idx: usize, is_solo: bool, live_ids: Option<(u64, u64)>) -> Option<network::EarlyPlace> {
        let player = if is_solo {
            let account = self.account.user_id();
            new_player(&self.doc, self.player_name(), self.player_display_name(), self.player_user_id(), account)
        } else {
            let name = format!("Player{}", idx + 1);
            new_player(&self.doc, name.clone(), name, -(idx as i64 + 1), None)
        };
        network::EarlyPlace::new(&self.doc, live_ids, player)
    }

    /// A player's connection opens on the server before its Player is made:
    /// a ServerReplicator comes into the NetworkServer (its ChildAdded runs
    /// now, GetPlayer nil and the player not in Players yet) and the
    /// connection's item under the Stats' Network (REE
    /// tools/parity/expected/loopback/starting_replicators.txt). Returns the
    /// replicator, whose player the join sets once the Player is made.
    fn open_server_connection(&mut self) -> Ref {
        use rustudio_engine::runtime::domains::services;
        let root = self.doc.dom.root_ref();
        let ns = match self.doc.find_child(root, "NetworkServer") {
            Some(ns) => ns,
            None => self.doc.dom.insert(root, InstanceBuilder::new("NetworkServer").with_name("NetworkServer")),
        };
        let replicator = self.doc.dom.insert(ns, InstanceBuilder::new("ServerReplicator").with_name("ServerReplicator"));
        self.doc.mark_tree(replicator);
        // (the Stats' Network is a StatsItem: found by its name)
        let network = self.doc.find_child(root, "Stats").and_then(|s| {
            let stats = self.doc.dom.get_by_ref(s)?;
            stats.children().iter().copied().find(|&c| self.doc.dom.get_by_ref(c).is_some_and(|i| i.name == "Network"))
        });
        let stats = network.map(|net| {
            let item = services::connection_stats_item(&mut self.doc, net, Side::Server);
            self.doc.mark_tree(item);
            let below: Vec<Ref> = self.doc.dom.descendants_of(item).map(|i| i.referent()).collect();
            (net, item, below)
        });
        self.with_side(Side::Server, |rt, _, _| {
            let item = stats.as_ref().map_or(Ref::none(), |s| s.1);
            match rt.lua.app_data_mut::<services::Connections>() {
                Some(mut c) => c.0.push(services::Connection { player: Ref::none(), replicator, stats: item }),
                None => {
                    rt.lua.set_app_data(services::Connections(vec![services::Connection {
                        player: Ref::none(),
                        replicator,
                        stats: item,
                    }]));
                }
            }
            rt.notify_parent(replicator, Ref::none(), ns, Vec::new());
            if let Some((net, item, below)) = stats {
                rt.notify_parent(item, Ref::none(), net, below);
            }
            rt.dispatch();
        });
        replicator
    }

    /// A player's connection ends after its leave's events: its
    /// ServerReplicator and Stats item go.
    fn close_server_connection(&mut self, player: Ref) {
        use rustudio_engine::runtime::domains::services;
        self.with_side(Side::Server, |rt, _, _| {
            let gone: Vec<Ref> = match rt.lua.app_data_mut::<services::Connections>() {
                Some(mut c) => {
                    let mut gone = Vec::new();
                    c.0.retain(|c| {
                        let ends = c.player == player;
                        if ends {
                            gone.extend([c.replicator, c.stats]);
                        }
                        !ends
                    });
                    gone
                }
                None => return,
            };
            for r in gone.into_iter().filter(|r| r.is_some()) {
                rt.apply_parent(r, Ref::none());
            }
            rt.dispatch();
        });
    }

    /// Creates Players.<name> on the server with Backpack and PlayerGui
    /// filled from StarterPack / StarterGui (both replicate to the owning client).
    fn create_player(&mut self) {
        let multi = self.play.as_ref().is_some_and(|s| s.multi_client);
        let root = self.doc.dom.root_ref();
        let players = match self.doc.find_child(root, "Players") {
            Some(p) => p,
            None => self
                .doc
                .dom
                .insert(root, InstanceBuilder::new("Players").with_name("Players")),
        };
        let account = self.account.user_id().filter(|_| !multi);
        let player = new_player(&self.doc, self.player_name(), self.player_display_name(), self.player_user_id(), account);
        let player = self.doc.dom.insert(players, player);
        if self.play.as_ref().is_some_and(|s| s.admitted().is_some()) {
            let id = self.player_user_id();
            if let Some(inst) = self.doc.dom.get_by_ref_mut(player) {
                inst.properties.insert(ustr("CharacterAppearanceId"), Variant::Int64(id));
            }
        }
        // (StarterGear first: a spawn's new Backpack comes last, REE
        // loopback/character_respawn "listed [StarterGear PlayerGui Backpack]")
        self.doc.dom.insert(player, InstanceBuilder::new("StarterGear"));
        let gui = self.doc.dom.insert(
            player,
            InstanceBuilder::new("PlayerGui").with_name("PlayerGui"),
        );
        // (empty until the first spawn fills a new one: REE loopback/
        // player_join "Backpack={}" before the character)
        self.doc.dom.insert(
            player,
            InstanceBuilder::new("Backpack").with_name("Backpack"),
        );
        // A streaming server pauses a joining player in integrity modes 2
        // and 3 until its client is ready (replicate_streaming
        // `pauses_at_join`; the client's clear comes back by
        // `replicate_owner_props`).
        if self.play.as_ref().is_some_and(|s| s.map.streaming()) && replicate::pauses_at_join(&self.doc) {
            if let Some(inst) = self.doc.dom.get_by_ref_mut(player) {
                inst.properties.insert(ustr("GameplayPaused"), Variant::Bool(true));
            }
        }
        // PlayerGui starts empty: StarterGui is copied in when a character
        // spawns (reset_player_gui), as on Roblox.
        let _ = gui;
        // Teams: join the auto-assignable team with the fewest players.
        let team = self.doc.find_child(root, "Teams").and_then(|t| {
            let d = &self.doc;
            d.dom.get_by_ref(t).and_then(|i| {
                i.children().iter().copied().find(|c| {
                    d.class_of(*c).is_some_and(|k| k == "Team")
                        && !matches!(d.prop(*c, "AutoAssignable"), Some(Variant::Bool(false)))
                })
            })
        });
        if let Some(team) = team {
            let color = self.doc.prop(team, "TeamColor");
            if let Some(inst) = self.doc.dom.get_by_ref_mut(player) {
                inst.properties.insert(ustr("Team"), Variant::Ref(team));
                inst.properties
                    .insert(ustr("Neutral"), Variant::Bool(false));
                if let Some(c) = color {
                    inst.properties.insert(ustr("TeamColor"), c);
                }
            }
        }
        self.doc.mark_tree(player);
        if let Some(p) = self.play.as_mut() {
            p.player = player;
            if !p.authority.server {
                if let Some(w) = p.server.as_mut().and_then(|server| server.world.as_mut()) {
                    w.network_owners.join(player, p.time);
                }
            }
        }
        self.record(RepOp::Parent(player));
    }

    /// Client side of joining: LocalPlayer, PlayerScripts (client-only,
    /// filled from StarterPlayerScripts), then LocalScripts start.
    fn setup_client_player(
        &mut self,
        core: CoreScriptsLoad,
    ) {
        let Some(s) = self.play.as_ref() else { return };
        let Some(cplayer) = s.map.s2c.get(&s.player).copied() else {
            return;
        };
        // What the client got in its first copy came from the server.
        self.with_side(Side::Client, |rt, _, map| {
            let replicated: Vec<Ref> = map.c2s.keys().copied().collect();
            replicate::note_server_humanoids(rt, &replicated);
        });
        if let Some(cdoc) = self.play.as_mut().and_then(|s| s.other_doc.as_mut()) {
            let root = cdoc.dom.root_ref();
            if let Some(players) = cdoc.find_child(root, "Players") {
                if let Some(i) = cdoc.dom.get_by_ref_mut(players) {
                    i.properties
                        .insert(ustr("LocalPlayer"), Variant::Ref(cplayer));
                }
                cdoc.mark_prop(players, ustr("LocalPlayer"));
            }
            // The client's Workspace.CurrentCamera, made with its DataModel
            // (`replicate::initial_client`); made here only if its scripts
            // left none since (Studio's next Heartbeat would).
            if let Some(ws) = cdoc.workspace() {
                if let Some((cam, true)) = cdoc.replenish_camera() {
                    cdoc.mark_tree(cam);
                }
                // A joining client's camera is Fixed, whatever the edit
                // camera was saved as, until its first character makes it
                // Custom (REE loopback camera_spawn "start: Fixed nil").
                if let Some(Variant::Ref(cam)) = cdoc.prop(ws, "CurrentCamera") {
                    if let Some(i) = cdoc.dom.get_by_ref_mut(cam) {
                        i.properties.insert(
                            ustr("CameraType"),
                            Variant::Enum(rbx_dom_weak::types::Enum::from_u32(
                                mech::CAMERA_TYPE_FIXED,
                            )),
                        );
                    }
                    cdoc.mark_prop(cam, ustr("CameraType"));
                }
            }
            // The client makes its own PlayerGui as it joins, so it is there
            // when ReplicatedFirst's LocalScripts start [verified: Studio
            // 0.747 Preloaded::loadFromBuffer calls Player::createPlayerGui
            // (none made when one exists) on the local player; ReplicatedFirst
            // ::setAllInstancesHaveReplicated starts the scripts without
            // waiting for one]. The server's arrives as this one
            // (replicate::arrive).
            let has_gui = cdoc.dom.get_by_ref(cplayer).is_some_and(|i| {
                i.children().iter().any(|k| cdoc.dom.get_by_ref(*k).is_some_and(|c| c.class == "PlayerGui"))
            });
            if !has_gui {
                let gui = cdoc.dom.insert(cplayer, InstanceBuilder::new("PlayerGui").with_name("PlayerGui"));
                cdoc.mark_tree(gui);
            }
            let scripts = cdoc.dom.insert(
                cplayer,
                InstanceBuilder::new("PlayerScripts").with_name("PlayerScripts"),
            );
            if let Some(sps) = cdoc
                .find_child(root, "StarterPlayer")
                .and_then(|sp| cdoc.find_child(sp, "StarterPlayerScripts"))
            {
                for k in cdoc
                    .dom
                    .get_by_ref(sps)
                    .map(|i| i.children().to_vec())
                    .unwrap_or_default()
                {
                    let c = cdoc.dom.clone_within(k);
                    cdoc.dom.transfer_within(c, scripts);
                }
            }
            cdoc.mark_tree(scripts);
            // Reorder client Player children to match Roblox:
            // PlayerScripts, PlayerGui, StarterGear, Backpack, then anything else.
            let wanted = ["PlayerScripts", "PlayerGui", "StarterGear", "Backpack"];
            let mut ordered = Vec::new();
            for cls in wanted {
                if let Some(ch) = cdoc.dom.get_by_ref(cplayer).and_then(|p| {
                    p.children().iter().copied().find(|&c| {
                        cdoc.dom.get_by_ref(c).is_some_and(|i| i.class == cls)
                    })
                }) {
                    ordered.push(ch);
                }
            }
            let rest: Vec<Ref> = cdoc.dom.get_by_ref(cplayer).map(|p| {
                p.children().iter().copied().filter(|c| !ordered.contains(c)).collect()
            }).unwrap_or_default();
            for r in ordered.into_iter().chain(rest) {
                cdoc.dom.transfer_within(r, cplayer);
            }
        }
        self.sync_view_size();
        match core {
            Some(Ok((installed, note))) => {
                self.info(note);
                // Attach server handlers for RobloxReplicatedStorage version queries
                // (without calling `run_luau_as`, which would swap `shown_front()`).
                self.with_side(Side::Server, |rt, _, _| {
                    let _ = rustudio_engine::runtime::security::with_main_identity(
                        &rt.lua,
                        rustudio_engine::runtime::security::CORE,
                        || {
                            rt.lua
                                .load(r#"
                                    local rrs = game:GetService("RobloxReplicatedStorage")
                                    local gv = rrs:FindFirstChild("GetServerVersion")
                                    if gv then gv.OnServerInvoke = function() return "0.747.0.7470000" end end
                                    local gc = rrs:FindFirstChild("GetServerChannel")
                                    if gc then gc.OnServerInvoke = function() return "LIVE" end end
                                "#)
                                .set_name("=version_handlers")
                                .exec()
                        },
                    );
                    rt.dispatch();
                });
                // (how long the entry script's first run took, all the
                // CoreScripts it adds started up to their first yield)
                let t0 = rustudio_core::time::Instant::now();
                let started = self.with_side(Side::Client, |rt, _, _| rt.start_core_scripts(installed));
                match started {
                    Some(Ok(())) => {
                        self.info(format!("CoreScripts: StarterScript started in {} ms", t0.elapsed().as_millis()));
                        if let Some(s) = self.play.as_mut() {
                            s.game.core_scripts_active = true;
                        }
                    }
                    Some(Err(e)) => self.error(format!("CoreScripts: {e}")),
                    None => {}
                }
            }
            Some(Err(e)) => self.error(e),
            None => {}
        }
        self.with_side(Side::Client, |rt, _, _| {
            let Some(mut w) = rt.world_mut() else { return };
            let root = w.d().dom.root_ref();
            let Some(players) = w.d().find_child(root, "Players") else { return };
            if !matches!(w.d().prop(players, "LocalPlayer"), Some(Variant::Ref(p)) if p == cplayer)
                || w.d().find_child(cplayer, "PlayerGui").is_none()
            {
                return;
            }
            w.client_joined = true;
            // ReplicatedFirst precedes the player's scripts. Rescan the live
            // tree here: scripts replicated before join were never queued.
            let cd = w.d();
            let first = cd.find_child(root, "ReplicatedFirst");
            let mut local = client_scripts(cd, &[first, Some(cplayer)]);
            for &svc in cd.dom.get_by_ref(root).expect("root").children() {
                if Some(svc) == first || cd.dom.get_by_ref(svc)
                    .is_some_and(|i| i.class == "CoreGui" || i.class == "CorePackages")
                {
                    continue;
                }
                for i in cd.dom.descendants_of(svc) {
                    if i.class == "Script" && w.runs_here(i.referent())
                        && !(svc == players && cd.is_ancestor(cplayer, i.referent()))
                    {
                        local.push(i.referent());
                    }
                }
            }
            drop(w);
            for r in local {
                rt.start_collected(r);
            }
            rt.finish_client_loading();
            rt.dispatch();
        });
    }
}

/// Growth-aware throttle for mobile emergency Luau burst GC.
///
/// Reacts quickly (`750 ms`) when a script actually bursts Luau memory upward
/// (`+32 MiB` above the previous post-GC floor), but backs off to `20 s` when a
/// game's live working set sits steadily above the threshold so we never stall
/// the main thread with repeated stop-the-world GC passes every second.
#[cfg_attr(not(any(target_os = "ios", target_os = "android")), allow(dead_code))]
#[derive(Default)]
struct BurstGcGate {
    last_at: Option<std::time::Instant>,
    post_gc_total: usize,
}

#[cfg_attr(not(any(target_os = "ios", target_os = "android")), allow(dead_code))]
impl BurstGcGate {
    const SIDE_BYTES: usize = 220 << 20;
    const TOTAL_BYTES: usize = 260 << 20;
    const GROWTH_BYTES: usize = 32 << 20;
    const FAST_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(750);
    const STEADY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(20);

    fn should_collect(&mut self, now: std::time::Instant, lua_s: usize, lua_c: usize) -> bool {
        let total = lua_s.saturating_add(lua_c);
        let over_threshold =
            lua_s >= Self::SIDE_BYTES || lua_c >= Self::SIDE_BYTES || total >= Self::TOTAL_BYTES;
        if !over_threshold {
            self.post_gc_total = 0;
            return false;
        }
        let cooldown = match self.last_at {
            None => return {
                self.last_at = Some(now);
                true
            },
            Some(_) if self.post_gc_total == 0 || total >= self.post_gc_total.saturating_add(Self::GROWTH_BYTES) => {
                Self::FAST_COOLDOWN
            }
            Some(_) => Self::STEADY_COOLDOWN,
        };
        if self.last_at.is_none_or(|t| now.saturating_duration_since(t) >= cooldown) {
            self.last_at = Some(now);
            true
        } else {
            false
        }
    }

    fn note_after_collect(&mut self, lua_s: usize, lua_c: usize) {
        self.post_gc_total = lua_s.saturating_add(lua_c);
    }
}

impl Game {
    /// Frees what each side's scripts can no longer reach (Runtime::collect),
    /// twice a second, and drops the freed instances from the replication
    /// pairs. Roblox's Lua GC does the same; without it every tracer, hole
    /// and effect part a game ever made stayed in memory for the session.
    fn collect_garbage(&mut self, dt: f32, host: &dyn GameHost) {
        let Some(s) = self.play.as_mut() else { return };
        s.memstats_frames += 1;
        s.memstats_worst = s.memstats_worst.max(dt);
        // (A pass that stopped at its time budget goes on the next frame.)
        let pass = s.time - s.gc_at >= rustudio_core::mech::GC_INTERVAL || s.gc_more;
        let client_count = s.client_count;
        let viewed_client = s.viewed_client;
        {
            let _sc = rustudio_core::bench::scope("p9_gc_step");
            self.with_side(Side::Server, |rt, _, _| rt.gc_step(dt as f64));
            for idx in 0..client_count {
                self.swap_client(idx);
                if self.play.as_ref().is_some_and(|s| !s.bg_stepped) {
                    continue;
                }
                self.with_side(Side::Client, |rt, _, _| rt.gc_step(dt as f64));
            }
            self.swap_client(viewed_client);
        }
        // On iOS/Android, trigger an aggressive Luau GC + orphan sweep when a VM
        // bursts past 220/260 MiB (e.g. a zone streaming script creating/destroying
        // 40k-part zones during teleports), but back off when live memory sits
        // steadily above the threshold so we don't hitch every ~0.75 s.
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            static BURST_GC: std::sync::Mutex<BurstGcGate> = std::sync::Mutex::new(BurstGcGate {
                last_at: None,
                post_gc_total: 0,
            });
            let (lua_s, lua_c) = self
                .play
                .as_ref()
                .map_or((0usize, 0usize), |s| s.lua_memory_bytes());
            let due = BURST_GC
                .lock()
                .ok()
                .is_some_and(|mut gate| gate.should_collect(std::time::Instant::now(), lua_s, lua_c));
            if due {
                self.trim_play_memory_server_front();
                let (after_s, after_c) = self
                    .play
                    .as_ref()
                    .map_or((0usize, 0usize), |s| s.lua_memory_bytes());
                if let Ok(mut gate) = BURST_GC.lock() {
                    gate.note_after_collect(after_s, after_c);
                }
                rustudio_core::heap::trim_async();
            }
        }
        let Some(s) = self.play.as_mut() else { return };
        if !pass {
            return;
        }
        s.gc_at = s.time;
        let fallen = std::mem::take(&mut s.engine_orphans);
        let pinned_players: HashSet<Ref> = s.all_players().into_iter().collect();
        let pinned_models: HashSet<Ref> = s.all_player_character_models().into_iter().collect();
        let due = rustudio_engine::runtime::memstats_on() && s.time - s.memstats_at >= 5.0;
        let _sc = rustudio_core::bench::scope("p9_collect");
        let (server_freed, srv, server_cut) = {
            let mut server_output = Vec::new();
            let res = if let Some(s) = self.play.as_mut() {
                if let Some(server) = s.server.as_mut() {
                    if let Some(mut w) = server.world.take() {
                        w.doc = Some(std::mem::replace(&mut self.doc, Document::placeholder()));
                        server.runtime.enter(w);
                        for r in &fallen {
                            server.runtime.note_orphan(*r);
                        }
                        // (Plugin roots and the objects plugins made stay: src/plugin_host.)
                        let plugin_pins = host.plugin_pins(&server.runtime.lua);
                        let map_ref = &s.map;
                        let slots_ref = &s.client_slots;
                        let freed = server.runtime.collect(
                            &|r| {
                                pinned_players.contains(&r)
                                    || pinned_models.contains(&r)
                                    || map_ref.s2c.contains_key(&r)
                                    || (client_count > 1
                                        && slots_ref
                                            .iter()
                                            .flatten()
                                            .any(|slot| slot.map.s2c.contains_key(&r)))
                                    || plugin_pins.contains(&r)
                            },
                            rustudio_core::mech::GC_BUDGET,
                        );
                        let cut = server.runtime.world_mut().is_some_and(|w| w.gc_cut);
                        let stats = if due { server.runtime.mem_stats() } else { String::new() };
                        let mut w = server.runtime.leave();
                        self.doc = w.doc.take().expect("server document returned");
                        server_output = std::mem::take(&mut w.output);
                        server.world = Some(w);
                        s.map.forget_collected_server(&freed);
                        for slot in s.client_slots.iter_mut().flatten() {
                            slot.map.forget_collected_server(&freed);
                        }
                        (freed.len(), stats, cut)
                    } else {
                        Default::default()
                    }
                } else {
                    Default::default()
                }
            } else {
                Default::default()
            };
            for (level, text) in server_output {
                self.push_log(level, format!("[Server] {text}"));
            }
            res
        };
        let mut client_freed = 0usize;
        let mut cli = String::new();
        let mut client_cut = false;
        for idx in 0..client_count {
            self.swap_client(idx);
            let (freed_i, cli_i, cut_i) = self
                .with_side(Side::Client, |rt, _, map| {
                    let plugin_pins = host.plugin_pins(&rt.lua);
                    let freed = rt.collect(&|r| map.client_pinned(r) || plugin_pins.contains(&r), rustudio_core::mech::GC_BUDGET);
                    map.forget_collected_client(&freed);
                    let cut = rt.world_mut().is_some_and(|w| w.gc_cut);
                    (freed.len(), if due && idx == 0 { rt.mem_stats() } else { String::new() }, cut)
                })
                .unwrap_or_default();
            client_freed += freed_i;
            if idx == 0 {
                cli = cli_i;
            }
            client_cut |= cut_i;
        }
        self.swap_client(viewed_client);
        let Some(s) = self.play.as_mut() else { return };
        s.gc_more = server_cut || client_cut;
        if !due {
            return;
        }
        let span = (s.time - s.memstats_at).max(1e-3);
        let fps = s.memstats_frames as f64 / span;
        let worst = s.memstats_worst * 1000.0;
        s.memstats_at = s.time;
        s.memstats_frames = 0;
        s.memstats_worst = 0.0;
        let rss = rustudio_core::platform::resident_bytes().map(|b| (b / 1024).to_string()).unwrap_or_default();
        let time = s.time;
        let (rs2c, rc2s) = (s.map.s2c.len(), s.map.c2s.len());
        eprintln!(
            "MEMSTATS t={time:.0} rss_kb={rss} fps={fps:.1} worst_ms={worst:.0} gc_freed={server_freed}/{client_freed} rep={rs2c}/{rc2s} | server {srv} | client {cli}"
        );
    }

    /// Whether the client's copy of the server's tool `t` is in a Backpack.
    fn client_copy_in_backpack(&mut self, t: Ref) -> bool {
        self.with_side(Side::Client, |rt, _, map| {
            let ct = map.s2c.get(&t).copied()?;
            let w = rt.world_mut()?;
            let d = w.d();
            let p = d.dom.get_by_ref(ct)?.parent();
            Some(d.class_of(p).is_some_and(|c| c == "Backpack"))
        })
        .flatten()
        .unwrap_or(false)
    }

    /// Whether the active client's copy of server tool `t` is where the
    /// server's is.
    fn client_has_move(&mut self, t: Ref) -> bool {
        self.with_side(Side::Client, |rt, server, map| {
            let sp = server.and_then(|d| d.dom.get_by_ref(t)).map(|i| i.parent());
            let cp = map.s2c.get(&t).and_then(|&ct| rt.world_mut().and_then(|w| w.d().dom.get_by_ref(ct).map(|i| i.parent())));
            cp.is_some() && sp.and_then(|sp| map.s2c.get(&sp).copied()) == cp
        })
        .unwrap_or(true)
    }

    /// The server's grips a client's own equip made (its waiting ops in
    /// `ops`), paired with the client's grip of that tool: the client's grip
    /// arrives with its move (REE services/tools.rs "A client's own tools"),
    /// and the server's later removal takes it away. A client that took its
    /// own away meanwhile takes nothing.
    fn pair_own_grips(&mut self, ops: std::ops::Range<usize>) {
        let grips: Vec<(Ref, Ref)> = self
            .with_side(Side::Server, |rt, _, _| {
                let Some(server) = rt.world_mut() else { return Vec::new() };
                let d = server.d();
                server.rep.get(ops).unwrap_or(&[])
                    .iter()
                    .filter_map(|op| match op {
                        RepOp::ParentTo(r, ..) | RepOp::Parent(r) => Some(*r),
                        _ => None,
                    })
                    .filter_map(|r| {
                        let i = d.dom.get_by_ref(r)?;
                        if i.name != "RightGrip" || !doc::is_a(&i.class, "Weld") {
                            return None;
                        }
                        let Some(Variant::Ref(handle)) = d.prop(r, "Part1") else { return None };
                        Some((r, d.dom.get_by_ref(handle)?.parent()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if grips.is_empty() {
            return;
        }
        self.with_side(Side::Client, |rt, _, map| {
            for (grip, tool) in grips {
                let own = map.s2c.get(&tool).and_then(|ct| rt.world_mut()?.own_grip_of.get(ct).copied());
                if let Some(own) = own.filter(|_| !map.s2c.contains_key(&grip)) {
                    map.adopt(grip, own);
                }
            }
        });
    }

    /// Streams queued server changes to the client, within the frame's
    /// replication budget (`replicate::apply_budgeted`).
    fn replicate(&mut self) {
        self.replicate_with(true, true);
    }

    /// Applies every waiting server change now: engine steps that read the
    /// client copy right after (player join, character spawn).
    fn replicate_now(&mut self) {
        self.replicate_with(false, true);
    }

    /// `dispatch` false: the change handlers wait for the clients' dispatch
    /// after their legacy queue (`receive_point`).
    fn replicate_with(&mut self, budgeted: bool, dispatch: bool) {
        // (players a server script took out of Players: the InvokeClient
        // calls waiting on them fail, REE loopback/player_leaving "Player
        // <name> disconnected during remote call to ...")
        let left: Vec<Ref> = self.server_world().map(|w| std::mem::take(&mut w.players_left)).unwrap_or_default();
        if !left.is_empty() {
            self.with_side(Side::Server, |rt, _, _| {
                for &p in &left {
                    let name = rustudio_engine::runtime::world(&rt.lua)
                        .ok()
                        .and_then(|w| w.d().dom.get_by_ref(p).map(|i| i.name.clone()))
                        .unwrap_or_default();
                    rt.fail_invokes_for_player(p, &format!("Player {name} disconnected during remote call"));
                }
            });
            // (each client's copy of the move fires PlayerRemoving)
            let (count, at) = self.play.as_ref().map_or((0, 0), |s| (s.client_count, s.active_client));
            for idx in 0..count {
                self.swap_client(idx);
                let mine: Vec<Ref> = self
                    .play
                    .as_ref()
                    .map(|s| left.iter().filter_map(|p| s.map.s2c.get(p).copied()).collect())
                    .unwrap_or_default();
                if let Some(w) = self.client_world() {
                    w.players_leaving.extend(mine);
                }
            }
            self.swap_client(at);
        }
        let (mut ops, mut requests, trees) = match self.server_world() {
            Some(w) => (
                std::mem::take(&mut w.rep),
                std::mem::take(&mut w.stream_requests),
                std::mem::take(&mut w.destroyed_trees),
            ),
            None => return,
        };
        // (the remotes with calls not yet delivered, which a destroy waits
        // behind: `RepMap::calls_in_flight`)
        let calls: Vec<Ref> = if ops.iter().any(|o| matches!(o, RepOp::Destroy(_))) {
            self.server_world().map(|w| w.outbox.iter().map(|m| m.inst).collect()).unwrap_or_default()
        } else {
            Vec::new()
        };
        let streaming_batch_id = if let Some(s) = self.play.as_mut() {
            let cursor = std::mem::take(&mut s.streaming_rep_cursor).min(ops.len());
            if let Some(idx) = s.streaming_index.clone() {
                s.streaming_batch_id = s.streaming_batch_id.wrapping_add(1);
                let bid = s.streaming_batch_id;
                idx.lock().unwrap().apply_ops(&self.doc, Some(bid), &ops[cursor..]);
                Some(bid)
            } else {
                None
            }
        } else {
            None
        };
        let Some((client_count, prev_active)) = self.play.as_ref().map(|p| (p.client_count, p.active_client)) else {
            return;
        };
        if client_count == 0 {
            return;
        }
        let own_moves = self.play.as_mut().map(|p| std::mem::take(&mut p.own_tool_moves)).unwrap_or_default();
        // (the ops of a client's own tool moves, which that client skips)
        let skips = |idx: usize, ops: &[RepOp], doc: Option<&Document>| -> Vec<usize> {
            let Some(doc) = doc else { return Vec::new() };
            own_moves
                .iter()
                .filter(|(i, _)| *i == idx)
                .flat_map(|(_, range)| range.clone())
                .filter(|&at| match ops.get(at) {
                    Some(RepOp::ParentTo(r, ..) | RepOp::Parent(r)) => doc.class_of(*r).is_some_and(|c| doc::is_a(&c, "Tool")),
                    _ => false,
                })
                .collect()
        };
        let drop_at = |ops: &mut Vec<RepOp>, at: Vec<usize>| {
            if at.is_empty() {
                return;
            }
            let mut i = 0;
            ops.retain(|_| {
                let keep = !at.contains(&i);
                i += 1;
                keep
            });
        };
        let server_authority = self.play.as_ref().is_some_and(|p| p.authority.server);
        let control_schemas = if server_authority {
            self.with_side(Side::Server, |rt, _, _| {
                rustudio_engine::runtime::domains::world::controls::export_schemas(&rt.lua)
            })
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        // Single-client fast path: zero op cloning.
        if client_count == 1 {
            let Some(play) = self.play.as_ref().filter(|p| p.client.is_some()) else { return };
            let streaming = play.map.streaming();
            if !streaming && ops.is_empty() && play.map.backlog() == 0 && control_schemas.is_empty() {
                return;
            }
            let player = play.player;
            self.with_side_physics(Side::Client, |rt, server, map, physics| {
                map.calls_in_flight = calls;
                map.destroyed_trees.extend(trees);
                if !own_moves.is_empty() {
                    let at = skips(0, &ops, server);
                    drop_at(&mut ops, at);
                }
                if let Some(server) = server {
                    let had_backlog = map.backlog() > 0;
                    if streaming {
                        let _sc = rustudio_core::bench::scope("rep_stream_update");
                        replicate::update_streaming_batched(server, rt, map, player, physics, &mut ops, requests, streaming_batch_id);
                    }
                    if budgeted {
                        replicate::apply_budgeted(server, rt, map, ops);
                    } else if streaming
                        && rt.world_mut().is_some_and(|w| w.realtime)
                        && (had_backlog || map.stream_backlog() > 64)
                    {
                        replicate::apply_immediate_with_deferred(server, rt, map, ops, Vec::new());
                    } else {
                        replicate::apply(server, rt, map, ops);
                    }
                    if streaming {
                        replicate::finish_streaming(server, rt, map);
                    }
                    rt.settle_tool_arrivals();
                }
                if !control_schemas.is_empty() {
                    rustudio_engine::runtime::domains::world::controls::import_schemas(&rt.lua, &control_schemas, &map.s2c);
                }
                if dispatch {
                    let _sc = rustudio_core::bench::scope("rep_dispatch");
                    rt.dispatch();
                }
            });
            return;
        }
        // Multi-client fan-out: each client receives the same server ops through
        // its own RepMap (with its own `for_player` filtering and streaming focus).
        for idx in 0..client_count {
            self.swap_client(idx);
            let Some(play) = self.play.as_ref().filter(|p| p.client.is_some()) else {
                continue;
            };
            let streaming = play.map.streaming();
            let player = play.player;
            let mut c_ops = if idx + 1 == client_count {
                std::mem::take(&mut ops)
            } else {
                ops.clone()
            };
            let c_reqs: Vec<_> = if requests.is_empty() {
                Vec::new()
            } else if idx + 1 == client_count {
                std::mem::take(&mut requests)
                    .into_iter()
                    .filter(|r| r.player.is_none() || r.player == player)
                    .collect()
            } else {
                requests
                    .iter()
                    .filter(|r| r.player.is_none() || r.player == player)
                    .cloned()
                    .collect()
            };
            if !streaming && c_ops.is_empty() && play.map.backlog() == 0 && control_schemas.is_empty() {
                continue;
            }
            self.with_side_physics(Side::Client, |rt, server, map, physics| {
                map.calls_in_flight = calls.clone();
                map.destroyed_trees.extend(trees.iter().map(|(k, v)| (*k, v.clone())));
                if !own_moves.is_empty() {
                    let at = skips(idx, &c_ops, server);
                    drop_at(&mut c_ops, at);
                }
                if let Some(server) = server {
                    let had_backlog = map.backlog() > 0;
                    if streaming {
                        let _sc = rustudio_core::bench::scope("rep_stream_update");
                        replicate::update_streaming_batched(server, rt, map, player, physics, &mut c_ops, c_reqs, streaming_batch_id);
                    }
                    if budgeted {
                        replicate::apply_budgeted(server, rt, map, c_ops);
                    } else if streaming
                        && rt.world_mut().is_some_and(|w| w.realtime)
                        && (had_backlog || map.stream_backlog() > 64)
                    {
                        replicate::apply_immediate_with_deferred(server, rt, map, c_ops, Vec::new());
                    } else {
                        replicate::apply(server, rt, map, c_ops);
                    }
                    if streaming {
                        replicate::finish_streaming(server, rt, map);
                    }
                    rt.settle_tool_arrivals();
                }
                if !control_schemas.is_empty() {
                    rustudio_engine::runtime::domains::world::controls::import_schemas(&rt.lua, &control_schemas, &map.s2c);
                }
                if dispatch {
                    let _sc = rustudio_core::bench::scope("rep_dispatch");
                    rt.dispatch();
                }
            });
        }
        self.swap_client(prev_active);
    }

    /// The driver's seat inputs to the server, after the client's scripts
    /// (the PlayerModule's VehicleController, a game's own): a client's
    /// `VehicleSeat.ThrottleFloat` / `SteerFloat` are the seat properties a
    /// Roblox server takes from it (accepted from any client with no
    /// ownership check), and the server's Throttle / Steer follow them
    /// [verified: matches Roblox].
    fn replicate_vehicle_seat(&mut self, seat: Ref, cseat: Ref) {
        let floats = |d: &Document, r: Ref| {
            let f = |k: &str| match d.prop(r, k) {
                Some(Variant::Float32(f)) => f,
                Some(Variant::Int32(n)) => n as f32,
                _ => 0.0,
            };
            [f("ThrottleFloat"), f("SteerFloat")]
        };
        let Some(client) = self.with_side(Side::Client, |rt, _, _| rt.world_mut().map(|w| floats(w.d(), cseat))).flatten() else {
            return;
        };
        let server = floats(&self.doc, seat);
        let changed: Vec<(&'static str, f32)> = ["ThrottleFloat", "SteerFloat"]
            .into_iter()
            .zip(client)
            .zip(server)
            .filter(|((_, c), s)| (c - s).abs() > 1e-4)
            .map(|(c, _)| c)
            .collect();
        if changed.is_empty() {
            return;
        }
        self.with_side(Side::Server, |rt, _, _| {
            for (name, f) in &changed {
                rt.apply_prop_from_client(seat, name, Variant::Float32(*f));
                let int = if *name == "ThrottleFloat" { "Throttle" } else { "Steer" };
                rt.apply_prop_from_client(seat, int, Variant::Int32(vehicle_seat_int(*f)));
            }
            rt.dispatch();
        });
    }

    /// The properties a Roblox server takes from the client that owns them,
    /// sent as that client changes them, after its scripts: its character
    /// Humanoid's MoveDirection (as MoveDirectionInternal, whose setter
    /// raises MoveDirection's Changed on the server), Jump (as
    /// JumpReplicate, which raises Jump's) and Sit [verified: matches
    /// Roblox; the API dump tags MoveDirection and Jump NotReplicated, so
    /// the hidden twins are their only way over]; and its Player's
    /// GameplayPaused, which the client
    /// sets as its streaming pause starts and ends (replicate_streaming
    /// `pauses_at_join` has the evidence). A server script reading the
    /// player's `Humanoid.MoveDirection` saw zero while it walked. Only a
    /// value the client's copy changed to is sent (one replicated to it is
    /// the server's own, and is skipped), and none comes back to it.
    /// `before_step`: the call before the characters step, which takes the
    /// client's PreAnimation changes. A value its copy has then that the
    /// server already has came from the server at the client's receive
    /// point (after its render step) and is left for the step's end: taken
    /// as the client's own, the client's next Move undid a server's
    /// Humanoid:Move on a character the server owns every other frame.
    fn replicate_owner_props(&mut self, before_step: bool) {
        let Some(s) = self.play.as_ref() else { return };
        let Some(cd) = s.other_doc.as_ref() else { return };
        let peer = s
            .client
            .as_ref()
            .and_then(|c| c.world.as_ref())
            .and_then(|w| w.play_peer.as_deref())
            .filter(|p| p.has_control);
        let mut keys: Vec<(Ref, &'static str)> = Vec::new();
        let mut jumped = false;
        if let Some(ch) = s.character.as_ref().filter(|c| !c.dead) {
            keys.extend(OWNER_HUMANOID_PROPS.iter().map(|p| (ch.humanoid, *p)));
            jumped = ch.jump_request || (before_step && s.game.jump);
        }
        if s.player.is_some() {
            keys.push((s.player, "GameplayPaused"));
        }
        let now: Vec<((Ref, &'static str), Variant)> = keys
            .into_iter()
            .filter_map(|k| {
                if let Some(peer) = peer {
                    let v = match k.1 {
                        "MoveDirection" => Variant::Vector3(rbx_dom_weak::types::Vector3::new(
                            peer.direction.x,
                            peer.direction.y,
                            peer.direction.z,
                        )),
                        "Jump" => Variant::Bool(jumped),
                        "Sit" => Variant::Bool(peer.humanoid.as_ref().is_some_and(|h| h.sit)),
                        "GameplayPaused" => Variant::Bool(peer.gameplay_paused),
                        _ => owner_prop_default(k.1),
                    };
                    return Some((k, v));
                }
                let c = *s.map.s2c.get(&k.0)?;
                let v = cd.prop(c, k.1).unwrap_or_else(|| owner_prop_default(k.1));
                // A Jump set and cleared again within the frame (the
                // PlayerModule writes it every RenderStepped) still went:
                // JumpReplicate goes with each set. This step's jump request
                // stands for it.
                let v = if k.1 == "Jump" && jumped { Variant::Bool(true) } else { v };
                cd.exists(c).then_some((k, v))
            })
            .collect();
        let mut sends = Vec::new();
        let mut seen = HashMap::with_capacity(now.len());
        for (k, v) in now {
            let last = s.owner_sent.get(&k);
            let moved = last.is_some_and(|last| *last != v);
            let send = moved && self.doc.prop(k.0, k.1).unwrap_or_else(|| owner_prop_default(k.1)) != v;
            if send {
                sends.push((k, v.clone()));
            }
            let kept = last.filter(|_| before_step && !send).cloned();
            seen.insert(k, kept.unwrap_or(v));
        }
        if let Some(s) = self.play.as_mut() {
            s.owner_sent = seen;
        }
        if sends.is_empty() {
            return;
        }
        self.with_side(Side::Server, |rt, _, _| {
            for ((r, name), v) in sends {
                rt.apply_prop_from_client(r, name, v);
            }
            rt.dispatch();
        });
    }

    /// Default placement hint for newly opened `Tab::PlayClient(cid)` tabs:
    /// Play Solo docks its Client tab beside `Tab::Viewport`, while Server &
    /// Clients follows the user's `PlayClientOpenMode` preference.
    pub fn play_client_default_placement(&self) -> PlayClientDefaultPlacement {
        if self.play.as_ref().is_some_and(|s| !s.multi_client) {
            PlayClientDefaultPlacement::DockedBesideViewport
        } else {
            PlayClientDefaultPlacement::UserPreference
        }
    }

    /// Returns the `PlayView` of the currently focused Client (from
    /// `ClientWindowState.view` in `multi_window` mode, falling back to
    /// `s.presentation`).
    pub fn active_client_view(&self) -> Option<&PlayView> {
        let s = self.play.as_ref()?;
        if s.multi_window {
            if let Some(idx) = s.focused_client {
                if let Some(v) = s.client_windows.get(idx).and_then(|w| w.view.as_ref()) {
                    return Some(v);
                }
            }
            if !s.multi_client {
                if let Some(v) = s.client_windows.first().and_then(|w| w.view.as_ref()) {
                    return Some(v);
                }
            }
        }
        s.presentation.as_ref()
    }

    /// Legacy button input can reach server Scripts in the player's
    /// replicated PlayerGui during local Play.
    pub(super) fn fire_server_gui_buttons(&mut self, buttons: Vec<GuiEvent>) {
        if buttons.is_empty() {
            return;
        }
        if self.play.as_ref().is_some_and(|s| s.server.is_none()) {
            if let Some(s) = self.play.as_mut() {
                for event in buttons {
                    let GuiEvent::Fire(client, name @ ("MouseButton1Down" | "MouseButton1Click"), args) = event else {
                        continue;
                    };
                    let Some(&wire_btn) = s.map.c2s.get(&client) else { continue };
                    let nums: Vec<f64> = args
                        .into_iter()
                        .filter_map(|a| match a {
                            GuiArg::Num(n) => Some(n),
                            _ => None,
                        })
                        .collect();
                    s.pending_guest_gui_buttons.push((wire_btn, name == "MouseButton1Click", nums));
                }
            }
            return;
        }
        let Some(gui) = self.play.as_ref()
            .and_then(|s| self.doc.find_child(s.player, "PlayerGui"))
        else {
            return;
        };
        self.with_side(Side::Server, |rt, _, map| {
            for event in buttons {
                let GuiEvent::Fire(client, name @ ("MouseButton1Down" | "MouseButton1Click"), args) = event else {
                    continue;
                };
                let Some(server) = map.c2s.get(&client).copied() else {
                    continue;
                };
                let owned_button = rt.world_mut().is_some_and(|w| {
                    w.d().class_of(server).is_some_and(|class| doc::is_a(&class, "GuiButton"))
                        && w.d().is_ancestor(gui, server)
                });
                if owned_button {
                    let args = args.into_iter().filter_map(|arg| match arg {
                        GuiArg::Num(n) => Some(Value::Number(n)),
                        _ => None,
                    }).collect();
                    rt.fire(server, name, args);
                }
            }
            rt.dispatch();
        });
    }

    /// Carries remote calls across: every client → server first (so replies can
    /// come back in the same frame), then server → targeted or all clients.
    /// Each side's receive point, at its frame's start (REE src/loopback/
    /// mod.rs `receive`, scheduler.rs `heartbeat_timers`): what the other
    /// side sent since its last one arrives, its RemoteFunction calls and
    /// answers resuming at once, then the legacy wait / delay / spawn queue
    /// resumes, then the event and change handlers run; all before
    /// PreAnimation, reading the last frame's time(). The server's comes
    /// first, and what it sends there reaches the clients at theirs in the
    /// same frame (REE remote_phase "OnServerInvoke ... Heartbeat > wait",
    /// "OnClientEvent ... wait > PreAnimation"; remote_time "time() of the
    /// Heartbeat before true").
    fn receive_point(&mut self, dt: f32) {
        let Some((client_count, server)) = self.play.as_ref().map(|s| (s.client_count, s.server.is_some())) else {
            return;
        };
        // (a remote guest's server is elsewhere: what it sent comes in
        // through the transport)
        if server {
            self.deliver_to_server();
            let equips = self.play.as_mut().map(|s| std::mem::take(&mut s.server_equips)).unwrap_or_default();
            for (idx, tool, by_parent) in equips {
                self.swap_client(idx);
                // (an EquipTool the client undid before it was sent, its
                // UnequipTools in the same frame or the next: the client's
                // moves reached the server themselves, and it grips nothing,
                // REE loopback/character_client_tools "equip and unequip in
                // a frame: both then: A Backpack, no grip")
                if !by_parent && tool.is_some_and(|t| self.client_copy_in_backpack(t)) {
                    continue;
                }
                let start = self.server_world().map_or(0, |w| w.rep.len());
                self.server_equip(tool, by_parent);
                let end = self.server_world().map_or(0, |w| w.rep.len());
                // (a move the client did not make itself, its EquipTool of a
                // Workspace tool, reaches it as the server's)
                if end > start && tool.is_none_or(|t| self.client_has_move(t)) {
                    self.pair_own_grips(start..end);
                    if let Some(s) = self.play.as_mut() {
                        s.own_tool_moves.push((idx, start..end));
                    }
                }
            }
            self.with_side(Side::Server, |rt, _, _| {
                rt.resume_legacy(dt as f64);
                rt.dispatch();
            });
        }
        if client_count == 0 {
            return;
        }
        let viewed = self.play.as_ref().map_or(0, |s| s.viewed_client);
        if server {
            self.replicate_with(true, false);
            self.deliver_to_clients();
        }
        let arrivals = self.play.as_mut().map(|s| std::mem::take(&mut s.arrivals)).unwrap_or_default();
        for a in arrivals {
            self.swap_client(a.idx);
            let Some(s2c) = self.play.as_ref().map(|s| {
                let refs = a.hums.iter().flat_map(|e| [e.humanoid_server, e.seat_server]).flatten().chain(a.npcs.iter().flat_map(|e| match *e {
                    npc::NpcEvent::State(h, _, _, seat) => [Some(h), seat],
                    npc::NpcEvent::Prop(h, _) | npc::NpcEvent::Running(h, _) | npc::NpcEvent::Move(h, _, _) => [Some(h), None],
                }).flatten()).chain(a.walks.iter().map(|w| w.0)).chain(a.unequips.iter().copied());
                refs.filter_map(|r| Some((r, *s.map.s2c.get(&r)?))).collect::<rustudio_core::RefMap>()
            }) else {
                continue;
            };
            self.with_side(Side::Client, |rt, _, _| {
                ServerPhase::fire_humanoid_list(a.hums.iter(), rt, Some(&s2c), true);
                ServerPhase::fire_npcs_list(&a.npcs, rt, Some(&s2c));
                for &(h, reached) in &a.walks {
                    if let Some(&ch) = s2c.get(&h) {
                        rt.fire(ch, "MoveToFinished", vec![Value::Boolean(reached)]);
                    }
                }
                for t in &a.unequips {
                    if let Some(&ct) = s2c.get(t) {
                        if !rt.take_unequipped_fired(ct) {
                            rt.fire(ct, "Unequipped", Vec::new());
                        }
                    }
                }
            });
        }
        for idx in 0..client_count {
            self.swap_client(idx);
            self.with_side(Side::Client, |rt, _, _| {
                rt.resume_legacy(dt as f64);
                rt.dispatch();
            });
        }
        self.swap_client(viewed);
    }

    /// What each client sent the server (`receive_point`).
    fn deliver_to_server(&mut self) {
        let Some((client_count, prev_active)) = self.play.as_ref().map(|p| (p.client_count, p.active_client)) else {
            return;
        };
        // 1. Client → Server across all clients.
        for idx in 0..client_count {
            self.swap_client(idx);
            let Some(player) = self.play.as_ref().map(|p| p.player) else {
                continue;
            };
            let to_server = self
                .client_world()
                .map(|w| std::mem::take(&mut w.outbox))
                .unwrap_or_default();
            let to_server = match self.play.as_mut() {
                Some(s) => s.map.gate_client_remotes(to_server),
                None => to_server,
            };
            rustudio_engine::runtime::domains::services::perf::remotes(false, &to_server);
            if std::env::var_os("RUSTUDIO_GUI_DEBUG").is_some() {
                for m in &to_server {
                    let name = self
                        .play_other_doc()
                        .and_then(|d| d.dom.get_by_ref(m.inst).map(|i| i.name.clone()))
                        .unwrap_or_default();
                    let mapped = self
                        .play
                        .as_ref()
                        .is_some_and(|s| s.map.c2s.contains_key(&m.inst));
                    self.info(format!(
                        "[remote] client {} → server {name} ({:?}) mapped={mapped} args={:?}",
                        idx + 1, m.kind, m.args
                    ));
                }
            }
            if !to_server.is_empty() {
                self.with_side(Side::Server, |rt, _, map| {
                    let mut adopted = Vec::new();
                    let m: &RepMap = map;
                    let c2s = |c: Ref| m.remote_server_ref(c);
                    for mut msg in to_server {
                        // (a client's grip of its own tool: the server's copy,
                        // paired with the client's)
                        if let RemoteKind::ToolGrip = msg.kind {
                            let (Some(tool), Some(rustudio_engine::runtime::Xfer::Inst(holder))) =
                                (m.c2s.get(&msg.inst).copied(), msg.args.first())
                            else {
                                continue;
                            };
                            let Some(holder) = m.c2s.get(holder).copied() else { continue };
                            if let Some(made) = rt.take_client_grip(tool, holder) {
                                // (an in-process client names its grip, even one it
                                // has taken away since; a networked guest's arrives
                                // as the one it made: replicate.rs `own_grip`)
                                if let Some(rustudio_engine::runtime::Xfer::Inst(grip)) = msg.args.get(1) {
                                    adopted.push((made, *grip));
                                }
                            }
                            continue;
                        }
                        replicate::wire_xfer(&mut msg.args);
                        if let RemoteKind::Reply(id, ok) = msg.kind {
                            rt.finish_invoke(id, ok, &msg.args, &c2s);
                            continue;
                        }
                        let Some(remote) = m.c2s.get(&msg.inst).copied() else {
                            continue;
                        };
                        match msg.kind {
                            RemoteKind::Event if rustudio_engine::runtime::domains::web_social::is_engine_msg(&msg.args) => {
                                rustudio_engine::runtime::domains::web_social::engine_message(rt, remote, player, &msg.args, &c2s)
                            }
                            RemoteKind::Event if rustudio_engine::runtime::domains::gui_input::is_engine_msg(&msg.args) => {
                                rustudio_engine::runtime::domains::gui_input::engine_message(rt, remote, player, &msg.args, &c2s)
                            }
                            RemoteKind::Event | RemoteKind::UnreliableEvent => rt.deliver_event(
                                remote,
                                "OnServerEvent",
                                Some(player),
                                &msg.args,
                                &c2s,
                            ),
                            RemoteKind::Invoke(id) => {
                                rt.serve_invoke(remote, player, id, &msg.args, &c2s)
                            }
                            RemoteKind::ToolEvent(ev) => {
                                // Only fire server Activated/Deactivated when the server actually has the tool in this player's character.
                                let in_char = rt.world_mut().is_some_and(|w| {
                                    let d = w.d();
                                    let ch = match d.prop(player, "Character") {
                                        Some(Variant::Ref(c)) if c.is_some() => Some(c),
                                        _ => None,
                                    };
                                    ch.is_some() && d.dom.get_by_ref(remote).map(|i| i.parent()) == ch
                                });
                                if in_char {
                                    rt.fire(remote, ev, vec![]);
                                }
                            }
                            RemoteKind::Reply(..) | RemoteKind::ToolGrip => {}
                        }
                    }
                    for (made, grip) in adopted {
                        map.adopt(made, grip);
                    }
                });
            }
        }
        self.swap_client(prev_active);
    }

    /// What the server sent each client, by its target: Some(player) to
    /// that client, None to every joined one (`receive_point`).
    fn deliver_to_clients(&mut self) {
        let Some((client_count, prev_active)) = self.play.as_ref().map(|p| (p.client_count, p.active_client)) else {
            return;
        };
        // 2. Server → Clients (routed by `msg.target`: Some(player) to that
        //    client only; None to every joined client).
        let to_clients_raw = self
            .server_world()
            .map(|w| std::mem::take(&mut w.outbox))
            .unwrap_or_default();
        let mut per_client: Vec<Vec<rustudio_engine::runtime::RemoteMsg>> =
            (0..client_count).map(|_| Vec::new()).collect();
        if client_count == 1 {
            per_client[0] = to_clients_raw;
        } else {
            for msg in to_clients_raw {
                if let Some(target_player) = msg.target {
                    if let Some(idx) = self.play.as_ref().and_then(|s| s.client_of_player(target_player)) {
                        per_client[idx].push(msg);
                    }
                } else {
                    for idx in 0..client_count {
                        if idx + 1 == client_count {
                            per_client[idx].push(msg);
                            break;
                        } else {
                            per_client[idx].push(msg.clone());
                        }
                    }
                }
            }
        }
        for (idx, raw) in per_client.into_iter().enumerate() {
            self.swap_client(idx);
            // Behind the replication sent before them (Roblox keeps one order).
            let to_client = match self.play.as_mut() {
                Some(s) => s.map.gate_remotes(raw),
                None => raw,
            };
            rustudio_engine::runtime::domains::services::perf::remotes(true, &to_client);
            if !to_client.is_empty() {
                if let Some(peer) = self.client_world().and_then(|w| w.play_peer.as_deref_mut()) {
                    peer.calls.extend(to_client);
                    continue;
                }
                self.with_side(Side::Client, |rt, _, map| {
                    let m: &RepMap = map;
                    let s2c = |s: Ref| m.remote_client_ref(s);
                    for mut msg in to_client {
                        replicate::wire_xfer(&mut msg.args);
                        match msg.kind {
                            RemoteKind::Event if rustudio_engine::runtime::domains::web_social::is_engine_msg(&msg.args) => {
                                if let Some(remote) = m.s2c.get(&msg.inst).copied() {
                                    rustudio_engine::runtime::domains::web_social::engine_message(rt, remote, Ref::none(), &msg.args, &s2c);
                                }
                            }
                            RemoteKind::Event | RemoteKind::UnreliableEvent => {
                                let target = if matches!(msg.kind, RemoteKind::Event) {
                                    m.reliable_event_target(msg.inst)
                                } else {
                                    m.s2c.get(&msg.inst).copied()
                                };
                                if let Some(remote) = target {
                                    rt.deliver_event(remote, "OnClientEvent", None, &msg.args, &s2c);
                                }
                            }
                            RemoteKind::Reply(id, ok) => rt.finish_invoke(id, ok, &msg.args, &s2c),
                            RemoteKind::Invoke(id) => {
                                if let Some(remote) = m.s2c.get(&msg.inst).copied() {
                                    rt.serve_client_invoke(remote, id, &msg.args, &s2c);
                                }
                            }
                            RemoteKind::ToolEvent(..) | RemoteKind::ToolGrip => {}
                        }
                    }
                });
            }
        }
        self.swap_client(prev_active);
    }

    /// Where characters appear: the capsule centre above the first enabled
    /// SpawnLocation, the yaw they face there (the spawn's own rotation about
    /// Y), and the SpawnLocation's ForceField `Duration` in seconds (default 10,
    /// or 0 when spawning without a SpawnLocation).
    fn character_spawn_point(&self) -> (Vec3, f32, f32) {
        // Test Here: where the camera was when the test started.
        if let Some(p) = self.play_here {
            return (p, 0.0, 0.0);
        }
        let d = &self.doc;
        // A team player spawns on a Neutral spawn or one in the team's colour.
        let player = self.play.as_ref().map(|p| p.player).filter(|p| p.is_some());
        let team_color = player
            .filter(|p| !matches!(d.prop(*p, "Neutral"), Some(Variant::Bool(true))))
            .and_then(|p| d.prop(p, "TeamColor"));
        let fits = |s: Ref| match &team_color {
            None => true,
            Some(c) => {
                !matches!(d.prop(s, "Neutral"), Some(Variant::Bool(false)))
                    || d.prop(s, "TeamColor").as_ref() == Some(c)
            }
        };
        let (active_idx, client_count) = self
            .play
            .as_ref()
            .map(|p| (p.active_client, p.client_count))
            .unwrap_or((0, 1));
        if let Some(ws) = d.workspace() {
            let mut spawns: Vec<(Vec3, f32, f32, Vec3)> = Vec::new();
            for i in d.dom.descendants_of(ws) {
                if i.class == "SpawnLocation"
                    && !matches!(d.prop(i.referent(), "Enabled"), Some(Variant::Bool(false)))
                    && fits(i.referent())
                {
                    if let Some(xf) = rustudio_render::scene::xform_of(d, i.referent()) {
                        let size = rustudio_render::scene::vec3_of(d.prop(i.referent(), "Size"))
                            .unwrap_or(Vec3::ONE);
                        let top = xf.pos + Vec3::Y * (size.y * 0.5);
                        // rot_y(yaw) * -Z = (-sin yaw, 0, -cos yaw).
                        let look = xf.rot * Vec3::NEG_Z;
                        let yaw = if look.x.abs() + look.z.abs() > 1e-4 {
                            (-look.x).atan2(-look.z)
                        } else {
                            0.0
                        };
                        let duration = match d.prop(i.referent(), "Duration") {
                            Some(Variant::Int32(v)) => v as f32,
                            Some(Variant::Int64(v)) => v as f32,
                            Some(Variant::Float32(v)) => v,
                            Some(Variant::Float64(v)) => v as f32,
                            _ => 10.0,
                        }
                        .max(0.0);
                        let right = xf.rot * Vec3::X;
                        spawns.push((
                            top,
                            yaw,
                            duration,
                            right,
                        ));
                    }
                }
            }
            if !spawns.is_empty() {
                let (mut pos, yaw, duration, right) = spawns[active_idx % spawns.len()];
                // When multiple players share a single SpawnLocation, spread them
                // cleanly apart (4 studs) so their capsules don't overlap on spawn.
                if client_count > 1 && spawns.len() < client_count {
                    let slot_in_spawn = active_idx / spawns.len();
                    let group_size = (client_count + spawns.len() - 1) / spawns.len();
                    let offset = (slot_in_spawn as f32 - (group_size.saturating_sub(1) as f32) * 0.5) * 4.0;
                    pos += right * offset;
                }
                return (pos, yaw, duration);
            }
        }
        let x_off = if client_count > 1 {
            (active_idx as f32 - (client_count.saturating_sub(1) as f32) * 0.5) * 4.0
        } else {
            0.0
        };
        (Vec3::new(x_off, mech::NO_SPAWN_BASE_Y, 0.0), 0.0, 0.0)
    }

    /// The Humanoid's settings come from StarterPlayer (Character* properties).
    fn humanoid_builder(&self) -> InstanceBuilder {
        let d = &self.doc;
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer");
        let f =
            |name: &str, default: f32| sp.and_then(|s| f32_of(d.prop(s, name))).unwrap_or(default);
        let use_power = sp
            .map(|s| {
                matches!(
                    d.prop(s, "CharacterUseJumpPower"),
                    Some(Variant::Bool(true))
                )
            })
            .unwrap_or(false);
        let break_joints_on_death = sp
            .map(|s| {
                !matches!(
                    d.prop(s, "CharacterBreakJointsOnDeath"),
                    Some(Variant::Bool(false))
                )
            })
            .unwrap_or(true);
        InstanceBuilder::new("Humanoid")
            .with_name("Humanoid")
            .with_property("Health", 100.0f32)
            .with_property("MaxHealth", 100.0f32)
            .with_property("WalkSpeed", f("CharacterWalkSpeed", mech::WALK_SPEED))
            .with_property("JumpHeight", f("CharacterJumpHeight", mech::JUMP_HEIGHT))
            .with_property("JumpPower", f("CharacterJumpPower", mech::JUMP_POWER))
            .with_property("UseJumpPower", use_power)
            .with_property("BreakJointsOnDeath", break_joints_on_death)
            .with_property(
                "MaxSlopeAngle",
                f("CharacterMaxSlopeAngle", mech::MAX_SLOPE_DEG),
            )
            // Spawned characters carry Status and Animator (Animate finds it
            // with FindFirstChildOfClass).
            .with_property("DisplayName", Variant::String(self.player_display_name()))
            .with_child(InstanceBuilder::new("Status").with_name("Status"))
            .with_child(InstanceBuilder::new("Animator").with_name("Animator"))
    }

    fn spawn_character(&mut self) {
        let Some(player) = self.play.as_ref().map(|p| p.player).filter(|p| p.is_some()) else {
            self.warn("No character: the play session has no Player (Run has none; Play makes one)");
            return;
        };
        let Some(ws) = self.doc.workspace() else {
            self.warn("No character: the place has no Workspace to spawn it in");
            return;
        };
        let appearance = self.takes_appearance(player);
        let (mut rig_type, colors, scales) = self.character_look();
        // StarterPlayer.StarterCharacter: a Model with a Humanoid is cloned
        // as every player's character, without their avatar (as on Roblox).
        let starter = self.starter_character();
        if let Some((_, r)) = starter {
            rig_type = r;
        }
        let (_, source) = self.rig_choice();
        let rig_name = |r: RigType| if r == RigType::R15 { "R15" } else { "R6" };
        let mut why = format!(
            "Character: {} (from the {})",
            rig_name(rig_type),
            source.label()
        );
        if let (RigSource::Picker, Some(p)) = (source, self.place_rig()) {
            if p != rig_type {
                why.push_str(&format!("; the place asks for {}", rig_name(p)));
            }
        }
        if starter.is_some() {
            why = format!("Character: StarterPlayer.StarterCharacter ({})", rig_name(rig_type));
        }
        self.info(why);
        let humanoid = self.humanoid_builder();
        let custom_starter = starter.is_some();
        let name = self.player_name();
        let m = match starter {
            Some((sc, _)) => {
                let m = self.doc.dom.clone_within(sc);
                self.doc.dom.transfer_within(m, ws);
                // (named after the player, not archivable, its Humanoid's
                // DisplayName the player's: REE server.luau Load;
                // loopback/character_load "StarterCharacter ... archivable
                // false", "display Player")
                if let Some(i) = self.doc.dom.get_by_ref_mut(m) {
                    i.name = name.clone();
                    i.properties.insert(ustr("Archivable"), Variant::Bool(false));
                }
                let display = self.player_display_name();
                if let Some(h) = self.doc.dom.get_by_ref(m).and_then(|i| {
                    i.children().iter().copied().find(|c| self.doc.class_of(*c).is_some_and(|k| k == "Humanoid"))
                }) {
                    if let Some(i) = self.doc.dom.get_by_ref_mut(h) {
                        i.properties.insert(ustr("DisplayName"), Variant::String(display));
                    }
                }
                // Animate finds the Animator with FindFirstChildOfClass.
                if let Some(h) = self.doc.dom.descendants_of(m).find(|i| i.class == "Humanoid").map(|i| i.referent()) {
                    let has = self.doc.dom.get_by_ref(h).is_some_and(|i| {
                        i.children().iter().any(|c| self.doc.dom.get_by_ref(*c).is_some_and(|c| c.class == "Animator"))
                    });
                    if !has {
                        self.doc.dom.insert(h, InstanceBuilder::new("Animator").with_name("Animator"));
                    }
                }
                m
            }
            None => {
                let m = rig::insert_character(
                    &mut self.doc.dom,
                    ws,
                    &name,
                    rig_type,
                    &colors,
                    &scales,
                    humanoid,
                );
                if let Some(inst) = self.doc.dom.get_by_ref_mut(m) {
                    inst.properties.insert(ustr("Archivable"), Variant::Bool(false));
                }
                // StarterPlayer.StarterHumanoid: a default rig's Humanoid
                // takes its values (Health too), keeping the rig's RigType,
                // HipHeight and children (REE server.luau Load;
                // loopback/character_load "StarterHumanoid: Humanoid walk 25
                // max 250").
                self.use_starter_humanoid(m);
                // What the body is made of, for a report of a character that
                // can't be seen (the Studio files' meshes or the stand-in blocks).
                let (parts, meshes) = self
                    .doc
                    .dom
                    .get_by_ref(m)
                    .map(|i| {
                        i.children().iter().filter_map(|c| self.doc.dom.get_by_ref(*c)).fold((0usize, 0usize), |(p, mm), ch| {
                            (p + usize::from(doc::is_a(&ch.class, "BasePart")), mm + usize::from(&*ch.class == "MeshPart"))
                        })
                    })
                    .unwrap_or((0, 0));
                self.info(format!("Character body: {parts} parts, {meshes} of them MeshParts"));
                // Everything a player expects of the character comes from
                // Studio's content: the body with its face, Animate, and the
                // PlayerModule whose CameraModule follows it and whose
                // ControlModule moves it. Without, the game looks broken in
                // three ways at once; say which one it is.
                if meshes == 0 && rustudio_core::default_scripts::studio_dir().is_none() {
                    self.warn(concat!(
                        "Studio's content isn't installed yet, so this character is rustudio's stand-in: ",
                        "no face, no animations, and no camera or movement scripts follow it. ",
                        "The download that starts with rustudio ends with a \"Studio content … installed\" line above ",
                        "(or says what failed); stop and press Play again after it.",
                    ));
                }
                if appearance {
                    match self.play.as_ref().filter(|s| s.dedicated.is_some()) {
                        Some(_) => {
                            if let Some(look) = self.player_look().cloned() {
                                rustudio_engine::avatar::dress(&mut self.doc, m, &look);
                            }
                        }
                        None => self.dress_character(m),
                    }
                }
                // (a load without the appearance has no Body Colors and no
                // OriginalPosition on the root's RootAttachment: both come
                // with the appearance; REE rigs.luau R15 body and Dress,
                // loopback/character_r15, character_r15_motors)
                if !appearance {
                    let colors = self.doc.find_child(m, "BodyColors");
                    let original = named_child(&self.doc, m, "HumanoidRootPart")
                        .and_then(|r| named_child(&self.doc, r, "RootAttachment"))
                        .and_then(|a| named_child(&self.doc, a, "OriginalPosition"));
                    for x in [colors, original].into_iter().flatten() {
                        self.doc.dom.destroy(x);
                    }
                }
                // The avatar's equipped emotes and spawn effect (Humanoid:PlayEmote,
                // /e, emote wheel, and Studio 0.750 playSpawnEffect read them from here).
                if let Some(look) = self
                    .player_look()
                    .filter(|l| appearance && (!l.emotes.is_empty() || l.spawn_effect.is_some()))
                    .cloned()
                {
                    if let Some(h) = self.doc.dom.descendants_of(m).find(|i| i.class == "Humanoid").map(|i| i.referent()) {
                        self.doc.dom.insert(h, rustudio_engine::avatar::emote_description(&look));
                    }
                    if let Some((_, bytes)) = &look.spawn_effect {
                        rustudio_engine::avatar::apply_spawn_effect_bytes(&mut self.doc, m, bytes, false);
                    }
                }
                m
            }
        };
        // Studio's avatar joint upgrade (StarterPlayer.AvatarJointUpgrade):
        // an R15 default body's rig Motor6Ds become AnimationConstraints + ball
        // sockets; custom StarterCharacter models keep their authored Motor6Ds.
        if !custom_starter && rig_type == RigType::R15 && rig::joint_upgrade(&self.doc) {
            rig::upgrade_rig(&mut self.doc.dom, m);
        }
        // StarterCharacterScripts go into the character.
        let root_ref = self.doc.dom.root_ref();
        if let Some(scs) = self
            .doc
            .find_child(root_ref, "StarterPlayer")
            .and_then(|sp| self.doc.find_child(sp, "StarterCharacterScripts"))
        {
            for k in self
                .doc
                .dom
                .get_by_ref(scs)
                .map(|i| i.children().to_vec())
                .unwrap_or_default()
            {
                let c = self.doc.dom.clone_within(k);
                self.doc.dom.transfer_within(c, m);
            }
        }
        // Roblox's Health and Animate, unless the place brought its own.
        rustudio_core::default_scripts::insert_character_scripts(&mut self.doc, m, rig_type);
        // Animations (R15 only, as on Roblox): the avatar's packages unless
        // the game picks Standard, then the game's per-slot overrides and
        // custom clips (game_avatar.rs).
        if rig_type == RigType::R15 && starter.is_none() {
            let rules = rustudio_engine::game_avatar::rules(&self.doc);
            let client = self.account.shared_client();
            let mut packs = if rules.player_packs && appearance {
                self.player_look().map(|l| l.animations.clone()).unwrap_or_default()
            } else {
                Vec::new()
            };
            for (kind, id) in &rules.overrides {
                packs.retain(|p| &p.0 != kind);
                if *id > 0 {
                    match rustudio_engine::game_avatar::package(client.as_ref(), *id) {
                        Some(b) => packs.push((kind.clone(), *id, b)),
                        None => self.warn(format!("Game animation override {kind} {id} could not be downloaded")),
                    }
                }
            }
            let slots = rustudio_engine::avatar::put_on_animation_packs(&mut self.doc, m, &packs);
            if !slots.is_empty() {
                let whose = if rules.overrides.is_empty() { "Avatar" } else { "Avatar / game" };
                self.info(format!("{whose} animations: {}", slots.join(", ")));
            }
            let clips = rustudio_engine::avatar::put_on_custom_clips(&mut self.doc, m, &rules.clips);
            if !clips.is_empty() {
                self.info(format!("Game animation clips: {}", clips.join(", ")));
            }
        }
        // Studio clears InternalCharacterAppearanceLoaded at the start
        // of an engine avatar load. A manual Player.Character assignment
        // is independent of that loader.
        let ready = ustr("InternalCharacterAppearanceLoaded");
        if matches!(self.doc.prop(player, ready.as_str()), Some(Variant::Bool(true))) {
            self.doc.set_prop_live(player, ready, Variant::Bool(false));
            self.record(RepOp::Prop(player, ready.to_string()));
        }
        if let Some(inst) = self.doc.dom.get_by_ref_mut(player) {
            inst.properties.insert(ustr("Character"), Variant::Ref(m));
        }
        self.doc.mark_prop(player, ustr("Character"));
        self.doc.mark_tree(m);
        let humanoid = self
            .doc
            .dom
            .get_by_ref(m)
            .and_then(|i| {
                i.children()
                    .iter()
                    .copied()
                    .find(|c| self.doc.class_of(*c).is_some_and(|k| k == "Humanoid"))
            })
            .unwrap_or_else(Ref::none);
        // Which parts collide, as on Studio's spawned character (round 22,
        // movement_probe: R15 HumanoidRootPart, UpperTorso, LowerTorso, Head;
        // R6 Torso, Head; limbs and R6's root don't). rustudio's controller
        // moves the body itself; scripts read these.
        let body: Vec<(Ref, bool)> = self
            .doc
            .dom
            .get_by_ref(m)
            .map(|i| i.children().to_vec())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| {
                let i = self.doc.dom.get_by_ref(c)?;
                doc::is_a(&i.class, "BasePart").then(|| (c, rig::studio_collides(&i.name, rig_type)))
            })
            .collect();
        for (c, on) in body {
            if let Some(i) = self.doc.dom.get_by_ref_mut(c) {
                i.properties.insert(ustr("CanCollide"), Variant::Bool(on));
                if i.class == "MeshPart" {
                    i.properties.insert(
                        ustr("CollisionFidelity"),
                        Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2)),
                    );
                }
            }
        }
        let rig = Rig::read(&self.doc, m);
        let rig_key = rig::joints_key(&self.doc, m);

        let (base, start_yaw, spawn_ff_duration) = self.character_spawn_point();
        let root_lift =
            rig::root_height(&self.doc, m)
                - (mech::CHARACTER_HALF_HEIGHT + mech::CHARACTER_RADIUS + mech::CHARACTER_HOVER);
        // The root as high above the spawn point as it is above the model's
        // lowest point, plus SPAWN_LIFT, in float32 steps: the default R15
        // body's measured height, another model's from its parts' boxes (REE
        // server.luau Place; loopback/character_r15 "root at 0.000 103.010",
        // character_load "StarterCharacter ... root 101.01000213623047").
        let above = if !custom_starter && rig_type == RigType::R15 {
            mech::R15_SPAWN_HEIGHT
        } else {
            model_root_above_lowest(&self.doc, m).unwrap_or(root_lift + mech::CHARACTER_HALF_HEIGHT + mech::CHARACTER_RADIUS + mech::CHARACTER_HOVER)
        };
        let state_sim_gen = self
            .play
            .as_mut()
            .map(|s| {
                s.state_sim_gen = s.state_sim_gen.wrapping_add(1);
                if let Some(peer) = s
                    .client
                    .as_mut()
                    .and_then(|c| c.world.as_mut())
                    .and_then(|w| w.play_peer.as_deref_mut())
                {
                    peer.state_sim_gen = s.state_sim_gen;
                }
                s.state_sim_gen
            })
            .unwrap_or(0);
        let root_y = (base.y + mech::SPAWN_LIFT) + above;
        let start = Vec3::new(base.x, body_y_for_root(root_y, root_lift), base.z);
        let ch = Character {
            model: m,
            accessories_seen: usize::MAX,
            floor_material: mech::MATERIAL_AIR,
            client_floor_material: mech::MATERIAL_AIR,
            humanoid,
            rig,
            rig_key,
            rig_type,
            body: CharBody {
                pos: start,
                vel_y: 0.0,
                grounded: false,
                // Not just off a ledge: no coyote jump mid-air at spawn.
                air_time: f32::MAX,
                ..Default::default()
            },
            root_lift,
            yaw: start_yaw,
            velocity: Vec3::ZERO,
            dead: false,
            touching: HashSet::new(),
            touch_pairs: Default::default(),
            seat_seen: HashSet::new(),
            state: State::Freefall,
            state_sim_gen,
            jump_request: false,
            landed_for: 0.0,
            last_speed: -1.0,
            last_root: None,
            server_anchored: false,
            server_anchor_fresh: false,
            client_rejoined: HashSet::new(),
            seat: None,
            client_sit: false,
            shape: hum_shape(&self.doc, m, root_lift),
            hum_mode_left: false,
            pitch: 0.0,
            wall: None,
            seat_cooldown: 0.0,
            forced: None,
            forced_for: 0.0,
            last_move_speed: -1.0,
            ladder: None,
            ladder_wait: 0,
            dynamic: Default::default(),
            carried: HashSet::new(),
        };
        let mut ch = ch;
        let pose = character_pose(&ch, &HashMap::new());
        // Where it stands now: a script moving it before the first frame
        // (PivotTo at spawn) is a teleport too.
        ch.last_root = pose.iter().find(|(r, _)| *r == ch.rig.root).map(|(_, x)| *x);
        rig::write_pose(&mut self.doc, &pose, None);
        let parts: Vec<Ref> = self
            .doc
            .dom
            .descendants_of(m)
            .filter(|i| doc::is_a(&i.class, "BasePart"))
            .map(|i| i.referent())
            .collect();
        if let Some(p) = self.play.as_mut() {
            p.physics.skip.extend(parts.iter().copied());
            p.physics.refresh(parts);
            p.character = Some(ch);
            p.respawn_at = None;
        }

        // A new Backpack on each spawn (refill_backpack).
        let first = self.play.as_ref().is_some_and(|s| s.spawns == 0);
        if let Some(s) = self.play.as_mut() {
            s.initial_spawn_frames = None;
            s.spawns += 1;
        }
        let tools = self.refill_backpack(player);

        // SpawnLocation.Duration > 0 grants a temporary ForceField child on the
        // character model, destroyed automatically when the timer expires.
        if spawn_ff_duration > 0.0 {
            let ff = self.doc.dom.insert(
                m,
                InstanceBuilder::new("ForceField")
                    .with_name("ForceField")
                    .with_property("Visible", true),
            );
            self.doc.mark_tree(ff);
            if let Some(s) = self.play.as_mut() {
                s.spawn_forcefields.push((ff, s.time + spawn_ff_duration as f64));
            }
        }
        // Roblox creates `SpawnerService` (Archivable = false, locked Parent) under
        // DataModel on the server's first LoadCharacter().
        let root = self.doc.dom.root_ref();
        let new_spawner = if self.doc.find_child(root, "SpawnerService").is_none() {
            let sp = self.doc.dom.insert(
                root,
                InstanceBuilder::new("SpawnerService")
                    .with_name("SpawnerService")
                    .with_property("Archivable", Variant::Bool(false)),
            );
            self.record(RepOp::Parent(sp));
            Some(sp)
        } else {
            None
        };

        // Player::finishCharacterLoading:
        // Play attached RBX_spawnEffect emitters on non-StarterCharacter spawns when
        // AvatarAccessoryRules.EnableSpawnEffects is true and no ForceField is active;
        // otherwise clear them so they don't linger or clash with a spawn ForceField.
        if !custom_starter {
            let has_ff = spawn_ff_duration > 0.0
                || self.doc.dom.get_by_ref(m).is_some_and(|i| {
                    i.children()
                        .iter()
                        .any(|&c| self.doc.class_of(c).is_some_and(|k| doc::is_a(&k, "ForceField")))
                });
            if !has_ff
                && self.doc.spawn_effects_enabled()
                && rustudio_engine::avatar::has_spawn_effect_description(&self.doc, m)
            {
                let roots = rustudio_engine::avatar::spawn_effect_instances(&self.doc, m);
                if !roots.is_empty() {
                    let now = self.play.as_ref().map_or(0.0, |s| s.time);
                    for &r in &roots {
                        rustudio_engine::avatar::set_spawn_effect_emitters_enabled(&mut self.doc, r, true);
                        if let Some(s) = self.play.as_mut() {
                            s.spawn_effects_disable.push((r, now + mech::SPAWN_EFFECT_LIFETIME_S));
                            s.spawn_effects_destroy.push((
                                r,
                                now + mech::SPAWN_EFFECT_LIFETIME_S + mech::SPAWN_EFFECT_DESTROY_DELAY_S,
                            ));
                        }
                    }
                    if let Some(inst) = self.doc.dom.get_by_ref_mut(player) {
                        inst.properties
                            .insert(ustr("InternalSpawnEffectPlayed"), Variant::Bool(true));
                    }
                    self.doc.mark_prop(player, ustr("InternalSpawnEffectPlayed"));
                    self.record(RepOp::Prop(player, "InternalSpawnEffectPlayed".into()));
                }
            } else {
                let _ = rustudio_engine::avatar::clear_spawn_effects(&mut self.doc, m);
            }
        }

        // Publish the rig and Character ref before spawn callbacks can add children
        // to the rig. Such children follow the rig into the client replica.
        self.record(RepOp::Parent(m));
        self.record(RepOp::Prop(player, "Character".into()));
        let server_scripts = self.server_scripts(Some(m));
        let spawned = self.doc.dom.descendants_of(m).map(|i| i.referent()).collect();
        self.with_side(Side::Server, |rt, _, _| {
            rt.fire(player, "CharacterAdded", vec![rt.inst(m)]);
            rt.notify_prop(player, "Character");
            rt.spawn_global("__rs_character_appearance_loaded", vec![rt.inst(player), rt.inst(m)]);
            rt.notify_parent(m, Ref::none(), ws, spawned);
            if let Some(sp) = new_spawner {
                rt.notify_parent(sp, Ref::none(), root, vec![sp]);
            }
            rt.dispatch();
        });
        self.with_side(Side::Server, |rt, _, _| {
            for r in server_scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
        // Replicate the new character, then the client's CharacterAdded and LocalScripts.
        // (Its LocalScripts wait for CharacterAdded and the GUI's: `held` below.)
        self.with_side(Side::Client, |rt, _, _| {
            if let Some(mut w) = rt.world_mut() {
                w.hold_character_scripts = true;
            }
        });
        self.replicate_now();
        let held = self
            .with_side(Side::Client, |rt, _, _| {
                rt.world_mut()
                    .map(|mut w| {
                        w.hold_character_scripts = false;
                        std::mem::take(&mut w.held)
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        // The Character change has reached the client: its own PlayerGui
        // resets now, before its CharacterAdded.
        self.reset_client_player_gui(player, m);
        let (cplayer, cmodel) = match self.play.as_ref() {
            Some(s) => (s.map.s2c.get(&player).copied(), s.map.s2c.get(&m).copied()),
            None => (None, None),
        };
        let mut character_scripts = Vec::new();
        if let (Some(cp), Some(cm)) = (cplayer, cmodel) {
            let local = self
                .play
                .as_ref()
                .and_then(|s| {
                    let cd = s.other_doc.as_ref()?;
                    let mut under = vec![Some(cm)];
                    under.extend(tools.iter().map(|t| s.map.s2c.get(t).copied()));
                    Some(client_scripts(cd, &under))
                })
                .unwrap_or_default();
            // The client's camera follows the new character's Humanoid.
            let chum = self
                .play
                .as_ref()
                .and_then(|s| s.map.s2c.get(&humanoid).copied());
            let ccam = self
                .play
                .as_ref()
                .and_then(|s| s.other_doc.as_ref())
                .and_then(
                    |cd| match cd.workspace().and_then(|ws| cd.prop(ws, "CurrentCamera")) {
                        Some(Variant::Ref(c)) if cd.exists(c) => Some(c),
                        _ => None,
                    },
                );
            self.with_side(Side::Client, |rt, _, _| {
                if let (Some(cam), Some(h)) = (ccam, chum) {
                    // The new Humanoid becomes the subject at the first load
                    // and, later, for the camera types that follow one
                    // (Attach, Track, Follow, Custom); Fixed, Watch, Orbital
                    // and Scriptable keep theirs (REE loopback camera_respawn
                    // "Fixed with humanoid: Fixed an old Humanoid").
                    let follows = rt.world_mut().is_some_and(|w| {
                        matches!(rustudio_render::scene::enum_u32(w.d().prop(cam, "CameraType")), Some(1 | 3 | 4 | 5))
                    });
                    if first || follows {
                        rt.set(cam, "CameraSubject", rt.inst(h));
                    }
                    if first {
                        // In Studio Play, the client's first character load (when
                        // CameraSubject was nil, e.g. CharacterAutoLoads = false)
                        // resets CurrentCamera.CameraType back to Custom so the
                        // default camera controller follows the new character even
                        // if a pre-spawn loading script set Scriptable, after the
                        // subject (REE loopback camera_spawn "+0 CameraSubject
                        // Humanoid in Player", "+0 CameraType Custom").
                        rt.apply_prop(
                            cam,
                            "CameraType",
                            Variant::Enum(rbx_dom_weak::types::Enum::from_u32(
                                mech::CAMERA_TYPE_CUSTOM,
                            )),
                        );
                    }
                }
                player_signal(rt, cp, PlayerSignal::CharacterAdded, cm);
                rt.dispatch();
            });
            character_scripts = held.into_iter().chain(local).collect();
        }
        // In multi-client sessions, notify every OTHER client's copy of `player`
        // that its Character spawned (`otherPlayer.CharacterAdded`).
        if let Some((count, owner_idx)) = self.play.as_ref().map(|s| (s.client_count, s.active_client)) {
            if count > 1 {
                for idx in 0..count {
                    if idx == owner_idx {
                        continue;
                    }
                    self.swap_client(idx);
                    let pair = self.play.as_ref().and_then(|s| {
                        Some((s.map.s2c.get(&player).copied()?, s.map.s2c.get(&m).copied()?))
                    });
                    if let Some((cp, cm)) = pair {
                        self.with_side(Side::Client, |rt, _, _| {
                            player_signal(rt, cp, PlayerSignal::CharacterAdded, cm);
                            rt.dispatch();
                        });
                    }
                }
                self.swap_client(owner_idx);
            }
        }
        // StarterGui into PlayerGui after CharacterAdded on both sides (Studio:
        // StarterGui's LocalScripts start after the client's CharacterAdded
        // and the deferred work it queued). The client's PlayerGui was reset
        // when the Character change reached it (`reset_client_player_gui`).
        // If a server CharacterAdded listener already replaced Player.Character
        // synchronously, `character_write` already ran `__rs_spawn_player_gui`.
        let replaced_during_spawn = matches!(
            self.doc.prop(player, "Character"),
            Some(Variant::Ref(cur)) if cur.is_some() && cur != m
        );
        if !replaced_during_spawn {
            let gui_copies = self.reset_player_gui(player, first);
            self.replicate_now();
            if let Some(cp) = cplayer {
                self.start_client_gui(cp, &gui_copies);
            }
        }
        // Then the new character's (and its tools') LocalScripts: Studio Play's
        // client runs Added → the new GUI LocalScript → the new character
        // LocalScript (measured in Play).
        if !character_scripts.is_empty() {
            self.with_side(Side::Client, |rt, _, _| {
                for r in character_scripts {
                    rt.start_collected(r);
                }
                rt.dispatch();
            });
        }
        // A server CharacterAdded listener or StarterCharacterScript may have
        // already replaced `Player.Character` synchronously during spawn.
        self.sync_script_character_active();
        rustudio_core::load_trace::mark("session: character spawned");
    }

    fn reset_character_control_state(s: &mut PlaySession) {
        s.game.forced_state = None;
        s.game.jump = false;
        s.game.move_target = None;
        s.game.sit_on = None;
        if let Some(peer) = s
            .client
            .as_mut()
            .and_then(|c| c.world.as_mut())
            .and_then(|w| w.play_peer.as_deref_mut())
        {
            peer.has_control = false;
            peer.direction = Vec3::ZERO;
            peer.humanoid = None;
            peer.root_pose = None;
            peer.linear_velocity_writes.clear();
            peer.angular_velocity = None;
            peer.movers.clear();
            peer.root_anchored = None;
            peer.collision_group = None;
            peer.vehicle_input = None;
        }
    }

    /// Adopts any `Player.Character` assigned directly by a server script (e.g.
    /// `Players.CharacterAutoLoads = false` or an R6 character swap) into each
    /// client slot's `Character` controller, and retires `s.character` when a
    /// script clears or replaces `Player.Character`.
    pub(super) fn sync_script_characters(&mut self) {
        let Some((mode, client_count, active_before)) = self
            .play
            .as_ref()
            .map(|s| (s.mode, s.client_count, s.active_client))
        else {
            return;
        };
        if mode != RunMode::Play || client_count == 0 {
            return;
        }
        for idx in 0..client_count {
            self.swap_client(idx);
            self.sync_script_character_active();
        }
        if client_count > 1 {
            self.swap_client(active_before);
        }
    }

    fn sync_script_character_active(&mut self) {
        let Some((player, current)) = self.play.as_ref().map(|s| {
            (s.player, s.character.as_ref().map(|c| c.model))
        }) else {
            return;
        };
        if player.is_none() || !self.doc.exists(player) {
            return;
        }
        let desired = match self.doc.prop(player, "Character") {
            Some(Variant::Ref(m)) if m.is_some() && self.doc.exists(m) => Some(m),
            _ => None,
        };
        if desired == current {
            return;
        }
        if let Some(old_ch) = self.play.as_mut().and_then(|s| s.character.take()) {
            self.drop_equipped();
            let mut old_parts: Vec<Ref> = Vec::new();
            if self.doc.exists(old_ch.model) {
                old_parts.extend(
                    self.doc
                        .dom
                        .descendants_of(old_ch.model)
                        .filter(|i| doc::is_a(&i.class, "BasePart"))
                        .map(|i| i.referent()),
                );
            }
            if old_ch.rig.root.is_some() && !old_parts.contains(&old_ch.rig.root) {
                old_parts.push(old_ch.rig.root);
            }
            for r in old_ch.rig.posed_parts() {
                if !old_parts.contains(&r) {
                    old_parts.push(r);
                }
            }
            for &r in &old_ch.carried {
                if !old_parts.contains(&r) {
                    old_parts.push(r);
                }
            }
            if let Some(s) = self.play.as_mut() {
                s.physics.remove_humanoid(old_ch.model);
                s.physics.skip.retain(|x| !old_parts.contains(x));
                if !old_ch.dead {
                    let live: Vec<Ref> = old_parts.into_iter().filter(|r| self.doc.exists(*r)).collect();
                    if !live.is_empty() {
                        s.physics.refresh(live);
                    }
                }
                Self::reset_character_control_state(s);
            }
        }
        let Some(m) = desired else {
            return;
        };
        // Avoid two client slots owning the same model simultaneously.
        if self
            .play
            .as_ref()
            .is_some_and(|s| s.all_player_character_models().contains(&m))
        {
            return;
        }
        let humanoid = self
            .doc
            .dom
            .get_by_ref(m)
            .and_then(|i| {
                i.children()
                    .iter()
                    .copied()
                    .find(|c| self.doc.class_of(*c).is_some_and(|k| k == "Humanoid"))
            })
            .unwrap_or_else(Ref::none);
        if humanoid.is_none() {
            return;
        }
        let rig = Rig::read(&self.doc, m);
        if rig.root.is_none() {
            return;
        }
        // If `npc_scan` already adopted this model before `Player.Character`
        // pointed to it, release the NPC controller first.
        if self.play.as_ref().is_some_and(|s| s.npcs.by_model.contains_key(&m)) {
            self.npc_remove(m);
        }
        let rig_key = rig::joints_key(&self.doc, m);
        let rig_type = match rustudio_render::scene::enum_u32(self.doc.prop(humanoid, "RigType")) {
            Some(0) => RigType::R6,
            Some(1) => RigType::R15,
            _ => {
                if self.doc.find_named(m, "UpperTorso").is_some() {
                    RigType::R15
                } else {
                    RigType::R6
                }
            }
        };
        let root_lift =
            rig::root_height(&self.doc, m)
                - (mech::CHARACTER_HALF_HEIGHT + mech::CHARACTER_RADIUS + mech::CHARACTER_HOVER);
        let root_xf = rustudio_render::scene::xform_of(&self.doc, rig.root)
            .unwrap_or(Xform { pos: Vec3::ZERO, rot: glam::Mat3::IDENTITY });
        let start = Vec3::new(root_xf.pos.x, body_y_for_root(root_xf.pos.y, root_lift), root_xf.pos.z);
        let look = root_xf.rot * Vec3::NEG_Z;
        let start_yaw = if look.x.abs() + look.z.abs() > 1e-4 {
            (-look.x).atan2(-look.z)
        } else {
            0.0
        };
        let state_sim_gen = self
            .play
            .as_mut()
            .map(|s| {
                s.state_sim_gen = s.state_sim_gen.wrapping_add(1);
                if let Some(peer) = s
                    .client
                    .as_mut()
                    .and_then(|c| c.world.as_mut())
                    .and_then(|w| w.play_peer.as_deref_mut())
                {
                    peer.state_sim_gen = s.state_sim_gen;
                }
                s.state_sim_gen
            })
            .unwrap_or(0);
        let ch = Character {
            model: m,
            accessories_seen: usize::MAX,
            floor_material: mech::MATERIAL_AIR,
            client_floor_material: mech::MATERIAL_AIR,
            humanoid,
            rig,
            rig_key,
            rig_type,
            body: CharBody {
                pos: start,
                vel_y: 0.0,
                grounded: false,
                air_time: f32::MAX,
                ..Default::default()
            },
            root_lift,
            yaw: start_yaw,
            velocity: Vec3::ZERO,
            dead: false,
            touching: HashSet::new(),
            touch_pairs: Default::default(),
            seat_seen: HashSet::new(),
            state: State::Freefall,
            state_sim_gen,
            jump_request: false,
            landed_for: 0.0,
            last_speed: -1.0,
            last_root: Some(root_xf),
            server_anchored: false,
            server_anchor_fresh: false,
            client_rejoined: HashSet::new(),
            seat: None,
            client_sit: false,
            shape: hum_shape(&self.doc, m, root_lift),
            hum_mode_left: false,
            pitch: 0.0,
            wall: None,
            seat_cooldown: 0.0,
            forced: None,
            forced_for: 0.0,
            last_move_speed: -1.0,
            ladder: None,
            ladder_wait: 0,
            dynamic: Default::default(),
            carried: HashSet::new(),
        };
        let mut parts: Vec<Ref> = self
            .doc
            .dom
            .descendants_of(m)
            .filter(|i| doc::is_a(&i.class, "BasePart"))
            .map(|i| i.referent())
            .collect();
        for r in ch.rig.posed_parts() {
            if !parts.contains(&r) {
                parts.push(r);
            }
        }
        if let Some(p) = self.play.as_mut() {
            Self::reset_character_control_state(p);
            p.physics.skip.extend(parts.iter().copied());
            p.physics.refresh(parts);
            p.character = Some(ch);
            p.respawn_at = None;
        }
    }

    /// A character spawn's PlayerGui reset on the server (measured in Studio
    /// Play): on a respawn everything there goes but the LayerCollectors with
    /// ResetOnSpawn false (a Folder too, made by a script or copied); the
    /// first spawn keeps what scripts made before it. Then StarterGui's
    /// children are copied in (a ResetOnSpawn false gui only the first time).
    /// Server Scripts in the copies start now; returns the copies for the
    /// client, whose LocalScripts start after its CharacterAdded.
    fn reset_player_gui(&mut self, player: Ref, first: bool) -> Vec<Ref> {
        let root = self.doc.dom.root_ref();
        let (Some(pg), Some(sg)) = (
            self.doc.find_child(player, "PlayerGui"),
            self.doc.find_child(root, "StarterGui"),
        ) else {
            return Vec::new();
        };
        let old: Vec<Ref> = self
            .doc
            .dom
            .get_by_ref(pg)
            .map(|i| i.children().to_vec())
            .unwrap_or_default()
            .into_iter()
            .filter(|c| !first && !kept_on_spawn(&self.doc, *c))
            .collect();
        self.with_side(Side::Server, |rt, _, _| {
            for c in &old {
                rt.apply_destroy(*c);
            }
        });
        let mut copies = Vec::new();
        for k in self.doc.dom.get_by_ref(sg).map(|i| i.children().to_vec()).unwrap_or_default() {
            if kept_on_spawn(&self.doc, k) && !first {
                continue;
            }
            let c = self.doc.dom.clone_within(k);
            self.doc.dom.transfer_within(c, pg);
            self.doc.mark_tree(c);
            self.record(RepOp::Parent(c));
            copies.push(c);
        }
        let scripts: Vec<Ref> = copies.iter().flat_map(|c| self.server_scripts(Some(*c))).collect();
        self.with_side(Side::Server, |rt, _, _| {
            for r in scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
        copies
    }

    /// The client's own PlayerGui reset, done as a Roblox client does it:
    /// the moment the server's Player.Character change reaches it, before
    /// its CharacterAdded fires: from the second character on, while
    /// StarterGui.ResetPlayerGuiOnSpawn is on, it destroys every child that
    /// isn't a LayerCollector with ResetOnSpawn false [verified: matches
    /// Roblox]. What a CharacterAdded handler
    /// or a GUI script puts in PlayerGui from then on stays; done after
    /// CharacterAdded, the reset destroyed a HUD such a handler had just
    /// cloned in.
    fn reset_client_player_gui(&mut self, player: Ref, m: Ref) {
        let Some(s) = self.play.as_mut() else { return };
        match s.gui_character.replace(m) {
            Some(seen) if seen != m => {}
            _ => return,
        }
        let root = self.doc.dom.root_ref();
        let reset = !self
            .doc
            .find_child(root, "StarterGui")
            .is_some_and(|sg| matches!(self.doc.prop(sg, "ResetPlayerGuiOnSpawn"), Some(Variant::Bool(false))));
        let Some(gone) = self.play.as_ref().filter(|_| reset).and_then(|s| {
            let cd = s.other_doc.as_ref()?;
            let pg = cd.find_child(*s.map.s2c.get(&player)?, "PlayerGui")?;
            let children = cd.dom.get_by_ref(pg)?.children().to_vec();
            Some(children.into_iter().filter(|c| !kept_on_spawn(cd, *c)).collect::<Vec<Ref>>())
        }) else {
            return;
        };
        self.with_side(Side::Client, |rt, _, _| {
            for c in gone {
                rt.apply_destroy(c);
            }
            rt.dispatch();
        });
    }

    /// The client's side of a spawn's GUI, after its CharacterAdded: the
    /// replicated StarterGui copies' LocalScripts start (its PlayerGui was
    /// reset before, `reset_client_player_gui`).
    fn start_client_gui(&mut self, cplayer: Ref, copies: &[Ref]) {
        let Some(local) = self.play.as_ref().and_then(|s| {
            let cd = s.other_doc.as_ref()?;
            cd.find_child(cplayer, "PlayerGui")?;
            let under: Vec<Option<Ref>> = copies.iter().map(|c| s.map.s2c.get(c).copied()).filter(Option::is_some).collect();
            Some(client_scripts(cd, &under))
        }) else {
            return;
        };
        self.with_side(Side::Client, |rt, _, _| {
            for r in local {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
    }

    /// StarterPlayer.StarterCharacter (a Model holding a Humanoid) and its
    /// rig type (UpperTorso = R15).
    fn starter_character(&self) -> Option<(Ref, RigType)> {
        let root = self.doc.dom.root_ref();
        let sp = self.doc.find_child(root, "StarterPlayer")?;
        let sc = self.doc.dom.get_by_ref(sp)?.children().iter().copied().find(|c| {
            self.doc.dom.get_by_ref(*c).is_some_and(|i| i.name == "StarterCharacter" && i.class == "Model")
        })?;
        self.doc.dom.descendants_of(sc).find(|i| i.class == "Humanoid")?;
        let r15 = self.doc.find_named(sc, "UpperTorso").is_some();
        Some((sc, if r15 { RigType::R15 } else { RigType::R6 }))
    }

    /// The place's avatar setting (StarterPlayer.GameSettingsAvatar: R6 /
    /// R15; PlayerChoice leaves it to the avatar).
    pub fn place_rig(&self) -> Option<RigType> {
        self.doc
            .explicit_avatar_type()
            .and_then(|v| match v {
                0 => Some(RigType::R6),
                1 => Some(RigType::R15),
                _ => None,
            })
    }

    /// Which rig the next character gets and which input decided it: the
    /// picker when it names one (an explicit choice wins), else the place's
    /// avatar setting, else the signed-in avatar, else the default (R15).
    pub fn rig_choice(&self) -> (RigType, RigSource) {
        if let Some(r) = self.play_rig {
            return (r, RigSource::Picker);
        }
        if let Some(r) = self.place_rig() {
            return (r, RigSource::Place);
        }
        if let Some(a) = self.player_look() {
            return (
                if a.r15 { RigType::R15 } else { RigType::R6 },
                RigSource::Avatar,
            );
        }
        let def = if mech::DEFAULT_RIG_R15 {
            RigType::R15
        } else {
            RigType::R6
        };
        (def, RigSource::Default)
    }

    /// Rig type, colours and scales for the next character: the rig from
    /// [`Self::rig_choice`]; colours and (R15) scales from the signed-in
    /// avatar when it has been fetched, else the default body's.
    /// Whether a load of `player`'s character with the web unreachable waits
    /// for the avatar's appearance and comes as its stand-in: no
    /// StarterCharacter, the player and StarterPlayer loading the appearance
    /// (CanLoadCharacterAppearance, LoadCharacterAppearance), an R15 rig
    /// (REE server.luau Load, R.AppearanceWait; loopback/character_appearance_offline).
    fn offline_appearance(&self, player: Ref) -> bool {
        rustudio_core::assets::offline() && self.rig_choice().0 == RigType::R15 && self.takes_appearance(player)
    }

    /// The avatar of the player being handled: the admitted player's on a
    /// dedicated server, else the signed-in account's.
    fn player_look(&self) -> Option<&rustudio_engine::avatar::AvatarLook> {
        match self.play.as_ref() {
            Some(s) => match &s.dedicated {
                Some(d) => d.look(*s.client_ids.get(s.active_client)?),
                None => self.account.avatar(),
            },
            None => self.account.avatar(),
        }
    }

    fn use_starter_humanoid(&mut self, m: Ref) {
        let root = self.doc.dom.root_ref();
        let Some(starter) = self
            .doc
            .find_child(root, "StarterPlayer")
            .and_then(|sp| named_child(&self.doc, sp, "StarterHumanoid"))
            .filter(|h| self.doc.class_of(*h).is_some_and(|c| c == "Humanoid"))
        else {
            return;
        };
        let Some(kept) = self.doc.dom.get_by_ref(m).and_then(|i| {
            i.children().iter().copied().find(|c| self.doc.class_of(*c).is_some_and(|k| k == "Humanoid"))
        }) else {
            return;
        };
        let rig_type = self.doc.prop(kept, "RigType");
        let hip = self.doc.prop(kept, "HipHeight");
        let display = self.doc.prop(kept, "DisplayName");
        let h = self.doc.dom.clone_within(starter);
        self.doc.dom.transfer_within(h, m);
        if let Some(i) = self.doc.dom.get_by_ref_mut(h) {
            i.name = "Humanoid".into();
            for (k, v) in [("RigType", rig_type), ("HipHeight", hip), ("DisplayName", display)] {
                if let Some(v) = v {
                    i.properties.insert(ustr(k), v);
                }
            }
        }
        let has_animator = self.doc.find_child(h, "Animator").is_some_and(|a| self.doc.class_of(a).is_some_and(|c| c == "Animator"));
        if !has_animator {
            self.doc.dom.insert(h, InstanceBuilder::new("Animator").with_name("Animator"));
        }
        let children: Vec<Ref> = self.doc.dom.get_by_ref(kept).map(|i| i.children().to_vec()).unwrap_or_default();
        for c in children {
            if self.doc.class_of(c).is_some_and(|k| k != "Animator") {
                self.doc.dom.transfer_within(c, h);
            }
        }
        self.doc.dom.destroy(kept);
    }

    /// Whether a load of `player`'s character takes the avatar's appearance:
    /// no StarterCharacter, the player's CanLoadCharacterAppearance and
    /// StarterPlayer's LoadCharacterAppearance on (REE server.luau Load).
    fn takes_appearance(&self, player: Ref) -> bool {
        if self.starter_character().is_some() {
            return false;
        }
        let d = &self.doc;
        let sp = d.find_child(d.dom.root_ref(), "StarterPlayer");
        !matches!(d.prop(player, "CanLoadCharacterAppearance"), Some(Variant::Bool(false)))
            && !sp.is_some_and(|sp| matches!(d.prop(sp, "LoadCharacterAppearance"), Some(Variant::Bool(false))))
    }

    fn character_look(&self) -> (RigType, rig::BodyColors, rig::Scales) {
        let (rig, _) = self.rig_choice();
        // (the web unreachable: a blank description's body in the classic
        // colours, head and arms Bright yellow, torso Bright blue, legs Br.
        // yellowish green; REE server.luau R.AppearanceOf)
        let player = self.play.as_ref().map_or_else(Ref::none, |p| p.player);
        if self.player_look().is_none() && player.is_some() && self.offline_appearance(player) {
            let (yellow, blue, green) = ([245, 205, 48], [13, 105, 172], [164, 189, 71]);
            let colors = rig::BodyColors { head: yellow, torso: blue, left_arm: yellow, right_arm: yellow, left_leg: green, right_leg: green };
            return (rig, colors, rig::Scales::default());
        }
        // (a load without the appearance is all Medium stone grey: Studio,
        // LoadCharacterAppearance off, R6 and R15)
        let plain = !self.takes_appearance(player);
        match self.player_look().filter(|_| !plain) {
            Some(a) => (
                rig,
                a.colors,
                if rig == RigType::R15 {
                    a.scales
                } else {
                    rig::Scales::default()
                },
            ),
            None => (
                rig,
                if rig == RigType::R15 || plain {
                    rig::BodyColors {
                        head: [163, 162, 165],
                        torso: [163, 162, 165],
                        left_arm: [163, 162, 165],
                        right_arm: [163, 162, 165],
                        left_leg: [163, 162, 165],
                        right_leg: [163, 162, 165],
                    }
                } else {
                    rig::BodyColors::default()
                },
                if rig == RigType::R15 {
                    rig::Scales {
                        height: 1.0,
                        width: 1.0,
                        depth: 1.0,
                        head: 1.0,
                        body_type: 0.0,
                        proportion: 0.0,
                    }
                } else {
                    rig::Scales::default()
                },
            ),
        }
    }

    /// A property of the player's Humanoid as its owner (the client) has it.
    /// Server Authority: the server is the only source of truth for the
    /// player's character (its Humanoid's values, its moves, its pose); the
    /// client's copy is only drawn.
    pub(super) fn server_authority(&self) -> bool {
        self.play.as_ref().is_some_and(|s| s.authority.server)
    }

    pub(super) fn character_server_owned(&self) -> bool {
        self.play.as_ref().is_some_and(|s| s.character_server_owned(&self.doc))
    }

    fn owned_humanoid_prop(&self, h: Ref, name: &str) -> Option<Variant> {
        // Server Authority or explicit SetNetworkOwner(nil) on the character:
        // the server's Humanoid drives physics; a LocalScript's WalkSpeed,
        // JumpPower, etc. do not affect the server-owned character.
        if self.character_server_owned() {
            return self.doc.prop(h, name);
        }
        if let Some(peer) = self
            .play
            .as_ref()
            .filter(|s| s.character.as_ref().is_some_and(|c| c.humanoid == h))
            .and_then(|s| s.client.as_ref()?.world.as_ref()?.play_peer.as_deref())
        {
            if let Some(ph) = peer.humanoid.as_ref() {
                let over = match name {
                    "WalkSpeed" => ph.walk_speed.map(Variant::Float32),
                    "JumpPower" => ph.jump_power.map(Variant::Float32),
                    "JumpHeight" => ph.jump_height.map(Variant::Float32),
                    "UseJumpPower" => ph.use_jump_power.map(Variant::Bool),
                    "HipHeight" => ph.hip_height.map(Variant::Float32),
                    "MaxSlopeAngle" => ph.max_slope_angle.map(Variant::Float32),
                    "AutoRotate" => Some(Variant::Bool(ph.auto_rotate)),
                    "PlatformStand" => Some(Variant::Bool(ph.platform_stand)),
                    "Sit" => Some(Variant::Bool(ph.sit)),
                    "EvaluateStateMachine" => Some(Variant::Bool(ph.evaluate_state_machine)),
                    "Health" => ph.health.map(Variant::Float32),
                    _ => None,
                };
                if over.is_some() {
                    return over;
                }
            }
        }
        let client = self
            .play
            .as_ref()
            .and_then(|s| s.other_doc.as_ref().zip(s.map.s2c.get(&h).copied()));
        match client {
            Some((cd, ch)) => cd.prop(ch, name),
            None => self.doc.prop(h, name),
        }
    }

    /// Applies validated `VehicleSeat` driving input received from a networked
    /// or parallel-local peer while seated in that `VehicleSeat`.
    fn apply_peer_vehicle_input(&mut self) {
        let Some((seat, tf, sf)) = self.play.as_ref().and_then(|s| {
            if s.authority.server {
                return None;
            }
            let peer = s.client.as_ref()?.world.as_ref()?.play_peer.as_deref()?;
            let (wire_seat, tf, sf) = peer.vehicle_input?;
            if !(tf.is_finite() && sf.is_finite()) {
                return None;
            }
            let server_seat = *s.map.c2s.get(&wire_seat)?;
            let seated = s.character.as_ref().and_then(|c| c.seat);
            if seated != Some(server_seat) || self.doc.class_of(server_seat).as_deref() != Some("VehicleSeat") {
                return None;
            }
            Some((server_seat, tf.clamp(-1.0, 1.0), sf.clamp(-1.0, 1.0)))
        }) else {
            return;
        };
        let f = |k: &str| match self.doc.prop(seat, k) {
            Some(Variant::Float32(v)) => v,
            Some(Variant::Int32(n)) => n as f32,
            _ => 0.0,
        };
        let mut changed = Vec::new();
        if (f("ThrottleFloat") - tf).abs() > 1e-4 {
            changed.push(("ThrottleFloat", "Throttle", tf));
        }
        if (f("SteerFloat") - sf).abs() > 1e-4 {
            changed.push(("SteerFloat", "Steer", sf));
        }
        if changed.is_empty() {
            return;
        }
        self.with_side(Side::Server, |rt, _, _| {
            for (name, int_name, val) in changed {
                rt.apply_prop_from_client(seat, name, Variant::Float32(val));
                rt.apply_prop_from_client(seat, int_name, Variant::Int32(vehicle_seat_int(val)));
            }
            rt.dispatch();
        });
    }

    fn owned_humanoid_f32(&self, h: Ref, name: &str, default: f32) -> f32 {
        f32_of(self.owned_humanoid_prop(h, name)).unwrap_or(default)
    }

    fn humanoid_f32(&self, h: Ref, name: &str, default: f32) -> f32 {
        f32_of(self.doc.prop(h, name)).unwrap_or(default)
    }

    /// Death: joints break (BreakJointsOnDeath), the parts fall loose, and
    /// the character respawns after Players.RespawnTime.
    fn kill_character(&mut self) {
        let auto = self.character_auto_loads();
        let respawn_in = self.respawn_time();
        let (model, humanoid, parts) = {
            let Some(s) = self.play.as_mut() else { return };
            let client_idx = s.active_client;
            let Some(ch) = s.character.as_mut() else {
                return;
            };
            if ch.dead {
                return;
            }
            ch.dead = true;
            if ch.state != State::Dead {
                s.deaths.push(HumPhaseEvents {
                    client_idx,
                    state_changes: vec![(ch.state, State::Dead)],
                    seat_change: None,
                    move_event: None,
                    running_speed: None,
                    floor_notifications: Vec::new(),
                    humanoid_server: Some(ch.humanoid),
                    seat_server: None,
                });
            }
            ch.state = State::Dead;
            s.respawn_at = auto.then(|| s.time + respawn_in as f64);
            let mut parts: Vec<Ref> = self
                .doc
                .dom
                .descendants_of(ch.model)
                .filter(|i| doc::is_a(&i.class, "BasePart"))
                .map(|i| i.referent())
                .collect();
            let carried_ext: Vec<Ref> = ch
                .carried
                .drain()
                .filter(|r| !parts.contains(r) && self.doc.exists(*r))
                .collect();
            parts.extend(carried_ext);
            (ch.model, ch.humanoid, parts)
        };
        let break_joints = !matches!(
            self.doc.prop(humanoid, "BreakJointsOnDeath"),
            Some(Variant::Bool(false))
        );
        let motors: Vec<Ref> = if break_joints {
            self.doc
                .dom
                .descendants_of(model)
                .filter(|i| rustudio_engine::rig::is_animated_joint(&i.class))
                .map(|i| i.referent())
                .collect()
        } else {
            Vec::new()
        };
        if break_joints {
            for m in &motors {
                self.doc.dom.transfer_within(*m, Ref::none());
                self.doc.mark_tree(*m);
            }
            // An upgraded R15 body's ball sockets are disabled with it .
            for b in rustudio_engine::rig::ball_sockets(&self.doc, model) {
                if let Some(inst) = self.doc.dom.get_by_ref_mut(b) {
                    inst.properties.insert(ustr("Enabled"), Variant::Bool(false));
                }
                self.doc.mark_prop(b, ustr("Enabled"));
                self.record(RepOp::Prop(b, "Enabled".into()));
            }
        } else if rustudio_engine::rig::joint_upgrade(&self.doc) {
            // When BreakJointsOnDeath is false and AvatarJointUpgrade is active,
            // Studio disables all AnimationConstraints while leaving the
            // BallSocketConstraints enabled so the dead character ragdolls.
            let anim_constraints: Vec<Ref> = self
                .doc
                .dom
                .descendants_of(model)
                .filter(|i| i.class == "AnimationConstraint")
                .map(|i| i.referent())
                .collect();
            for ac in anim_constraints {
                if let Some(inst) = self.doc.dom.get_by_ref_mut(ac) {
                    inst.properties.insert(ustr("Enabled"), Variant::Bool(false));
                }
                self.doc.mark_prop(ac, ustr("Enabled"));
                self.record(RepOp::Prop(ac, "Enabled".into()));
            }
        }
        for r in &parts {
            // (With BreakJointsOnDeath off, the root part keeps its own
            // CanCollide: in Studio an R6 root's stays false while its limbs'
            // turn true. With it on, both turn true.)
            if !break_joints && self.doc.dom.get_by_ref(*r).is_some_and(|i| i.name == "HumanoidRootPart") {
                continue;
            }
            if let Some(inst) = self.doc.dom.get_by_ref_mut(*r) {
                inst.properties
                    .insert(ustr("CanCollide"), Variant::Bool(true));
            }
            self.doc.mark_prop(*r, ustr("CanCollide"));
            // (The client reads it too: Studio's probe T14 sees every limb
            // CanCollide true in the frame the joints go.)
            self.record(RepOp::Prop(*r, "CanCollide".into()));
        }
        if let Some(s) = self.play.as_mut() {
            // The character's assembly splits (BreakJointsOnDeath): each part
            // its own body, keeping the velocity the assembly had.
            {
                let v = s.physics.humanoid_root(model).map(|(_, v, _)| v);
                s.physics.remove_humanoid(model);
                if let Some(v) = v {
                    for r in &parts {
                        s.physics.set_velocity(*r, v);
                    }
                }
            }
            s.physics.skip.retain(|x| !parts.contains(x));
            s.physics.dead_parts.extend(parts.iter().copied());
            // The server takes the loose parts over; the client shows its copy through
            // the interpolation buffer from now on (studio path).
            if s.physics.studio.is_some() && s.client.is_some() {
                for r in &parts {
                    s.handover.insert(*r, Default::default());
                    s.map.buffered.insert(*r);
                }
            }
            s.physics.refresh(parts.iter().copied());
        }
        for m in motors {
            self.record(RepOp::Parent(m));
        }
        if auto {
            let secs = format!("{respawn_in:.2}");
            let secs = secs.trim_end_matches('0').trim_end_matches('.');
            self.warn(format!(
                "{} died; respawning in {secs} s",
                self.player_name()
            ));
        } else {
            self.warn(format!(
                "{} died (CharacterAutoLoads is off: a script must call LoadCharacter)",
                self.player_name()
            ));
        }
    }

    /// The order a death breaks `joints` (the model's, in its tree order):
    /// its JointInstances as Model:BreakJoints takes them, part by part from
    /// each part's list (`anim::death_joint_order`: one in no part's list
    /// stays), then its AnimationConstraints in tree order (REE
    /// src/world/parts.rs break_model_joints; loopback/humanoid_replication
    /// "removing RootJoint, Right Hip, Neck, Left Hip", server/humanoid_death
    /// "case neck off free ... end 0 Dead Neck").
    fn death_joint_order(&self, model: Ref, joints: &[Ref]) -> Vec<Ref> {
        let mut order = rustudio_engine::runtime::domains::anim::death_joint_order(&self.doc, model);
        order.extend(joints.iter().copied().filter(|&j| !self.doc.class_of(j).is_some_and(|c| doc::is_a(&c, "JointInstance"))));
        order
    }

    /// NPC Humanoid death: emits `StateChanged(_, Dead)`, records `Dead` for
    /// `GetState()`, and breaks the model's joints when `BreakJointsOnDeath`
    /// is enabled (Roblox default: `true`).
    pub(super) fn kill_npc(&mut self, humanoid: Ref, allow_break: bool) {
        if !self.doc.exists(humanoid) {
            return;
        }
        let Some(model) = self.doc.dom.get_by_ref(humanoid).map(|i| i.parent()) else {
            return;
        };
        if !self.doc.exists(model) {
            return;
        }
        let is_player_char = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .is_some_and(|c| c.humanoid == humanoid || c.model == model);
        if is_player_char {
            return;
        }
        let already_dead = {
            let Some(s) = self.play.as_mut() else { return };
            if !s.npcs.dead.insert(humanoid) {
                true
            } else {
                let prev = s
                    .npcs
                    .state_of(model)
                    .unwrap_or(State::Running);
                if prev != State::Dead {
                    s.npcs.events.push(npc::NpcEvent::State(humanoid, prev, State::Dead, None));
                }
                false
            }
        };
        if already_dead {
            return;
        }
        // (the engine's own step reads it Dead from now on, and takes no
        // second death: REE server/humanoid_death "50 and 0 before the first
        // step free" dies once)
        self.with_side(Side::Server, |rt, _, _| rustudio_engine::runtime::domains::anim::npc_died(&rt.lua, humanoid));
        let eval_on = !matches!(
            self.doc.prop(humanoid, "EvaluateStateMachine"),
            Some(Variant::Bool(false))
        );
        let break_joints = allow_break
            && eval_on
            && !matches!(
                self.doc.prop(humanoid, "BreakJointsOnDeath"),
                Some(Variant::Bool(false))
            );
        let sit_was = matches!(self.doc.prop(humanoid, "Sit"), Some(Variant::Bool(true)));
        let ps_was = matches!(self.doc.prop(humanoid, "PlatformStand"), Some(Variant::Bool(true)));
        let jump_was = matches!(self.doc.prop(humanoid, "Jump"), Some(Variant::Bool(true)));
        let health = match self.doc.prop(humanoid, "Health") {
            Some(Variant::Float32(v)) => v,
            Some(Variant::Float64(v)) => v as f32,
            _ => 0.0,
        };
        // Update Dead state in server runtime before any HealthChanged fires so
        // `Humanoid:GetState()` already reads `Dead` inside HealthChanged handlers.
        self.with_side(Side::Server, |rt, _, _| {
            if let Some(mut w) = rt.world_mut() {
                w.humanoid_states.insert(humanoid, "Dead");
            }
            if sit_was {
                rt.apply_prop(humanoid, "Sit", Variant::Bool(false));
            }
            if ps_was {
                rt.apply_prop(humanoid, "PlatformStand", Variant::Bool(false));
            }
            if jump_was {
                rt.apply_prop(humanoid, "Jump", Variant::Bool(false));
            }
        });
        if sit_was {
            self.record(RepOp::Prop(humanoid, "Sit".into()));
        }
        if ps_was {
            self.record(RepOp::Prop(humanoid, "PlatformStand".into()));
        }
        if jump_was {
            self.record(RepOp::Prop(humanoid, "Jump".into()));
        }
        if !break_joints {
            let anim_constraints: Vec<Ref> = if eval_on && rustudio_engine::rig::joint_upgrade(&self.doc) {
                self.doc
                    .dom
                    .descendants_of(model)
                    .filter(|i| i.class == "AnimationConstraint")
                    .map(|i| i.referent())
                    .collect()
            } else {
                Vec::new()
            };
            if !anim_constraints.is_empty() || health != 0.0 || sit_was || ps_was || jump_was {
                let disable_list = anim_constraints.clone();
                self.with_side(Side::Server, |rt, _, _| {
                    for ac in disable_list {
                        rt.apply_prop(ac, "Enabled", Variant::Bool(false));
                    }
                    if health != 0.0 {
                        rt.apply_prop(humanoid, "Health", Variant::Float32(0.0));
                    }
                    rt.dispatch();
                });
                for ac in &anim_constraints {
                    if let Some(inst) = self.doc.dom.get_by_ref_mut(*ac) {
                        inst.properties.insert(ustr("Enabled"), Variant::Bool(false));
                    }
                    self.doc.mark_prop(*ac, ustr("Enabled"));
                    self.record(RepOp::Prop(*ac, "Enabled".into()));
                }
                if health != 0.0 {
                    self.record(RepOp::Prop(humanoid, "Health".into()));
                }
            }
            let ragdoll_parts: Vec<Ref> = if !anim_constraints.is_empty() {
                let parts: Vec<Ref> = self
                    .doc
                    .dom
                    .descendants_of(model)
                    .filter(|i| doc::is_a(&i.class, "BasePart"))
                    .map(|i| i.referent())
                    .collect();
                for r in &parts {
                    if let Some(inst) = self.doc.dom.get_by_ref_mut(*r) {
                        inst.properties.insert(ustr("CanCollide"), Variant::Bool(true));
                    }
                    self.doc.mark_prop(*r, ustr("CanCollide"));
                    self.record(RepOp::Prop(*r, "CanCollide".into()));
                }
                parts
            } else {
                Vec::new()
            };
            self.npc_remove(model);
            if !ragdoll_parts.is_empty() {
                if let Some(s) = self.play.as_mut() {
                    s.physics.dead_parts.extend(ragdoll_parts.iter().copied());
                    if s.physics.studio.is_some() && s.client.is_some() {
                        for r in &ragdoll_parts {
                            s.handover.insert(*r, Default::default());
                            s.map.buffered.insert(*r);
                        }
                    }
                    s.physics.refresh(ragdoll_parts.iter().copied());
                }
            }
            return;
        }
        let parts: Vec<Ref> = self
            .doc
            .dom
            .descendants_of(model)
            .filter(|i| doc::is_a(&i.class, "BasePart"))
            .map(|i| i.referent())
            .collect();
        let motors: Vec<Ref> = self
            .doc
            .dom
            .descendants_of(model)
            .filter(|i| rustudio_core::doc::is_a(&i.class, "JointInstance") || rustudio_engine::rig::is_animated_joint(&i.class))
            .map(|i| i.referent())
            .collect();
        if !motors.is_empty() || health != 0.0 {
            let detach_list = self.death_joint_order(model, &motors);
            self.with_side(Side::Server, |rt, _, _| {
                for m in detach_list {
                    let _ = rustudio_engine::runtime::set_parent(&rt.lua, m, Ref::none());
                }
                if health != 0.0 {
                    rt.apply_prop(humanoid, "Health", Variant::Float32(0.0));
                }
                rt.dispatch();
            });
            if health != 0.0 {
                self.record(RepOp::Prop(humanoid, "Health".into()));
            }
        }
        for b in rustudio_engine::rig::ball_sockets(&self.doc, model) {
            if let Some(inst) = self.doc.dom.get_by_ref_mut(b) {
                inst.properties.insert(ustr("Enabled"), Variant::Bool(false));
            }
            self.doc.mark_prop(b, ustr("Enabled"));
            self.record(RepOp::Prop(b, "Enabled".into()));
        }
        for r in &parts {
            if let Some(inst) = self.doc.dom.get_by_ref_mut(*r) {
                inst.properties.insert(ustr("CanCollide"), Variant::Bool(true));
            }
            self.doc.mark_prop(*r, ustr("CanCollide"));
            self.record(RepOp::Prop(*r, "CanCollide".into()));
        }
        self.npc_remove(model);
        if let Some(s) = self.play.as_mut() {
            s.physics.dead_parts.extend(parts.iter().copied());
            if s.physics.studio.is_some() && s.client.is_some() {
                for r in &parts {
                    s.handover.insert(*r, Default::default());
                    s.map.buffered.insert(*r);
                }
            }
            s.physics.refresh(parts.iter().copied());
        }
        for m in motors {
            self.record(RepOp::Parent(m));
        }
    }

    /// The client copies of the parts the server took over (`kill_character`): once a
    /// frame, after the frame's replication, the server's state goes into each part's
    /// buffer and the client copy takes the buffer's pose (CHAR-NOTES round DEATH).
    fn handover_frame(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        if s.handover.is_empty() {
            return;
        }
        let now = s.time;
        if s.other_doc.is_none() {
            return;
        }
        let mut writes: Vec<(Ref, Xform)> = Vec::new();
        let gone: Vec<Ref> = s.handover.keys().copied().filter(|r| self.doc.dom.get_by_ref(*r).is_none()).collect();
        for r in gone {
            s.handover.remove(&r);
            s.map.buffered.remove(&r);
        }
        for (r, h) in s.handover.iter_mut() {
            let (Some(c), Some(Variant::CFrame(cf))) = (s.map.s2c.get(r).copied(), self.doc.prop(*r, "CFrame")) else {
                continue;
            };
            let owner = Xform::from_cframe(&cf);
            // Its joints on the client changed, for example because a script replaced the
            // limbs' Motor6Ds. All its parts take the server's pose of this frame together and
            // hold it. (In Studio they hold the pose their client last showed. This copy only
            // has the buffered limb poses, which are behind what the Animator showed on the
            // player's screen.)
            let joined = s.other_doc.as_ref().is_some_and(|d| {
                h.joined(rustudio_engine::runtime::domains::world::part::with_graph(d, |g| g.assembly(c)))
            });
            if joined {
                writes.push((c, owner));
            }
            let (v, w) = s.physics.part_motion(*r).unwrap_or((Vec3::ZERO, Vec3::ZERO));
            let shown = s
                .other_doc
                .as_ref()
                .and_then(|d| match d.prop(c, "CFrame") {
                    Some(Variant::CFrame(x)) => Some(Xform::from_cframe(&x)),
                    _ => None,
                })
                .unwrap_or(owner);
            if let Some(x) = h.frame(now, (owner, v, w), shown) {
                writes.push((c, x));
            }
        }
        if writes.is_empty() {
            return;
        }
        self.with_side(Side::Client, |rt, _, _| {
            if let Some(mut w) = rt.world_mut() {
                let d = w.dm();
                for (c, x) in &writes {
                    if let Some(i) = d.dom.get_by_ref_mut(*c) {
                        i.properties.insert(ustr("CFrame"), Variant::CFrame(x.to_cframe()));
                    }
                    d.mark_prop(*c, ustr("CFrame"));
                }
            }
        });
    }

    fn respawn(&mut self) {
        if let Some(old) = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model) {
            self.fire_character_removing(old);
        }
        // The tool it held goes with it (it isn't put back in the Backpack).
        self.drop_equipped();
        self.unequip_client_tool_dropped();
        // The old character leaves Workspace before the new one is stored and
        // CharacterAdded fires, and is destroyed (Destroying on it and all it
        // holds; a no-op when a script destroyed it already) only after: the        // Character setter's pre-store hook emits
        // CharacterRemoving, detaches and defers the disposal
        // (Studio Play's server: Removing,
        // detach -> new CharacterAdded -> old Destroying).
        let old = self.play.as_mut().and_then(|s| s.character.take()).map(|c| c.model);
        if let Some(s) = self.play.as_mut() {
            // Drop stale per-character client control state (especially `health = 0`
            // from the dead character) so the freshly spawned character is never
            // immediately re-killed before the client replicates the new character.
            s.game.forced_state = None;
            s.game.jump = false;
            s.game.move_target = None;
            s.game.sit_on = None;
            if let Some(peer) = s
                .client
                .as_mut()
                .and_then(|c| c.world.as_mut())
                .and_then(|w| w.play_peer.as_deref_mut())
            {
                peer.humanoid = None;
                peer.root_pose = None;
                peer.linear_velocity_writes.clear();
                peer.angular_velocity = None;
                peer.movers.clear();
                peer.root_anchored = None;
                peer.collision_group = None;
                peer.vehicle_input = None;
            }
        }
        if let Some(old) = old {
            self.with_side(Side::Server, |rt, _, _| {
                rt.apply_parent(old, Ref::none());
                rt.dispatch();
            });
        }
        self.spawn_character();
        // (destroyed a second on, as a departed player's character, unless
        // Workspace.PlayerCharacterDestroyBehavior is Disabled: REE
        // services/players.rs; loopback/character_load "old: destroyed a
        // second on")
        if let Some(old) = old {
            self.with_side(Side::Server, |rt, _, _| {
                rt.spawn_global("__rs_character_retire", vec![rt.inst(old)]);
                rt.dispatch();
            });
        }
    }

    /// A spawn's Backpack: the player's old one is destroyed (what a script
    /// put in it with it) and a new one holding copies of StarterPack's
    /// children, then of the player's StarterGear's, takes its place, the
    /// copies in it already as it arrives (REE services/players.rs
    /// respawn_backpack; loopback/character_respawn "old Backpack Destroying,
    /// Player.ChildRemoved Backpack, ..., Player.ChildAdded Backpack",
    /// character_load "same Backpack false"). Returns the copies.
    fn refill_backpack(&mut self, player: Ref) -> Vec<Ref> {
        let old = self.doc.dom.get_by_ref(player).and_then(|i| {
            i.children().iter().copied().find(|&c| self.doc.class_of(c).is_some_and(|k| k == "Backpack"))
        });
        if let Some(old) = old {
            self.with_side(Side::Server, |rt, _, _| rt.apply_destroy(old));
        }
        let bp = self.doc.dom.insert(player, InstanceBuilder::new("Backpack").with_name("Backpack"));
        let pack = self.doc.find_child(self.doc.dom.root_ref(), "StarterPack");
        let gear = self.doc.find_child(player, "StarterGear");
        let mut copies = Vec::new();
        for source in [pack, gear].into_iter().flatten() {
            let children = self.doc.dom.get_by_ref(source).map(|i| i.children().to_vec()).unwrap_or_default();
            for child in children {
                let copy = self.doc.dom.clone_within(child);
                self.doc.dom.transfer_within(copy, bp);
                copies.push(copy);
            }
        }
        self.doc.mark_tree(bp);
        self.record(RepOp::Parent(bp));
        let subtree: Vec<Ref> = self.doc.dom.descendants_of(bp).map(|i| i.referent()).collect();
        let scripts: Vec<Ref> = copies.iter().flat_map(|c| self.server_scripts(Some(*c))).collect();
        self.with_side(Side::Server, |rt, _, _| {
            rt.notify_parent(bp, Ref::none(), player, subtree);
            for r in scripts {
                rt.start_collected(r);
            }
            rt.dispatch();
        });
        copies
    }

    /// After the client's scripts ran: UserInputService.MouseBehavior /
    /// MouseIconEnabled (the view grabs the cursor) and UserGameSettings.RotationType.
    fn read_client_input_state(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        if let Some(cd) = s.other_doc.as_ref() {
            s.camera_scriptable = cd
                .workspace()
                .and_then(|ws| match cd.prop(ws, "CurrentCamera") {
                    Some(Variant::Ref(r)) if cd.exists(r) => Some(r),
                    _ => None,
                })
                .is_some_and(|cam| rustudio_render::scene::enum_u32(cd.prop(cam, "CameraType")) == Some(6));
            if let Some(u) = cd.find_child(cd.dom.root_ref(), "UserInputService") {
                let inst = cd.dom.get_by_ref(u);
                s.mouse_behavior = match inst.and_then(|i| i.properties.get(&ustr("MouseBehavior")))
                {
                    Some(Variant::Enum(e)) => e.to_u32(),
                    _ => 0,
                };
                s.mouse_icon = !matches!(
                    inst.and_then(|i| i.properties.get(&ustr("MouseIconEnabled"))),
                    Some(Variant::Bool(false))
                );
            }
            // The cursor image: UserInputService.MouseIcon wins over the
            // PlayerMouse's Icon (Roblox); "" means the system arrow.
            let content = |r: Ref, name: &str| match cd.prop(r, name) {
                Some(Variant::String(t)) => Some(t),
                Some(Variant::ContentId(c)) => Some(c.as_str().to_string()),
                Some(Variant::Content(c)) => c.as_uri().map(|u| u.to_string()),
                _ => None,
            }
            .filter(|t| !t.trim().is_empty());
            let uis_icon = cd
                .find_child(cd.dom.root_ref(), "UserInputService")
                .and_then(|u| content(u, "MouseIcon"));
            let (mouse, tool_mouse) = s
                .client
                .as_ref()
                .and_then(|c| c.world.as_ref())
                .map(|w| (w.input.mouse, w.input.tool_mouse))
                .unwrap_or((None, None));
            s.cursor_image = uis_icon
                .or_else(|| tool_mouse.and_then(|m| content(m, "Icon")))
                .or_else(|| mouse.and_then(|m| content(m, "Icon")));
        }
        if let Some(peer) = s.client.as_ref().and_then(|c| c.world.as_ref()).and_then(|w| w.play_peer.as_deref()) {
            s.camera_relative = peer.camera_yaw.is_some();
        } else if let Some(c) = s.client.as_ref() {
            let rot: Option<String> = c
                .runtime
                .lua
                .globals()
                .get::<mlua::Table>("__rs_user_game_settings")
                .ok()
                .and_then(|t| t.get::<Value>("RotationType").ok())
                .and_then(|v| match v {
                    Value::UserData(ud) => ud.borrow::<LEnumItem>().ok().map(|e| e.name.clone()),
                    _ => None,
                });
            s.camera_relative = rot.as_deref() == Some("CameraRelative");
        }
    }

    /// Server colliders and replicated body positions follow the server's
    /// own joints. Client Animator tracks reach that rig via sync_client_animator_tracks.
    /// A local PreSimulation Transform only belongs in that client's ClientJoints solve.
    fn joint_transforms(&self) -> HashMap<Ref, Xform> {
        let mut out = HashMap::new();
        let Some(s) = self.play.as_ref() else {
            return out;
        };
        let Some(ch) = s.character.as_ref() else {
            return out;
        };
        for j in &ch.rig.joints {
            if let Some(Variant::CFrame(cf)) = self.doc.dom.get_by_ref(j.motor)
                .and_then(|i| i.properties.get(&ustr("Transform")))
            {
                out.insert(j.motor, Xform::from_cframe(cf));
            }
        }
        out
    }

    /// Mirrors active tracks from the active client's character Animator onto
    /// the Server Animator (`anim_replicate::sync_from_client`).
    ///
    /// When `peer_only` is true, only inbound `ToHost::Tracks` packets queued
    /// on a `network_proxy()` slot are drained (called before the Server
    /// Animator steps so tracks pose the server character on the same frame
    /// and are never delayed by background client pacing). When `peer_only` is
    /// false, in-process single-worker clients also collect their client VM's
    /// tracks directly.
    pub(super) fn sync_client_animator_tracks(&mut self, peer_only: bool) {
        let Some(s) = self.play.as_ref() else { return };
        if s.authority.server {
            return;
        }
        let is_peer = s.network_proxy();
        if peer_only && !is_peer {
            return;
        }
        if is_peer {
            let Some((player, hum, c_hum)) = s.character.as_ref().and_then(|c| {
                Some((s.player, c.humanoid, s.map.s2c.get(&c.humanoid).copied()))
            }) else {
                return;
            };
            let sa = self
                .doc
                .dom
                .get_by_ref(hum)
                .and_then(|i| {
                    i.children()
                        .iter()
                        .copied()
                        .find(|r| self.doc.class_of(*r).is_some_and(|c| c == "Animator"))
                });
            let c_anim = sa.and_then(|r| s.map.s2c.get(&r).copied());
            let pending = self
                .play
                .as_mut()
                .and_then(|s| s.client.as_mut()?.world.as_mut()?.play_peer.as_deref_mut())
                .and_then(|peer| peer.tracks.take());
            let Some((target, snaps)) = pending else {
                return;
            };
            // The host selects the owning character. Reject stale packets
            // after respawn and never use a guest-supplied target directly.
            let valid_target = c_anim.is_some_and(|ca| target == ca)
                || c_hum.is_some_and(|ch| target == ch);
            if !valid_target {
                return;
            }
            let s_anim = match sa {
                Some(sa) => sa,
                None => {
                    let sa = self
                        .doc
                        .dom
                        .insert(hum, InstanceBuilder::new("Animator").with_name("Animator"));
                    self.doc.mark_tree(sa);
                    self.record(RepOp::Parent(sa));
                    sa
                }
            };
            self.with_side(Side::Server, |rt, _, _| {
                rustudio_engine::anim_replicate::sync_from_client(&rt.lua, s_anim, player, &snaps);
            });
            return;
        }
        // In-process client -> Server Animator replication for this player's
        // character. If a classic R6 rig or gear lazily created a client-only
        // Animator under the character's Humanoid without a server Animator,
        // create & map the server Animator automatically so client animations
        // replicate to server.
        let ensure_pair = s.character.as_ref().and_then(|c| {
            let hum = c.humanoid;
            let sa = self
                .doc
                .dom
                .get_by_ref(hum)?
                .children()
                .iter()
                .copied()
                .find(|r| self.doc.class_of(*r).is_some_and(|cl| cl == "Animator"));
            if let Some(sa) = sa {
                let ca = s.map.s2c.get(&sa).copied()?;
                return Some((s.player, sa, ca, None));
            }
            let chum = s.map.s2c.get(&hum).copied()?;
            let cd = s.other_doc.as_ref()?;
            let ca = cd
                .dom
                .get_by_ref(chum)?
                .children()
                .iter()
                .copied()
                .find(|r| cd.class_of(*r).is_some_and(|cl| cl == "Animator"))?;
            Some((s.player, Ref::none(), ca, Some(hum)))
        });
        let anim_pair = match ensure_pair {
            Some((player, _, ca, Some(hum))) => {
                let sa = self.doc.dom.insert(hum, InstanceBuilder::new("Animator").with_name("Animator"));
                self.doc.mark_tree(sa);
                if let Some(s) = self.play.as_mut() {
                    s.map.s2c.insert(sa, ca);
                    s.map.c2s.insert(ca, sa);
                }
                Some((player, sa, ca))
            }
            Some((player, sa, ca, None)) => Some((player, sa, ca)),
            None => None,
        };
        if let Some((player, s_anim, c_anim)) = anim_pair {
            let snaps = self.with_side(Side::Client, |rt, _, _| {
                rustudio_engine::anim_replicate::collect_client_tracks(&rt.lua, c_anim)
            });
            if let Some(snaps) = snaps {
                self.with_side(Side::Server, |rt, _, _| {
                    rustudio_engine::anim_replicate::sync_from_client(&rt.lua, s_anim, player, &snaps);
                });
            }
        }
    }

    /// The client Humanoid's MoveDirection (at most length 1; it only has a
    /// vertical part while swimming) and AutoRotate, for the server-side
    /// `humanoid`.
    fn client_move_request(&self, humanoid: Ref) -> (Vec3, bool) {
        let Some(s) = self.play.as_ref() else {
            return (Vec3::ZERO, true);
        };
        if let Some(peer) = s
            .client
            .as_ref()
            .and_then(|c| c.world.as_ref())
            .and_then(|w| w.play_peer.as_deref())
            .filter(|_| !s.authority.server && !s.character_server_owned(&self.doc))
        {
            let auto = peer.humanoid.as_ref().map_or(true, |h| h.auto_rotate);
            return (peer.direction, auto);
        }
        // Server Authority or explicit SetNetworkOwner(nil): read the server's
        // Humanoid (which still receives client WASD MoveDirection via
        // `replicate_owner_props` in classic networking).
        let (cd, h) = if s.character_server_owned(&self.doc) {
            (&self.doc, humanoid)
        } else {
            let Some((cd, h)) = s.other_doc.as_ref().zip(s.map.s2c.get(&humanoid).copied()) else {
                return (Vec3::ZERO, true);
            };
            (cd, h)
        };
        let dir = match cd.prop(h, "MoveDirection") {
            Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
            _ => Vec3::ZERO,
        };
        let dir = if dir.length() > 1.0 {
            dir.normalize()
        } else {
            dir
        };
        let auto = !matches!(cd.prop(h, "AutoRotate"), Some(Variant::Bool(false)));
        (if dir.is_finite() { dir } else { Vec3::ZERO }, auto)
    }

    /// Seats (Seat / VehicleSeat), as Roblox does them: touching an enabled,
    /// empty seat (or Seat:Sit) sits the humanoid — a SeatWeld from the seat
    /// to the HumanoidRootPart, Seat.Occupant, Humanoid.Sit and SeatPart —
    /// and jumping, Sit = false, a removed SeatWeld or a gone / disabled seat
    /// gets it up again. The welds and properties are made by the server's
    /// library (`__rs_seat` / `__rs_unseat`) so they replicate and fire
    /// Changed like a script's.
    fn update_seat(&mut self, humanoid: Ref, jump: bool, dt: f32) -> Option<SeatChange> {
        let (seat, touching, cooldown, root, dead, asked, seat_off, seen) = {
            let s = self.play.as_mut()?;
            let asked = s.game.sit_on.take();
            let off = s.game.states_off.contains("Seated");
            let ch = s.character.as_mut()?;
            ch.seat_cooldown = (ch.seat_cooldown - dt).max(0.0);
            let seen = std::mem::replace(&mut ch.seat_seen, ch.touching.clone());
            (
                ch.seat,
                ch.touching.clone(),
                ch.seat_cooldown,
                ch.rig.root,
                ch.dead,
                asked,
                off,
                seen,
            )
        };
        // The client's Sit going from true to false (its LocalScript stood up).
        let client_sit = matches!(self.owned_humanoid_prop(humanoid, "Sit"), Some(Variant::Bool(true)));
        let client_stood = {
            let ch = self.play.as_mut().and_then(|s| s.character.as_mut());
            ch.map(|c| std::mem::replace(&mut c.client_sit, client_sit) && !client_sit).unwrap_or(false)
        };
        if let Some(seat) = seat {
            // (a seat filled by someone else's SeatWeld may stay Disabled:
            // Roblox ejects when Disabled is set, not while it is true)
            let by_weld = self.play.as_ref().and_then(|s| s.character.as_ref()).is_some_and(|c| c.dynamic.seat_by_weld);
            let held = if by_weld { self.seat_is_valid(seat) } else { self.seat_is_usable(seat) };
            let gone = !held
                || self.seat_weld_holding(root).map(|(s, _)| s) != Some(seat)
                || client_stood
                || matches!(self.doc.prop(humanoid, "Sit"), Some(Variant::Bool(false)));
            if !(jump || gone || dead) {
                return None;
            }
            self.unseat_humanoid(humanoid, seat, root);
            // Out of the seat: the capsule rises clear of the seat's top (it
            // sat sunk into it).
            let top = rustudio_render::scene::xform_of(&self.doc, seat).map(|xf| {
                let h = match self.doc.prop(seat, "Size") {
                    Some(Variant::Vector3(v)) => v.y,
                    _ => 1.0,
                };
                xf.pos.y + h / 2.0
            });
            if let Some(ch) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
                ch.seat = None;
                ch.dynamic.seat_left = Some(seat);
                ch.seat_cooldown = mech::SEAT_COOLDOWN_S;
                if let Some(top) = top {
                    let clear = top
                        + mech::CHARACTER_HALF_HEIGHT
                        + mech::CHARACTER_RADIUS
                        + mech::CHARACTER_HOVER;
                    ch.body.pos.y = ch.body.pos.y.max(clear);
                }
            }
            return Some(SeatChange {
                active: false,
                seat: Some(seat),
            });
        }
        if dead || seat_off {
            return None;
        }
        // A SeatWeld someone else made holding the root (a script's, or the
        // server's from its Seat:Sit) seats the humanoid, a
        // Disabled seat too: Roblox's Seat takes any Weld named SeatWeld added
        // under it whose Part1 is a humanoid's body part, checking neither
        // Disabled nor Occupant [verified: matches Roblox]. Seats disabled for
        // touch and filled by the server's Sit had the character standing
        // in its car, and a VehicleSeat never got its Throttle and Steer.
        if let Some((seat, _)) = self.seat_weld_holding(root) {
            self.with_side(Side::Server, |rt, _, _| {
                rt.spawn_global("__rs_seated", vec![rt.inst(humanoid), rt.inst(seat)]);
                rt.dispatch();
            });
            if let Some(ch) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
                ch.seat = Some(seat);
                ch.dynamic.seat_by_weld = true;
            }
            return Some(SeatChange {
                active: true,
                seat: Some(seat),
            });
        }
        // Only a touch that began (Studio: standing on a seat after jumping
        // off it doesn't sit again; round 22 movement_probe seat).
        // The seat just left doesn't seat again for a while; another one
        // does at once (Studio 0.747: a different Seat touched 0.7 s after
        // leaving one seats the character, the same one doesn't).
        let left = self.play.as_ref().and_then(|s| s.character.as_ref()).and_then(|c| c.dynamic.seat_left);
        let touched = touching
            .iter()
            .copied()
            .filter(|r| !seen.contains(r))
            .filter(|r| cooldown <= 0.0 || Some(*r) != left)
            .find(|r| self.seat_is_usable(*r) && self.seat_is_vacant(*r));
        // With the dynamic Humanoid a touch seats `SEAT_TOUCH_FRAMES` later
        // (the server's SeatWeld on its way back: play_humanoid.rs).
        let touched = {
            let seat_wait = self.play.as_mut().and_then(|s| s.character.as_mut()).map(|ch| {
                match (ch.dynamic.seat_wait, touched) {
                    (None, Some(r)) => {
                        ch.dynamic.seat_wait = Some((r, hum_glue::SEAT_TOUCH_FRAMES - 1));
                        None
                    }
                    (Some((r, 0)), _) => {
                        ch.dynamic.seat_wait = None;
                        Some(r)
                    }
                    (Some((r, n)), _) => {
                        ch.dynamic.seat_wait = Some((r, n - 1));
                        None
                    }
                    (None, None) => None,
                }
            });
            seat_wait.flatten().filter(|&r| self.seat_is_usable(r) && self.seat_is_vacant(r))
        };
        // Seat:Sit takes a Disabled seat too: it checks the humanoid (alive,
        // with a torso, in Workspace), the seat's Occupant and SeatWeld,
        // never Disabled [verified: matches Roblox]; a game that disables its car
        // seats for touch seats its driver with Sit from a prompt.
        let asked = asked.filter(|r| self.seat_is_valid(*r) && self.seat_is_vacant(*r));
        let by_sit = asked.is_some_and(|r| !self.seat_is_usable(r));
        let pick = asked.or(touched)?;
        self.with_side(Side::Server, |rt, _, _| {
            rt.spawn_global(
                "__rs_seat",
                vec![rt.inst(humanoid), rt.inst(pick), rt.inst(root)],
            );
            rt.dispatch();
        });
        if let Some(ch) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
            ch.seat = Some(pick);
            // (held like a weld's: Disabled was already true when it sat)
            ch.dynamic.seat_by_weld = by_sit;
        }
        // Mirror the character's new seated CFrames onto the client document
        // right away so that when SeatWeld replicates to the client,
        // entering_joint_moves sees the character already at the seat rather
        // than pulling an unanchored vehicle to the character's old position.
        if let Some(root_xf) = rustudio_render::scene::xform_of(&self.doc, root) {
            let pose = self
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .map(|ch| ch.rig.solve(root_xf, &ch.dynamic.transforms));
            if let Some(pose) = pose {
                if let Some(s) = self.play.as_mut() {
                    s.write_client_pose(&pose);
                    if let Some(ch) = s.character.as_mut() {
                        ch.last_root = Some(root_xf);
                    }
                }
            }
        }
        Some(SeatChange {
            active: true,
            seat: Some(pick),
        })
    }

    fn unseat_humanoid(&mut self, humanoid: Ref, seat: Ref, root: Ref) {
        self.with_side(Side::Server, |rt, _, _| {
            rt.spawn_global("__rs_unseat", vec![rt.inst(humanoid), rt.inst(seat), rt.inst(root)]);
            rt.dispatch();
        });
    }

    /// Whether `r` is a Seat / VehicleSeat still parented in the DataModel.
    pub(super) fn seat_is_valid(&self, r: Ref) -> bool {
        self.doc
            .class_of(r)
            .is_some_and(|c| c == "Seat" || c == "VehicleSeat")
            && self.doc.dom.get_by_ref(r).is_some_and(|i| i.parent().is_some())
    }

    /// Whether `r` is a valid, non-Disabled Seat / VehicleSeat.
    pub(super) fn seat_is_usable(&self, r: Ref) -> bool {
        self.seat_is_valid(r) && !matches!(self.doc.prop(r, "Disabled"), Some(Variant::Bool(true)))
    }

    /// A script can add the weld before the humanoid step sets Occupant.
    /// Never create a second weld in that window, even for an explicit Sit.
    fn seat_is_vacant(&self, seat: Ref) -> bool {
        let ws = self.doc.workspace();
        if matches!(
            self.doc.prop(seat, "Occupant"),
            Some(Variant::Ref(h)) if h.is_some() && ws.is_some_and(|w| self.doc.is_ancestor(w, h))
        ) {
            return false;
        }
        self.doc.dom.get_by_ref(seat).is_some_and(|s| {
            !s.children().iter().any(|&child| self.is_seat_weld(child))
        })
    }

    fn is_seat_weld(&self, r: Ref) -> bool {
        self.doc.dom.get_by_ref(r).is_some_and(|i| i.name == "SeatWeld" && doc::is_a(&i.class, "Weld"))
            && rustudio_core::body::joint_enabled(&self.doc, r)
    }

    /// Return (seat, weld) together so the pose uses the joint holding this
    /// root, not an unrelated child with the same name.
    fn seat_weld_holding(&self, root: Ref) -> Option<(Ref, Ref)> {
        let joints = rustudio_engine::runtime::domains::world::part::with_graph(&self.doc, |g| g.joints_of(root));
        joints.into_iter().find_map(|j| {
            if !self.is_seat_weld(j) {
                return None;
            }
            if !matches!(self.doc.prop(j, "Part1"), Some(Variant::Ref(p)) if p == root) {
                return None;
            }
            let seat = self.doc.dom.get_by_ref(j)?.parent();
            self.doc.class_of(seat).is_some_and(|c| c == "Seat" || c == "VehicleSeat").then_some((seat, j))
        })
    }

    /// Players.RespawnTime in seconds (default 5); non-finite values fall back
    /// to the default and negative values clamp to 0.
    pub(super) fn respawn_time(&self) -> f32 {
        let root = self.doc.dom.root_ref();
        self.doc
            .find_child(root, "Players")
            .and_then(|p| f32_of(self.doc.prop(p, "RespawnTime")))
            .filter(|t| t.is_finite())
            .map_or(mech::RESPAWN_TIME, |t| t.max(0.0))
    }

    /// Players.CharacterAutoLoads (default true).
    pub(super) fn character_auto_loads(&self) -> bool {
        let root = self.doc.dom.root_ref();
        !self.doc.find_child(root, "Players").is_some_and(|p| {
            matches!(
                self.doc.prop(p, "CharacterAutoLoads"),
                Some(Variant::Bool(false))
            )
        })
    }

    /// Whether an asynchronous server physics job is currently running.
    pub(crate) fn has_pending_play_physics(&self) -> bool {
        self.play
            .as_ref()
            .and_then(|s| s.pending_frame.as_ref())
            .is_some_and(|p| p.job.is_some())
    }

    /// Join the outstanding job. Bench summaries also use this to read the
    /// completed world's counts after collecting their final display frame.
    pub(crate) fn wait_for_play_physics(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        let Some(pending) = s.pending_frame.as_mut() else { return };
        if let Some(job) = pending.job.take() {
            let (physics, ready) = job.join();
            s.physics.0 = Some(physics);
            pending.ready = Some(ready);
        }
    }

    pub(crate) fn capture_play_keys(&mut self, keyboard: &PlayKeyboard) -> PlayKeys {
        // Keys: character movement and UserInputService (client side).
        // A focused TextBox has the keys: the character doesn't hear them, but
        // UserInputService still does, with gameProcessedEvent true (chat typing).
        // The key positions are physical, like Roblox's KeyCodes: WASD moves
        // from the keys labelled ZQSD on AZERTY (src/keys.rs).
        let textbox = keyboard.textbox;
        // No-UI runs report every key Roblox has a KeyCode for (F5–F12, /).
        let all_keys = keyboard.no_ui;
        let focused_client = self.focused_play_client();
        let prev_active = if self.is_multi_window() {
            let prev = self.play.as_ref().map(|s| s.active_client);
            if let Some(idx) = focused_client {
                self.swap_client(idx);
            }
            prev
        } else {
            None
        };
        let blocked = keyboard.blocked
            || focused_client.is_none()
            || self.play.as_ref().is_some_and(|s| s.game.menu_open);
        let typing = blocked || textbox;
        let mut raw_keys: HashSet<String> = if blocked {
            HashSet::new()
        } else {
            let mut k: HashSet<String> = self
                .phys
                .iter()
                .filter_map(|k| key_name(k, all_keys))
                .map(String::from)
                .collect();
            // egui reports modifiers apart from keys (shift-lock is LeftShift).
            let mods = keyboard.modifiers;
            for (on, name) in [
                (mods.shift || keyboard.shift, "LeftShift"),
                (mods.ctrl, "LeftControl"),
                (mods.alt, "LeftAlt"),
            ] {
                if on {
                    k.insert(name.to_string());
                }
            }
            k
        };
        let mut keys: HashSet<String> = if typing { HashSet::new() } else { raw_keys.clone() };
        // (name, gameProcessedEvent)
        let (mut began, mut ended): (Vec<(String, bool)>, Vec<(String, bool)>) = {
            let s = self.play.as_mut().expect("playing");
            let mut b: Vec<(String, bool)> = raw_keys
                .difference(&s.keys_prev)
                .map(|k| (k.clone(), textbox))
                .collect();
            let mut e: Vec<String> = s.keys_prev.difference(&raw_keys).cloned().collect();
            // A tap that came and went between two frames: unprocessed gameplay
            // taps (e.g. a quick Space press) are held for this frame so
            // `InputBegan` reaches `PlayerModule:OnRenderStepped` before
            // `InputEnded` fires on the next frame; Escape and processed/TextBox
            // taps still fire Begin+End in the same frame.
            let taps = std::mem::take(&mut s.game.key_taps);
            {
                // (Escape only arrives here in no-UI runs, processed, and gets
                // past the menu it just opened or closed.)
                for (k, processed) in taps {
                    if blocked && k != egui::Key::Escape {
                        continue;
                    }
                    let Some(name) = key_name(k, all_keys) else { continue };
                    let name = name.to_string();
                    if !raw_keys.contains(&name)
                        && !s.keys_prev.contains(&name)
                        && !b.iter().any(|(n, _)| *n == name)
                    {
                        if !processed && !typing && k != egui::Key::Escape {
                            raw_keys.insert(name.clone());
                            keys.insert(name.clone());
                            b.push((name, false));
                        } else {
                            b.push((name.clone(), processed));
                            e.push(name);
                        }
                    }
                }
            }
            if !blocked {
                // Shift has no key event in egui, only modifier state: a
                // tap pressed and released between two frames (a hitch, a
                // quick press) would never reach shift lock without this.
                let shift = "LeftShift".to_string();
                if !raw_keys.contains(&shift) && !s.keys_prev.contains(&shift) {
                    if keyboard.shift_tapped {
                        b.push((shift.clone(), textbox));
                        e.push(shift);
                    }
                }
            }
            for (k, p) in &b {
                if *p {
                    s.keys_processed.insert(k.clone());
                }
            }
            let e = e
                .into_iter()
                .map(|k| {
                    let p = s.keys_processed.remove(&k);
                    (k, p)
                })
                .collect();
            s.keys_prev = raw_keys;
            (b, e)
        };
        // The virtual controller turns its keys into gamepad input; the
        // keyboard hears none of them (nor any other key) while it's on.
        let controller = self.controller_on;
        if let Some(s) = self.play.as_mut() {
            s.virtual_pad.set_on(controller);
            let pad = s.virtual_pad.take(&mut keys, &mut began, &mut ended, textbox);
            s.pad_inputs.extend(pad);
        }
        if !typing && began.iter().any(|(key, processed)| {
            !processed && matches!(key.as_str(), "W" | "A" | "S" | "D" | "Up" | "Down" | "Space")
        }) {
            self.play_input_pose_due = true;
        }
        if let Some(prev) = prev_active {
            self.swap_client(prev);
        }
        PlayKeys {
            focused: keyboard.focused,
            keys,
            began,
            ended,
            perf_stats_toggle: !typing && keyboard.perf_stats_toggle,
        }
    }

    /// Once a session has gone on for `after` seconds, its DataModels stop
    /// sharing their instances (`Document::own_table_meanwhile`).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn own_tables(&mut self, after: f32) {
        const AGAIN: std::time::Duration = std::time::Duration::from_secs(1);
        let Some(s) = self.play.as_mut() else { return };
        let now = rustudio_core::time::Instant::now();
        let at = *s.own_tables_at.get_or_insert_with(|| now + std::time::Duration::from_secs_f32(after));
        if now < at {
            return;
        }
        s.own_tables_at = Some(now + AGAIN);
        let slots = s.client_slots.iter_mut().flatten().filter_map(|slot| slot.doc.as_mut());
        let windows = s.client_windows.iter_mut().map(|win| &mut win.doc);
        for doc in std::iter::once(&mut self.doc).chain(&mut s.other_doc).chain(slots).chain(windows) {
            doc.own_table_meanwhile();
        }
    }

    /// One frame of the play session.
    pub fn play_tick(&mut self, ctx: &egui::Context, dt: f32, host: &mut dyn GameHost, no_ui: bool, shift: bool) {
        rustudio_core::load_trace::play_frame();
        #[cfg(not(target_arch = "wasm32"))]
        self.own_tables(mech::OWN_TABLE_AFTER_S[0]);
        let mut keyboard = PlayKeyboard::read(ctx, self.gui.focus.is_some(), no_ui, shift);
        if self.play_thread.is_some() {
            self.threaded_step(keyboard, dt, host);
        } else {
            self.flush_direct_editor_edits();
            self.drain_direct_client_window_inputs(&mut keyboard);
            self.step_play(dt, host, &keyboard, false);
            self.update_close_state();
            if self.play.is_some() {
                let _ = self.doc.marks_for(rustudio_core::doc::Reader::RenderSnapshot);
                self.note_shown_selection();
                self.sync_direct_client_windows();
            }
        }
    }

    /// Single-threaded / WASM multi-window input bridge: routes each
    /// `ClientWindowState`'s pending keyboard, mouse, and GUI events into its
    /// matching `ClientSlot` before `step_play`.
    fn drain_direct_client_window_inputs(&mut self, keyboard: &mut PlayKeyboard) {
        if !self.is_multi_window() {
            return;
        }
        let Some((client_count, focused, prev_direct_focused, has_windows)) = self
            .play
            .as_ref()
            .map(|s| {
                (
                    s.client_count,
                    s.focused_client.filter(|&i| i < s.client_count),
                    s.direct_focused_client,
                    !s.client_windows.is_empty(),
                )
            })
        else {
            return;
        };
        if client_count == 0 {
            return;
        }
        // Mirror `play_worker.rs`'s `game.set_focused_client(focused)`: when UI
        // focus moves between Player1, Player2, ..., and Server in direct/WASM
        // mode, release held keys on the previous client, move `viewed_client`
        // to the newly focused client so `game_inputs()` (`last_pointer`, mouse
        // buttons, ClickDetectors, tools, hotbar, chat) runs on the focused
        // client instead of staying pinned to Player1, and update audio mutes.
        if focused != prev_direct_focused {
            self.server_front();
            if let Some(old_idx) = prev_direct_focused.filter(|&i| i < client_count) {
                self.release_client_keys(old_idx);
            }
            if let Some(s) = self.play.as_mut() {
                s.showing = Side::Server;
                s.direct_focused_client = focused;
                if let Some(idx) = focused {
                    s.viewed_client = idx;
                }
            }
            self.sync_audio_mutes();
            self.shown_front();
        } else if let Some(idx) = focused {
            if let Some(s) = self.play.as_mut() {
                if s.viewed_client != idx {
                    s.viewed_client = idx;
                }
            }
        }
        if !has_windows {
            return;
        }
        let prev_active = self.play.as_ref().map_or(0, |s| s.active_client);
        let mut layouts: Vec<(usize, rustudio_engine::gui::GuiLayoutDelta)> = Vec::new();
        let mut viewports: Vec<(usize, egui::Rect)> = Vec::new();
        let mut full_qualities: Vec<(usize, bool)> = Vec::new();
        let mut focused_viewport = None;
        let mut focused_payload = None;
        if let Some(s) = self.play.as_mut() {
            for (idx, win) in s.client_windows.iter_mut().enumerate() {
                full_qualities.push((idx, win.full_quality));
                if win.viewport_rect.is_positive() {
                    viewports.push((idx, win.viewport_rect));
                }
                if !win.pending_gui_layout_delta.is_empty() {
                    layouts.push((idx, std::mem::take(&mut win.pending_gui_layout_delta)));
                }
            }
            if let Some(idx) = focused.filter(|&i| i < s.client_windows.len()) {
                let win = &mut s.client_windows[idx];
                if win.viewport_rect.is_positive() {
                    focused_viewport = Some(win.viewport_rect);
                }
                focused_payload = Some((
                    idx,
                    win.pending_keyboard.take(),
                    win.phys.clone(),
                    std::mem::take(&mut win.pending_input),
                    std::mem::take(&mut win.pending_gui_events),
                    std::mem::take(&mut win.pending_mouse_delta),
                    std::mem::take(&mut win.pending_mouse_moved),
                    std::mem::take(&mut win.pending_mouse_move_processed),
                    std::mem::take(&mut win.pending_uis_mouse),
                    std::mem::take(&mut win.pending_touch_input),
                    std::mem::take(&mut win.pending_wheel),
                    std::mem::take(&mut win.pending_wheel_processed),
                    std::mem::take(&mut win.pending_key_taps),
                    std::mem::take(&mut win.pending_active),
                ));
            }
            for (idx, win) in s.client_windows.iter_mut().enumerate() {
                if focused != Some(idx) {
                    win.pending_keyboard = None;
                    win.pending_input = Default::default();
                    win.pending_gui_events.clear();
                    win.pending_mouse_delta = glam::Vec2::ZERO;
                    win.pending_mouse_moved = false;
                    win.pending_mouse_move_processed = false;
                    win.pending_uis_mouse.clear();
                    win.pending_touch_input.clear();
                    win.pending_wheel.clear();
                    win.pending_wheel_processed = false;
                    win.pending_key_taps.clear();
                    win.pending_active = false;
                }
            }
        }
        if let Some(rect) = focused_viewport {
            self.viewport_rect = rect;
        }
        self.server_front();
        for (idx, hq) in full_qualities {
            self.swap_client(idx);
            if let Some(s) = self.play.as_mut() {
                s.full_quality = hq;
            }
        }
        for (idx, delta) in layouts {
            self.swap_client(idx);
            if let Some(s) = self.play.as_mut() {
                s.game.gui_layout_delta.merge(delta);
            }
        }
        for (idx, rect) in viewports {
            self.swap_client(idx);
            if let Some(s) = self.play.as_mut() {
                if let Some(w) = s.client.as_mut().and_then(|c| c.world.as_mut()) {
                    w.input.view_size = [rect.width(), rect.height()];
                }
            }
        }
        if let Some((
            idx,
            kb,
            phys,
            events,
            gui_events,
            mouse_delta,
            mouse_moved,
            mouse_move_processed,
            uis_mouse,
            touch_input,
            wheel,
            wheel_processed,
            key_taps,
            active,
        )) = focused_payload
        {
            *keyboard = kb.unwrap_or_else(PlayKeyboard::unfocused);
            self.phys = phys;
            self.swap_client(idx);
            let pointer = events.pointer.map(|pointer| self.resolve_play_pointer(pointer));
            let ray_clicks = events
                .ray_clicks
                .into_iter()
                .filter_map(|(pointer, button)| {
                    self.resolve_play_pointer(pointer)
                        .click
                        .map(|(r, at)| (r, at, button))
                })
                .collect::<Vec<_>>();
            if let Some(s) = self.play.as_mut() {
                let p = &mut s.game;
                p.input.pointer = pointer;
                p.input.clicks.extend(events.clicks);
                p.input.clicks.extend(ray_clicks);
                p.input.buttons.extend(events.buttons);
                p.input.chat.extend(events.chat);
                p.input.slots.extend(events.slots);
                p.input.slot_moves.extend(events.slot_moves);
                p.input.drop_tool |= events.drop_tool;
                p.gui_events.extend(gui_events);
                s.mouse_delta += mouse_delta;
                s.mouse_moved |= mouse_moved;
                s.mouse_move_processed |= mouse_move_processed;
                p.uis_mouse.extend(uis_mouse);
                p.touch_input.extend(touch_input);
                s.wheel.extend(wheel);
                s.wheel_processed |= wheel_processed;
                p.key_taps.extend(key_taps);
                if active {
                    p.last_activity = s.time;
                }
            }
        } else {
            keyboard.focused = false;
            keyboard.blocked = true;
        }
        self.swap_client(prev_active);
        self.shown_front();
    }

    /// Single-threaded / WASM multi-window snapshot bridge: keeps every
    /// `ClientWindowState` (`doc`, `cam`, cursor/mouse state, flashes, kicked)
    /// synced from its `ClientSlot` without a worker thread.
    pub(crate) fn sync_direct_client_windows(&mut self) {
        let has_windows = self.play.as_ref().is_some_and(|s| !s.client_windows.is_empty());
        if !self.is_multi_window() || (self.render_state.is_none() && !has_windows) {
            return;
        }
        let Some((client_count, prev_active, client_ids, client_names)) = self.play.as_ref().map(|s| {
            (
                s.client_count,
                s.active_client,
                s.client_ids.clone(),
                s.client_names.clone(),
            )
        }) else {
            return;
        };
        self.server_front();
        let server_doc_id = self.doc.id;
        let fallback_cam = self.cam.clone();
        // Reconcile `client_windows` by stable `client_id`.
        if let Some(s) = self.play.as_mut() {
            let mut existing: HashMap<u64, ClientWindowState> = s
                .client_windows
                .drain(..)
                .map(|w| (w.client_id, w))
                .collect();
            for idx in 0..client_count {
                let cid = client_ids.get(idx).copied().unwrap_or((idx + 1) as u64);
                let name = client_names
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| format!("Player{}", idx + 1));
                let mut win = existing
                    .remove(&cid)
                    .unwrap_or_else(|| {
                        let mut w = ClientWindowState::new(cid, name.clone());
                        w.full_quality = s.default_full_quality;
                        w
                    });
                win.name = name;
                s.client_windows.push(win);
            }
        }
        for idx in 0..client_count {
            self.swap_client(idx);
            if let Some(s) = self.play.as_mut() {
                let has_character = s.character.as_ref().is_some_and(|c| !c.dead);
                let mb = s.mouse_behavior;
                let mi = s.mouse_icon;
                let ci = s.cursor_image.clone();
                let cl = s.game.clickable;
                let kk = s.game.kicked.clone();
                let csa = s.game.core_scripts_active;
                let (chat_on, topbar_inset) = s
                    .client
                    .as_ref()
                    .and_then(|c| c.world.as_ref())
                    .map_or((true, None), |w| (!w.core_gui_off.contains("Chat"), w.topbar_inset));
                let fl = s.game.flashes.clone();
                let map_ref = &s.map.s2c;
                let lookup = |r: Ref| map_ref.get(&r).copied();
                if let (Some(cd), Some(win)) = (s.other_doc.as_mut(), s.client_windows.get_mut(idx)) {
                    let cam = Game::camera_from_doc(cd).unwrap_or_else(|| fallback_cam.clone());
                    let snap = win.direct_source.capture_with_server(
                        cd,
                        &cam,
                        Some((server_doc_id, &lookup as &dyn Fn(Ref) -> Option<Ref>)),
                    );
                    let src_doc_id = snap.source_document_id();
                    let styled = rustudio_engine::gui::capture_styled_snapshot(src_doc_id);
                    if let Ok(Some((old_win_doc, _))) = snap.apply(&mut win.receiver, &mut win.doc, &mut win.cam) {
                        if old_win_doc.id != win.doc.id {
                            rustudio_engine::gui::clear_styled_doc(old_win_doc.id);
                            rustudio_engine::runtime::domains::world::misc::clear_wireframe_doc(old_win_doc.id);
                        }
                        egui_wgpu::prewarm::drop_later(old_win_doc);
                    }
                    let _ = win.doc.marks_for(rustudio_core::doc::Reader::RenderSnapshot);
                    rustudio_engine::gui::apply_styled_snapshot(win.doc.id, styled);
                    rustudio_engine::runtime::domains::world::misc::set_wireframe_doc_alias(win.doc.id, src_doc_id);

                    win.mouse_behavior = mb;
                    win.mouse_icon = mi;
                    win.cursor_image = ci;
                    win.clickable = cl;
                    win.kicked = kk;
                    win.core_scripts_active = csa;
                    win.chat_on = chat_on;
                    win.topbar_inset = topbar_inset;
                    win.flashes = fl;
                    win.has_character = has_character;
                }
            }
        }
        self.swap_client(prev_active);
        self.shown_front();
    }

    /// One Play step while the compositor sends the window no redraws (another
    /// workspace, minimized): nothing is drawn, and the game sees no keys, as
    /// when Studio's window loses focus.
    pub fn play_tick_hidden(&mut self, dt: f32, host: &mut dyn GameHost, no_ui: bool) {
        let keyboard = PlayKeyboard {
            focused: false,
            blocked: true,
            textbox: false,
            modifiers: egui::Modifiers::default(),
            shift_tapped: false,
            perf_stats_toggle: false,
            no_ui,
            shift: false,
        };
        if self.play_thread.is_some() {
            self.threaded_step(keyboard, dt, host);
        } else {
            self.step_play(dt, host, &keyboard, false);
            self.update_close_state();
        }
    }

    /// Whether the gameplay worker should look in on its world's physics
    /// while it waits for the next step (`play_worker_idle`).
    pub(crate) fn play_worker_idle_due(&self) -> bool {
        self.fixed_dt.is_none()
            && self.play.as_ref().is_some_and(|s| {
                s.server_phase.is_none() && s.pending_frame.as_ref().is_some_and(|p| p.job.is_some())
            })
    }

    /// Returns true when every active client slot in this server session is a
    /// `network_proxy()` (parallel local clients or networked guests) and
    /// Server Authority fixed-step rollback is inactive.
    fn all_proxy_clients_realtime(&mut self) -> bool {
        let Some((client_count, active, sa)) = self
            .play
            .as_ref()
            .map(|s| (s.client_count, s.active_client, s.authority.server))
        else {
            return false;
        };
        if client_count == 0 || sa {
            return false;
        }
        let mut all_proxy = true;
        for idx in 0..client_count {
            self.swap_client(idx);
            if !self.play.as_ref().is_some_and(PlaySession::network_proxy) {
                all_proxy = false;
                break;
            }
        }
        self.swap_client(active);
        all_proxy
    }

    /// Replicates completed server-phase deltas and queued arrivals into each
    /// proxy client replica immediately after physics completes, so local peers
    /// receive the current tick's poses without waiting for the next server tick.
    fn flush_proxy_replication(&mut self) {
        let Some((client_count, server, viewed)) = self
            .play
            .as_ref()
            .map(|s| (s.client_count, s.server.is_some(), s.viewed_client))
        else {
            return;
        };
        if !server || client_count == 0 {
            return;
        }
        self.replicate_with(true, false);
        self.deliver_to_clients();
        let arrivals = self
            .play
            .as_mut()
            .map(|s| std::mem::take(&mut s.arrivals))
            .unwrap_or_default();
        for a in arrivals {
            self.swap_client(a.idx);
            let Some(s2c) = self.play.as_ref().map(|s| {
                let refs = a
                    .hums
                    .iter()
                    .flat_map(|e| [e.humanoid_server, e.seat_server])
                    .flatten()
                    .chain(
                        a.npcs
                            .iter()
                            .flat_map(|e| match *e {
                                npc::NpcEvent::State(h, _, _, seat) => [Some(h), seat],
                                npc::NpcEvent::Prop(h, _)
                                | npc::NpcEvent::Running(h, _)
                                | npc::NpcEvent::Move(h, _, _) => [Some(h), None],
                            })
                            .flatten(),
                    )
                    .chain(a.walks.iter().map(|w| w.0))
                    .chain(a.unequips.iter().copied());
                refs.filter_map(|r| Some((r, *s.map.s2c.get(&r)?)))
                    .collect::<rustudio_core::RefMap>()
            }) else {
                continue;
            };
            self.with_side(Side::Client, |rt, _, _| {
                ServerPhase::fire_humanoid_list(a.hums.iter(), rt, Some(&s2c), true);
                ServerPhase::fire_npcs_list(&a.npcs, rt, Some(&s2c));
                for &(h, reached) in &a.walks {
                    if let Some(&ch) = s2c.get(&h) {
                        rt.fire(ch, "MoveToFinished", vec![Value::Boolean(reached)]);
                    }
                }
                for t in &a.unequips {
                    if let Some(&ct) = s2c.get(t) {
                        if !rt.take_unequipped_fired(ct) {
                            rt.fire(ct, "Unequipped", Vec::new());
                        }
                    }
                }
            });
        }
        self.swap_client(viewed);
    }

    /// The gameplay worker between steps: once the world's batch has
    /// finished, the tick's server half runs now instead of after the next
    /// display boundary. It needs nothing from that boundary (the keys reach
    /// the client half, which still runs there), and it shortens the next
    /// step's path to its physics batch by the server's scripts and
    /// replication (a test place on a low-end laptop: ~3.3 of ~11 ms). An unfinished
    /// batch is left to the step, which can still hurry it.
    pub(crate) fn play_worker_idle(&mut self) {
        self.play_worker_idle_inner(None);
    }

    /// Like [`Self::play_worker_idle`], and when all clients are proxy peers
    /// (parallel local Play), immediately finishes the proxy client mirror and
    /// replicates server deltas so `PlayWorker` can call `publish_local_peers`
    /// right after physics finishes instead of waiting one full server tick.
    /// Returns `true` when fresh proxy deltas are ready to publish now.
    pub(crate) fn play_worker_idle_for_peers(&mut self, host: &mut dyn GameHost) -> bool {
        self.play_worker_idle_inner(Some(host))
    }

    fn play_worker_idle_inner(&mut self, peer_host: Option<&mut dyn GameHost>) -> bool {
        if !self.play_worker_idle_due() {
            return false;
        }
        let Some(s) = self.play.as_mut() else { return false };
        let Some(pending) = s.pending_frame.as_mut() else { return false };
        let Some((physics, ready)) = pending.job.as_ref().and_then(|job| job.try_join()) else {
            return false;
        };
        pending.job = None;
        s.physics.0 = Some(physics);
        pending.ready = Some(ready);
        let Some(pending) = s.pending_frame.take() else { return false };
        let _early = rustudio_core::bench::scope("gameplay_early_server");
        self.server_front();
        // (Before the batch's poses land: a script's move of the player's
        // character while it ran, `hum_script_moves`.)
        self.hum_script_moves();
        let result = self.play.as_mut().expect("playing").physics.finish_frame(
            &mut self.doc, pending.ready.expect("joined physics frame"),
        );
        self.trace_step_motion();
        let phase = self.finish_server_phase(pending.input, result);
        let ready_to_publish = if let Some(host) = peer_host {
            if self.all_proxy_clients_realtime() {
                let mut unfocused = self.capture_play_keys(&PlayKeyboard::unfocused());
                self.finish_client_phase(host, phase, &mut unfocused);
                self.flush_proxy_replication();
                true
            } else {
                if let Some(s) = self.play.as_mut() {
                    s.server_phase = Some((phase, pending.deferred_dt));
                }
                false
            }
        } else {
            if let Some(s) = self.play.as_mut() {
                s.server_phase = Some((phase, pending.deferred_dt));
            }
            false
        };
        self.shown_front();
        ready_to_publish
    }

    /// RUSTUDIO_MOTION_TRACE: the world steps a published batch ran and
    /// where the player's character root ended up (motion_trace.rs `S`).
    fn trace_step_motion(&self) {
        if !rustudio_core::motion_trace::on() {
            return;
        }
        static LAST_STEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(s) = self.play.as_ref() else { return };
        let ticks = s.physics.steps.saturating_sub(LAST_STEPS.swap(s.physics.steps, std::sync::atomic::Ordering::Relaxed));
        if let Some(p) = s.character.as_ref().and_then(|c| rustudio_core::motion_trace::root_of(&self.doc, c.model)) {
            rustudio_core::motion_trace::record('S', format_args!("{:.6} {ticks} {:.4} {:.4} {:.4}", s.time, p.x, p.y, p.z));
        }
    }

    /// Intercepts server-authored `AssemblyLinearVelocity`, `ApplyImpulse`,
    /// `AssemblyAngularVelocity`, and `ApplyAngularImpulse` writes targeting any
    /// ClientOwned character and queues them into `PeerCharOwner::pending_impulses`
    /// so the owning client applies knockback / launch-pad velocity without a
    /// positional snapback.
    fn forward_server_char_impulses(&mut self) {
        use rustudio_engine::runtime::{PeerCharImpulse, PeerCharMode};
        let Some(s) = self.play.as_mut() else { return };
        if s.authority.server || s.client_count == 0 {
            return;
        }
        // Collect (slot_idx, model_ref) for all ClientOwned networked characters.
        let mut owned_chars: Vec<(usize, Ref)> = Vec::new();
        let active = s.active_client;
        if let Some(peer) = s.client.as_ref().and_then(|c| c.world.as_ref()).and_then(|w| w.play_peer.as_deref()) {
            if peer.char_owner.mode == PeerCharMode::ClientOwned {
                if let Some(m) = peer.char_owner.character {
                    owned_chars.push((active, m));
                }
            }
        }
        for (idx, slot) in s.client_slots.iter().enumerate() {
            if let Some(slot) = slot.as_ref() {
                if let Some(peer) = slot.side.as_ref().and_then(|c| c.world.as_ref()).and_then(|w| w.play_peer.as_deref()) {
                    if peer.char_owner.mode == PeerCharMode::ClientOwned {
                        if let Some(m) = peer.char_owner.character {
                            owned_chars.push((idx, m));
                        }
                    }
                }
            }
        }
        if owned_chars.is_empty() {
            return;
        }
        let doc = &self.doc;
        let find_owner_slot = |part: Ref| -> Option<(usize, Ref)> {
            owned_chars
                .iter()
                .copied()
                .find(|&(_, m)| part == m || doc.is_ancestor(m, part))
        };
        let mut queued: Vec<(usize, PeerCharImpulse)> = Vec::new();
        if let Some(w) = s.server.as_mut().and_then(|sv| sv.world.as_mut()) {
            for (slot_idx, model, is_additive, vec) in w.take_owned_velocity_impulses(&find_owner_slot) {
                if vec.is_finite() {
                    let imp = if is_additive {
                        PeerCharImpulse::AddLinear { model, delta: vec }
                    } else {
                        PeerCharImpulse::SetLinear { model, vel: vec }
                    };
                    queued.push((slot_idx, imp));
                }
            }
        }
        let server_doc_id = self.doc.id;
        let spin_sets = rustudio_physics::physics::live::take_spin_sets_of(server_doc_id, |r| {
            find_owner_slot(r).is_some()
        });
        for (r, w_vec) in spin_sets {
            if let Some((slot_idx, model)) = find_owner_slot(r) {
                if w_vec.is_finite() {
                    queued.push((slot_idx, PeerCharImpulse::SetAngular { model, vel: w_vec }));
                }
            }
        }
        let spin_adds = rustudio_physics::physics::live::take_spins_of(server_doc_id, |r| {
            find_owner_slot(r).is_some()
        });
        for (r, dw) in spin_adds {
            if let Some((slot_idx, model)) = find_owner_slot(r) {
                if dw.is_finite() {
                    queued.push((slot_idx, PeerCharImpulse::AddAngular { model, delta: dw }));
                }
            }
        }
        for (slot_idx, imp) in queued {
            let peer = if slot_idx == active {
                s.client
                    .as_mut()
                    .and_then(|c| c.world.as_mut())
                    .and_then(|w| w.play_peer.as_deref_mut())
            } else {
                s.client_slots
                    .get_mut(slot_idx)
                    .and_then(|sl| sl.as_mut())
                    .and_then(|sl| sl.side.as_mut())
                    .and_then(|c| c.world.as_mut())
                    .and_then(|w| w.play_peer.as_deref_mut())
            };
            if let Some(peer) = peer {
                if peer.char_owner.pending_impulses.len() < 32 {
                    peer.char_owner.pending_impulses.push(imp);
                }
            }
        }
    }

    pub(crate) fn step_play(&mut self, dt: f32, host: &mut dyn GameHost, keyboard: &PlayKeyboard, render_in_parallel: bool) -> bool {
        self.step_play_with_pre_physics(dt, host, keyboard, render_in_parallel, |_, _| {})
    }

    pub(crate) fn step_play_with_pre_physics(
        &mut self,
        dt: f32,
        host: &mut dyn GameHost,
        keyboard: &PlayKeyboard,
        render_in_parallel: bool,
        before_async_physics: impl FnOnce(&mut Self, &mut dyn GameHost),
    ) -> bool {
        let mut dt = dt;
        let mut display_keys = None;
        // The deferred join, between frames, with the shown side in front.
        self.step_join(host);
        if let Some((phase, deferred)) = self.play.as_mut().and_then(|s| s.server_phase.take()) {
            // (Its server half ran early: play_worker_idle.)
            dt += deferred;
            self.server_front();
            let keys = display_keys.insert(self.capture_play_keys(keyboard));
            self.finish_client_phase(host, phase, keys);
        }
        if let Some(s) = self.play.as_mut() {
            if let Some(pending) = s.pending_frame.as_mut() {
                if let Some(job) = pending.job.as_ref() {
                    let mut result = job.try_join();
                    // (Not under fixed simulation: a simulation frame's ticks are
                    // its own, none owed to later.)
                    if result.is_none() && s.fixed.is_none() && rustudio_physics::physics::hurry_enabled() && job.should_hurry() {
                        // The world's batch is still running: it yields to this
                        // frame (the Humanoids finish their ticks against the
                        // environment held still; the environment's ticks are owed
                        // and caught up between frames, physics.rs `PhysicsJob::hurry`).
                        // Studio's client steps the local character apart from the
                        // server's world, whose physics never holds up its frame.
                        // (Not when hurrying would gain little: `should_hurry`.)
                        job.hurry();
                        let _wait = rustudio_core::bench::scope("physics_pose_wait");
                        let _tail = rustudio_core::bench::scope("physics_hurry_tail");
                        result = Some(pending.job.take().expect("pending physics job").join());
                    }
                    let result = result.or_else(|| {
                        // During movement, continue as soon as physics is
                        // ready. Threaded Play keeps drawing its last snapshot
                        // while this waits, except at the first input edge.
                        let moving = pending.input.humanoids.iter().any(|(_, h)| h.active_input);
                        // On the gameplay worker every step completes: waiting
                        // here blocks only the worker (the viewport keeps
                        // drawing the last publication), while skipping cost a
                        // whole display boundary for a batch that was usually
                        // a few ms from done (a test place on a low-end laptop: 215 of 1,893
                        // displays carried no new state). The direct path
                        // still skips while idle so it never stalls a frame.
                        let must_publish = moving || render_in_parallel || self.fixed_dt.is_some();
                        must_publish.then(|| {
                            let _wait = rustudio_core::bench::scope("physics_pose_wait");
                            pending.job.take().expect("pending physics job").join()
                        })
                    });
                    let Some((physics, ready)) = result else {
                        // An unfinished step can miss presentation without
                        // blocking it. Limit the elapsed time the next step
                        // inherits to the same simulation hitch budget.
                        let elapsed = pending.deferred_dt + dt;
                        pending.deferred_dt = elapsed.min(rustudio_core::mech::MAX_FRAME_DT);
                        if elapsed > pending.deferred_dt {
                            rustudio_core::bench::add("physics_elapsed_clipped", f64::from(elapsed - pending.deferred_dt) * 1000.0, 1);
                        }
                        rustudio_core::bench::add("physics_wait_frames", 0.0, 1);
                        return false;
                    };
                    pending.job = None;
                    s.physics.0 = Some(physics);
                    pending.ready = Some(ready);
                }
            }
        }
        if let Some(pending) = self.play.as_mut().and_then(|s| s.pending_frame.take()) {
            dt += pending.deferred_dt;
            self.server_front();
            // (Before the batch's poses land: a script's move of the player's
            // character while it ran, `hum_script_moves`.)
            self.hum_script_moves();
            let result = self.play.as_mut().unwrap().physics.finish_frame(
                &mut self.doc, pending.ready.expect("joined physics frame"),
            );
            // Keyboard edges belong to the upcoming RenderStepped, which
            // feeds the local controller for the batch we prepare below.
            let keys = display_keys.insert(self.capture_play_keys(keyboard));
            self.finish_play_tick(host, pending.input, result, keys);
        }
        let Some(mode) = self.play.as_ref().map(|p| p.mode) else {
            return true;
        };
        // An avatar that arrived or refreshed after Play started is stored on
        // both worlds now (tracked by `avatar_revision`, so refreshed avatars
        // always overwrite older cached copies). Once `server_front()` swaps
        // the server DataModel into `self.doc` below, respawn the character if
        // updated within the first ~3s before player movement (or when the
        // initial avatar arrives asynchronously on wasm32).
        let mut avatar_updated = false;
        let mut avatar_was_none = false;
        let acct_rev = self.account.avatar_revision();
        if let (Some(look), Some(s)) = (self.account.avatar(), self.play.as_mut()) {
            if !s.player_moved {
                let moved_now = !s.keys_prev.is_empty()
                    || s.character.as_ref().is_some_and(|c| {
                        c.last_speed > 0.5
                            || c.jump_request
                            || (c.velocity.x * c.velocity.x + c.velocity.z * c.velocity.z) > 0.25
                    });
                if moved_now {
                    s.player_moved = true;
                }
            }
            if !s.multi_client && s.avatar_revision != acct_rev {
                for w in [
                    s.server.as_mut().and_then(|server| server.world.as_mut()),
                    s.client.as_mut().and_then(|c| c.world.as_mut()),
                ]
                .into_iter()
                .flatten()
                {
                    if w.avatar.is_none() {
                        avatar_was_none = true;
                    }
                    w.avatar = Some(look.clone());
                }
                s.avatar_revision = acct_rev;
                avatar_updated = true;
            }
        }
        // Roblox steps the game by at most 1/15 s a frame: slower frames slow
        // time(), physics and animations, while waits keep wall time (World::realtime).
        let realtime = self.fixed_dt.is_none();
        let elapsed = dt.clamp(0.0, rustudio_core::mech::MAX_FRAME_DT);
        if realtime && dt > elapsed {
            rustudio_core::bench::add("physics_elapsed_clipped", f64::from(dt - elapsed) * 1000.0, 1);
        }
        let dt = elapsed;
        // Fixed simulation: the whole 1/60 s frames this frame's time covers
        // (after the clamp and the time a late step carried).
        let fixed = self.play.as_mut().and_then(|s| {
            let f = s.fixed.as_mut()?;
            let first = f.frame();
            Some((f.advance(f64::from(dt)), first))
        });
        // The in-game menu's Leave stops the session; Reset Character kills
        // the character on the server (Humanoid.Health = 0, as Roblox does).
        if self.play.as_ref().is_some_and(|s| s.any_shutdown_requested()) && self.leave_step(host) {
            return true;
        }
        // StudioTestService:EndTest ends the session; the Studio services
        // read the editor's settings (runtime/domains/testing*.rs).
        {
            use rustudio_engine::runtime::domains::testing as t;
            let ended = self.play.as_ref()
                .and_then(|p| p.server.as_ref())
                .and_then(|s| t::take_end_request(&s.runtime.lua));
            if let Some(value) = ended {
                self.stop_play(host);
                host.end_test(value, &self.log);
                return true;
            }
            t::set_editor_state(t::EditorState {
                snap_move: self.snap_move,
                move_inc: self.move_inc,
                snap_rotate: self.snap_rotate,
                rotate_inc: self.rotate_inc,
                local_space: self.local_space,
                ..Default::default()
            });
        }
        if rustudio_core::profiler::active() {
            use rustudio_core::profiler::{counter_unit, frame, Cat, FrameKind, Unit};
            frame(FrameKind::Heartbeat);
            if let Some(s) = self.play.as_ref() {
                let server = s.server.as_ref().map_or(0, |x| x.runtime.lua.used_memory());
                counter_unit("Luau heap (server)", Cat::Script, Unit::Bytes, server as f64);
                let is_proxy_peer = s
                    .client
                    .as_ref()
                    .and_then(|x| x.world.as_ref())
                    .is_some_and(|w| w.play_peer.is_some());
                if !is_proxy_peer {
                    let client = s.client.as_ref().map_or(0, |x| x.runtime.lua.used_memory());
                    counter_unit("Luau heap (client)", Cat::Script, Unit::Bytes, client as f64);
                }
            }
        }
        self.server_front();
        // Respawn into the newly arrived or refreshed avatar only after
        // `server_front()`, because `respawn()` / `spawn_character()` operate
        // on the server DataModel (`self.doc`) and replicate to `other_doc`
        // (client). On native/mobile, auto-respawn if updated within the first
        // ~3s before the player starts moving; on wasm32, also respawn when
        // the initial async avatar arrives.
        let should_respawn = avatar_updated
            && self.character_auto_loads()
            && self.play.as_ref().is_some_and(|s| {
                s.character.is_some()
                    && ((cfg!(target_arch = "wasm32") && avatar_was_none)
                        || (!s.player_moved && s.time <= 3.0))
            });
        if should_respawn {
            self.respawn();
        }
        let client_count = self.play.as_ref().map_or(0, |s| s.client_count);
        for idx in 0..client_count {
            self.swap_client(idx);
            if let Some(h) = self.play.as_mut().and_then(|s| {
                std::mem::take(&mut s.game.reset_request)
                    .then(|| s.character.as_ref().map(|c| c.humanoid))
                    .flatten()
            }) {
                self.with_side(Side::Server, |rt, _, _| {
                    rt.set(h, "Health", Value::Number(0.0));
                });
            }
            // The menu's Settings: UserGameSettings changes on the client.
            let menu_lua = self
                .play
                .as_mut()
                .map(|s| std::mem::take(&mut s.game.menu.lua))
                .unwrap_or_default();
            for code in menu_lua {
                if let Some(e) = self.run_luau_as_active_client(&code, rustudio_engine::runtime::security::CORE) {
                    self.warn(format!("Settings: {e}"));
                }
            }
        }
        if let Some(v) = self.play.as_ref().map(|s| s.viewed_client) {
            self.swap_client(v);
        }
        self.sync_script_characters();

        // 1. Server script changes from last frame reach physics.
        let sc = rustudio_core::bench::scope("p1_physics_sync");
        self.forward_server_char_impulses();
        {
            let cam_pos = self.cam.pos;
            let s = self.play.as_mut().expect("playing");
            let w = s.server.as_mut().and_then(|server| server.world.as_mut()).expect("server world");
            let vel = std::mem::take(&mut w.velocity_requests);
            w.velocity_write_bases.clear();
            s.physics.set_terrain_focus(Some(cam_pos));
            s.physics.sync(&mut self.doc);
            if s.client_count <= 1 {
                let rev = s.map.streaming_collider_revision();
                if s.physics.streaming_visibility_revision() != rev {
                    if s.physics.streaming_visibility_revision().is_none() || rev.is_none() {
                        s.map.clear_unstreamed_deltas();
                        s.physics.set_streaming_visibility(rev, s.map.unstreamed_parts().into_iter());
                    } else if let Some((rev, reset, deltas)) = s.map.take_streaming_visibility_updates() {
                        if reset {
                            s.physics.set_streaming_visibility(Some(rev), s.map.unstreamed_parts().into_iter());
                        } else {
                            s.physics.apply_streaming_visibility_deltas(rev, deltas);
                        }
                    }
                }
            } else {
                s.physics.set_streaming_visibility(None, std::iter::empty());
            }
            s.refresh_network_owners(&self.doc);
            s.follow_clients(&self.doc);
            for (r, v) in vel {
                s.physics.set_velocity(r, v);
            }
            // The client's own loose parts near the character, in this world as
            // stand-ins the character stands on and pushes (studio path,
            // physics_client_link.rs). Disabled under Server Authority and multi-client.
            if studio_path() && mode == RunMode::Play && !s.authority.server && s.client_count <= 1 {
                let _l = rustudio_core::bench::scope("p1b_client_link");
                let remote_char = s
                    .character
                    .as_ref()
                    .is_some_and(|c| s.physics.is_humanoid_remote_owned(c.model));
                if s.character_server_owned(&self.doc) || remote_char {
                    s.physics.clear_remote_client_link(&self.doc);
                } else if let Some(peer) = s
                    .client
                    .as_mut()
                    .and_then(|c| c.world.as_mut())
                    .and_then(|w| w.play_peer.as_deref_mut())
                {
                    if peer.client_link_dirty {
                        peer.client_link_dirty = false;
                        if let Some(sync) = peer.client_link.as_ref() {
                            s.physics.apply_remote_client_link(&self.doc, &s.map.c2s, sync);
                        } else {
                            s.physics.clear_remote_client_link(&self.doc);
                        }
                    }
                }
                let model = s.character.as_ref().map(|c| c.model);
                s.physics.link_client_bodies(&mut s.client_sim, &s.map.c2s, model);
            } else if s.authority.server || s.client_count > 1 {
                s.physics.clear_remote_client_link(&self.doc);
            }
            s.time += dt as f64;
        }

        drop(sc);
        self.receive_point(dt);
        // Clicks, chat, tool keys and mouse buttons from the viewport (for viewed client).
        self.game_inputs();
        if let Some((k, first)) = fixed {
            self.step_fixed_frames(host, keyboard, &mut display_keys, mode, dt, realtime, k, first);
            return true;
        }
        // Studio's frame order (checks/humanoid-physics SPEC §0.1): the
        // RunService events before the world steps fire before it, the
        // Humanoid steps between PreAnimation and the Animator.
        {
            let _s = rustudio_core::bench::scope("p2a_lua_pre");
            // (CameraRelative's turn: on the studio path after the client's
            // RenderStepped, at the end of the last frame, `hum_face_camera`.)
            if mode == RunMode::Play && !studio_path() {
                for idx in 0..client_count {
                    self.swap_client(idx);
                    self.hum_face_camera();
                }
            }
            self.lua_pre_physics(mode, dt, 0);
        }
        // 2. Characters (one per alive client, all simulated in the shared world).
        self.sync_script_characters();
        let sc = rustudio_core::bench::scope("p2_character");
        let mut hum_outs: Vec<(usize, hum_glue::HumFrameOut)> = Vec::new();
        if mode == RunMode::Play {
            let _s = rustudio_core::bench::scope("p2_player_humanoid");
            if let Some(s) = self.play.as_mut() {
                s.physics.clear_client_movers();
            }
            for idx in 0..client_count {
                self.swap_client(idx);
                // Replicate client MoveDirection / Jump / Sit changes made in
                // PreAnimation before stepping a server-owned character.
                if !self.server_authority() {
                    self.apply_peer_vehicle_input();
                    self.replicate_owner_props(true);
                    self.sync_client_animator_tracks(true);
                    if studio_path()
                        && self.play.as_ref().is_some_and(|s| {
                            s.client
                                .as_ref()
                                .and_then(|c| c.world.as_ref())
                                .and_then(|w| w.play_peer.as_deref())
                                .is_some_and(|p| p.camera_yaw.is_some())
                        })
                    {
                        self.hum_face_camera();
                    }
                }
                if self.play_has_character()
                    && !self.play.as_ref().is_some_and(|s| s.map.gameplay_paused())
                {
                    hum_outs.push((idx, self.hum_pre(dt)));
                } else {
                    self.hold_dead_health();
                }
            }
        }
        {
            let _s = rustudio_core::bench::scope("p2_npc_pre");
            self.npc_pre(dt);
            // Flush NPC state/jump events on the server in the PreAnimation
            // window (before Stepped / PreSimulation) so server Humanoids match
            // Roblox's frame phase.
            let (pre_events, npc_states) = match self.play.as_mut() {
                Some(s) => {
                    let evs = std::mem::take(&mut s.npcs.events);
                    let st: Vec<(Ref, &'static str)> = s.npcs.states().collect();
                    s.npcs.client_events.extend(evs.iter().filter_map(|e| match e {
                        npc::NpcEvent::Prop(..) => None,
                        npc::NpcEvent::State(h, o, n, seat) => Some(npc::NpcEvent::State(*h, *o, *n, *seat)),
                        npc::NpcEvent::Running(h, sp) => Some(npc::NpcEvent::Running(*h, *sp)),
                        npc::NpcEvent::Move(h, ev, sp) => Some(npc::NpcEvent::Move(*h, *ev, *sp)),
                    }));
                    (evs, st)
                }
                None => (Vec::new(), Vec::new()),
            };
            if !pre_events.is_empty() || !npc_states.is_empty() {
                self.with_side(Side::Server, |rt, _, _| {
                    if let Some(mut w) = rt.world_mut() {
                        for (h, st) in &npc_states {
                            w.humanoid_states.insert(*h, *st);
                        }
                    }
                    if !pre_events.is_empty() {
                        ServerPhase::fire_npc_list(&pre_events, rt, None);
                        rt.dispatch();
                    }
                });
            }
        }
        {
            let _s = rustudio_core::bench::scope("p2b_lua_pre");
            self.lua_pre_physics(mode, dt, 1);
        }
        // The clients' writes to their characters in Stepped / PreSimulation (a mover's
        // value, AssemblyLinearVelocity) are this frame's (probe T26_presim_*).
        if !hum_outs.is_empty() {
            let _s = rustudio_core::bench::scope("p2_client_writes");
            if let Some(s) = self.play.as_mut() {
                s.physics.clear_client_movers();
            }
            for &(idx, _) in &hum_outs {
                self.swap_client(idx);
                if let Some(model) = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model) {
                    self.hum_client_writes(model);
                }
            }
        }
        // Changes from Stepped / PreSimulation reach this frame's solve.
        {
            let _s = rustudio_core::bench::scope("p2_stepped_sync");
            self.forward_server_char_impulses();
            if let Some(s) = self.play.as_mut() {
                let vel = s
                    .server
                    .as_mut()
                    .and_then(|server| server.world.as_mut())
                    .map(|w| {
                        w.velocity_write_bases.clear();
                        std::mem::take(&mut w.velocity_requests)
                    })
                    .unwrap_or_default();
                s.physics.sync(&mut self.doc);
                s.follow_clients(&self.doc);
                for (r, v) in vel {
                    s.physics.set_velocity(r, v);
                }
            }
            // If `sync` rebuilt a vehicle assembly (e.g. on the frame SeatWeld was
            // created, or a car became this client's), re-attach any seated or
            // welded-on character's FixedJoint to the live body (`character_hold`).
            for idx in 0..client_count {
                self.swap_client(idx);
                let model = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model);
                if let Some((model, hold)) = model.zip(self.character_hold()) {
                    if let Some(s) = self.play.as_mut() {
                        s.physics.seat_humanoid(model, Some(hold));
                    }
                }
            }
            self.resync_npc_seats();
        }
        if !hum_outs.is_empty() {
            for &(idx, _) in &hum_outs {
                self.swap_client(idx);
                self.hum_roots_seen();
            }
            let _pose = rustudio_core::bench::scope("p2_humanoid_pose");
            for &(idx, _) in &hum_outs {
                self.swap_client(idx);
                self.hum_pose();
            }
        }
        {
            let _pose = rustudio_core::bench::scope("p2_npc_pose");
            self.npc_pose();
            self.server_pose_rigs();
        }
        // The Animator stepped after PreAnimation (p2b) and wrote the next
        // frame's Transforms; the frame is published before the world steps
        // (which solves the joints again, p6a). The client's joints place the
        // limbs from them now, so a published limb is where its joint puts
        // it: other players' limbs were drawn where the last solve (p6d) put
        // them under the Animator's newer Transforms, a mean 0.04 studs and
        // up to 1.6 for running characters [measured: limb vs joint in the
        // published frame, 60 s with ~30 other players' characters].
        // Each client in multi-client Play solves its own.
        {
            let _cj = rustudio_core::bench::scope("p2c_client_joints");
            let active = self.play.as_ref().map_or(0, |s| s.active_client);
            for idx in 0..client_count {
                self.swap_client(idx);
                if self.play.as_ref().is_some_and(|s| s.network_proxy()) {
                    continue;
                }
                if let Some(s) = self.play.as_mut() {
                    let articulated_rigs = s
                        .client
                        .as_ref()
                        .and_then(|c| c.world.as_ref())
                        .zip(s.other_doc.as_ref())
                        .map(|(w, cd)| hum_glue::collect_articulated_rigs(cd, &w.humanoid_states))
                        .unwrap_or_default();
                    s.client_joints.set_articulated_rigs(articulated_rigs);
                    if let Some(cd) = s.other_doc.as_mut() {
                        s.client_joints.solve(cd, &s.map.c2s);
                    }
                }
                self.pose_client_rejoined();
            }
            self.swap_client(active);
        }

        drop(sc);
        // Publish in-process local peers while `s.physics.0` is still present
        // (and `other_doc` reflects the just-replicated frame) so starting the
        // next async physics job does not force `publish_local_peers` to join
        // it synchronously right after launch.
        if realtime {
            // `before_async_physics` (e.g. `publish_local_peers`) expects the
            // shown DataModel in front and leaves it there (even when there are
            // no peers); pair with `server_front()` below so a no-op callback
            // never double-swaps `self.doc` and `other_doc` when
            // `showing == Side::Client`.
            self.shown_front();
            before_async_physics(self, host);
            if self.play.is_none() {
                return true;
            }
            self.server_front();
        }
        // Keep the rendered document on the UI thread while the solver works
        // on its owned world. Commit and replicate at the next frame boundary.
        let sc = rustudio_core::bench::scope("p3_physics_step");
        self.sync_touch_interest();
        let input = PlayFrameInput {
            mode, dt, realtime, humanoids: hum_outs, local_input_edge: self.play_input_pose_due,
            sim_frames: None, earlier: StepResult::default(),
        };
        let s = self.play.as_mut().expect("playing");
        let mut physics = s.physics.0.take().expect("physics is ready");
        s.last_sim_steps = Some(physics.steps);
        physics.set_realtime(realtime);
        let queued = if realtime {
            let skip = physics.skip.clone();
            physics.start_frame(&mut self.doc, dt).map(|job| (job, skip))
        } else {
            Err(physics)
        };
        match queued {
            Ok((job, skip)) => {
                s.pending_frame = Some(PendingPlayFrame {
                    input, job: Some(job), ready: None, deferred_dt: 0.0, skip,
                });
                self.shown_front();
            }
            Err(mut physics) => {
                let result = physics.step(&mut self.doc, dt);
                s.physics.0 = Some(physics);
                drop(sc);
                let keys = display_keys.get_or_insert_with(|| self.capture_play_keys(keyboard));
                self.finish_play_tick(host, input, result, keys);
            }
        }
        true
    }

    fn finish_play_tick(&mut self, host: &mut dyn GameHost, input: PlayFrameInput, result: StepResult, display_keys: &mut PlayKeys) {
        let phase = self.finish_server_phase(input, result);
        self.finish_client_phase(host, phase, display_keys);
    }

    /// The server half of a finished tick (the world's step published,
    /// touches, server scripts, replication). Its client half follows at
    /// the display boundary with that boundary's keys (`finish_client_phase`);
    /// a gameplay worker whose physics finished early runs this half in
    /// the idle time before the boundary (`play_worker_idle`).
    fn finish_server_phase(&mut self, input: PlayFrameInput, result: StepResult) -> ServerPhase {
        let PlayFrameInput { mode, dt, realtime, humanoids: hum_outs, sim_frames, earlier, .. } = input;
        let mut result = result;
        if !earlier.moved.is_empty() || !earlier.touches.is_empty() || !earlier.fallen.is_empty() {
            // The frame's earlier simulation frames (play_fixed_sim.rs) first.
            let StepResult { mut moved, mut touches, mut fallen } = earlier;
            moved.append(&mut result.moved);
            touches.append(&mut result.touches);
            fallen.append(&mut result.fallen);
            result = StepResult { moved, touches, fallen };
        }
        let sc = rustudio_core::bench::scope("p3_physics_publish");
        let client_count = self.play.as_ref().map_or(0, |s| s.client_count);
        let mut char_touches_list: Vec<(usize, Ref, rustc_hash::FxHashSet<(Ref, Ref)>)> = Vec::new();
        let mut hum_events: Vec<HumPhaseEvents> = Vec::new();
        if sim_frames != Some(0) {
            let _s = rustudio_core::bench::scope("p3a_npc_post");
            self.npc_post();
            self.server_pose_rigs();
        }
        for (idx, mut o) in hum_outs {
            let _s = rustudio_core::bench::scope("p3a_humanoid_post");
            self.swap_client(idx);
            self.hum_post(&mut o);
            if let Some(touches) = std::mem::take(&mut o.touches) {
                if let Some(model) = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| c.model) {
                    char_touches_list.push((idx, model, touches));
                }
            }
            let mut state_changes = std::mem::take(&mut o.earlier_state_changes);
            state_changes.extend(o.state_change);
            if let Some(s) = self.play.as_mut() {
                s.state_log.extend(state_changes.iter().map(|(_, next)| next.enum_name().to_string()));
            }
            let seat_change = o.seat_change.take();
            let seat_server = seat_change.as_ref().and_then(|c| c.seat);
            hum_events.push(HumPhaseEvents {
                client_idx: idx,
                state_changes,
                seat_change,
                move_event: o.move_event,
                running_speed: o.running_speed,
                floor_notifications: o.floor_notifications,
                humanoid_server: o.humanoid.is_some().then_some(o.humanoid),
                seat_server,
            });
        }
        if let Some(s) = self.play.as_mut() {
            hum_events.append(&mut s.deaths);
        }
        if let Some(v) = self.play.as_ref().map(|s| s.viewed_client) {
            self.swap_client(v);
        }
        for (r, _) in &result.moved {
            self.record(RepOp::Moved(*r));
        }
        // Below FallenPartsDestroyHeight a part is taken out of the tree: its
        // Parent goes to nil (Studio: ChildRemoved and AncestryChanged fire, not
        // Destroying, and it can be parented back), ancestor Models lose a
        // PrimaryPart that fell, and ancestor Models with no remaining BaseParts
        // are removed as well.
        let (fallen_signals, fallen_removed) = unparent_fallen_parts(&mut self.doc, &result.fallen);
        for r in &fallen_removed {
            self.record(RepOp::Parent(*r));
        }
        for (r, old, below) in fallen_signals {
            self.with_side(Side::Server, |rt, _, _| rt.notify_parent(r, old, Ref::none(), below));
        }
        if let Some(s) = self.play.as_mut() {
            s.engine_orphans.extend(fallen_removed);
        }

        drop(sc);
        // Touch events (CanTouch parts only).
        let sc = rustudio_core::bench::scope("p3b_touch_prep");
        // (A part only the client has, met by its character (physics_client_link.rs),
        // is read from the client's document.)
        let client_doc = self.play.as_ref().and_then(|s| s.other_doc.as_ref());
        let can_touch = |doc: &Document, r: Ref| {
            let v = doc.prop(r, "CanTouch").or_else(|| {
                doc.dom.get_by_ref(r).is_none().then(|| client_doc.and_then(|cd| cd.prop(r, "CanTouch"))).flatten()
            });
            !matches!(v, Some(Variant::Bool(false)))
        };
        // Each player character's solver can regenerate several manifolds for
        // the same part pair inside a frame. Use each character's pair snapshot
        // for persistent edges, while the rest of the world keeps solver events.
        let char_models: HashSet<Ref> = char_touches_list.iter().map(|(_, m, _)| *m).collect();
        let is_character_part = |r: Ref| -> Option<Ref> {
            let m = self.play.as_ref()?.physics.hums.of_part.get(&r).copied()?;
            char_models.contains(&m).then_some(m)
        };
        let mut part_touches = Vec::new();
        let mut transient_by_model: HashMap<Ref, rustc_hash::FxHashMap<(Ref, Ref), bool>> = HashMap::default();
        for (a, b, began) in result.touches {
            if !can_touch(&self.doc, a) || !can_touch(&self.doc, b) {
                continue;
            }
            let matched = if char_models.is_empty() {
                None
            } else if let Some(m) = is_character_part(a) {
                Some((m, (a, b)))
            } else if let Some(m) = is_character_part(b) {
                Some((m, (b, a)))
            } else {
                None
            };
            if let Some((m, pair)) = matched {
                let map = transient_by_model.entry(m).or_default();
                if began {
                    map.entry(pair).or_insert(false);
                } else if let Some(ended) = map.get_mut(&pair) {
                    *ended = true;
                }
            } else if self.doc.exists(a) && self.doc.exists(b) {
                part_touches.push(PlayTouch { a, b, began, character: false });
            }
        }
        let mut client_only = HashSet::new();
        for (idx, model, mut now) in char_touches_list {
            self.swap_client(idx);
            let client_doc = self.play.as_ref().and_then(|s| s.other_doc.as_ref());
            now.retain(|(a, b)| {
                let ct = |r: Ref| {
                    let v = self.doc.prop(r, "CanTouch").or_else(|| {
                        self.doc.dom.get_by_ref(r).is_none().then(|| client_doc.and_then(|cd| cd.prop(r, "CanTouch"))).flatten()
                    });
                    !matches!(v, Some(Variant::Bool(false)))
                };
                ct(*a) && ct(*b)
            });
            let transient = transient_by_model.remove(&model).unwrap_or_default();
            if let Some(ch) = self.play.as_mut().and_then(|s| s.character.as_mut()) {
                let contact = |a, b, began| PlayTouch { a, b, began, character: true };
                part_touches.extend(now.difference(&ch.touch_pairs).map(|&(a, b)| contact(a, b, true)));
                part_touches.extend(ch.touch_pairs.difference(&now).map(|&(a, b)| contact(a, b, false)));
                for (pair @ (a, b), ended) in transient {
                    if ended && !now.contains(&pair) && !ch.touch_pairs.contains(&pair) {
                        part_touches.extend([contact(a, b, true), contact(a, b, false)]);
                    }
                }
                ch.touching = now.iter().map(|&(_, b)| b).collect();
                ch.touching.extend(ch.dynamic.floor_part.filter(|r| {
                    !matches!(self.doc.prop(*r, "CanTouch"), Some(Variant::Bool(false)))
                }));
                ch.touch_pairs = now;
            }
        }
        client_only.extend(
            part_touches
                .iter()
                .flat_map(|t| [t.a, t.b])
                .filter(|&r| self.doc.dom.get_by_ref(r).is_none()),
        );
        let velocities = self
            .play
            .as_ref()
            .map(|s| s.physics.velocities())
            .unwrap_or_default();
        let mut state_names: HashMap<Ref, &'static str> = HashMap::default();
        if let Some(s) = self.play.as_ref() {
            if let Some(c) = &s.character {
                state_names.insert(c.humanoid, c.state.enum_name());
            }
            for slot in s.client_slots.iter().flatten() {
                if let Some(c) = &slot.character {
                    state_names.insert(c.humanoid, c.state.enum_name());
                }
            }
        }
        // The other Humanoids (play_npc.rs): their states and this frame's
        // StateChanged / Running / Climbing / Swimming events.
        let npc_events: Vec<npc::NpcEvent> = match self.play.as_mut() {
            Some(s) => {
                state_names.extend(s.npcs.states());
                let mut evs = std::mem::take(&mut s.npcs.client_events);
                evs.extend(std::mem::take(&mut s.npcs.events));
                evs
            }
            None => Vec::new(),
        };
        drop(sc);
        let sc = rustudio_core::bench::scope("p4_server_lua");
        let root = self.doc.dom.root_ref();
        let run_service = self.doc.find_child(root, "RunService");
        let mut phase = ServerPhase {
            mode, dt, realtime, part_touches, client_only, velocities,
            state_names, npc_events, hum_events, server_out: Default::default(), sim_frames,
        };
        phase.server_out = self
            .with_side(Side::Server, |rt, _, _| {
                if let Some(mut w) = rt.world_mut() {
                    w.velocities.clear();
                    w.velocities.reserve(phase.velocities.len());
                    w.velocities.extend(phase.velocities.iter().map(|(k, v)| (*k, *v)));
                    w.humanoid_states.clone_from(&phase.state_names);
                }
                rustudio_engine::runtime::domains::anim::set_physics_humanoids(
                    &rt.lua,
                    phase.state_names.keys().copied(),
                );
                phase.fire_touches(rt, None);
                phase.fire_humanoid_all(rt, None, false);
                // Server NPC events already fired in PreAnimation right after npc_pre.
                if let Some(mut w) = rt.world_mut() {
                    rustudio_engine::runtime::domains::world::part::step_kept_motion(&mut w);
                }
                rt.advance_distributed_game_time();
                if let Some(rs) = run_service {
                    if let Some(sim_dt) = post_simulation_dt(sim_frames, dt) {
                        rt.fire(rs, "PostSimulation", vec![Value::Number(sim_dt)]);
                    }
                }
                if let Some(mut w) = rt.world_mut() {
                    w.realtime = realtime;
                }
                rt.step_tasks(dt as f64);
                if let Some(rs) = run_service {
                    rt.fire_event_now_then_dispatch(rs, "Heartbeat", vec![Value::Number(dt as f64)]);
                }
                rt.world_mut()
                    .map(|mut w| {
                        (
                            std::mem::take(&mut w.died),
                            std::mem::take(&mut w.load_character),
                        )
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        self.game_requests(Side::Server);
        // Server scripts may have assigned or cleared Player.Character directly
        // (e.g. CharacterAutoLoads = false, or an R6 character swap).
        self.sync_script_characters();
        // Server scripts may have moved an equipped tool out of a character
        // (e.g. to Workspace or nil) without routing through Backpack.
        for idx in 0..client_count {
            self.swap_client(idx);
            self.check_server_tool();
        }
        // Loose Workspace Tool touch pickup (Roblox TouchInterest / TouchTransmitter
        // auto-equip on character touch) and SpawnLocation team checkpoints.
        self.process_workspace_tool_pickups(&phase.part_touches);
        self.process_spawn_location_touches(&phase.part_touches);
        if client_count > 1 {
            self.swap_client(0);
        }

        drop(sc);
        // 5. Replicate to all clients, then client scripts.
        let sc = rustudio_core::bench::scope("p5_replicate");
        // The server's Animator track slots, then the frame's replication.
        self.with_side(Side::Server, |rt, _, _| rustudio_engine::anim_replicate::publish(&rt.lua));
        for idx in 0..client_count {
            self.swap_client(idx);
            if let Some(s) = self.play.as_mut() {
                s.map.begin_frame(dt as f64);
            }
        }
        // Server Authority: detect mispredictions against each client's predicted
        // snapshot BEFORE replication overwrites client state, then stitch,
        // replicate to all clients, and run rollback + forward resimulation per client.
        let sa_active = self.play.as_ref().is_some_and(|s| s.authority.server && s.mode == RunMode::Play);
        let mut sa_plans: Vec<(usize, Option<fixed_sim_loop::SaReconcilePlan>)> = Vec::new();
        if sa_active {
            for idx in 0..client_count {
                self.swap_client(idx);
                let plan = self.detect_sa_mispredictions();
                sa_plans.push((idx, plan));
            }
            self.gather_stitch_keys_all();
            // (Server Authority's stitching takes the frame's changes now;
            // otherwise they reach the clients at their receive point)
            self.replicate();
        }
        if sa_active {
            for (idx, plan) in sa_plans {
                self.swap_client(idx);
                if let Some(plan) = plan {
                    self.apply_sa_rollback_and_resim(plan);
                } else {
                    self.remove_unmatched_stitches();
                }
            }
        }
        for idx in 0..client_count {
            self.swap_client(idx);
            self.handover_frame();
        }
        if let Some(v) = self.play.as_ref().map(|s| s.viewed_client) {
            self.swap_client(v);
        }
        drop(sc);
        phase
    }

    /// The client half of a finished tick: client scripts with the keys of
    /// this display boundary, each client's own simulation, respawns, the view.
    fn finish_client_phase(&mut self, host: &mut dyn GameHost, mut phase: ServerPhase, display_keys: &mut PlayKeys) {
        let (mode, dt) = (phase.mode, phase.dt);
        let velocities = std::mem::take(&mut phase.velocities);
        let state_names = std::mem::take(&mut phase.state_names);
        let client_count = self.play.as_ref().map_or(0, |s| s.client_count);
        let viewed_client = self.play.as_ref().map_or(0, |s| s.viewed_client);
        let focused_client = self.focused_play_client();
        let sc = rustudio_core::bench::scope("p6_client_lua");
        if mode == RunMode::Play && client_count > 0 {
            // In interactive multi-window Server & Clients mode, unfocused
            // background Client windows pace their client-side Lua/ClientSim
            // ticks (~20 Hz, staggered at most 1 background client per frame)
            // while the Server (physics, Humanoids, server scripts, replication)
            // and the focused Client always run at full frame rate.
            const BG_CLIENT_STEP_DT: f32 = 1.0 / 20.0;
            let pace_bg = self.fixed_dt.is_none()
                && client_count > 1
                && self.play.as_ref().is_some_and(|s| s.multi_window && s.time >= 2.5);
            let mut bg_budget = 1usize;
            for idx in 0..client_count {
                self.swap_client(idx);
                let is_focused = focused_client == Some(idx);
                let release_only = focused_client.is_none() && idx == viewed_client && !display_keys.ended.is_empty();
                let hum_transition = phase.hum_events.iter().any(|e| {
                    e.client_idx == idx
                        && (!e.state_changes.is_empty()
                            || e.seat_change.is_some()
                            || e.move_event.is_some())
                });
                let must_step = !pace_bg
                    || is_focused
                    || release_only
                    || hum_transition
                    || self.play.as_ref().is_some_and(|s| {
                        s.full_quality
                            || s.initial_spawn_frames.is_some()
                            || s.respawn_at.is_some()
                            || !s.game.gui_events.is_empty()
                            || !s.game.menu_events.is_empty()
                            || !s.game.key_taps.is_empty()
                            || s.game.reset_request
                            || s.game.leave_request
                    });
                let client_dt = if let Some(s) = self.play.as_mut() {
                    if must_step {
                        s.bg_stepped = true;
                        (dt + std::mem::take(&mut s.bg_accum_dt))
                            .min(rustudio_core::mech::MAX_FRAME_DT)
                    } else {
                        s.bg_accum_dt += dt;
                        if bg_budget > 0 && s.bg_accum_dt >= BG_CLIENT_STEP_DT {
                            bg_budget -= 1;
                            s.bg_stepped = true;
                            std::mem::take(&mut s.bg_accum_dt)
                                .min(rustudio_core::mech::MAX_FRAME_DT)
                        } else {
                            s.bg_stepped = false;
                            continue;
                        }
                    }
                } else {
                    dt
                };
                let mut idle_keys = PlayKeys {
                    focused: false,
                    keys: HashSet::new(),
                    began: Vec::new(),
                    ended: Vec::new(),
                    perf_stats_toggle: false,
                };
                let keys_for_client: &mut PlayKeys = if is_focused || release_only {
                    &mut *display_keys
                } else {
                    &mut idle_keys
                };
                self.finish_one_client(
                    host,
                    &phase,
                    client_dt,
                    idx,
                    is_focused,
                    keys_for_client,
                    &velocities,
                    &state_names,
                );
            }
            self.swap_client(viewed_client);
            self.finalize_kicked_multi_clients();
        }
        drop(sc);

        self.collect_garbage(dt, host);

        // 6. Deaths and respawns (across all clients + NPCs).
        let (died, reload) = std::mem::take(&mut phase.server_out);
        for h in died {
            if let Some(idx) = self.play.as_ref().and_then(|s| s.client_of_humanoid(h)) {
                self.swap_client(idx);
                if let Some(s) = self.play.as_mut() {
                    s.state_log.push("Dead".into());
                }
                self.kill_character();
            }
        }
        #[cfg(target_arch = "wasm32")]
        let waiting_for_avatar = self.account.signed_in()
            && self.account.avatar().is_none()
            && self.account.busy();
        #[cfg(not(target_arch = "wasm32"))]
        let waiting_for_avatar = false;
        for idx in 0..client_count {
            self.swap_client(idx);
            let (due, reload_me) = self.play.as_ref().map_or((false, false), |s| {
                let due = s.respawn_at.is_some_and(|t| s.time >= t);
                let reload_me = reload.contains(&s.player) || (client_count == 1 && !reload.is_empty());
                (due, reload_me)
            });
            if due || reload_me {
                self.respawn();
            }
            let initial_due = self.play.as_mut().is_some_and(|s| {
                let Some(frames) = s.initial_spawn_frames.as_mut() else { return false };
                if waiting_for_avatar && s.time < 6.0 {
                    *frames = (*frames).max(1);
                    return false;
                }
                *frames -= 1;
                if *frames != 0 {
                    return false;
                }
                s.initial_spawn_frames = None;
                true
            });
            if initial_due {
                if self.character_auto_loads() {
                    self.spawn_character();
                } else if let Some(s) = self.play.as_mut() {
                    s.map.set_streaming_await_character(false);
                }
            }
        }
        self.swap_client(viewed_client);
        // Expire temporary SpawnLocation ForceFields once their Duration elapses.
        let expired_ffs: Vec<Ref> = if let Some(s) = self.play.as_mut() {
            let now = s.time;
            let mut due = Vec::new();
            s.spawn_forcefields.retain(|&(ff, expire_at)| {
                if now >= expire_at {
                    due.push(ff);
                    false
                } else {
                    true
                }
            });
            due
        } else {
            Vec::new()
        };
        self.engine_destroy(expired_ffs);
        // Studio 0.750 spawn effect lifecycle: disable ParticleEmitters after
        // SPAWN_EFFECT_LIFETIME_S (0.25 s live FFlag) and destroy RBX_spawnEffect roots
        // via Debris after SPAWN_EFFECT_LIFETIME_S + SPAWN_EFFECT_DESTROY_DELAY_S (5.25 s).
        let (disable_fx, destroy_fx): (Vec<Ref>, Vec<Ref>) = if let Some(s) = self.play.as_mut() {
            let now = s.time;
            let mut dis = Vec::new();
            s.spawn_effects_disable.retain(|&(r, at)| {
                if now >= at {
                    dis.push(r);
                    false
                } else {
                    true
                }
            });
            let mut del = Vec::new();
            s.spawn_effects_destroy.retain(|&(r, at)| {
                if now >= at {
                    del.push(r);
                    false
                } else {
                    true
                }
            });
            (dis, del)
        } else {
            (Vec::new(), Vec::new())
        };
        if !disable_fx.is_empty() {
            let mut disabled_emitters = Vec::new();
            for r in disable_fx {
                if self.doc.exists(r) {
                    for em in rustudio_engine::avatar::set_spawn_effect_emitters_enabled(&mut self.doc, r, false) {
                        self.record(RepOp::Prop(em, "Enabled".into()));
                        disabled_emitters.push(em);
                    }
                }
            }
            if !disabled_emitters.is_empty() {
                self.with_side(Side::Server, |rt, _, _| {
                    for em in disabled_emitters {
                        rt.notify_prop(em, "Enabled");
                    }
                    rt.dispatch();
                });
            }
        }
        self.engine_destroy(destroy_fx);
        // (the frame's changes reach the clients at their receive point)

        self.game_tick_end();

        // 7. The view is the viewed client's Workspace.CurrentCamera, whatever its
        // CameraType: Roblox's CameraModule (or the place's own camera
        // script) moves it. Looking at the server side frees the editor camera.
        self.swap_client(viewed_client);
        let client_cam = (mode == RunMode::Play
            && self
                .play
                .as_ref()
                .is_some_and(|s| s.showing == Side::Client))
        .then(|| self.play.as_ref().and_then(|s| s.other_doc.as_ref()))
        .flatten()
        .and_then(|cd| {
            let ws = cd.workspace()?;
            let cam = match cd.prop(ws, "CurrentCamera") {
                Some(Variant::Ref(r)) if cd.exists(r) => r,
                _ => cd.find_child(ws, "Camera")?,
            };
            let xf = rustudio_render::scene::xform_of(cd, cam)?;
            let fov = f32_of(cd.prop(cam, "FieldOfView")).unwrap_or(mech::FOV_DEG);
            // ProjectionType Orthographic (domains/world_camera.rs).
            let ortho = (rustudio_render::scene::enum_u32(cd.prop(cam, "ProjectionType")) == Some(1)).then(|| {
                (
                    f32_of(cd.prop(cam, "OrthographicSize")).unwrap_or(35.0),
                    rustudio_render::scene::enum_u32(cd.prop(cam, "OrthographicMode")).unwrap_or(0),
                )
            });
            let stretch = f32_of(cd.prop(cam, "ViewStretch")).unwrap_or(1.0);
            let fov_mode = rustudio_render::scene::enum_u32(cd.prop(cam, "FieldOfViewMode")).unwrap_or(0);
            Some((xf, fov, ortho, stretch, fov_mode))
        });
        if let Some((xf, fov, ortho, stretch, fov_mode)) = client_cam {
            self.cam.ortho = ortho;
            self.cam.stretch = stretch;
            self.cam.fov_mode = fov_mode;
            let look = -xf.rot.z_axis;
            self.cam.pos = xf.pos;
            self.cam.set_rotation(xf.rot);
            self.cam.focus = xf.pos + look * 10.0;
            self.cam.fov_deg = fov;
            self.cam.mode = CameraMode::Fly;
        } else {
            self.cam.ortho = None;
            self.cam.stretch = 1.0;
            self.cam.fov_mode = 0;
        }
        // RUSTUDIO_FEEL_TRACE: what this frame draws (the view's camera and
        // the character's root as they are when the tick ends), for
        //
        if feel_trace() {
            if let Some(s) = self.play.as_ref() {
                let root = s.character.as_ref().and_then(|c| {
                    let cr = s.map.s2c.get(&c.rig.root).copied()?;
                    rustudio_render::scene::xform_of(s.other_doc.as_ref()?, cr)
                });
                if let Some(r) = root {
                    let yaw = |look: Vec3| (-look.x).atan2(-look.z);
                    rustudio_core::log::tee_log(&format!(
                        "FEELR|{:.4}|{:.4}|{:.4},{:.4},{:.4}|{:.5}|{:.4},{:.4},{:.4}|{:.5}",
                        s.time,
                        dt,
                        r.pos.x,
                        r.pos.y,
                        r.pos.z,
                        yaw(-r.rot.z_axis),
                        self.cam.pos.x,
                        self.cam.pos.y,
                        self.cam.pos.z,
                        yaw(self.cam.forward()),
                    ));
                }
            }
        }
        // Draw newly mounted client rows styled in their first frame. The
        // server already resolved its styles at the timer resumption point.
        for idx in 0..client_count {
            self.swap_client(idx);
            self.with_side(Side::Client, |rt, _, _| rustudio_engine::runtime::domains::gui_input::restyle(&rt.lua));
        }
        self.swap_client(viewed_client);
        self.shown_front();
    }

    /// Runs the client script, input, animation, joint and local-physics phase
    /// for whichever client slot (`client_idx`) is currently active.
    #[allow(clippy::too_many_arguments)]
    fn finish_one_client(
        &mut self,
        host: &mut dyn GameHost,
        phase: &ServerPhase,
        client_dt: f32,
        client_idx: usize,
        is_focused: bool,
        display_keys: &mut PlayKeys,
        velocities: &rustc_hash::FxHashMap<Ref, Vec3>,
        state_names: &HashMap<Ref, &'static str>,
    ) {
        let PlayKeys { focused: focused_now, keys, began, ended, perf_stats_toggle } = display_keys;
        let focused_now = *focused_now;
        let began = std::mem::take(began);
        let ended = std::mem::take(ended);
        let (mode, dt, realtime) = (phase.mode, client_dt, phase.realtime);
        // While the session closes the clients have left (Studio closes
        // PlayClient first): their scripts no longer run.
        let mode = if self.play.as_ref().is_some_and(|s| s.closing.is_some()) { RunMode::Run } else { mode };
        // A network frame can include multiple ticks. Only the final seat
        // transition determines the camera, independent of movement events.
        let my_hum_ev = phase.hum_events.iter().rev().find(|e| e.client_idx == client_idx && e.seat_change.is_some());
        let humanoid_server = my_hum_ev.and_then(|e| e.humanoid_server);
        let seat_server = my_hum_ev.and_then(|e| e.seat_server);
        let prep = rustudio_core::bench::scope("p6a_prep");
        let peer_proxy = self.play.as_ref().is_some_and(PlaySession::network_proxy);
        // Both the local VM and the host's proxy need the solver snapshot.
        // Peer::publish diffs the proxy world even on frames with no events.
        let root_motion = self.play.as_ref().and_then(|s| s.character.as_ref()).map(|c| (c.rig.root, c.velocity));
        let mirror_motion = |s2c: &rustudio_core::RefMap,
                             motion: &mut rustc_hash::FxHashMap<Ref, Vec3>,
                             states: &mut HashMap<Ref, &'static str>| {
            motion.clear();
            motion.extend(velocities.iter().filter_map(|(r, v)| Some((*s2c.get(r)?, *v))));
            if let Some((root, velocity)) = root_motion {
                if let Some(&client_root) = s2c.get(&root) {
                    motion.insert(client_root, velocity);
                }
            }
            states.clear();
            states.extend(state_names.iter().filter_map(|(r, name)| Some((*s2c.get(r)?, *name))));
        };
        if peer_proxy {
            let server_doc_id = self.doc.id;
            let char_state_sim_gen = self
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .map_or(0, |c| c.state_sim_gen);
            if let Some(s) = self.play.as_mut() {
                let hums: Vec<HumPhaseEvents> = phase.hum_events.iter().filter(|e| e.server_seated()).cloned().collect();
                if !hums.is_empty() || !phase.npc_events.is_empty() {
                    s.arrivals.push(ClientArrival { idx: client_idx, hums, npcs: phase.npc_events.clone(), ..Default::default() });
                }
            }
            drop(prep);
            self.with_side(Side::Client, |rt, _, map| {
                if let Some(mut w) = rt.world_mut() {
                    let world = &mut *w;
                    mirror_motion(&map.s2c, &mut world.velocities, &mut world.humanoid_states);
                    if let Some(peer) = world.play_peer.as_deref_mut() {
                        peer.state_sim_gen = char_state_sim_gen;
                    }
                    rustudio_physics::physics::live::mirror(server_doc_id, world.d().id, &map.s2c);
                }
                let own_client_owned = rt
                    .world_mut()
                    .and_then(|w| {
                        let p = w.play_peer.as_deref()?;
                        (p.char_owner.mode == rustudio_engine::runtime::PeerCharMode::ClientOwned)
                            .then_some(p.char_owner.character)
                            .flatten()
                    });
                phase.fire_touches(rt, Some(&map.s2c));
                ServerPhase::fire_humanoid_list(
                    phase.hum_events.iter().filter(|e| {
                        !e.server_seated()
                            && !(own_client_owned.is_some()
                                && e.client_idx == client_idx
                                && e.seat_change.is_none())
                    }),
                    rt,
                    Some(&map.s2c),
                    true,
                );
            });
            self.replicate_owner_props(false);
            if let Some(s) = self.play.as_mut() {
                if let Some(peer) = s.client.as_ref().and_then(|c| c.world.as_ref()).and_then(|w| w.play_peer.as_deref()) {
                    s.camera_relative = peer.camera_yaw.is_some();
                }
            }
            let req = rustudio_core::bench::scope("p6c_requests");
            if mode == RunMode::Play && studio_path() {
                self.hum_face_camera();
            }
            self.sync_client_animator_tracks(false);
            drop(req);
            return;
        }
        let current_seat = self
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .and_then(|c| c.seat);
        let map_s2c: rustudio_core::RefMap = self
            .play
            .as_ref()
            .map(|s| {
                let full = &s.map.s2c;
                let mut m = rustudio_core::RefMap::with_capacity_and_hasher(
                    phase.part_touches.len() * 2 + state_names.len() + phase.hum_events.len() * 2 + 4,
                    Default::default(),
                );
                for r in phase
                    .part_touches
                    .iter()
                    .flat_map(|t| [t.a, t.b])
                    .chain(phase.hum_events.iter().filter_map(|e| e.humanoid_server))
                    .chain(phase.hum_events.iter().filter_map(|e| e.seat_server))
                    .chain(current_seat)
                    .chain(s.character.as_ref().map(|c| c.rig.root))
                {
                    if let Some(&c) = full.get(&r) {
                        m.insert(r, c);
                    }
                }
                m
            })
            .unwrap_or_default();
        if let Some(s) = self.play.as_mut() {
            let hums: Vec<HumPhaseEvents> = phase.hum_events.iter().filter(|e| e.server_seated()).cloned().collect();
            if !hums.is_empty() || !phase.npc_events.is_empty() {
                s.arrivals.push(ClientArrival { idx: client_idx, hums, npcs: phase.npc_events.clone(), ..Default::default() });
            }
        }
        let (crs, cuis) = match self.play.as_ref().and_then(|s| s.other_doc.as_ref()) {
            Some(cd) => {
                let r = cd.dom.root_ref();
                (
                    cd.find_child(r, "RunService"),
                    cd.find_child(r, "UserInputService"),
                )
            }
            None => (None, None),
        };
        self.tell_client_equipped();
        if is_focused {
            self.game_client_inputs();
        }
        self.check_client_tool();
        let client_touches = self
            .play
            .as_mut()
            .map(|s| std::mem::take(&mut s.client_touches))
            .unwrap_or_default();
        let humanoid_client = humanoid_server.and_then(|h| map_s2c.get(&h).copied());
        let (gui_events, gui_layout_delta, mouse_events, menu_events, menu_open) =
            match self.play.as_mut() {
                Some(s) => (
                    std::mem::take(&mut s.game.gui_events),
                    std::mem::take(&mut s.game.gui_layout_delta),
                    std::mem::take(&mut s.game.uis_mouse),
                    std::mem::take(&mut s.game.menu_events),
                    s.game.menu_open,
                ),
                None => Default::default(),
            };
        let touch_input = self.play.as_mut().map(|s| std::mem::take(&mut s.game.touch_input)).unwrap_or_default();
        let touch_mode = self.touch_mode();
        let server_buttons = gui_events.iter()
            .filter(|event| matches!(event, GuiEvent::Fire(_, "MouseButton1Down" | "MouseButton1Click", _)))
            .cloned()
            .collect();
        let gui_service = self
            .play
            .as_ref()
            .and_then(|s| s.other_doc.as_ref())
            .and_then(|cd| cd.find_child(cd.dom.root_ref(), "GuiService"));
        let (mouse_xy, mouse_delta, mouse_moved, mouse_move_processed, wheel, wheel_processed) =
            match self.play.as_mut() {
                Some(s) => {
                    let xy = s.game.last_pointer.map(|p| p.xy).unwrap_or([0.0, 0.0]);
                    (
                        xy,
                        std::mem::take(&mut s.mouse_delta),
                        std::mem::take(&mut s.mouse_moved),
                        std::mem::take(&mut s.mouse_move_processed),
                        std::mem::take(&mut s.wheel),
                        std::mem::take(&mut s.wheel_processed),
                    )
                }
                None => ([0.0, 0.0], glam::Vec2::ZERO, false, false, Vec::new(), false),
            };
        let (mx, my) = (
            mouse_xy[0] as f64,
            (mouse_xy[1] - mech::GUI_TOP_INSET) as f64,
        );
        let window_focus_change = if is_focused {
            self.play.as_mut().and_then(|s| {
                (s.window_focused != focused_now).then(|| {
                    s.window_focused = focused_now;
                    focused_now
                })
            })
        } else {
            None
        };
        let accepts_gamepad = is_focused && focused_now && (self.is_multi_window() || self.play_game_input()) && !menu_open;
        let device_pad = self.device.as_ref().is_some_and(|v| v.device.native_gamepad()) || self.controller_on;
        let virtual_pad = if is_focused {
            self.play.as_mut().and_then(|s| {
                let slot = s.gamepads.reserve(device_pad);
                s.virtual_pad.slot = slot;
                slot.map(|slot| slot as u8)
            })
        } else {
            None
        };
        let gamepads = if is_focused {
            self.play
                .as_mut()
                .map(|s| {
                    let mut frame = s.gamepads.poll(accepts_gamepad);
                    let pad = std::mem::take(&mut s.pad_inputs);
                    if accepts_gamepad {
                        frame.inputs.extend(pad);
                    } else {
                        frame.inputs.extend(pad.into_iter().filter(|i| i.state == "End" || (i.state == "Change" && i.position == glam::Vec3::ZERO)));
                        frame.inputs.extend(s.virtual_pad.release_all());
                    }
                    s.virtual_pad.heard = accepts_gamepad;
                    if let Some(slot) = s.virtual_pad.slot {
                        frame.devices[slot] = Some(s.virtual_pad.device());
                    }
                    frame
                })
                .unwrap_or_default()
        } else {
            Default::default()
        };
        if !gamepads.inputs.is_empty() {
            let mut nav_dir: Option<(f32, f32, &'static str)> = None;
            let mut nav_activate = false;
            let mut nav_back = false;
            let mut nav_toggle = false;
            for input in &gamepads.inputs {
                if input.state == "Begin" {
                    match input.key {
                        "DPadUp" => nav_dir = Some((0.0, -1.0, "NextSelectionUp")),
                        "DPadDown" => nav_dir = Some((0.0, 1.0, "NextSelectionDown")),
                        "DPadLeft" => nav_dir = Some((-1.0, 0.0, "NextSelectionLeft")),
                        "DPadRight" => nav_dir = Some((1.0, 0.0, "NextSelectionRight")),
                        "ButtonA" => nav_activate = true,
                        "ButtonB" => nav_back = true,
                        "ButtonSelect" => nav_toggle = true,
                        _ => {}
                    }
                } else if input.key == "Thumbstick1" {
                    let sx: i8 = if input.position.x > 0.55 {
                        1
                    } else if input.position.x < -0.55 {
                        -1
                    } else {
                        0
                    };
                    let sy: i8 = if input.position.y > 0.55 {
                        -1
                    } else if input.position.y < -0.55 {
                        1
                    } else {
                        0
                    };
                    let prev = self.gui.pad_nav_stick;
                    self.gui.pad_nav_stick = (sx, sy);
                    if nav_dir.is_none() && (sx, sy) != prev {
                        if sy < 0 && prev.1 >= 0 {
                            nav_dir = Some((0.0, -1.0, "NextSelectionUp"));
                        } else if sy > 0 && prev.1 <= 0 {
                            nav_dir = Some((0.0, 1.0, "NextSelectionDown"));
                        } else if sx < 0 && prev.0 >= 0 {
                            nav_dir = Some((-1.0, 0.0, "NextSelectionLeft"));
                        } else if sx > 0 && prev.0 <= 0 {
                            nav_dir = Some((1.0, 0.0, "NextSelectionRight"));
                        }
                    }
                }
            }
            if nav_dir.is_some() || nav_activate || nav_back || nav_toggle {
                if let Some(cd) = self.play.as_ref().and_then(|s| s.other_doc.as_ref()) {
                    self.gui.navigate_gamepad(cd, nav_dir, nav_activate, nav_back, nav_toggle);
                }
            }
        }
        let client_own = self
            .play
            .as_ref()
            .map(|s| s.client_sim.own_motion(&s.map.c2s))
            .unwrap_or_default();
        let mut client_states = HashMap::with_capacity(state_names.len());
        let mut client_velocities = rustc_hash::FxHashMap::with_capacity_and_hasher(
            velocities.len() + client_own.len() + 1,
            Default::default(),
        );
        if let Some(s) = self.play.as_ref() {
            mirror_motion(&s.map.s2c, &mut client_velocities, &mut client_states);
        }
        client_velocities.extend(client_own.iter().map(|(r, m)| (*r, m.0)));
        drop(prep);
        // A connected peer drives its own VehicleSeat (`apply_peer_vehicle_input`);
        // its host-side proxy has no keys of its own to write over it.
        let peer_proxy = self
            .play
            .as_ref()
            .and_then(|s| s.client.as_ref()?.world.as_ref())
            .is_some_and(|w| w.play_peer.is_some());
        let seat_pair: Option<(Ref, Ref)> = current_seat
            .filter(|_| !peer_proxy)
            .filter(|&seat| self.doc.class_of(seat).as_deref() == Some("VehicleSeat"))
            .and_then(|seat| map_s2c.get(&seat).copied().map(|cseat| (seat, cseat)))
            .or_else(|| {
                // On a Guest (`s.server.is_none()`), `s.character` is None; resolve
                // the VehicleSeat directly from the client Humanoid's SeatPart.
                let s = self.play.as_ref().filter(|s| s.server.is_none())?;
                let cd = s.other_doc.as_ref()?;
                let local = *s.map.s2c.get(&s.player)?;
                let Variant::Ref(model) = cd.prop(local, "Character")? else { return None };
                let hum = cd.find_child(model, "Humanoid")?;
                let Variant::Ref(cseat) = cd.prop(hum, "SeatPart")? else { return None };
                if cd.class_of(cseat).as_deref() != Some("VehicleSeat") {
                    return None;
                }
                let wire_seat = s.map.c2s.get(&cseat).copied().unwrap_or(cseat);
                Some((wire_seat, cseat))
            });
        let vehicle_input: Option<(Ref, Ref, f32, f32)> = seat_pair.map(|(seat, cseat)| {
                let fwd = keys.contains("W") || keys.contains("Up");
                let back = keys.contains("S") || keys.contains("Down");
                let right = keys.contains("D") || keys.contains("Right");
                let left = keys.contains("A") || keys.contains("Left");
                let mut tf = (i32::from(fwd) - i32::from(back)) as f32;
                let mut sf = (i32::from(right) - i32::from(left)) as f32;
                if tf == 0.0 && sf == 0.0 {
                    for input in &gamepads.inputs {
                        if input.key == "Thumbstick1" {
                            if input.position.y.abs() > 0.14 {
                                tf = input.position.y.clamp(-1.0, 1.0);
                            }
                            if input.position.x.abs() > 0.14 {
                                sf = input.position.x.clamp(-1.0, 1.0);
                            }
                        }
                    }
                }
                (seat, cseat, tf, sf)
            });
        let vehicle_seat = vehicle_input.map(|(seat, cseat, _, _)| (seat, cseat));
        if !peer_proxy {
            let _cj = rustudio_core::bench::scope("p6a_client_joints");
            let view = self.lod_view();
            let cam_pos = view.map_or(self.cam.pos, |v| v.pos);
            rustudio_engine::runtime::domains::anim::anim_tracks::set_camera_pos(cam_pos);
            if let Some(s) = self.play.as_mut() {
                s.client_joints.set_view(view);
                let own_root = s
                    .character
                    .as_ref()
                    .and_then(|c| s.map.s2c.get(&c.rig.root).copied())
                    .or_else(|| {
                        let cd = s.other_doc.as_ref()?;
                        let &lp = s.map.s2c.get(&s.player)?;
                        let Variant::Ref(model) = cd.prop(lp, "Character")? else { return None };
                        cd.find_named(model, "HumanoidRootPart").or_else(|| match cd.prop(model, "PrimaryPart") {
                            Some(Variant::Ref(r)) if r.is_some() && cd.exists(r) => Some(r),
                            _ => None,
                        })
                    });
                s.client_joints.set_own_root(own_root);
                let articulated_rigs = s
                    .other_doc
                    .as_ref()
                    .map(|cd| hum_glue::collect_articulated_rigs(cd, &client_states))
                    .unwrap_or_default();
                s.client_joints.set_articulated_rigs(articulated_rigs);
                s.client_joints.set_lod(Self::client_lod(self.fixed_dt.is_some(), s.multi_window && s.client_count > 1, is_focused));
                if let Some(cd) = s.other_doc.as_mut() {
                    s.client_joints.solve(cd, &s.map.c2s);
                }
            }
            {
                let _rj = rustudio_core::bench::scope("cj_rejoined");
                self.pose_client_rejoined();
            }
        }
        let lua_sc = rustudio_core::bench::scope("p6b_lua");
        let server_doc_id = self.doc.id;
        // The server mirror must not replace a delayed client's predicted head.
        let predicted_spins = self.play.as_ref().and_then(|s| s.sa_physics.as_deref()).map(|p| {
            p.overlay_motion(&mut client_velocities, &mut client_states)
        });
        // The keys' throttle / steer go to the seat when they change, so a
        // script's own write between key changes is what the server hears
        // (the PlayerModule's VehicleController writes them on
        // RenderStepped, before a Heartbeat script's write replicates;
        // here the keys are read before the frame's scripts run).
        let keys_now = vehicle_input.map(|(seat, _, tf, sf)| (seat, tf, sf));
        let key_write = vehicle_input.filter(|_| self.play.as_ref().is_some_and(|s| s.vehicle_keys != keys_now));
        if let Some(s) = self.play.as_mut() {
            s.vehicle_keys = keys_now;
        }
        let mut max_tb_seq = 0u64;
        self.with_client_and_joints(|rt, _, map, client_joints, player, guest_yaw_sync| {
            if let Some((_, cseat, tf, sf)) = key_write {
                let (ti, si) = (vehicle_seat_int(tf), vehicle_seat_int(sf));
                let (cur_t, cur_tf, cur_s, cur_sf) = rt
                    .world_mut()
                    .map(|w| {
                        let d = w.d();
                        let i32p = |k: &str| match d.prop(cseat, k) {
                            Some(Variant::Int32(n)) => n,
                            Some(Variant::Float32(f)) => f as i32,
                            _ => 0,
                        };
                        let f32p = |k: &str| match d.prop(cseat, k) {
                            Some(Variant::Float32(f)) => f,
                            Some(Variant::Int32(n)) => n as f32,
                            _ => 0.0,
                        };
                        (i32p("Throttle"), f32p("ThrottleFloat"), i32p("Steer"), f32p("SteerFloat"))
                    })
                    .unwrap_or((0, 0.0, 0, 0.0));
                if cur_t != ti || (cur_tf - tf).abs() > 1e-4 || cur_s != si || (cur_sf - sf).abs() > 1e-4 {
                    if cur_t != ti {
                        rt.apply_prop(cseat, "Throttle", Variant::Int32(ti));
                    }
                    if (cur_tf - tf).abs() > 1e-4 {
                        rt.apply_prop(cseat, "ThrottleFloat", Variant::Float32(tf));
                    }
                    if cur_s != si {
                        rt.apply_prop(cseat, "Steer", Variant::Int32(si));
                    }
                    if (cur_sf - sf).abs() > 1e-4 {
                        rt.apply_prop(cseat, "SteerFloat", Variant::Float32(sf));
                    }
                }
            }
            if let Some(mut w) = rt.world_mut() {
                w.velocities = client_velocities;
                w.velocity_reads.clear();
                let _s = rustudio_core::bench::scope("p6b_mirror");
                // The event map above contains only contact and character
                // refs. A spinning loose body need not have either event.
                rustudio_physics::physics::live::mirror(server_doc_id, w.d().id, &map.s2c);
                if let Some(spins) = predicted_spins {
                    rustudio_physics::physics::live::overlay_spins(w.d().id, spins);
                }
                rustudio_physics::physics::live::overlay_spins(
                    w.d().id,
                    client_own.iter().map(|(r, m)| (*r, (m.1, m.2))),
                );
                drop(_s);
                w.keys_down = keys.clone();
                w.humanoid_states = client_states;
                let phys_hums: Vec<Ref> = w.humanoid_states.keys().copied().collect();
                if !gui_layout_delta.is_empty() {
                    let old = gui_layout_delta.reset.then(|| std::mem::take(&mut w.input.gui_layout));
                    w.input.apply_gui_layout_delta(gui_layout_delta);
                    if let Some(old) = old {
                        host.keep_play_layout(&old, &mut w.input.gui_layout);
                    }
                    w.input.gui_layout_gen = w.input.gui_layout_gen.wrapping_add(1).max(1);
                }
                w.input.menu_open = menu_open;
                w.input.virtual_pad = virtual_pad;
                // Before the device's Changed events, so their handlers read
                // GamepadEnabled / the pads as they are now.
                w.input.gamepads = gamepads.devices.clone();
                drop(w);
                rustudio_engine::runtime::domains::anim::set_physics_humanoids(&rt.lua, phys_hums);
            }
            {
                let _s = rustudio_core::bench::scope("p6b_layout_changes");
                if let Some(uis) = cuis.filter(|_| gamepads.vacated != 0) {
                    for i in (0..8).filter(|i| gamepads.vacated & (1 << i) != 0) {
                        let pad = LEnumItem::from_name("UserInputType", &format!("Gamepad{}", i + 1))
                            .and_then(|e| rustudio_engine::ltypes::enum_value(&rt.lua, e).ok())
                            .unwrap_or(Value::Nil);
                        rt.fire(uis, "GamepadDisconnected", vec![pad]);
                    }
                }
                let _ = rustudio_engine::runtime::ext::fire_device_changes(&rt.lua);
                let _ = rustudio_engine::runtime::ext::fire_layout_changes(&rt.lua);
            }
            // Physics / simulation events precede PostSimulation and Heartbeat.
            phase.fire_touches(rt, Some(&map_s2c));
            for (a, b, started) in &client_touches {
                let (ev, twin) = if *started { ("Touched", "LocalSimulationTouched") } else { ("TouchEnded", "StoppedTouching") };
                rt.fire(*a, ev, vec![rt.inst(*b)]);
                rt.fire(*b, ev, vec![rt.inst(*a)]);
                if *started {
                    rustudio_engine::rig::fire_humanoid_touched(rt, *a, *b);
                }
                rt.fire(*a, twin, vec![rt.inst(*b)]);
                rt.fire(*b, twin, vec![rt.inst(*a)]);
            }
            let cseat = seat_server.and_then(|s| map_s2c.get(&s).copied());
            if let (Some(sc), Some(chum)) = (my_hum_ev.and_then(|e| e.seat_change.as_ref()), humanoid_client) {
                let cam_update = rt.world_mut().and_then(|w| {
                    let d = w.d();
                    let ws = d.workspace()?;
                    let cam = match d.prop(ws, "CurrentCamera") {
                        Some(Variant::Ref(c)) if d.exists(c) => c,
                        _ => return None,
                    };
                    let cur = match d.prop(cam, "CameraSubject") {
                        Some(Variant::Ref(r)) if r.is_some() => Some(r),
                        _ => None,
                    };
                    if sc.active {
                        let s = cseat?;
                        if d.class_of(s).as_deref() == Some("VehicleSeat") && cur == Some(chum) {
                            Some((cam, s))
                        } else {
                            None
                        }
                    } else if cur.is_some()
                        && (cur == cseat
                            || cur.is_some_and(|r| {
                                !d.exists(r) || d.class_of(r).as_deref() == Some("VehicleSeat")
                            }))
                    {
                        Some((cam, chum))
                    } else {
                        None
                    }
                });
                if let Some((cam, subj)) = cam_update {
                    rt.set(cam, "CameraSubject", rt.inst(subj));
                }
            }
            ServerPhase::fire_humanoid_list(phase.hum_events.iter().filter(|e| !e.server_seated()), rt, Some(&map_s2c), true);

            // Finish the simulation half of the frame: PostSimulation -> task step -> Heartbeat.
            let d_val = || Value::Number(dt as f64);
            if let Some(mut w) = rt.world_mut() {
                rustudio_engine::runtime::domains::world::part::step_kept_motion(&mut w);
            }
            rt.advance_distributed_game_time();
            if let Some(rs) = crs {
                if let Some(sim_dt) = post_simulation_dt(phase.sim_frames, dt) {
                    rt.fire(rs, "PostSimulation", vec![Value::Number(sim_dt)]);
                }
                if let Some(mut w) = rt.world_mut() {
                    w.realtime = realtime;
                }
                rt.step_tasks(dt as f64);
                rt.fire_event_now_then_dispatch(rs, "Heartbeat", vec![d_val()]);
                if studio_path() {
                    if let Some(mut w) = rt.world_mut() {
                        hum_glue::scriptable_camera_focus(w.dm());
                    }
                }
            } else {
                if let Some(mut w) = rt.world_mut() {
                    w.realtime = realtime;
                }
                let _s = rustudio_core::bench::scope("p6b_rt_step");
                rt.step(dt as f64);
            }

            // UserInputService / GUI input runs after Heartbeat and right before
            // BindToRenderStep -> RenderStepped -> PreRender (Studio frame order).
            if let Some(gs) = gui_service {
                for open in &menu_events {
                    rt.fire(gs, if *open { "MenuOpened" } else { "MenuClosed" }, vec![]);
                }
            }
            let ev = |state: &str,
                      uit: &str,
                      key: &str,
                      pos: (f64, f64, f64),
                      delta: (f64, f64),
                      gpe: bool| {
                let s = |x: &str| Value::String(rt.lua.create_string(x).expect("lua string"));
                rt.spawn_global(
                    "__rs_input_event",
                    vec![
                        s(state),
                        s(uit),
                        s(key),
                        Value::Number(pos.0),
                        Value::Number(pos.1),
                        Value::Number(pos.2),
                        Value::Number(delta.0),
                        Value::Number(delta.1),
                        Value::Boolean(gpe),
                    ],
                );
            };
            rt.spawn_global("__rs_input_frame_end", vec![Value::Number(dt as f64)]);
            let mouse_buttons = |begin: bool| {
                for (button, down, processed) in &mouse_events {
                    if *down != begin {
                        continue;
                    }
                    let uit = if *button == 1 { "MouseButton1" } else { "MouseButton2" };
                    ev(
                        if *down { "Begin" } else { "End" },
                        uit,
                        "Unknown",
                        (mx, my, 0.0),
                        (0.0, 0.0),
                        *processed,
                    );
                }
            };
            use crate::touch::TouchEvent as TE;
            let has_touch = !touch_input.is_empty();
            let mut t_pre_ended: Vec<(TE, bool)> = Vec::new();
            let mut pre_ended_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
            let mut began_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
            let mut t_began: Vec<(TE, bool)> = Vec::new();
            let mut t_moved: Vec<(TE, bool)> = Vec::new();
            let mut t_ended: Vec<(TE, bool)> = Vec::new();
            let mut moved_idx_by_id: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
            for (e, gpe) in touch_input {
                match e {
                    TE::Began { id, .. } => {
                        began_ids.insert(id);
                        t_began.push((e, gpe));
                    }
                    TE::Moved { id, pos, delta } => {
                        // Coalesce multiple `Moved` samples for the same finger that arrived across
                        // high-refresh UI frames before this client tick: summing `delta` and keeping
                        // the latest `pos` prevents the second sample from clobbering the shared
                        // `InputObject.Delta` before deferred `InputChanged` / `TouchMoved` run.
                        if let Some(&idx) = moved_idx_by_id.get(&id) {
                            if let TE::Moved { pos: prev_pos, delta: prev_delta, .. } = &mut t_moved[idx].0 {
                                *prev_pos = pos;
                                *prev_delta += delta;
                            }
                        } else {
                            moved_idx_by_id.insert(id, t_moved.len());
                            t_moved.push((TE::Moved { id, pos, delta }, gpe));
                        }
                    }
                    TE::LongPress { state: crate::touch::GestureState::Begin | crate::touch::GestureState::Change, .. }
                    | TE::Pan { state: crate::touch::GestureState::Begin | crate::touch::GestureState::Change, .. }
                    | TE::Pinch { state: crate::touch::GestureState::Begin | crate::touch::GestureState::Change, .. }
                    | TE::Rotate { state: crate::touch::GestureState::Begin | crate::touch::GestureState::Change, .. } => {
                        t_moved.push((e, gpe));
                    }
                    TE::Ended { id, .. } if t_began.is_empty() && !began_ids.contains(&id) => {
                        // Preserve chronological order when a previous finger lifts (or is
                        // cancelled) BEFORE a new finger starts in the same tick (e.g. fast
                        // re-touch on Android reusing pointer_id=0), so DynamicThumbstick /
                        // CameraInput release the old InputObject before evaluating the new Begin.
                        pre_ended_ids.insert(id);
                        t_pre_ended.push((e, gpe));
                    }
                    TE::Tap { .. }
                    | TE::Swipe { .. }
                    | TE::LongPress { state: crate::touch::GestureState::End, .. }
                    | TE::Pan { state: crate::touch::GestureState::End, .. }
                    | TE::Pinch { state: crate::touch::GestureState::End, .. }
                    | TE::Rotate { state: crate::touch::GestureState::End, .. }
                        if t_began.is_empty() && !t_pre_ended.is_empty() =>
                    {
                        t_pre_ended.push((e, gpe));
                    }
                    TE::Ended { .. }
                    | TE::Tap { .. }
                    | TE::Swipe { .. }
                    | TE::LongPress { state: crate::touch::GestureState::End, .. }
                    | TE::Pan { state: crate::touch::GestureState::End, .. }
                    | TE::Pinch { state: crate::touch::GestureState::End, .. }
                    | TE::Rotate { state: crate::touch::GestureState::End, .. } => {
                        t_ended.push((e, gpe));
                    }
                }
            }
            if has_touch {
                let mut g_pre_ended = Vec::new();
                let mut g_began = Vec::new();
                let mut g_moved = Vec::new();
                let mut g_ended = Vec::new();
                for ev_gui in gui_events {
                    match &ev_gui {
                        GuiEvent::Fire(_, "InputBegan" | "MouseButton1Down" | "MouseButton2Down" | "Focused", _) => {
                            g_began.push(ev_gui);
                        }
                        GuiEvent::Fire(_, "InputChanged" | "MouseMoved", _) => {
                            g_moved.push(ev_gui);
                        }
                        GuiEvent::Fire(_, "InputEnded" | "MouseButton1Up" | "MouseButton2Up" | "MouseButton1Click" | "MouseButton2Click" | "Activated" | "FocusLost", args) => {
                            let is_pre = args.iter().any(|a| {
                                matches!(a, rustudio_engine::gui::GuiArg::Touch { id, .. } if pre_ended_ids.contains(id))
                            });
                            if is_pre {
                                g_pre_ended.push(ev_gui);
                            } else {
                                g_ended.push(ev_gui);
                            }
                        }
                        _ => g_began.push(ev_gui),
                    }
                }
                let had_g_pre_ended = !g_pre_ended.is_empty();
                if had_g_pre_ended {
                    max_tb_seq = max_tb_seq.max(game::fire_gui_events(rt, g_pre_ended, gui_service));
                }
                for (e, gpe) in &t_pre_ended {
                    fire_touch_event(rt, e, *gpe);
                }
                let had_g_moved = !g_moved.is_empty();
                let has_after_pre_ended = !t_began.is_empty() || !g_began.is_empty() || !t_moved.is_empty() || had_g_moved || !t_ended.is_empty() || !g_ended.is_empty();
                if has_after_pre_ended && (!t_pre_ended.is_empty() || had_g_pre_ended) {
                    rt.dispatch();
                }
                let has_after_began = !t_moved.is_empty() || had_g_moved || !t_ended.is_empty() || !g_ended.is_empty();
                let has_after_moved = !t_ended.is_empty() || !g_ended.is_empty();
                for (e, gpe) in &t_began {
                    fire_touch_event(rt, e, *gpe);
                }
                mouse_buttons(true);
                if !g_began.is_empty() {
                    max_tb_seq = max_tb_seq.max(game::fire_gui_events(rt, g_began, gui_service));
                }
                if has_after_began && !t_began.is_empty() {
                    rt.dispatch();
                }
                for (e, gpe) in &t_moved {
                    fire_touch_event(rt, e, *gpe);
                }
                if had_g_moved {
                    max_tb_seq = max_tb_seq.max(game::fire_gui_events(rt, g_moved, gui_service));
                }
                if has_after_moved && (!t_moved.is_empty() || had_g_moved) {
                    rt.dispatch();
                }
                if !g_ended.is_empty() {
                    max_tb_seq = max_tb_seq.max(game::fire_gui_events(rt, g_ended, gui_service));
                }
                for (e, gpe) in &t_ended {
                    fire_touch_event(rt, e, *gpe);
                }
            } else {
                mouse_buttons(true);
                max_tb_seq = max_tb_seq.max(game::fire_gui_events(rt, gui_events, gui_service));
            }
            game::step_smooth_scrolls(rt, dt);
            if let Some(on) = window_focus_change {
                rt.spawn_global("__rs_window_focus", vec![Value::Boolean(on)]);
            }
            let allow_mouse = !touch_mode || rustudio_engine::mouse_lock::virtual_mouse_active();
            if mouse_moved && allow_mouse {
                ev(
                    "Change",
                    "MouseMovement",
                    "Unknown",
                    (mx, my, 0.0),
                    (mouse_delta.x as f64, mouse_delta.y as f64),
                    mouse_move_processed,
                );
            }
            if allow_mouse {
                for &z in &wheel {
                    let s = |x: &str| Value::String(rt.lua.create_string(x).expect("lua string"));
                    rt.spawn_global(
                        "__rs_input_event",
                        vec![
                            s("Change"),
                            s("MouseWheel"),
                            s("Unknown"),
                            Value::Number(mx),
                            Value::Number(my),
                            Value::Number(z as f64),
                            Value::Number(0.0),
                            Value::Number(0.0),
                            Value::Boolean(wheel_processed),
                            Value::Number((z * mech::POINTER_ACTION_WHEEL_PER_NOTCH) as f64),
                        ],
                    );
                }
            }
            mouse_buttons(false);
            if let Some(uis) = cuis {
                let pad = |i: usize| {
                    LEnumItem::from_name("UserInputType", &format!("Gamepad{}", i + 1))
                        .and_then(|e| rustudio_engine::ltypes::enum_value(&rt.lua, e).ok())
                        .unwrap_or(Value::Nil)
                };
                for i in 0..8 {
                    if gamepads.removed & (1 << i) != 0 {
                        rt.fire(uis, "GamepadDisconnected", vec![pad(i)]);
                    }
                    if gamepads.added & (1 << i) != 0 {
                        rt.fire(uis, "GamepadConnected", vec![pad(i)]);
                    }
                }
            }
            if !gamepads.inputs.is_empty() {
                rustudio_engine::gui::share().selection_visible = true;
            }
            if rustudio_engine::runtime::domains::gui_input::validate_selection(&rt.lua) {
                rt.dispatch();
            }
            for input in &gamepads.inputs {
                ev(
                    input.state,
                    &format!("Gamepad{}", input.slot + 1),
                    input.key,
                    (f64::from(input.position.x), f64::from(input.position.y), f64::from(input.position.z)),
                    (f64::from(input.delta.x), f64::from(input.delta.y)),
                    false,
                );
            }
            let perf_shortcut = *perf_stats_toggle
                || (began.iter().any(|(k, processed)| !processed && k == "F7")
                    && keys.contains("LeftControl")
                    && keys.contains("LeftShift"));
            if perf_shortcut {
                let _ = rustudio_engine::runtime::security::with_main_identity(
                    &rt.lua,
                    rustudio_engine::runtime::security::CORE,
                    || {
                        rt.lua
                            .load(r#"local g = UserSettings():GetService("UserGameSettings"); g.PerformanceStatsVisible = not g.PerformanceStatsVisible"#)
                            .set_name("=perf_stats_shortcut")
                            .exec()
                    },
                );
            }
            for (list, state) in [(&began, "Begin"), (&ended, "End")] {
                for (k, processed) in list {
                    ev(state, "Keyboard", k, (0.0, 0.0, 0.0), (0.0, 0.0), *processed);
                }
            }
            rt.dispatch();

            // Render step (Studio 0.747 `render_step_order`):
            // BindToRenderStep -> Tween step (held) -> Style pass (held) -> early MessageOut
            // -> 1 deferred pass -> RenderStepped -> PreRender -> release tween+style signals
            // -> full flush -> render-step MessageOut.
            if let Some(rs) = crs {
                // (the render step's scripts keep subnormals: float_mode)
                let render_float = rustudio_engine::float_mode::RenderStepFloat::enter();
                let early_mark = rustudio_engine::runtime::domains::services::snapshot_client_msg_out(&rt.lua);
                let saved_time = rt.world_mut().map(|mut w| {
                    let t = w.time;
                    w.time = t + 0.001;
                    t
                });
                if let Ok(run_bound) = rt.lua.globals().get::<mlua::Function>("__rs_run_render_steps") {
                    if guest_yaw_sync {
                        let _ = rt.lua.scope(|scope| {
                            let hook = scope.create_function_mut(|lua, ()| {
                                let cam_rel = lua
                                    .globals()
                                    .get::<mlua::Table>("__rs_user_game_settings")
                                    .ok()
                                    .and_then(|t| t.get::<Value>("RotationType").ok())
                                    .and_then(|v| match v {
                                        Value::UserData(ud) => ud.borrow::<LEnumItem>().ok().map(|e| e.name.clone()),
                                        _ => None,
                                    })
                                    .as_deref()
                                    == Some("CameraRelative");
                                if !cam_rel {
                                    return Ok(());
                                }
                                let Some(&local_player) = map.s2c.get(&player) else {
                                    return Ok(());
                                };
                                if let Some(mut w) = rt.world_mut() {
                                    let heading = {
                                        let d = w.d();
                                        d.workspace()
                                            .and_then(|ws| match d.prop(ws, "CurrentCamera") {
                                                Some(Variant::Ref(c)) if c.is_some() && d.exists(c) => Some(c),
                                                _ => None,
                                            })
                                            .and_then(|cam| {
                                                let cf = rustudio_render::scene::xform_of(d, cam)?;
                                                let focus = match d.prop(cam, "Focus") {
                                                    Some(Variant::CFrame(f)) => Some(Xform::from_cframe(&f)),
                                                    _ => None,
                                                };
                                                let diff = focus
                                                    .map(|f| f.pos - cf.pos)
                                                    .filter(|v| v.x.abs() + v.z.abs() > 1e-4);
                                                Some(diff.unwrap_or(-cf.rot.z_axis))
                                            })
                                            .filter(|l| l.x.abs() + l.z.abs() >= 1e-4)
                                    };
                                    if let Some(look) = heading {
                                        let yaw = rustudio_physics::humanoid::yaw_of_look(look);
                                        let world = &mut *w;
                                        if let Some(cd) = world.doc.as_mut() {
                                            apply_guest_camera_yaw_in_doc(
                                                cd,
                                                local_player,
                                                &world.humanoid_states,
                                                yaw,
                                                Some((client_joints, &map.c2s)),
                                            );
                                        }
                                    }
                                }
                                Ok(())
                            })?;
                            run_bound.call::<()>((d_val(), hook))
                        });
                    } else {
                        let _ = run_bound.call::<()>(d_val());
                    }
                }
                if let Some(mut w) = rt.world_mut() {
                    w.hold_events = true;
                    w.tweens_stepped_in_render = true;
                }
                let _ = rustudio_engine::runtime::domains::anim::step_tweens_now(&rt.lua, dt as f64);
                let held_tween = rt
                    .world_mut()
                    .map(|mut w| {
                        w.hold_events = false;
                        std::mem::take(&mut w.held_events)
                    })
                    .unwrap_or_default();
                rustudio_engine::runtime::domains::gui_input::restyle_dt(&rt.lua, dt as f64);
                rustudio_engine::runtime::domains::services::deliver_client_msg_out(&rt.lua, Some(early_mark));
                rustudio_engine::runtime::domains::services::set_in_msg_out(&rt.lua, true);
                rt.dispatch_rounds(1);
                rustudio_engine::runtime::domains::services::set_in_msg_out(&rt.lua, false);
                rt.fire(rs, "RenderStepped", vec![d_val()]);
                rt.fire(rs, "PreRender", vec![d_val()]);
                if !held_tween.is_empty() {
                    if let Some(mut w) = rt.world_mut() {
                        w.events.extend(held_tween);
                    }
                }
                rustudio_engine::runtime::domains::gui_input::flush_style_signals(&rt.lua);
                rt.dispatch();
                // (the CurrentCamera gets the window once the PreRender
                // handlers ran; its Changed handlers run next: REE
                // camera_current_screen "preRender: New Changed ViewportSize")
                if matches!(rustudio_engine::runtime::domains::world::render_step(&rt.lua), Ok(true)) {
                    rt.dispatch();
                }
                rustudio_engine::runtime::domains::services::deliver_client_msg_out(&rt.lua, None);
                rustudio_engine::runtime::domains::services::set_in_msg_out(&rt.lua, true);
                rt.dispatch();
                rustudio_engine::runtime::domains::services::set_in_msg_out(&rt.lua, false);
                if let Some(mut w) = rt.world_mut() {
                    w.tweens_stepped_in_render = false;
                }
                if let (Some(t), Some(mut w)) = (saved_time, rt.world_mut()) {
                    w.time = t;
                }
                drop(render_float);
                // (its legacy queue, and the WaitForChild waits ended by
                // then, resume at its receive point: `receive_point`)
            }
            if let Some(mut w) = rt.world_mut() {
                w.realtime = realtime;
            }
        });
        if max_tb_seq > 0 {
            if let Some(s) = self.play.as_mut() {
                s.game.tb_ack_seq = s.game.tb_ack_seq.max(max_tb_seq);
            }
        }
        drop(lua_sc);
        if let Some((seat, cseat)) = vehicle_seat {
            self.replicate_vehicle_seat(seat, cseat);
        }
        self.replicate_owner_props(false);
        self.fire_server_gui_buttons(server_buttons);
        let req = rustudio_core::bench::scope("p6c_requests");
        self.game_requests(Side::Client);
        self.read_client_input_state();
        if mode == RunMode::Play && studio_path() {
            self.hum_face_camera();
        }
        self.sync_client_animator_tracks(false);
        drop(req);
        if !peer_proxy {
            let _cj = rustudio_core::bench::scope("p6d_client_joints");
            if let Some(s) = self.play.as_mut() {
                if let Some(cd) = s.other_doc.as_mut() {
                    s.client_joints.solve(cd, &s.map.c2s);
                }
            }
            self.pose_client_rejoined();
        }
        let _cp = rustudio_core::bench::scope("p6e_client_physics");
        let mut client_fallen_signals: Vec<(Ref, Ref, Vec<Ref>)> = Vec::new();
        if let Some(s) = self.play.as_mut() {
            let already_stepped = std::mem::take(&mut s.client_sim_stepped_pre);
            let client_hum_part = |r: Ref| {
                s.client_sim
                    .physics()
                    .is_some_and(|p| p.hums.of_part.contains_key(&r))
            };
            let own: HashSet<Ref> =
                s.physics.skip.iter().filter_map(|r| s.map.s2c.get(r).copied()).collect();
            let mut vel: Vec<(Ref, glam::Vec3)> = match s.client.as_mut().and_then(|c| c.world.as_mut()) {
                Some(w) => {
                    if let Some(writes) = &mut w.guest_writes {
                        if let Some(cd) = &s.other_doc {
                            use rustudio_physics::physics::live;
                            let mapped = |r| {
                                s.map.c2s.contains_key(&r)
                                    && !s.client_sim.delegated(r)
                                    && !s.client_sim.is_local_unanchored_part(r)
                                    && !client_hum_part(r)
                            };
                            for (r, v) in w.velocity_requests.extract_if(.., |(r, _)| mapped(*r)) {
                                let (base, additive) = match w.velocity_write_bases.get(&r).copied().flatten() {
                                    Some((b, add)) => (Some(b), add),
                                    None => (None, false),
                                };
                                writes.linear.push((r, v, base, additive));
                            }
                            w.velocity_write_bases.retain(|r, _| !mapped(*r));
                            writes.angular.extend(live::take_spin_sets_of(cd.id, mapped).into_iter().map(|(r, v)| (r, v, false)));
                            writes.angular.extend(live::take_spins_of(cd.id, mapped).into_iter().map(|(r, v)| (r, v, true)));
                        }
                    }
                    if already_stepped {
                        // `client_sim` already stepped between PreSimulation and PostSimulation
                        // on this frame; preserve any Heartbeat / InputBegan / RenderStepped
                        // velocity writes targeting the local character, delegated bodies, or
                        // client-local parts for next frame's pre-PostSimulation step.
                        return;
                    }
                    let (keep, take) = std::mem::take(&mut w.velocity_requests)
                        .into_iter()
                        .partition(|(r, _)| own.contains(r));
                    w.velocity_requests = keep;
                    take
                }
                None => Vec::new(),
            };
            if already_stepped {
                return;
            }
            // (Keep existing fallback block below when client_sim did not step in pre-sim.)
            let player = s.player;
            let owners = s.server.as_ref().and_then(|x| x.world.as_ref()).map(|w| &w.network_owners);
            if let Some(owners) = owners.filter(|_| player.is_some() && !s.authority.server && s.physics.has_loose_assemblies()) {
                let owns = |root: &Ref| owners.owner(*root) == player;
                vel.retain(|&(r, v)| {
                    let Some(&sr) = s.map.c2s.get(&r) else { return true };
                    let Some(parts) = s.physics.loose_members(sr) else { return true };
                    if parts.iter().any(owns) {
                        s.physics.set_velocity(sr, v);
                    }
                    false
                });
                if let Some(cid) = s.other_doc.as_ref().map(|d| d.id) {
                    // Consume every replicated loose body's spin request now.
                    // A non-owner's impulse must not survive a later handoff.
                    let pick = |r: Ref| s.map.c2s.get(&r).is_some_and(|sr| s.physics.loose_members(*sr).is_some());
                    let sets = rustudio_physics::physics::live::take_spin_sets_of(cid, pick);
                    let adds = rustudio_physics::physics::live::take_spins_of(cid, pick);
                    for (r, w, add) in sets.into_iter().map(|(r, w)| (r, w, false)).chain(adds.into_iter().map(|(r, w)| (r, w, true))) {
                        let sr = s.map.c2s[&r];
                        if s.physics.loose_members(sr).is_some_and(|parts| parts.iter().any(owns)) {
                            s.physics.set_spin(sr, w, add);
                        }
                    }
                }
            }
            let linked = studio_path() && s.physics.link_active() && s.client_count <= 1;
            if linked {
                let kicks = s.physics.link_kicks();
                let bodies = s.physics.link_bodies();
                s.client_sim.kick(&kicks, &bodies);
            }
            if let Some(cd) = s.other_doc.as_mut() {
                let out = s.client_sim.step(&s.physics, &self.doc, cd, &s.map.s2c, &s.map.c2s, &vel, dt);
                if linked {
                    let motion = s.client_sim.link_motion();
                    s.physics.link_note_motion(&motion, dt);
                }
                let can_touch = |r: Ref| !matches!(cd.prop(r, "CanTouch"), Some(Variant::Bool(false)));
                s.client_touches
                    .extend(out.touches.into_iter().filter(|(a, b, _)| can_touch(*a) && can_touch(*b)));
                let (c_sigs, _) = unparent_fallen_parts(cd, &out.fallen);
                client_fallen_signals.extend(c_sigs);
                if s.client_sim.has_bodies() {
                    rustudio_physics::physics::live::mirror(server_doc_id, cd.id, &s.map.s2c);
                    let own = s.client_sim.own_motion(&s.map.c2s);
                    rustudio_physics::physics::live::overlay_spins(cd.id, own.into_iter().map(|(r, m)| (r, (m.1, m.2))));
                }
            }
        }
        for (r, old, below) in client_fallen_signals {
            self.with_side(Side::Client, |rt, _, _| rt.notify_parent(r, old, Ref::none(), below));
        }
    }


    /// Runs a Luau chunk on one side of the Play session (test harness);
    /// its prints go to Output like a script's. Returns an error message.
    pub fn run_luau(&mut self, side: Side, code: &str) -> Option<String> {
        self.run_luau_as(side, code, rustudio_engine::runtime::security::COMMAND)
    }

    /// Runs a Luau chunk on client `client_idx` (`0..client_count`) at COMMAND
    /// identity (multi-client tests and Command Bar).
    pub fn run_luau_client(&mut self, client_idx: usize, code: &str) -> Option<String> {
        self.run_luau_client_as(client_idx, code, rustudio_engine::runtime::security::COMMAND)
    }

    /// Runs a Luau chunk on client `client_idx` at identity `id`.
    pub fn run_luau_client_as(&mut self, client_idx: usize, code: &str, id: u8) -> Option<String> {
        if self.play_thread.is_some() {
            return self.threaded_luau_client(client_idx, code, id);
        }
        let count = self.play.as_ref().map(|p| p.client_count).unwrap_or(0);
        if client_idx >= count {
            return Some(format!(
                "client:{} does not exist ({count} active; start with --clients {})",
                client_idx + 1,
                client_idx + 1
            ));
        }
        self.server_front();
        self.swap_client(client_idx);
        let r = self.run_luau_as_active_client(code, id);
        self.shown_front();
        r
    }

    /// Runs a Luau chunk on the currently active client slot (caller MUST
    /// already have `server_front()` active).
    fn run_luau_as_active_client(&mut self, code: &str, id: u8) -> Option<String> {
        self.with_side(Side::Client, |rt, _, _| {
            let out = rustudio_engine::runtime::security::with_main_identity(&rt.lua, id, || {
                let env = rustudio_engine::globals_parity::harness_env(&rt.lua)?;
                let f = rt.lua.load(code).set_name("=harness").set_environment(env).into_function()?;
                let th = rustudio_engine::runtime::domains::assets_cloud::scene::create_thread(&rt.lua, f)?;
                th.resume::<mlua::MultiValue>(()).map(|_| ())
            })
            .err()
            .map(|e| rustudio_engine::runtime::describe_error(&e));
            rt.dispatch();
            out
        })
        .flatten()
    }

    /// `run_luau` at identity `id` (the in-game menu runs as a CoreScript).
    pub fn run_luau_as(&mut self, side: Side, code: &str, id: u8) -> Option<String> {
        if self.play_thread.is_some() {
            return self.threaded_luau(side, code, id);
        }
        // Direct (unthreaded) Play: edits the editor made since the last
        // frame go first; the chunk's own writes then leave the shown
        // DataModel's marks as a frame's scripts do (play_tick), so the next
        // frame doesn't take them for editor edits and fire their Changed a
        // second time (REE value_changed_order, client: the first IntValue's
        // events twice). The Play worker's game takes no editor edits from its
        // marks: they are what it publishes to the view (`Publication`).
        let direct = !self.is_play_worker_game;
        if direct {
            self.flush_direct_editor_edits();
        }
        self.server_front();
        let r = self.with_side(side, |rt, _, _| {
            // The given identity, for this chunk and what it spawns.
            let _flush = rustudio_engine::float_mode::FloatFlushGuard::enter();
            let out = rustudio_engine::runtime::security::with_main_identity(&rt.lua, id, || {
                // Scripts' _G and shared, with every host global.
                let env = rustudio_engine::globals_parity::harness_env(&rt.lua)?;
                // As a thread, like the Studio command bar: the chunk may
                // yield (task.wait), and its errors still come back here.
                let f = rt.lua.load(code).set_name("=harness").set_environment(env).into_function()?;
                let th = rustudio_engine::runtime::domains::assets_cloud::scene::create_thread(&rt.lua, f)?;
                th.resume::<mlua::MultiValue>(()).map(|_| ())
            })
            .err()
            .map(|e| rustudio_engine::runtime::describe_error(&e));
            rt.dispatch();
            out
        });
        self.shown_front();
        if direct && self.play.is_some() {
            let _ = self.doc.marks_for(rustudio_core::doc::Reader::RenderSnapshot);
        }
        r.flatten()
    }

    /// The chat button state and free rectangle of the client's top bar.
    pub(crate) fn play_topbar(&self) -> (bool, Option<rustudio_engine::ltypes::LRect>) {
        let Some(s) = self.play.as_ref() else {
            return (true, None);
        };
        if let Some(view) = s.presentation.as_ref() {
            return (view.chat_on, view.topbar_inset);
        }
        s.client
            .as_ref()
            .and_then(|c| c.world.as_ref())
            .map_or((true, None), |w| (!w.core_gui_off.contains("Chat"), w.topbar_inset))
    }

    #[cfg(target_arch = "wasm32")]
    pub fn queue_play_side(
        &mut self,
        side: Side,
        run: impl FnOnce(&Runtime, Option<&Document>, &mut RepMap) + Send + 'static,
    ) {
        self.with_play_side(side, run);
    }

    /// `with_side` from outside the Play tick (the editor's UI, the plugin
    /// host): the server is put in front first and the shown side back
    /// after, so each side's runtime gets its own DataModel whichever side
    /// the editor shows.
    pub fn with_play_side<R>(
        &mut self,
        side: Side,
        f: impl FnOnce(&Runtime, Option<&Document>, &mut RepMap) -> R,
    ) -> Option<R> {
        self.server_front();
        let r = self.with_side(side, f);
        self.shown_front();
        r
    }

    /// The Play session's sides (server, and the client in Play).
    pub fn play_sides(&self) -> Vec<Side> {
        match self.play.as_ref() {
            Some(s) if s.mode == RunMode::Play => vec![Side::Server, Side::Client],
            Some(_) => vec![Side::Server],
            None => Vec::new(),
        }
    }

    /// A side's Lua state between frames (read its app data; don't call
    /// into the runtime with it).
    pub fn play_side_lua(&self, side: Side) -> Option<&mlua::Lua> {
        let s = self.play.as_ref()?;
        match side {
            Side::Server => s.server.as_ref().map(|server| &server.runtime.lua),
            Side::Client => s.client.as_ref().map(|c| &c.runtime.lua),
        }
    }

    /// A side's DataModel between frames (the shown one is `self.doc`).
    pub fn play_side_doc_mut(&mut self, side: Side) -> Option<&mut Document> {
        let s = self.play.as_mut()?;
        if s.showing == side {
            Some(&mut self.doc)
        } else {
            s.other_doc.as_mut()
        }
    }

    /// The other side's DataModel while playing (the one not shown).
    pub fn play_other_doc(&self) -> Option<&Document> {
        self.play.as_ref()?.other_doc.as_ref()
    }

    /// Completed physics world steps of the local Play session, or `None` when
    /// there is no session or its physics is in flight on another thread.
    pub fn play_sim_steps(&self) -> Option<u64> {
        if self.play_thread.is_some() {
            return self.threaded_sim_steps();
        }
        let s = self.play.as_ref()?;
        s.physics.sim_steps().or(s.last_sim_steps)
    }

    /// Status text for the toolbar / status bar.
    pub fn play_status(&self) -> Option<String> {
        if self.play_thread.is_some() {
            return self.threaded_status();
        }
        let s = self.play.as_ref()?;
        let what = if s.mode == RunMode::Play {
            "Playing"
        } else {
            "Running"
        };
        let ch = match &s.character {
            Some(c) if c.dead => " · respawning".to_string(),
            Some(c) => {
                let h = if s.showing == Side::Server {
                    self.humanoid_f32(c.humanoid, "Health", 100.0)
                } else {
                    100.0
                };
                format!(" · {} · health {h:.0}", c.state.enum_name())
            }
            None => String::new(),
        };
        let side = if s.client.is_some() {
            let label = match s.showing {
                Side::Server => "Server".to_string(),
                Side::Client => s.client_label(s.viewed_client),
            };
            if s.client_count > 1 {
                format!(" · {} clients · viewing {label}", s.client_count)
            } else {
                format!(" · viewing {label}")
            }
        } else {
            String::new()
        };
        Some(format!("{what} {:.1} s{ch}{side}", s.time))
    }
}

/// `RUSTUDIO_FEEL_TRACE` is set (the per-frame FEELR lines, with RUSTUDIO_LOG_TEE).
fn feel_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUSTUDIO_FEEL_TRACE").is_some())
}

fn script_enabled(d: &Document, r: Ref) -> bool {
    !matches!(d.prop(r, "Disabled"), Some(Variant::Bool(true)))
        && !matches!(d.prop(r, "Enabled"), Some(Variant::Bool(false)))
}

/// The player's character Humanoid properties its client sends to the
/// server (`Game::replicate_owner_props`).
const OWNER_HUMANOID_PROPS: &[&str] = &["MoveDirection", "Jump", "Sit"];

/// What an owner-sent property reads before anything set it.
fn owner_prop_default(name: &str) -> Variant {
    match name {
        "MoveDirection" => Variant::Vector3(rbx_dom_weak::types::Vector3::new(0.0, 0.0, 0.0)),
        _ => Variant::Bool(false),
    }
}

/// Rotates the guest's local character root in `cd` to match `cam_yaw` when
/// `CameraRelative` (shift-lock / first-person) is active, without recording a
/// script teleport in `guest_writes`. When `client_joints` is provided, solves
/// character joints and any external client-only welded assemblies immediately.
fn apply_guest_camera_yaw_in_doc(
    cd: &mut Document,
    local_player: Ref,
    humanoid_states: &HashMap<Ref, &'static str>,
    cam_yaw: f32,
    client_joints: Option<(&mut rustudio_physics::client_joints::ClientJoints, &rustudio_core::RefMap)>,
) -> bool {
    if !cam_yaw.is_finite() {
        return false;
    }
    let Some(Variant::Ref(model)) = cd.prop(local_player, "Character") else {
        return false;
    };
    if model.is_none() || !cd.exists(model) {
        return false;
    }
    let Some(hum) = cd.find_child(model, "Humanoid") else {
        return false;
    };
    let Some(root) = cd.find_named(model, "HumanoidRootPart").or_else(|| match cd.prop(model, "PrimaryPart") {
        Some(Variant::Ref(r)) if r.is_some() && cd.exists(r) => Some(r),
        _ => None,
    }) else {
        return false;
    };
    let health = rustudio_render::scene::f32_of(cd.prop(hum, "Health")).unwrap_or(100.0);
    if health <= 0.0 {
        return false;
    }
    if matches!(cd.prop(hum, "SeatPart"), Some(Variant::Ref(r)) if r.is_some() && cd.exists(r)) {
        return false;
    }
    if matches!(cd.prop(hum, "Sit"), Some(Variant::Bool(true)))
        || matches!(cd.prop(hum, "PlatformStand"), Some(Variant::Bool(true)))
        || matches!(cd.prop(hum, "AutoRotate"), Some(Variant::Bool(false)))
        || matches!(cd.prop(hum, "EvaluateStateMachine"), Some(Variant::Bool(false)))
    {
        return false;
    }
    let state = humanoid_states.get(&hum).copied();
    if matches!(state, Some("Dead" | "Seated" | "PlatformStanding" | "Ragdoll" | "Physics")) {
        return false;
    }
    if matches!(cd.prop(root, "Anchored"), Some(Variant::Bool(true)))
        || rustudio_engine::runtime::domains::world::part::with_graph(cd, |g| g.grounded(cd, root))
    {
        return false;
    }
    let Some(root_xf) = rustudio_render::scene::xform_of(cd, root) else {
        return false;
    };
    if state == Some("Swimming") && root_xf.rot.y_axis.y < 0.7 {
        return false;
    }
    let facing = -root_xf.rot.z_axis;
    if facing.x.abs() + facing.z.abs() < 1e-4 {
        return false;
    }
    let delta = rustudio_physics::humanoid::wrap(cam_yaw - rustudio_physics::humanoid::yaw_of_look(facing));
    if delta.abs() < 1e-5 {
        return false;
    }
    let new_xf = Xform {
        pos: root_xf.pos,
        rot: glam::Mat3::from_rotation_y(delta) * root_xf.rot,
    };
    let cframe_key = rustudio_core::ukey!("CFrame");
    if let Some(inst) = cd.dom.get_by_ref_mut(root) {
        inst.properties.insert(cframe_key, Variant::CFrame(new_xf.to_cframe()));
    }
    cd.mark_prop(root, cframe_key);
    if let Some((cj, c2s)) = client_joints {
        cj.set_own_root(Some(root));
        cj.solve(cd, c2s);
    }
    true
}

/// LocalScripts (and RunContext=Client Scripts) under the given client instances.
/// What a character spawn leaves in PlayerGui: a LayerCollector (ScreenGui,
/// BillboardGui, SurfaceGui) with ResetOnSpawn false. Everything else there
/// goes (measured in Studio Play, a script's Folder too).
fn kept_on_spawn(d: &Document, r: Ref) -> bool {
    d.class_of(r).is_some_and(|c| doc::is_a(&c, "LayerCollector"))
        && matches!(d.prop(r, "ResetOnSpawn"), Some(Variant::Bool(false)))
}

/// Starts, on threads of their own, what Play's client waits on as its
/// CoreScripts start (the decoded patch and their first web answers), so a
/// Play started later finds them ready: while a window makes its GPU device
/// or a place opens. Nothing when Play would run no CoreScripts; a path
/// already started is not started again.
#[cfg(not(target_arch = "wasm32"))]
pub fn prefetch_for_play() {
    static STARTED: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);
    if !rustudio_core::rustudio_settings::core_scripts() {
        return;
    }
    let Some(path) = rustudio_core::core_scripts::patch_path() else { return };
    let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if started.as_ref() == Some(&path) {
        return;
    }
    *started = Some(path.clone());
    rustudio_core::core_scripts::prefetch(path);
    let _ = rustudio_core::client_flags::load();
    rustudio_engine::runtime::domains::services::prefetch_for_core_scripts();
}

/// What `load_core_scripts` made for the client, carried to the join.
type CoreScriptsLoad = Option<Result<(rustudio_core::core_scripts::Installed, String), String>>;

/// Whether Play's clients run Roblox's CoreScripts.
pub(crate) fn runs_core_scripts() -> bool {
    use rustudio_core::{core_scripts, rustudio_settings};
    rustudio_settings::core_scripts() && (core_scripts::patch_path().is_some() || rustudio_settings::core_scripts_forced())
}

/// Puts Studio's data model patch in the client's DataModel
/// (core_scripts::install). Returns what to start and a line for Output.
fn init_client_core_scripts(cdoc: &mut Document) -> CoreScriptsLoad {
    if runs_core_scripts() {
        // Populate Stats.PerformanceStats with native StatsItem children
        // (not creatable via Instance.new) for DevConsole & PerformanceStats.
        let root = cdoc.dom.root_ref();
        let stats = cdoc.find_child(root, "Stats").unwrap_or_else(|| {
            cdoc.dom
                .insert(root, InstanceBuilder::new("Stats").with_name("Stats"))
        });
        let perf = cdoc
            .dom
            .get_by_ref(stats)
            .and_then(|s| {
                s.children()
                    .iter()
                    .copied()
                    .find(|c| cdoc.dom.get_by_ref(*c).is_some_and(|i| i.name == "PerformanceStats"))
            })
            .unwrap_or_else(|| {
                cdoc.dom
                    .insert(stats, InstanceBuilder::new("Folder").with_name("PerformanceStats"))
            });
        for n in [
            "Memory", "CPU", "GPU", "NetworkSent", "NetworkReceived", "Ping",
            "MaxMemory", "MaxCPU", "MaxGPU", "MaxNetworkSent", "MaxNetworkReceived", "MaxPing",
        ] {
            let exists = cdoc.dom.get_by_ref(perf).is_some_and(|p| {
                p.children()
                    .iter()
                    .any(|c| cdoc.dom.get_by_ref(*c).is_some_and(|i| i.name == n))
            });
            if !exists {
                cdoc.dom.insert(
                    perf,
                    InstanceBuilder::new("StatsItem")
                        .with_name(n)
                        .with_property("DisplayName", rbx_dom_weak::types::Variant::String(n.into())),
                );
            }
        }
        Some(load_core_scripts(cdoc))
    } else {
        None
    }
}

fn load_core_scripts(cdoc: &mut Document) -> Result<(rustudio_core::core_scripts::Installed, String), String> {
    let path = rustudio_core::core_scripts::patch_path().ok_or_else(|| {
        format!("CoreScripts: no {} in the Studio install", rustudio_core::core_scripts::PATCH)
    })?;
    // Roblox's served client flags pick the CoreScripts' UI variants
    // (client_flags.rs).
    let flags = rustudio_core::client_flags::load();
    let t0 = rustudio_core::time::Instant::now();
    let (installed, cached) =
        rustudio_core::core_scripts::install_cached(cdoc, &path).map_err(|e| format!("CoreScripts: {e}"))?;
    let note = format!(
        "CoreScripts: {} modules and {} CoreScripts from {} ({} ms, {}); {flags}",
        installed.modules.len(),
        installed.scripts.len(),
        path.display(),
        t0.elapsed().as_millis(),
        if cached { "cached" } else { "decoded" }
    );
    rustudio_core::load_trace::mark("play: core scripts installed");
    Ok((installed, note))
}

fn client_scripts(cd: &Document, under: &[Option<Ref>]) -> Vec<Ref> {
    let mut out = Vec::new();
    for u in under.iter().flatten() {
        for i in cd.dom.descendants_of(*u) {
            let client_script = i.class == "Script"
                && rustudio_render::scene::enum_u32(cd.prop(i.referent(), "RunContext")) == Some(2);
            if (i.class == "LocalScript" || client_script) && script_enabled(cd, i.referent()) {
                out.push(i.referent());
            }
        }
    }
    out
}

/// The character's pose: capsule → HumanoidRootPart → Motor6D chain, each
/// joint turned by its Motor6D.Transform.
fn character_pose(ch: &Character, transforms: &HashMap<Ref, Xform>) -> Vec<(Ref, Xform)> {
    let rot = Mat3::from_rotation_y(ch.yaw) * Mat3::from_rotation_x(ch.pitch);
    let root = Xform {
        pos: ch.body.pos + Vec3::Y * ch.root_lift,
        rot,
    };
    ch.rig.solve(root, transforms)
}

/// The Humanoid controller's view of a character (round 22): its hip
/// (R6: the 2-stud legs), root size and the box its torso, head and
/// root fill in the root's frame, from the root's bottom up (Studio's limbs
/// don't collide; anything under the root's bottom is the floor rays' job).
fn hum_shape(doc: &Document, model: Ref, root_lift: f32) -> rustudio_physics::physics::HumShape {
    let root = doc.find_named(model, "HumanoidRootPart");
    let root_xf = root.and_then(|r| rustudio_render::scene::xform_of(doc, r));
    let size = root.and_then(|r| rustudio_render::scene::vec3_of(doc.prop(r, "Size"))).unwrap_or(Vec3::new(2.0, 2.0, 1.0));
    let hip = rig::root_height(doc, model) - size.y * 0.5;
    let mut lo = -size * 0.5;
    let mut hi = size * 0.5;
    for inst in doc.dom.descendants_of(model) {
        if !doc::is_a(&inst.class, "BasePart") {
            continue;
        }
        let r = inst.referent();
        let s = rustudio_render::scene::vec3_of(doc.prop(r, "Size")).unwrap_or(Vec3::ONE);
        if !matches!(inst.name.as_str(), "UpperTorso" | "LowerTorso" | "Torso" | "Head") {
            continue;
        }
        let (Some(rx), Some(px)) = (root_xf, rustudio_render::scene::xform_of(doc, r)) else { continue };
        let inv = rx.rot.transpose();
        for i in 0..8 {
            let c = Vec3::new(
                if i & 1 == 0 { -s.x } else { s.x },
                if i & 2 == 0 { -s.y } else { s.y },
                if i & 4 == 0 { -s.z } else { s.z },
            ) * 0.5;
            let w = px.pos + px.rot * c;
            let l = inv * (w - rx.pos);
            lo = lo.min(l);
            hi = hi.max(l);
        }
    }
    // From the root's bottom up, whatever hangs lower.
    lo.y = -size.y * 0.5;
    let mut mass = 0.0f32;
    let mut parts = 0u32;
    for inst in doc.dom.descendants_of(model) {
        if doc::is_a(&inst.class, "BasePart") {
            parts += 1;
            if let Some(s) = rustudio_render::scene::vec3_of(doc.prop(inst.referent(), "Size")) {
                mass += s.x * s.y * s.z * mech::PART_DENSITY;
            }
        }
    }
    let r6 = doc.find_named(model, "UpperTorso").is_none() && doc.find_named(model, "Torso").is_some();
    rustudio_physics::physics::HumShape { hip, root_size: size, box_lo: lo, box_hi: hi, root_lift, mass, parts, r6 }
}

/// RUSTUDIO_SOLVER=studio (or studio-nextgen): the Play-side changes that came with the
/// Studio solver port (client-owned assemblies' script velocities, shift lock's turn
/// before the frame is drawn) apply; the default rapier path keeps its old behaviour.
fn studio_path() -> bool {
    rustudio_physics::solver::kind() != rustudio_physics::solver::SolverKind::Rapier
}

impl Game {
    /// The parts whose touches a script hears, on either side (`World::touch_refs`):
    /// the part itself, or every part of a character whose Humanoid.Touched is heard
    /// (rig.rs `fire_humanoid_touched`: the model's direct BasePart children). Given to
    /// the physics when a side's set grew.
    fn sync_touch_interest(&mut self) {
        let Some(s) = self.play.as_mut() else { return };
        let Some(server) = s.server.as_ref() else { return };
        let srev = server.with_world(|w| w.touch_rev).unwrap_or(0);
        let clients = std::iter::once((s.client.as_ref(), s.other_doc.as_ref(), &s.map))
            .chain(s.client_slots.iter().flatten().map(|slot| (slot.side.as_ref(), slot.doc.as_ref(), &slot.map)));
        let crev = clients.clone().filter_map(|(side, _, _)| side?.with_world(|w| w.touch_rev))
            .fold(0u64, u64::wrapping_add);
        if s.touch_seen == Some((srev, crev)) {
            return;
        }
        s.touch_seen = Some((srev, crev));
        let mut parts: rustc_hash::FxHashSet<Ref> = Default::default();
        let mut add = |d: &Document, r: Ref, map: Option<&RepMap>| {
            let mut insert = |part| {
                parts.insert(part);
                if let Some(sr) = map.and_then(|m| m.c2s.get(&part)) {
                    parts.insert(*sr);
                }
            };
            let Some(i) = d.dom.get_by_ref(r) else { return };
            insert(r);
            if i.class == "Humanoid" {
                if let Some(model) = d.dom.get_by_ref(i.parent()) {
                    for &c in model.children() {
                        if d.dom.get_by_ref(c).is_some_and(|ci| doc::is_a(&ci.class, "BasePart")) {
                            insert(c);
                        }
                    }
                }
            }
        };
        server.with_world(|w| {
            for &r in &w.touch_refs {
                add(&self.doc, r, None);
            }
        });
        for (side, doc, map) in clients {
            if let (Some(side), Some(doc)) = (side, doc) {
                side.with_world(|w| {
                    for &r in &w.touch_refs {
                        add(doc, r, Some(map));
                    }
                });
            }
        }
        // Workspace loose Tool handles and team-changing SpawnLocations:
        // Roblox handles both on character touch even when no Lua script
        // connected `Touched`. Maintained via a filtered ClassIndex instead of
        // walking all Workspace descendants.
        s.touch_index
            .update(&mut self.doc, |c| c == "SpawnLocation" || doc::is_a(c, "Tool"));
        if let Some(ws) = self.doc.workspace() {
            for &r in s.touch_index.list() {
                if !self.doc.is_ancestor(ws, r) {
                    continue;
                }
                let Some(inst) = self.doc.dom.get_by_ref(r) else {
                    continue;
                };
                if inst.class == "SpawnLocation"
                    && !matches!(self.doc.prop(r, "Enabled"), Some(Variant::Bool(false)))
                    && matches!(self.doc.prop(r, "AllowTeamChangeOnTouch"), Some(Variant::Bool(true)))
                    && matches!(self.doc.prop(r, "Neutral"), Some(Variant::Bool(false)))
                {
                    parts.insert(r);
                    continue;
                }
                if !doc::is_a(&inst.class, "Tool") {
                    continue;
                }
                let parent = inst.parent();
                let held_by_character = self
                    .doc
                    .dom
                    .get_by_ref(parent)
                    .filter(|p| doc::is_a(&p.class, "Model"))
                    .is_some_and(|m| {
                        m.children().iter().any(|c| {
                            self.doc
                                .class_of(*c)
                                .is_some_and(|k| doc::is_a(&k, "Humanoid"))
                        })
                    });
                if held_by_character {
                    continue;
                }
                if let Some(handle) = inst.children().iter().copied().find(|c| {
                    self.doc
                        .dom
                        .get_by_ref(*c)
                        .is_some_and(|i| i.name == "Handle" && doc::is_a(&i.class, "BasePart"))
                }) {
                    parts.insert(handle);
                }
            }
        }
        s.physics.set_touch_interest(parts);
    }
}

/// One mouse-as-touch event for the client's scripts (library.luau
/// __rs_touch_event): positions as flat x, y lists.
fn fire_touch_event(rt: &Runtime, e: &crate::touch::TouchEvent, gpe: bool) {
    use crate::touch::{GestureState, TouchEvent as T};
    let lua = &rt.lua;
    let s = |x: &str| Value::String(lua.create_string(x).expect("lua string"));
    let n = |x: f32| Value::Number(f64::from(x));
    let list = |ps: &[egui::Pos2]| -> Value {
        match lua.create_sequence_from(ps.iter().flat_map(|p| [f64::from(p.x), f64::from(p.y)])) {
            Ok(t) => Value::Table(t),
            Err(_) => Value::Nil,
        }
    };
    let pair = |v: egui::Vec2| -> Value {
        match lua.create_sequence_from([f64::from(v.x), f64::from(v.y)]) {
            Ok(t) => Value::Table(t),
            Err(_) => Value::Nil,
        }
    };
    let st = |g: &GestureState| s(match g {
        GestureState::Begin => "Begin",
        GestureState::Change => "Change",
        GestureState::End => "End",
    });
    let nil = Value::Nil;
    let args = match e {
        T::Began { id, pos } => vec![s("Began"), rustudio_engine::lua_int(*id as i64), n(pos.x), n(pos.y), n(0.0), n(0.0), Value::Boolean(gpe)],
        T::Moved { id, pos, delta } => vec![s("Moved"), rustudio_engine::lua_int(*id as i64), n(pos.x), n(pos.y), n(delta.x), n(delta.y), Value::Boolean(gpe)],
        T::Ended { id, pos } => vec![s("Ended"), rustudio_engine::lua_int(*id as i64), n(pos.x), n(pos.y), n(0.0), n(0.0), Value::Boolean(gpe)],
        T::Tap { positions } => vec![s("Tap"), nil.clone(), nil.clone(), nil.clone(), nil.clone(), nil.clone(), Value::Boolean(gpe), list(positions)],
        T::LongPress { positions, state } => vec![s("LongPress"), nil.clone(), nil.clone(), nil.clone(), nil.clone(), nil.clone(), Value::Boolean(gpe), list(positions), st(state)],
        T::Pan { positions, translation, velocity, state } => vec![s("Pan"), nil.clone(), nil.clone(), nil.clone(), nil.clone(), nil.clone(), Value::Boolean(gpe), list(positions), pair(*translation), pair(*velocity), st(state)],
        T::Swipe { direction, touches } => vec![s("Swipe"), nil.clone(), nil.clone(), nil.clone(), nil.clone(), nil.clone(), Value::Boolean(gpe), s(&format!("{direction:?}")), rustudio_engine::lua_int(*touches as i64)],
        T::Pinch { positions, scale, velocity, state } => vec![s("Pinch"), nil.clone(), nil.clone(), nil.clone(), nil.clone(), nil.clone(), Value::Boolean(gpe), list(positions), n(*scale), n(*velocity), st(state)],
        T::Rotate { positions, rotation, velocity, state } => vec![s("Rotate"), nil.clone(), nil.clone(), nil.clone(), nil.clone(), nil.clone(), Value::Boolean(gpe), list(positions), n(*rotation), n(*velocity), st(state)],
    };
    rt.spawn_global("__rs_touch_event", args);
}

#[cfg(test)]
mod client_start_order_tests {
    use crate::game::Game;
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_engine::runtime::{RunMode, Side};

    #[test]
    fn realtime_peer_publication_preserves_the_viewed_client() {
        let mut game = Game::new(None);
        game.start_play_joined();
        let play = game.play.as_ref().unwrap();
        assert_eq!(play.showing, Side::Client);
        let client = game.doc.id;
        let server = play.other_doc.as_ref().unwrap().id;
        assert_ne!(client, server);
        let mut published = false;
        game.step_play_with_pre_physics(1.0 / 60.0, &mut (), &super::PlayKeyboard::focused(), true, |game, _| {
            published = true;
            assert_eq!(game.doc.id, client);
            game.server_front();
            assert_eq!(game.doc.id, server);
            game.shown_front();
        });
        assert!(published);
        assert_eq!(game.doc.id, client);
        assert_eq!(game.play.as_ref().unwrap().other_doc.as_ref().unwrap().id, server);
        game.wait_for_play_physics();
    }

    #[test]
    fn play_uses_workspace_signal_behavior_on_both_sides() {
        use super::SignalMode;
        use rbx_dom_weak::{types::Enum, ustr};

        let mut game = Game::new(None);
        let workspace = game.doc.workspace().unwrap();
        game.doc.dom.get_by_ref_mut(workspace).unwrap().properties.insert(
            ustr("SignalBehavior2"),
            Enum::from_u32(2).into(),
        );
        game.start_play_joined();
        let play = game.play.as_ref().unwrap();
        for side in [&play.server, &play.client] {
            let world = side.as_ref().unwrap().world.as_ref().unwrap();
            assert_eq!(world.signal_mode, SignalMode::Deferred);
        }
    }

    /// Studio's client connects once the server is running
    /// (mech::PLAY_JOIN_DELAY_S): the server's scripts get its first frames
    /// to themselves, and the client's first scripts see what they did.
    #[test]
    fn the_player_joins_after_the_server_has_run() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sss = game.doc.find_child(root, "ServerScriptService")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ServerScriptService").with_name("ServerScriptService")));
        game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", r#"
            task.wait()
            workspace:SetAttribute("Ready", true)
        "#.to_string()));
        let rf = game.doc.find_child(root, "ReplicatedFirst")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ReplicatedFirst").with_name("ReplicatedFirst")));
        game.doc.dom.insert(rf, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            _G.readyAtStart = workspace:GetAttribute("Ready")
        "#.to_string()));
        game.start_play(RunMode::Play, &mut (), false, None);
        assert!(game.play.as_ref().unwrap().player.is_none(), "no player before the server has run");
        let ctx = egui::Context::default();
        let mut frames = 0;
        while game.play.as_ref().unwrap().player.is_none() {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            frames += 1;
            assert!(frames < 60, "the player never joined");
        }
        let t = game.play.as_ref().unwrap().time;
        assert!(t >= rustudio_core::mech::PLAY_JOIN_DELAY_S && t < rustudio_core::mech::PLAY_JOIN_DELAY_S + 1.0 / 30.0, "joined at {t}");
        for _ in 0..3 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(game.run_luau(Side::Client, r#"assert(_G.readyAtStart == true, tostring(_G.readyAtStart))"#), None);
    }

    /// The client's Workspace.CurrentCamera exists from the moment its
    /// DataModel does, before the player joins (plugins and the first
    /// client scripts index it then [user report: Moon Animator 2, Blender
    /// Animations]), and the join keeps that one camera.
    #[test]
    fn the_client_camera_is_there_before_the_join() {
        let mut game = Game::new(None);
        game.start_play(RunMode::Play, &mut (), false, None);
        assert!(game.play.as_ref().unwrap().player.is_none(), "no player yet");
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local cam = workspace.CurrentCamera
                assert(cam ~= nil and cam:IsA("Camera") and cam.Parent == workspace, tostring(cam))
                _G.firstCamera = cam
            "#),
            None
        );
        let ctx = egui::Context::default();
        let mut frames = 0;
        while game.play.as_ref().unwrap().player.is_none() {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            frames += 1;
            assert!(frames < 60, "the player never joined");
        }
        for _ in 0..3 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local n = 0
                for _, d in workspace:GetDescendants() do
                    if d:IsA("Camera") then n += 1 end
                end
                assert(n == 1, "cameras: " .. n)
                assert(workspace.CurrentCamera == _G.firstCamera, "the join made another camera")
            "#),
            None
        );
    }

    #[test]
    fn run_context_client_scripts_start_once_after_initial_and_late_join() {
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        let root = game.doc.dom.root_ref();
        let rs = game.doc.find_child(root, "ReplicatedStorage").unwrap();
        let storage = game.doc.find_child(root, "ServerStorage").unwrap();
        let sss = game.doc.find_child(root, "ServerScriptService").unwrap();
        let pack = game.doc.find_child(root, "StarterPack").unwrap();
        let client = |name: &str| InstanceBuilder::new("Script")
            .with_name(name)
            .with_property("RunContext", rbx_dom_weak::types::Enum::from_u32(2))
            .with_property("Source", r#"
                local lp = game:GetService("Players").LocalPlayer
                if not lp or not lp:FindFirstChildOfClass("PlayerGui") then _G.early = script.Name end
                _G.starts = _G.starts or {}
                _G.starts[script] = (_G.starts[script] or 0) + 1
            "#.to_string());
        game.doc.dom.insert(rs, client("Existing"));
        game.doc.dom.insert(storage, client("Dynamic"));
        // The Backpack copy arrives with each player's character, including
        // a late joiner's (REE services/players.rs respawn_backpack).
        game.doc.dom.insert(pack, client("InBackpack"));
        game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", r#"
            local copy = game:GetService("ServerStorage").Dynamic:Clone()
            copy.Parent = game:GetService("ReplicatedStorage")
        "#.to_string()));

        game.start_play_multi(1, &mut (), false, None);
        game.server_front();
        game.replicate_now();
        game.shown_front();
        assert_eq!(game.run_luau_client(0, r#"
            assert(game:GetService("ReplicatedStorage"):FindFirstChild("Dynamic"))
            assert(not game:GetService("Players").LocalPlayer and not _G.starts)
        "#), None);
        game.finish_join_for_tests();
        tick(&mut game, 10);
        let joined = r#"
            assert(not _G.early, _G.early)
            local rs = game:GetService("ReplicatedStorage")
            assert(_G.starts[rs.Existing] == 1, "existing script")
            assert(_G.starts[rs.Dynamic] == 1, "server clone")
            -- Backpacks replicate to other clients too. Each copy is its own script.
            for _, player in game:GetService("Players"):GetPlayers() do
                assert(_G.starts[player.Backpack.InBackpack] == 1, "backpack script")
            end
        "#;
        assert_eq!(game.run_luau_client(0, joined), None);
        let late = game.add_play_client(&mut ()).unwrap();
        tick(&mut game, 10);
        assert_eq!(game.run_luau_client(late, joined), None);
        assert_eq!(game.run_luau(Side::Server, r#"
            local copy = game:GetService("ServerStorage").Dynamic:Clone()
            copy.Name = "AfterJoin"
            copy.Parent = game:GetService("ReplicatedStorage")
        "#), None);
        tick(&mut game, 2);
        for idx in [0, late] {
            assert_eq!(game.run_luau_client(idx, joined), None);
            assert_eq!(game.run_luau_client(idx, r#"
                assert(_G.starts[game:GetService("ReplicatedStorage").AfterJoin] == 1)
            "#), None);
        }
    }

    #[test]
    fn play_caps_frame_time_and_fires_heartbeat_before_render() {
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        game.start_play_joined();
        assert_eq!(game.run_luau(Side::Client, r#"
            local rs = game:GetService("RunService")
            _G.frames = {}
            rs.Heartbeat:Connect(function(dt) table.insert(_G.frames, {"H", dt}) end)
            rs.RenderStepped:Connect(function(dt) table.insert(_G.frames, {"R", dt}) end)
        "#), None);
        let ctx = egui::Context::default();
        for dt in [0.25, 1.0 / 60.0] {
            game.play_tick(&ctx, dt, &mut (), true, false);
        }
        assert_eq!(game.run_luau(Side::Client, r#"
            local f = _G.frames
            assert(#f == 4)
            for i, dt in {1/15, 1/60} do
                local h, r = f[2*i-1], f[2*i]
                assert(h[1] == "H" and r[1] == "R")
                assert(math.abs(h[2] - dt) < 1e-6 and r[2] == h[2])
            end
        "#), None);
    }

    /// Studio Play: a ReplicatedFirst LocalScript runs before the
    /// StarterPlayerScripts and StarterGui ones. A Future test place's
    /// boot cover (made in ReplicatedFirst, found and removed by a
    /// StarterPlayerScripts script) stayed black because rustudio ran the
    /// PlayerScripts first, which made a second cover nobody removed.
    #[test]
    fn replicated_first_local_scripts_run_first() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ls = |src: &str| InstanceBuilder::new("LocalScript").with_property("Source", src.to_string());
        let rf = game.doc.find_child(root, "ReplicatedFirst")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ReplicatedFirst").with_name("ReplicatedFirst")));
        let sp = game.doc.find_child(root, "StarterPlayer")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer")));
        let sps = game.doc.find_child(sp, "StarterPlayerScripts")
            .unwrap_or_else(|| game.doc.dom.insert(sp, InstanceBuilder::new("StarterPlayerScripts").with_name("StarterPlayerScripts")));
        let sg = game.doc.find_child(root, "StarterGui")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterGui").with_name("StarterGui")));
        let gui = game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("G"));
        game.doc.dom.insert(sps, ls(r#"
            _G.playerScriptsLoaded = game:IsLoaded()
            _G.order = (_G.order or "") .. "sps,"
            local pg = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
            _G.found = pg:FindFirstChild("Cover") ~= nil
        "#));
        game.doc.dom.insert(gui, ls(r#"_G.order = (_G.order or "") .. "gui,""#));
        game.doc.dom.insert(rf, ls(r#"
            _G.earlyLoaded = game:IsLoaded()
            _G.loadedEvents = 0
            game.Loaded:Connect(function()
                assert(game:IsLoaded())
                _G.loadedEvents += 1
            end)
            _G.order = (_G.order or "") .. "rf,"
            local c = Instance.new("ScreenGui")
            c.Name = "Cover"
            c.Parent = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
            game.Loaded:Wait()
            _G.resumedLoaded = game:IsLoaded()
        "#));
        game.start_play_joined();
        // (a server's game is never loaded: REE tools/parity/expected/server/game_loaded.txt)
        assert_eq!(game.run_luau(Side::Server, "assert(not game:IsLoaded())"), None);
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        for _ in 0..30 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Client, r#"
                assert(string.sub(_G.order or "", 1, 3) == "rf,", "order " .. tostring(_G.order))
                assert(_G.found == true, "PlayerScripts script did not see ReplicatedFirst's cover")
                assert(_G.earlyLoaded == false and _G.playerScriptsLoaded and _G.resumedLoaded)
                assert(_G.loadedEvents == 1 and game:IsLoaded())
            "#),
            None
        );
    }

    /// A place whose client script holds damaged bytecode as its Source (a
    /// game's compiled LocalScript stored as text through a lossy UTF-8
    /// conversion) plays on: that script fails to load with an error in
    /// the Output, the others run and the character spawns. The loader
    /// used to read past the damaged chunk and Play died with SIGSEGV just
    /// after PlayerScriptsLoader started [verified: gdb, an offline Play
    /// of a 10.5k instance place, 2026-12-05].
    #[test]
    fn a_script_with_damaged_bytecode_fails_alone() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sp = game.doc.find_child(root, "StarterPlayer")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer")));
        let sps = game.doc.find_child(sp, "StarterPlayerScripts")
            .unwrap_or_else(|| game.doc.dom.insert(sp, InstanceBuilder::new("StarterPlayerScripts").with_name("StarterPlayerScripts")));
        let compiled = rustudio_engine::bytecode_cache::compiler()
            .compile(r#"local t = {a = 0.1, b = "héllo"} _G.damaged = t.a print(t.b)"#)
            .unwrap();
        let damaged = String::from_utf8_lossy(&compiled).into_owned();
        assert_ne!(damaged.as_bytes(), &compiled[..], "the chunk has non-UTF-8 bytes");
        game.doc.dom.insert(sps, InstanceBuilder::new("LocalScript").with_name("Damaged").with_property("Source", damaged));
        game.doc.dom.insert(sps, InstanceBuilder::new("LocalScript").with_name("Fine").with_property("Source", "_G.fine = true".to_string()));
        game.start_play_joined();
        tick(&mut game, 60);
        let out = client_string(&mut game, r#"
            local char = game:GetService("Players").LocalPlayer.Character
            _G.out = tostring(_G.fine) .. " " .. tostring(_G.damaged) .. " " .. tostring(char and char:FindFirstChild("Humanoid") ~= nil)
        "#);
        assert_eq!(out, "true nil true");
        assert!(game.log.iter().any(|l| l.text.contains("Damaged: malformed bytecode")), "{:?}", game.log.iter().map(|l| &l.text).collect::<Vec<_>>());
    }

    #[test]
    fn touch_device_never_grabs_the_cursor() {
        // a game in shift lock / first person (LockCenter) on a phone: the
        // cursor stays free, so the bar and the frame stay reachable
        let mut game = Game::new(None);
        let panel = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1914.0, 718.0));
        let d = rustudio_core::devices::preset("iphone_14").unwrap();
        let view = crate::device_view::DeviceView::layout(panel, d, rustudio_core::devices::Orientation::Landscape,
            crate::device_view::Scaling::FitToWindow, rustudio_core::devices::Insets::default(), 96.0, 1.0);
        game.viewport_rect = view.screen_win;
        game.device = Some(view);
        game.start_play_joined();
        tick(&mut game, 5);
        assert!(game.touch_mode());
        game.play.as_mut().unwrap().mouse_behavior = 1;
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let resp = ui.allocate_rect(ui.max_rect(), egui::Sense::click_and_drag());
            game.update_game_mouse(ui.ctx(), &resp, egui::Vec2::ZERO, &[]);
        })
        .textures_delta
        .clear();
        assert!(game.game_grab.is_none());
        assert!(!game.cursor_log.iter().any(|c| c.starts_with("game-grab")), "{:?}", game.cursor_log);
    }

    /// A right press over the game view that no GUI takes holds the mouse
    /// while MouseBehavior stays Default (the engine's right-mouse pan) and
    /// lets go when the button comes up; a Scriptable camera gets no pan.
    #[test]
    fn right_press_pans_with_default_mouse_behavior() {
        let mut game = Game::new(None);
        game.start_play_joined();
        tick(&mut game, 5);
        game.play.as_mut().unwrap().mouse_behavior = 0;
        let ctx = egui::Context::default();
        let at = egui::pos2(200.0, 200.0);
        let frame = |game: &mut Game, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                focused: true,
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                let resp = ui.allocate_rect(ui.max_rect(), egui::Sense::click_and_drag());
                game.update_game_mouse(ui.ctx(), &resp, egui::Vec2::ZERO, &[]);
            })
            .textures_delta
            .clear();
        };
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut game, vec![egui::Event::PointerMoved(at)]);
        assert!(game.game_grab.is_none());
        frame(&mut game, vec![button(true)]);
        assert!(game.game_grab.is_some(), "the right press holds the mouse: {:?}", game.cursor_log);
        frame(&mut game, vec![]);
        assert!(game.game_grab.is_some(), "held while the button is down");
        frame(&mut game, vec![button(false)]);
        assert!(game.game_grab.is_none(), "let go with the button");
        game.play.as_mut().unwrap().camera_scriptable = true;
        frame(&mut game, vec![button(true)]);
        assert!(game.game_grab.is_none(), "a Scriptable camera gets no pan");
        frame(&mut game, vec![button(false)]);
    }

    /// A Play started with a device already chosen: the first client script
    /// sees its flags (the PlayerModule reads PreferredInput once as it starts).
    #[test]
    fn play_starts_with_the_simulated_flags() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let rf = game.doc.find_child(root, "ReplicatedFirst")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ReplicatedFirst").with_name("ReplicatedFirst")));
        game.doc.dom.insert(rf, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local U = game:GetService("UserInputService")
            _G.pref = U.PreferredInput.Name
            _G.view = workspace.CurrentCamera.ViewportSize
        "#.to_string()));
        let panel = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1914.0, 718.0));
        let d = rustudio_core::devices::preset("iphone_14").unwrap();
        let view = crate::device_view::DeviceView::layout(panel, d, rustudio_core::devices::Orientation::Landscape,
            crate::device_view::Scaling::FitToWindow, rustudio_core::devices::Insets::default(), 96.0, 1.0);
        game.viewport_rect = view.screen_win;
        let want = view.safe_size();
        game.device = Some(view);
        game.start_play_joined();
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, &format!(r#"
                assert(_G.pref == "Touch", tostring(_G.pref))
                assert(_G.view == Vector2.new({}, {}), tostring(_G.view))
            "#, want[0], want[1])),
            None
        );
    }

    #[test]
    fn pointer_xy_is_in_safe_device_points() {
        let mut game = Game::new(None);
        let panel = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(1914.0, 718.0));
        let d = rustudio_core::devices::preset("iphone_14").unwrap();
        let view = crate::device_view::DeviceView::layout(panel, d, rustudio_core::devices::Orientation::Landscape,
            crate::device_view::Scaling::FitToWindow, rustudio_core::devices::Insets::default(), 96.0, 1.0);
        let at = view.to_window(egui::pos2(47.0 + 10.0, 20.0));
        game.viewport_rect = view.screen_win;
        let want = view.safe_size();
        game.device = Some(view);
        let xy = game.view_xy(at);
        assert!((xy[0] - 10.0).abs() < 1e-3 && (xy[1] - 20.0).abs() < 1e-3, "{xy:?}");
        assert_eq!(game.script_view_size(), want);
    }

    fn tick(game: &mut Game, n: usize) {
        let ctx = egui::Context::default();
        for _ in 0..n {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
    }

    /// StyleSheet matches are reused for the StyleLink roots a change didn't
    /// touch: a new tagged frame, a rename onto a `#Name` selector, a tag
    /// taken off and a destroyed frame each restyle their own root, and the
    /// other root keeps its styled values.
    #[test]
    fn stylesheet_restyles_the_roots_a_change_touches() {
        let mut game = Game::new(None);
        game.start_play_joined();
        tick(&mut game, 10);
        let client = |game: &mut Game, src: &str| {
            let err = game.run_luau(Side::Client, src);
            assert_eq!(err, None, "{src}");
        };
        client(&mut game, r##"
            local pg = game:GetService("Players").LocalPlayer:FindFirstChildOfClass("PlayerGui")
            local sheet = Instance.new("StyleSheet")
            sheet.Parent = game:GetService("ReplicatedStorage")
            local big = Instance.new("StyleRule") big.Selector = ".big" big.Parent = sheet
            big:SetProperty("BackgroundTransparency", 0.5)
            local named = Instance.new("StyleRule") named.Selector = "#Named" named.Parent = sheet
            named:SetProperty("BackgroundTransparency", 0.25)
            local function screen(name)
                local g = Instance.new("ScreenGui") g.Name = name g.Parent = pg
                local link = Instance.new("StyleLink") link.StyleSheet = sheet link.Parent = g
                local f = Instance.new("Frame") f:AddTag("big") f.Parent = g
                return g, f
            end
            local a, fa = screen("A")
            local b, fb = screen("B")
            _G.st = { a = a, b = b, fa = fa, fb = fb }
        "##);
        tick(&mut game, 3);
        client(&mut game, "local s = _G.st assert(s.fa:GetStyled('BackgroundTransparency') == 0.5 and s.fb:GetStyled('BackgroundTransparency') == 0.5)");
        client(&mut game, r#"
            local s = _G.st
            s.new = Instance.new("Frame") s.new:AddTag("big") s.new.Parent = s.a
            s.plain = Instance.new("Frame") s.plain.Parent = s.b
        "#);
        tick(&mut game, 3);
        client(&mut game, r#"
            local s = _G.st
            assert(s.new:GetStyled("BackgroundTransparency") == 0.5, "new tagged frame: " .. s.new:GetStyled("BackgroundTransparency"))
            assert(s.plain:GetStyled("BackgroundTransparency") == 0, "plain frame: " .. s.plain:GetStyled("BackgroundTransparency"))
            s.plain.Name = "Named"
            s.fa:RemoveTag("big")
        "#);
        tick(&mut game, 3);
        client(&mut game, r#"
            local s = _G.st
            assert(s.plain:GetStyled("BackgroundTransparency") == 0.25, "renamed frame: " .. s.plain:GetStyled("BackgroundTransparency"))
            assert(s.fa:GetStyled("BackgroundTransparency") == 0, "untagged frame: " .. s.fa:GetStyled("BackgroundTransparency"))
            assert(s.fb:GetStyled("BackgroundTransparency") == 0.5 and s.new:GetStyled("BackgroundTransparency") == 0.5)
            s.new:Destroy()
            s.fa:AddTag("big")
        "#);
        tick(&mut game, 3);
        client(&mut game, "local s = _G.st assert(s.fa:GetStyled('BackgroundTransparency') == 0.5 and s.fb:GetStyled('BackgroundTransparency') == 0.5)");
    }

    /// What a script builds during a frame (React mounts rows from the
    /// scheduler's task.delay(0), or a RenderStepped handler) is styled when
    /// that frame is drawn. The drawn state is read at the next frame's
    /// PreAnimation, its first event, before any of its own work; styled only
    /// at the next frame's domain step, the rows drew one frame in their
    /// class defaults (a light grey flash on a dark list).
    #[test]
    fn stylesheet_styles_what_scripts_make_in_the_same_frame() {
        let mut game = Game::new(None);
        game.start_play_joined();
        tick(&mut game, 10);
        let client = |game: &mut Game, src: &str| {
            let err = game.run_luau(Side::Client, src);
            assert_eq!(err, None, "{src}");
        };
        client(&mut game, r##"
            local pg = game:GetService("Players").LocalPlayer:FindFirstChildOfClass("PlayerGui")
            local sheet = Instance.new("StyleSheet")
            sheet.Parent = game:GetService("ReplicatedStorage")
            local big = Instance.new("StyleRule") big.Selector = ".big" big.Parent = sheet
            big:SetProperty("BackgroundTransparency", 0.5)
            local g = Instance.new("ScreenGui") g.Parent = pg
            local link = Instance.new("StyleLink") link.StyleSheet = sheet link.Parent = g
            _G.st = { g = g }
        "##);
        tick(&mut game, 3);
        client(&mut game, r#"
            local rs = game:GetService("RunService")
            _G.seen = {}
            local function row(key)
                local f = Instance.new("Frame") f:AddTag("big") f.Parent = _G.st.g
                rs.PreAnimation:Once(function() _G.seen[key] = f:GetStyled("BackgroundTransparency") end)
            end
            task.delay(0, function() row("timer") end)
            rs.RenderStepped:Once(function() row("render") end)
        "#);
        tick(&mut game, 3);
        client(&mut game, r#"
            for _, key in { "timer", "render" } do
                local seen = _G.seen[key]
                assert(seen == 0.5, key .. ": drawn styled in its first frame: " .. tostring(seen))
            end
        "#);
    }

    /// Restyles keep each StyleLink's matches and re-match only the subtrees
    /// that changed; the values are a full restyle's: rule Priority, nested
    /// rules, descendant selectors through a retagged ancestor, ::UICorner
    /// pseudo children, a script's override kept until it resets the
    /// property to its class default, a rule's property changed, and an
    /// instance moved between styled parents or destroyed.
    #[test]
    fn stylesheet_restyles_incrementally_like_a_full_restyle() {
        let mut game = Game::new(None);
        game.start_play_joined();
        tick(&mut game, 10);
        let client = |game: &mut Game, src: &str| {
            let err = game.run_luau(Side::Client, src);
            assert_eq!(err, None, "{src}");
        };
        client(&mut game, r##"
            local pg = game:GetService("Players").LocalPlayer:FindFirstChildOfClass("PlayerGui")
            local sheet = Instance.new("StyleSheet")
            sheet.Parent = game:GetService("ReplicatedStorage")
            local function rule(sel, prio, parent, props)
                local r = Instance.new("StyleRule") r.Selector = sel r.Priority = prio r.Parent = parent
                r:SetProperties(props)
                return r
            end
            local card = rule(".card", 0, sheet, { BackgroundTransparency = 0.5 })
            local card2 = rule(".card", 1, sheet, { BackgroundTransparency = 0.25 })
            rule("> TextLabel", 0, card, { TextTransparency = 0.5 })
            rule(".dark >> TextLabel", 2, sheet, { TextTransparency = 0.75 })
            rule(".round::UICorner", 0, sheet, { CornerRadius = UDim.new(0, 8) })
            local g = Instance.new("ScreenGui") g.Parent = pg
            local link = Instance.new("StyleLink") link.StyleSheet = sheet link.Parent = g
            local c = Instance.new("Frame") c:AddTag("card") c.Parent = g
            local lab = Instance.new("TextLabel") lab.Parent = c
            local plain = Instance.new("Frame") plain.Parent = g
            local lab2 = Instance.new("TextLabel") lab2.Parent = plain
            _G.st = { card2 = card2, c = c, lab = lab, plain = plain, lab2 = lab2 }
        "##);
        tick(&mut game, 2);
        client(&mut game, r#"
            local s = _G.st
            assert(s.c:GetStyled("BackgroundTransparency") == 0.25, "priority: " .. s.c:GetStyled("BackgroundTransparency"))
            assert(s.lab:GetStyled("TextTransparency") == 0.5, "nested: " .. s.lab:GetStyled("TextTransparency"))
            assert(s.lab2:GetStyled("TextTransparency") == 0 and s.plain:GetStyled("BackgroundTransparency") == 0)
            s.plain:AddTag("dark")
            s.c:AddTag("dark")
            s.c:AddTag("round")
        "#);
        tick(&mut game, 2);
        client(&mut game, r#"
            local s = _G.st
            assert(s.lab2:GetStyled("TextTransparency") == 0.75, "descendant of a retagged frame: " .. s.lab2:GetStyled("TextTransparency"))
            assert(s.lab:GetStyled("TextTransparency") == 0.75, "priority over nested: " .. s.lab:GetStyled("TextTransparency"))
            assert(s.c:FindFirstChildOfClass("UICorner") == nil)
            assert(s.c:GetStyled("CornerRadius", "::UICorner") == UDim.new(0, 8), "pseudo style")
            s.c:RemoveTag("round")
            s.c.BackgroundTransparency = 0.875
        "#);
        tick(&mut game, 2);
        client(&mut game, r#"
            local s = _G.st
            local state = "BackgroundTransparency=" .. s.c:GetStyled("BackgroundTransparency")
            assert(not pcall(function() s.c:GetStyled("CornerRadius", "::UICorner") end), "pseudo style removed")
            assert(s.c:GetStyled("BackgroundTransparency") == 0.875, "script override: " .. state)
            s.plain:AddTag("card")
        "#);
        tick(&mut game, 2);
        client(&mut game, r#"
            local s = _G.st
            assert(s.c:GetStyled("BackgroundTransparency") == 0.875, "override kept: " .. s.c:GetStyled("BackgroundTransparency"))
            assert(s.plain:GetStyled("BackgroundTransparency") == 0.25, "newly matched: " .. s.plain:GetStyled("BackgroundTransparency"))
            s.c.BackgroundTransparency = 0
        "#);
        tick(&mut game, 2);
        client(&mut game, r#"
            local s = _G.st
            assert(s.c:GetStyled("BackgroundTransparency") == 0.25, "default hands back: " .. s.c:GetStyled("BackgroundTransparency"))
            s.card2:SetProperty("BackgroundTransparency", 0.125)
        "#);
        tick(&mut game, 2);
        client(&mut game, r#"
            local s = _G.st
            assert(s.c:GetStyled("BackgroundTransparency") == 0.125 and s.plain:GetStyled("BackgroundTransparency") == 0.125, "rule property changed")
            s.lab2.Parent = s.c
            s.c:RemoveTag("dark")
        "#);
        tick(&mut game, 2);
        client(&mut game, r#"
            local s = _G.st
            assert(s.lab2:GetStyled("TextTransparency") == 0.5, "moved under a card: " .. s.lab2:GetStyled("TextTransparency"))
            assert(s.lab:GetStyled("TextTransparency") == 0.5, "ancestor untagged: " .. s.lab:GetStyled("TextTransparency"))
            s.c:RemoveTag("card")
        "#);
        tick(&mut game, 2);
        client(&mut game, r#"
            local s = _G.st
            assert(s.c:GetStyled("BackgroundTransparency") == 0, "unmatched restores: " .. s.c:GetStyled("BackgroundTransparency"))
            assert(s.lab:GetStyled("TextTransparency") == 0 and s.lab2:GetStyled("TextTransparency") == 0, "nested unmatched")
            s.c:Destroy()
        "#);
        tick(&mut game, 2);
        client(&mut game, "local s = _G.st assert(s.plain:GetStyled('BackgroundTransparency') == 0.125)");
    }

    /// A Play on a phone (or Current device) with a client logger of
    /// gamepad events and flags in `_G.log`.
    fn pad_game(device: Option<&str>) -> Game {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let rf = game.doc.find_child(root, "ReplicatedFirst")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ReplicatedFirst").with_name("ReplicatedFirst")));
        game.doc.dom.insert(rf, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local U = game:GetService("UserInputService")
            _G.log = {}
            local function log(s) table.insert(_G.log, s) end
            for _, n in {"InputBegan", "InputChanged", "InputEnded"} do
                U[n]:Connect(function(io)
                    if io.UserInputType.Name:sub(1, 7) == "Gamepad" or io.UserInputType == Enum.UserInputType.Keyboard then
                        log(string.format("%s %s %s %d,%d,%d", n, io.UserInputType.Name, io.KeyCode.Name, io.Position.X, io.Position.Y, io.Position.Z))
                    end
                end)
            end
            U.GamepadConnected:Connect(function(g) log("GamepadConnected " .. g.Name) end)
            U.GamepadDisconnected:Connect(function(g) log("GamepadDisconnected " .. g.Name) end)
            for _, p in {"GamepadEnabled", "PreferredInput"} do
                U:GetPropertyChangedSignal(p):Connect(function() log(p .. "=" .. tostring(U[p])) end)
            end
        "#.to_string()));
        if let Some(id) = device {
            let panel = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1914.0, 718.0));
            let d = rustudio_core::devices::preset(id).unwrap();
            let view = crate::device_view::DeviceView::layout(panel, d, rustudio_core::devices::Orientation::Landscape,
                crate::device_view::Scaling::FitToWindow, rustudio_core::devices::Insets::default(), 96.0, 1.0);
            game.viewport_rect = view.screen_win;
            game.device = Some(view);
        } else {
            game.viewport_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        }
        game.start_play_joined();
        // (no host pads: one plugged into the test machine would take Gamepad1)
        game.play.as_mut().unwrap().gamepads = Default::default();
        tick(&mut game, 30);
        game
    }

    /// Runs Luau on the client that leaves a string in `_G.out`; returns it
    /// (passed back as the chunk's error: run_luau returns only errors).
    fn client_string(game: &mut Game, code: &str) -> String {
        let e = game.run_luau(Side::Client, &format!("{code}\nerror('OUT[' .. tostring(_G.out) .. ']', 0)")).unwrap_or_default();
        let at = e.find("OUT[").unwrap_or_else(|| panic!("{e}"));
        let rest = &e[at + 4..];
        rest[..rest.rfind(']').unwrap()].to_string()
    }

    /// A chunk run between frames (the command bar, a harness) fires its own
    /// writes' Changed once: the next frame doesn't take them for editor
    /// edits (REE value_changed_order, style_extras "no link anywhere").
    #[test]
    fn a_chunk_run_between_frames_fires_its_changed_once() {
        let mut game = Game::new(None);
        game.start_play_joined();
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Client, r#"
            local v = Instance.new("IntValue")
            _G.fired = {}
            v.Name = "Before"
            v.Changed:Connect(function(x) table.insert(_G.fired, tostring(x)) end)
            v.Value = 1
            v.Value = 2
        "#), None);
        tick(&mut game, 5);
        assert_eq!(client_string(&mut game, "_G.out = table.concat(_G.fired, ',')"), "1,2");
    }

    /// A client applies HumanoidDescriptions to Humanoids it made, as a
    /// server does; the character the server made stays the server's
    /// (Studio's Humanoid::setupApplyDescription).
    #[test]
    fn a_client_applies_descriptions_to_its_own_humanoids() {
        let mut game = Game::new(None);
        game.start_play_joined();
        tick(&mut game, 60);
        assert_eq!(game.run_luau(Side::Client, r#"
            local char = game:GetService("Players").LocalPlayer.Character
            local ok, e = pcall(function() char.Humanoid:ApplyDescription(Instance.new("HumanoidDescription")) end)
            _G.server_made = tostring(ok) .. " " .. tostring(e)
            local m = Instance.new("Model")
            local root = Instance.new("Part") root.Name = "HumanoidRootPart" root.Parent = m
            local hum = Instance.new("Humanoid") hum.Parent = m
            m.Parent = workspace
            _G.own = "pending"
            task.spawn(function()
                local ok2, e2 = pcall(function() hum:ApplyDescription(Instance.new("HumanoidDescription")) end)
                _G.own = tostring(ok2) .. " " .. tostring(e2)
            end)
        "#), None);
        tick(&mut game, 60);
        let server_made = client_string(&mut game, "_G.out = _G.server_made");
        assert_eq!(server_made, "false Humanoid::ApplyDescription() can only be called by the backend server");
        assert_eq!(client_string(&mut game, "_G.out = _G.own"), "true nil");
    }

    /// Play starts from the place's collision groups
    /// (Workspace.CollisionGroupData; a client's arrive so from its
    /// server): a client script sees them registered and set apart.
    #[test]
    fn play_loads_the_places_collision_groups() {
        let mut game = Game::new(None);
        let mut data = vec![1, 3];
        for (id, mask, name) in [(0u8, 0xffff_ffffu32, "Default"), (1, 0xffff_fffb, "Player"), (2, 0xffff_fffd, "Corpse")] {
            data.extend_from_slice(&[id, 4]);
            data.extend_from_slice(&mask.to_le_bytes());
            data.push(name.len() as u8);
            data.extend_from_slice(name.as_bytes());
        }
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.get_by_ref_mut(ws).unwrap().properties.insert(rbx_dom_weak::ustr("CollisionGroupData"), rbx_dom_weak::types::Variant::BinaryString(data.into()));
        game.start_play_joined();
        tick(&mut game, 30);
        let out = client_string(&mut game, r#"
            local ps = game:GetService("PhysicsService")
            _G.out = tostring(ps:IsCollisionGroupRegistered("Corpse")) .. " " .. tostring(ps:CollisionGroupsAreCollidable("Corpse", "Player"))
                .. " " .. tostring(ps:CollisionGroupsAreCollidable("Corpse", "Default"))
        "#);
        assert_eq!(out, "true false true");
    }

    /// ApplyDescription on R6 puts on the body parts a description names
    /// with BodyPartDescription children (how the avatar editor sets them):
    /// the torso package's R6 CharacterMesh, the head asset's SpecialMesh in
    /// place of the Head's mesh.
    #[test]
    fn body_part_descriptions_set_the_r6_torso_and_head() {
        use rbx_dom_weak::types::Enum;
        // Fixture assets in the asset cache ApplyDescription loads from
        // (avatar_web::start_asset), under ids no real asset has.
        let (torso_id, head_id) = (8_100_000_000_000_001u64, 8_100_000_000_000_002u64);
        let mut pkg = rustudio_core::doc::Document::new_place();
        let root = pkg.dom.root_ref();
        let r6 = pkg.dom.insert(root, InstanceBuilder::new("Folder").with_name("R6"));
        pkg.dom.insert(r6, InstanceBuilder::new("CharacterMesh").with_property("BodyPart", Enum::from_u32(1)).with_property("MeshId", 48112070i64));
        let torso = pkg.encode(&[r6], false).unwrap();
        let sm = pkg.dom.insert(root, InstanceBuilder::new("SpecialMesh").with_name("Mesh")
            .with_property("MeshType", Enum::from_u32(5))
            .with_property("MeshId", rbx_dom_weak::types::ContentId::from("rbxassetid://134079402")));
        let head = pkg.encode(&[sm], false).unwrap();
        let dir = rustudio_core::assets::cache_dir().join("assets");
        std::fs::create_dir_all(&dir).unwrap();
        let files = [dir.join(format!("{torso_id}_vlatest.bin")), dir.join(format!("{head_id}_vlatest.bin"))];
        std::fs::write(&files[0], torso).unwrap();
        std::fs::write(&files[1], head).unwrap();

        let mut game = Game::new(None);
        game.start_play_joined();
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, &format!(r#"
            local m = game:GetService("Players"):CreateHumanoidModelFromDescription(Instance.new("HumanoidDescription"), Enum.HumanoidRigType.R6)
            m.Parent = workspace
            local d = Instance.new("HumanoidDescription")
            for part, id in {{ Torso = {torso_id}, Head = {head_id} }} do
                local b = Instance.new("BodyPartDescription")
                b.BodyPart = Enum.BodyPart[part]
                b.AssetId = id
                b.Parent = d
            end
            _G.r6 = "pending"
            task.spawn(function()
                local ok, e = pcall(function() m.Humanoid:ApplyDescription(d) end)
                local meshes = {{}}
                for _, c in m:GetChildren() do
                    if c:IsA("CharacterMesh") then table.insert(meshes, c.BodyPart.Name .. "=" .. c.MeshId) end
                end
                local heads = {{}}
                for _, c in m.Head:GetChildren() do
                    if c:IsA("SpecialMesh") then table.insert(heads, tostring(c.MeshId)) end
                end
                _G.r6 = tostring(ok) .. " " .. tostring(e) .. "|" .. table.concat(meshes, ",") .. "|" .. table.concat(heads, ",")
            end)
        "#)), None);
        let mut e = String::new();
        for _ in 0..200 {
            tick(&mut game, 10);
            e = game.run_luau(Side::Server, "error('OUT[' .. tostring(_G.r6) .. ']', 0)").unwrap_or_default();
            if !e.contains("OUT[pending]") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for f in &files {
            let _ = std::fs::remove_file(f);
        }
        assert!(e.contains("OUT[true nil|Torso=rbxassetid://48112070|rbxassetid://134079402]"), "{e}");
    }

    fn pad_log(game: &mut Game) -> Vec<String> {
        let s = client_string(game, "_G.out = table.concat(_G.log, '|') _G.log = {}");
        s.split('|').filter(|l| !l.is_empty()).map(String::from).collect()
    }

    fn client_flags(game: &mut Game) -> String {
        client_string(game, r#"
            local U = game:GetService("UserInputService")
            _G.out = string.format("%s %s %s %s %s", tostring(U.TouchEnabled), tostring(U.KeyboardEnabled), tostring(U.MouseEnabled), tostring(U.GamepadEnabled), U.PreferredInput.Name)
        "#)
    }

    fn press(game: &mut Game, key: egui::Key, down: bool) {
        game.phys.ingest(&egui::RawInput {
            events: vec![egui::Event::Key { key, physical_key: Some(key), pressed: down, repeat: false, modifiers: Default::default() }],
            ..Default::default()
        });
    }

    /// Ticks with the window focused (gamepads are heard only then).
    fn ptick(game: &mut Game, n: usize) {
        let ctx = egui::Context::default();
        for _ in 0..n {
            ctx.begin_pass(egui::RawInput { focused: true, ..Default::default() });
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            ctx.end_pass().textures_delta.clear();
        }
    }

    /// Opening the Controller Emulator on a phone (measured in Studio):
    /// GamepadEnabled and Gamepad1 at once, PreferredInput still Touch.
    #[test]
    fn controller_connects_gamepad1_at_once() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut game = pad_game(Some("iphone_14"));
        pad_log(&mut game);
        game.controller_on = true;
        ptick(&mut game, 3);
        assert_eq!(pad_log(&mut game), ["GamepadEnabled=true", "GamepadConnected Gamepad1"]);
        assert_eq!(client_flags(&mut game), "true false false true Touch");
    }

    /// The first mapped key: PreferredInput Gamepad, then the stick moves;
    /// the keyboard hears nothing (measured).
    #[test]
    fn first_mapped_key_prefers_gamepad() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut game = pad_game(Some("iphone_14"));
        game.controller_on = true;
        ptick(&mut game, 3);
        pad_log(&mut game);
        press(&mut game, egui::Key::W, true);
        ptick(&mut game, 2);
        press(&mut game, egui::Key::W, false);
        ptick(&mut game, 2);
        press(&mut game, egui::Key::Num9, true);
        ptick(&mut game, 2);
        press(&mut game, egui::Key::Num9, false);
        ptick(&mut game, 2);
        assert_eq!(
            pad_log(&mut game),
            [
                "PreferredInput=Enum.PreferredInput.Gamepad",
                "InputChanged Gamepad1 Thumbstick1 0,1,0",
                "InputEnded Gamepad1 Thumbstick1 0,0,0",
                "InputBegan Gamepad1 ButtonA 0,0,1",
                "InputEnded Gamepad1 ButtonA 0,0,0",
            ]
        );
        assert_eq!(client_flags(&mut game), "true false false true Gamepad");
    }

    /// A character a script made without a Humanoid leaves with its player too.
    #[test]
    fn a_character_without_a_humanoid_goes_with_its_player() {
        let mut game = Game::new(None);
        game.default_player_scripts = false;
        game.start_play(RunMode::Play, &mut (), false, None);
        tick(&mut game, 30);
        let err = game.run_luau(
            Side::Server,
            "local p = game.Players:GetPlayers()[1]
            local body = Instance.new('Model') body.Name = 'Body' body.Parent = workspace
            p.Character = body
            game:BindToClose(function() task.wait(1) end)
            task.wait()
            p.CharacterRemoving:Connect(function(m)
                workspace:SetAttribute('Left', (workspace:GetAttribute('Left') or '') .. m.Name)
            end)",
        );
        assert_eq!(err, None);
        tick(&mut game, 5);
        game.request_stop(&mut ());
        assert!(game.is_closing() && !game.close_finished());
        let gone = "assert(not workspace:FindFirstChild('Body'), 'still there') \
             assert(workspace:GetAttribute('Left') == 'Body', 'left: ' .. tostring(workspace:GetAttribute('Left')))";
        assert_eq!(game.run_luau(Side::Server, gone), None);
        game.stop_play(&mut ());
    }

    /// Closing the panel gives the phone back its own input (measured).
    #[test]
    fn closing_restores_the_device() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut game = pad_game(Some("iphone_14"));
        game.controller_on = true;
        ptick(&mut game, 3);
        press(&mut game, egui::Key::W, true);
        ptick(&mut game, 2);
        pad_log(&mut game);
        game.controller_on = false;
        ptick(&mut game, 3);
        let log = pad_log(&mut game);
        assert_eq!(log[..3], ["GamepadEnabled=false", "PreferredInput=Enum.PreferredInput.Touch", "GamepadDisconnected Gamepad1"], "{log:?}");
        assert!(!log.iter().any(|l| l.contains("Thumbstick")), "{log:?}");
        assert_eq!(client_flags(&mut game), "true false false false Touch");
    }

    /// Holding W, then the window loses focus: the stick lets go once
    /// (a real pad's releases arrive the same way), and comes back with
    /// focus while W is still down.
    #[test]
    fn controller_lets_go_when_the_window_loses_focus() {
        let mut game = pad_game(Some("iphone_14"));
        game.controller_on = true;
        ptick(&mut game, 3);
        press(&mut game, egui::Key::W, true);
        ptick(&mut game, 2);
        pad_log(&mut game);
        tick(&mut game, 4); // (unfocused)
        assert_eq!(pad_log(&mut game), ["InputEnded Gamepad1 Thumbstick1 0,0,0"]);
        ptick(&mut game, 2);
        assert_eq!(pad_log(&mut game), ["InputChanged Gamepad1 Thumbstick1 0,1,0"]);
    }

    fn device_view(id: &str) -> crate::device_view::DeviceView {
        let panel = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1914.0, 718.0));
        crate::device_view::DeviceView::layout(panel, rustudio_core::devices::preset(id).unwrap(), rustudio_core::devices::Orientation::Landscape,
            crate::device_view::Scaling::FitToWindow, rustudio_core::devices::Insets::default(), 96.0, 1.0)
    }

    /// A console with a mouse click, then a key (measured on Xbox One):
    /// the click turns the keyboard and mouse on but keeps PreferredInput
    /// Gamepad; a key makes it KeyboardAndMouse.
    #[test]
    fn mouse_and_keys_on_a_console() {
        use rustudio_core::devices::Preferred;
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut game = Game::new(None);
        game.device = Some(device_view("xbox"));
        let f = game.device_input().flags;
        assert!(!f.keyboard && !f.mouse && f.gamepad && f.preferred == Preferred::Gamepad);
        game.input_flip = crate::game::InputFlip::Mouse;
        let d = game.device_input();
        assert!(d.flip && d.flags.keyboard && d.flags.mouse && d.flags.gamepad && d.flags.preferred == Preferred::Gamepad);
        game.input_flip = crate::game::InputFlip::Key;
        assert_eq!(game.device_input().flags.preferred, Preferred::KeyboardAndMouse);
    }

    /// The left button is a finger only on a touch device without a mouse,
    /// in Play on the client's view.
    #[test]
    fn left_drag_becomes_touch_not_mouse() {
        let mut game = pad_game(Some("iphone_14"));
        assert!(game.touch_mode());
        game.device = Some(device_view("xbox"));
        assert!(!game.touch_mode());
        game.device = None;
        assert!(!game.touch_mode());
        game.device = Some(device_view("android_tv_1080"));
        assert!(game.touch_mode());
    }

    /// LeftAlt (for a pinch) is keyboard input on a phone: it flips to
    /// keyboard and mouse until the fingers come down (measured).
    #[test]
    fn left_alt_flips_a_phone_until_the_touch() {
        let mut game = pad_game(Some("iphone_14"));
        let ctx = egui::Context::default();
        let mut keys = |game: &mut Game, modifiers: egui::Modifiers| {
            ctx.begin_pass(egui::RawInput { events: vec![egui::Event::ModifiersChanged(modifiers)], focused: true, ..Default::default() });
            game.game_keys(&ctx, true);
            ctx.end_pass().textures_delta.clear();
        };
        keys(&mut game, egui::Modifiers::NONE);
        assert_eq!(game.input_flip, crate::game::InputFlip::None);
        keys(&mut game, egui::Modifiers { alt: true, ..Default::default() });
        assert_eq!(game.input_flip, crate::game::InputFlip::Key);
        game.input_flip = crate::game::InputFlip::None; // (the touch began)
        keys(&mut game, egui::Modifiers { alt: true, ..Default::default() });
        assert_eq!(game.input_flip, crate::game::InputFlip::None, "held, not pressed again");
    }

    /// Android's back button opens Roblox's in-game menu with no key event
    /// (measured: MenuOpened, nothing on InputBegan).
    #[test]
    fn android_back_opens_the_menu_without_a_key() {
        let mut game = pad_game(Some("samsung_galaxy_a16"));
        assert_eq!(game.run_luau(Side::Client, "game:GetService('GuiService').MenuOpened:Connect(function() table.insert(_G.log, 'MenuOpened') end)"), None);
        pad_log(&mut game);
        game.android_back();
        ptick(&mut game, 5);
        let log = pad_log(&mut game);
        assert!(log.contains(&"MenuOpened".to_string()), "{log:?}");
        assert!(!log.iter().any(|l| l.contains("Keyboard")), "{log:?}");
    }

    /// With no device simulated (Current device): desktop flags plus a pad.
    #[test]
    fn controller_with_current_device() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut game = pad_game(None);
        pad_log(&mut game);
        game.controller_on = true;
        ptick(&mut game, 3);
        assert_eq!(pad_log(&mut game), ["GamepadEnabled=true", "GamepadConnected Gamepad1"]);
        assert_eq!(client_flags(&mut game), "false true true true KeyboardAndMouse");
        press(&mut game, egui::Key::D, true);
        ptick(&mut game, 2);
        assert_eq!(pad_log(&mut game), ["PreferredInput=Enum.PreferredInput.Gamepad", "InputChanged Gamepad1 Thumbstick1 1,0,0"]);
    }

    #[test]
    fn multi_touch_jump_and_camera_dont_stick() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if rustudio_core::default_scripts::studio_dir().is_none() {
            return;
        }
        let mut game = pad_game(Some("iphone_14"));
        let ctx = egui::Context::default();
        let rect = game.viewport_rect;
        let run_frame = |game: &mut Game, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                focused: true,
                screen_rect: Some(rect),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
                let painter = ui.painter_at(rect);
                let gui_took = game.draw_view_gui(ui.ctx(), &painter, rect, &resp, true);
                game.finish_view_gui(ui.ctx(), rect, 1.0 / 60.0);
                game.game_viewport(ui, rect, &resp, gui_took);
            })
            .textures_delta
            .clear();
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        };
        // Warm up GUI layout so JumpButton & DynamicThumbstickFrame are in gui.hits
        for _ in 0..5 {
            run_frame(&mut game, vec![]);
        }
        let jb_pos = client_string(&mut game, r#"
            local p = game:GetService("Players").LocalPlayer
            local jb = p.PlayerGui:FindFirstChild("JumpButton", true)
            if jb then
                local ap, as = jb.AbsolutePosition, jb.AbsoluteSize
                _G.out = string.format("%.1f,%.1f", ap.X + as.X/2, ap.Y + as.Y/2)
            else
                _G.out = "NONE"
            end
        "#);
        eprintln!("JumpButton center (GUI): {jb_pos}");
        let v = game.device.as_ref().unwrap().clone();
        let parts: Vec<f32> = jb_pos.split(',').filter_map(|s| s.parse().ok()).collect();
        assert_eq!(parts.len(), 2, "JumpButton missing: {jb_pos}");
        // Convert GUI pos (below top inset) to window pos
        let jb_win = v.to_window(egui::pos2(parts[0] + v.safe.left, parts[1] + v.safe.top + rustudio_core::mech::GUI_TOP_INSET));
        let cam_win1 = rect.center();
        let cam_win2 = cam_win1 + egui::vec2(40.0, 0.0);
        let mk_touch = |id: u64, phase: egui::TouchPhase, pos: egui::Pos2| egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos,
            force: None,
        };
        // 1. Same-frame fast tap on JumpButton (Start + End in ONE frame, Deferred-safe!)
        run_frame(&mut game, vec![
            mk_touch(1, egui::TouchPhase::Start, jb_win),
            mk_touch(1, egui::TouchPhase::End, jb_win),
        ]);
        for _ in 0..5 {
            run_frame(&mut game, vec![]);
        }
        let j_fast = client_string(&mut game, r#"
            local c = game:GetService("Players").LocalPlayer.Character
            local h = c and c:FindFirstChildOfClass("Humanoid")
            _G.out = tostring(h and h.Jump)
        "#);
        // 2. Multi-frame tap on JumpButton: Start -> End
        run_frame(&mut game, vec![mk_touch(10, egui::TouchPhase::Start, jb_win)]);
        let j1 = client_string(&mut game, r#"
            local c = game:GetService("Players").LocalPlayer.Character
            local h = c and c:FindFirstChildOfClass("Humanoid")
            _G.out = tostring(h and h.Jump)
        "#);
        run_frame(&mut game, vec![mk_touch(10, egui::TouchPhase::End, jb_win)]);
        for _ in 0..5 {
            run_frame(&mut game, vec![]);
        }
        let j2 = client_string(&mut game, r#"
            local c = game:GetService("Players").LocalPlayer.Character
            local h = c and c:FindFirstChildOfClass("Humanoid")
            _G.out = tostring(h and h.Jump)
        "#);
        eprintln!("Jump state: fast_up={j_fast} down={j1} up={j2}");
        // 3. Drag camera with 1 finger where final Move + End land in the SAME frame!
        let cam_before = client_string(&mut game, r#"
            local cf = workspace.CurrentCamera.CFrame
            local lv = cf.LookVector
            _G.out = string.format("pos=%.2f,%.2f,%.2f look=%.3f,%.3f,%.3f", cf.Position.X, cf.Position.Y, cf.Position.Z, lv.X, lv.Y, lv.Z)
        "#);
        run_frame(&mut game, vec![mk_touch(2, egui::TouchPhase::Start, cam_win1)]);
        run_frame(&mut game, vec![
            mk_touch(2, egui::TouchPhase::Move, cam_win2),
            mk_touch(2, egui::TouchPhase::End, cam_win2),
        ]);
        let cam_after1 = client_string(&mut game, r#"
            local cf = workspace.CurrentCamera.CFrame
            local lv = cf.LookVector
            _G.out = string.format("pos=%.2f,%.2f,%.2f look=%.3f,%.3f,%.3f", cf.Position.X, cf.Position.Y, cf.Position.Z, lv.X, lv.Y, lv.Z)
        "#);
        // 4. Drag camera AGAIN with a new finger id (3) — must ROTATE, NOT pinch-zoom!
        run_frame(&mut game, vec![mk_touch(3, egui::TouchPhase::Start, cam_win1)]);
        run_frame(&mut game, vec![mk_touch(3, egui::TouchPhase::Move, cam_win2)]);
        run_frame(&mut game, vec![
            mk_touch(3, egui::TouchPhase::Move, cam_win2 + egui::vec2(40.0, 0.0)),
            mk_touch(3, egui::TouchPhase::End, cam_win2 + egui::vec2(40.0, 0.0)),
        ]);
        let cam_after2 = client_string(&mut game, r#"
            local cf = workspace.CurrentCamera.CFrame
            local lv = cf.LookVector
            _G.out = string.format("pos=%.2f,%.2f,%.2f look=%.3f,%.3f,%.3f", cf.Position.X, cf.Position.Y, cf.Position.Z, lv.X, lv.Y, lv.Z)
        "#);
        eprintln!("Cam before: {cam_before}\nCam after1: {cam_after1}\nCam after2: {cam_after2}");
        assert_eq!(j_fast, "false");
        assert_eq!(j1, "true");
        assert_eq!(j2, "false");
        assert_ne!(cam_after1, cam_after2, "second drag must still rotate camera");

        // The OS reports a compatibility mouse for the first finger only.
        // A world drag with a second finger still drives PlayerMouse, even
        // when the first finger moves over the jump button.
        assert_eq!(game.run_luau(Side::Client, "game.Players.LocalPlayer.CameraMode = Enum.CameraMode.LockFirstPerson"), None);
        for _ in 0..45 {
            run_frame(&mut game, vec![]);
        }
        let check_pointer = |game: &mut Game, at: egui::Pos2| {
            let [x, y] = game.view_xy(at);
            let observed = client_string(game, r#"
                local m = game.Players.LocalPlayer:GetMouse()
                _G.out = string.format("%.1f,%.1f", m.X, m.Y)
            "#);
            assert_eq!(observed, format!("{x:.1},{y:.1}"));
        };
        run_frame(&mut game, vec![
            egui::Event::PointerMoved(jb_win),
            mk_touch(4, egui::TouchPhase::Start, jb_win),
            mk_touch(5, egui::TouchPhase::Start, cam_win1),
        ]);
        check_pointer(&mut game, cam_win1);
        run_frame(&mut game, vec![mk_touch(5, egui::TouchPhase::Move, cam_win2)]);
        check_pointer(&mut game, cam_win2);
        let shifted = jb_win + egui::vec2(1.0, 0.0);
        run_frame(&mut game, vec![
            egui::Event::PointerMoved(shifted),
            mk_touch(4, egui::TouchPhase::Move, shifted),
        ]);
        check_pointer(&mut game, cam_win2);
        run_frame(&mut game, vec![
            mk_touch(5, egui::TouchPhase::End, cam_win2),
            mk_touch(4, egui::TouchPhase::End, shifted),
        ]);
        run_frame(&mut game, vec![]);
        check_pointer(&mut game, cam_win2);
    }

    #[test]
    fn mobile_scrolling_frame_touch_drag_over_child_button_scrolls_without_camera_or_click() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut game = pad_game(Some("iphone_14"));
        let ctx = egui::Context::default();
        let rect = game.viewport_rect;
        let run_frame = |game: &mut Game, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                focused: true,
                screen_rect: Some(rect),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
                let painter = ui.painter_at(rect);
                let gui_took = game.draw_view_gui(ui.ctx(), &painter, rect, &resp, true);
                game.finish_view_gui(ui.ctx(), rect, 1.0 / 60.0);
                game.game_viewport(ui, rect, &resp, gui_took);
            })
            .textures_delta
            .clear();
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        };
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local pg = game:GetService("Players").LocalPlayer:WaitForChild("PlayerGui")
                local sg = Instance.new("ScreenGui")
                sg.Name = "ScrollTestGui"
                sg.DisplayOrder = 0
                sg.Parent = pg
                local sf = Instance.new("ScrollingFrame")
                sf.Name = "List"
                sf.Size = UDim2.fromOffset(220, 200)
                sf.Position = UDim2.fromOffset(40, 80)
                sf.CanvasSize = UDim2.fromOffset(220, 900)
                sf.ScrollBarThickness = 0
                sf.Parent = sg
                _G.clicks = 0
                local btn = Instance.new("TextButton")
                btn.Name = "RowBtn"
                btn.Size = UDim2.fromOffset(200, 120)
                btn.Position = UDim2.fromOffset(10, 10)
                btn.Text = "Row"
                btn.Parent = sf
                btn.Activated:Connect(function() _G.clicks += 1 end)
                btn.MouseButton1Click:Connect(function() _G.clicks += 1 end)
                _G.sf = sf
                _G.btn = btn
                "#,
            ),
            None
        );
        for _ in 0..5 {
            run_frame(&mut game, vec![]);
        }
        let btn_center = client_string(
            &mut game,
            r#"
            local ap, as = _G.btn.AbsolutePosition, _G.btn.AbsoluteSize
            _G.out = string.format("%.1f,%.1f", ap.X + as.X * 0.5, ap.Y + as.Y * 0.5)
            "#,
        );
        let parts: Vec<f32> = btn_center.split(',').filter_map(|s| s.parse().ok()).collect();
        assert_eq!(parts.len(), 2, "RowBtn layout missing: {btn_center}");
        let v = game.device.as_ref().unwrap().clone();
        let to_win = |gx: f32, gy: f32| {
            v.to_window(egui::pos2(
                gx + v.safe.left,
                gy + v.safe.top + rustudio_core::mech::GUI_TOP_INSET,
            ))
        };
        let p0 = to_win(parts[0], parts[1]);
        let p1 = to_win(parts[0], parts[1] - 30.0);
        let p2 = to_win(parts[0], parts[1] - 75.0);
        let mk_touch = |id: u64, phase: egui::TouchPhase, pos: egui::Pos2| egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos,
            force: None,
        };
        let cam_before = client_string(
            &mut game,
            r#"
            local lv = workspace.CurrentCamera.CFrame.LookVector
            _G.out = string.format("%.3f,%.3f,%.3f", lv.X, lv.Y, lv.Z)
            "#,
        );
        game.log.clear();

        run_frame(&mut game, vec![mk_touch(0, egui::TouchPhase::Start, p0)]);
        run_frame(&mut game, vec![mk_touch(0, egui::TouchPhase::Move, p1)]);
        run_frame(&mut game, vec![mk_touch(0, egui::TouchPhase::Move, p2)]);
        run_frame(&mut game, vec![mk_touch(0, egui::TouchPhase::End, p2)]);
        for _ in 0..3 {
            run_frame(&mut game, vec![]);
        }

        let cp_y: f32 = client_string(&mut game, r#"_G.out = tostring(_G.sf.CanvasPosition.Y)"#)
            .parse()
            .unwrap_or(0.0);
        let clicks: i32 = client_string(&mut game, r#"_G.out = tostring(_G.clicks)"#)
            .parse()
            .unwrap_or(-1);
        let cam_after = client_string(
            &mut game,
            r#"
            local lv = workspace.CurrentCamera.CFrame.LookVector
            _G.out = string.format("%.3f,%.3f,%.3f", lv.X, lv.Y, lv.Z)
            "#,
        );
        let errors: Vec<_> = game
            .log
            .iter()
            .filter(|l| l.level == rustudio_core::log::Level::Error)
            .map(|l| l.text.clone())
            .collect();
        assert!(errors.is_empty(), "ScrollingFrame drag must not trigger Lua errors (e.g. CameraInput assert): {errors:?}");
        assert!(cp_y > 50.0, "ScrollingFrame.CanvasPosition.Y must scroll on touch drag over child button, got {cp_y}");
        assert_eq!(clicks, 0, "dragging to scroll ScrollingFrame must not fire child button click");
        assert_eq!(cam_before, cam_after, "ScrollingFrame touch drag must not rotate camera");
    }

    #[test]
    fn mobile_dynamic_thumbstick_re_touch_and_multitouch_camera_stay_synced() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if rustudio_core::default_scripts::studio_dir().is_none() {
            return;
        }
        let mut game = pad_game(Some("iphone_14"));
        let ctx = egui::Context::default();
        let rect = game.viewport_rect;
        let run_frame = |game: &mut Game, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                focused: true,
                screen_rect: Some(rect),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
                let painter = ui.painter_at(rect);
                let gui_took = game.draw_view_gui(ui.ctx(), &painter, rect, &resp, true);
                game.finish_view_gui(ui.ctx(), rect, 1.0 / 60.0);
                game.game_viewport(ui, rect, &resp, gui_took);
            })
            .textures_delta
            .clear();
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        };
        for _ in 0..8 {
            run_frame(&mut game, vec![]);
        }
        let dt_rect_str = client_string(
            &mut game,
            r#"
            local p = game:GetService("Players").LocalPlayer
            local dt = p.PlayerGui:FindFirstChild("DynamicThumbstickFrame", true)
            if dt then
                local ap, as = dt.AbsolutePosition, dt.AbsoluteSize
                _G.out = string.format("%.1f,%.1f,%.1f,%.1f", ap.X, ap.Y, as.X, as.Y)
            else
                _G.out = "NONE"
            end
            "#,
        );
        let nums: Vec<f32> = dt_rect_str.split(',').filter_map(|s| s.parse().ok()).collect();
        assert_eq!(nums.len(), 4, "DynamicThumbstickFrame missing: {dt_rect_str}");
        let v = game.device.as_ref().unwrap().clone();
        let to_win = |gx: f32, gy: f32| {
            v.to_window(egui::pos2(
                gx + v.safe.left,
                gy + v.safe.top + rustudio_core::mech::GUI_TOP_INSET,
            ))
        };
        // Anchor point well inside DynamicThumbstickFrame (not negative safeInset margin).
        let base_gx = nums[0].max(0.0) + 70.0;
        let base_gy = nums[1].max(0.0) + nums[3] * 0.5;
        let thumb_a0 = to_win(base_gx, base_gy);
        let thumb_a1 = to_win(base_gx + 45.0, base_gy - 35.0);
        // Re-touch at a shifted position using the SAME Android pointer_id (0) in the same frame as End!
        let thumb_b0 = to_win(base_gx + 80.0, base_gy + 20.0);
        let thumb_b1 = to_win(base_gx + 80.0, base_gy - 40.0);
        let cam0 = rect.center() + egui::vec2(120.0, 0.0);
        let cam1 = cam0 + egui::vec2(55.0, 0.0);
        let mk_touch = |id: u64, phase: egui::TouchPhase, pos: egui::Pos2| egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos,
            force: None,
        };
        let move_mag = |game: &mut Game| -> f32 {
            client_string(
                game,
                r#"
                local c = game:GetService("Players").LocalPlayer.Character
                local h = c and c:FindFirstChildOfClass("Humanoid")
                _G.out = tostring(h and h.MoveDirection.Magnitude or 0)
                "#,
            )
            .parse()
            .unwrap_or(0.0)
        };
        game.log.clear();

        // 1. Touch & drag DynamicThumbstick with pointer_id 0 while dragging camera with pointer_id 1.
        run_frame(&mut game, vec![mk_touch(0, egui::TouchPhase::Start, thumb_a0)]);
        run_frame(
            &mut game,
            vec![
                mk_touch(0, egui::TouchPhase::Move, thumb_a1),
                mk_touch(1, egui::TouchPhase::Start, cam0),
            ],
        );
        run_frame(
            &mut game,
            vec![
                mk_touch(0, egui::TouchPhase::Move, thumb_a1),
                mk_touch(1, egui::TouchPhase::Move, cam1),
            ],
        );
        let mag1 = move_mag(&mut game);
        assert!(mag1 > 0.5, "DynamicThumbstick drag must drive Humanoid.MoveDirection, got {mag1}");

        // 2. Same-frame End + Start on Android pointer_id 0 at a NEW position while camera finger lifts.
        run_frame(
            &mut game,
            vec![
                mk_touch(0, egui::TouchPhase::End, thumb_a1),
                mk_touch(0, egui::TouchPhase::Start, thumb_b0),
                mk_touch(1, egui::TouchPhase::End, cam1),
            ],
        );
        // Drag straight up from thumb_b0: must move cleanly and NOT desync to thumb_a0.
        run_frame(&mut game, vec![mk_touch(0, egui::TouchPhase::Move, thumb_b1)]);
        run_frame(&mut game, vec![mk_touch(0, egui::TouchPhase::Move, thumb_b1)]);
        let mag2 = move_mag(&mut game);
        assert!(mag2 > 0.5, "re-touched DynamicThumbstick on reused OS id must still move, got {mag2}");

        // 3. Release finger 0 -> MoveDirection must drop back to 0 (never stuck).
        run_frame(&mut game, vec![mk_touch(0, egui::TouchPhase::End, thumb_b1)]);
        for _ in 0..3 {
            run_frame(&mut game, vec![]);
        }
        let mag_end = move_mag(&mut game);
        assert!(mag_end < 0.05, "released DynamicThumbstick must stop moving, got {mag_end}");
        let errors: Vec<_> = game
            .log
            .iter()
            .filter(|l| l.level == rustudio_core::log::Level::Error)
            .map(|l| l.text.clone())
            .collect();
        assert!(errors.is_empty(), "DynamicThumbstick multi-touch must not emit Lua errors: {errors:?}");
    }

    #[test]
    fn multi_touch_tap_activates_equipped_tool() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if rustudio_core::default_scripts::studio_dir().is_none() {
            return;
        }
        let mut game = pad_game(Some("iphone_14"));
        let ctx = egui::Context::default();
        let rect = game.viewport_rect;
        let run_frame = |game: &mut Game, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                focused: true,
                screen_rect: Some(rect),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
                let painter = ui.painter_at(rect);
                let gui_took = game.draw_view_gui(ui.ctx(), &painter, rect, &resp, true);
                game.finish_view_gui(ui.ctx(), rect, 1.0 / 60.0);
                game.game_viewport(ui, rect, &resp, gui_took);
            })
            .textures_delta
            .clear();
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        };
        for _ in 0..5 {
            run_frame(&mut game, vec![]);
        }
        // Equip a client Tool and record Activated / Deactivated + Mouse.Button1Down counts.
        client_string(&mut game, r#"
            local p = game:GetService("Players").LocalPlayer
            local tool = Instance.new("Tool")
            tool.Name = "Bronze"
            tool.RequiresHandle = false
            tool.Parent = p.Backpack
            _G.act = 0
            _G.deact = 0
            _G.m1 = 0
            tool.Activated:Connect(function() _G.act += 1 end)
            tool.Deactivated:Connect(function() _G.deact += 1 end)
            p:GetMouse().Button1Down:Connect(function() _G.m1 += 1 end)
            p.Character:FindFirstChildOfClass("Humanoid"):EquipTool(tool)
            _G.out = "ok"
        "#);
        for _ in 0..3 {
            run_frame(&mut game, vec![]);
        }
        let jb_pos = client_string(&mut game, r#"
            local p = game:GetService("Players").LocalPlayer
            local jb = p.PlayerGui:FindFirstChild("JumpButton", true)
            local ap, as = jb.AbsolutePosition, jb.AbsoluteSize
            _G.out = string.format("%.1f,%.1f", ap.X + as.X/2, ap.Y + as.Y/2)
        "#);
        let v = game.device.as_ref().unwrap().clone();
        let parts: Vec<f32> = jb_pos.split(',').filter_map(|s| s.parse().ok()).collect();
        let jb_win = v.to_window(egui::pos2(parts[0] + v.safe.left, parts[1] + v.safe.top + rustudio_core::mech::GUI_TOP_INSET));
        let world_win = rect.center();
        let mk_touch = |id: u64, phase: egui::TouchPhase, pos: egui::Pos2| egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos,
            force: None,
        };
        // 1. Tapping JumpButton (GUI) must NOT swing the sword.
        run_frame(&mut game, vec![mk_touch(1, egui::TouchPhase::Start, jb_win)]);
        run_frame(&mut game, vec![mk_touch(1, egui::TouchPhase::End, jb_win)]);
        // 2. Dragging the camera must NOT swing the sword.
        run_frame(&mut game, vec![mk_touch(2, egui::TouchPhase::Start, world_win)]);
        run_frame(&mut game, vec![mk_touch(2, egui::TouchPhase::Move, world_win + egui::vec2(40.0, 0.0))]);
        run_frame(&mut game, vec![mk_touch(2, egui::TouchPhase::End, world_win + egui::vec2(40.0, 0.0))]);
        let after_non_swing = client_string(&mut game, r#"_G.out = string.format("%d,%d,%d", _G.act, _G.deact, _G.m1)"#);
        assert_eq!(after_non_swing, "0,0,0", "GUI tap and camera drag must not activate tool");
        // 3. Tapping the 3D world MUST activate the tool.
        run_frame(&mut game, vec![mk_touch(3, egui::TouchPhase::Start, world_win)]);
        run_frame(&mut game, vec![mk_touch(3, egui::TouchPhase::End, world_win)]);
        let after_tap = client_string(&mut game, r#"_G.out = string.format("%d,%d,%d", _G.act, _G.deact, _G.m1)"#);
        assert_eq!(after_tap, "1,1,1", "world tap must activate and deactivate tool");
        // 4. Tapping the 3D world with finger 2 while finger 1 holds a GUI button MUST STILL activate the tool.
        run_frame(&mut game, vec![mk_touch(4, egui::TouchPhase::Start, jb_win)]);
        run_frame(&mut game, vec![mk_touch(5, egui::TouchPhase::Start, world_win)]);
        run_frame(&mut game, vec![mk_touch(5, egui::TouchPhase::End, world_win)]);
        run_frame(&mut game, vec![mk_touch(4, egui::TouchPhase::End, jb_win)]);
        let after_multi = client_string(&mut game, r#"_G.out = string.format("%d,%d,%d", _G.act, _G.deact, _G.m1)"#);
        assert_eq!(after_multi, "2,2,2", "world tap during multi-touch GUI hold must still activate tool");
    }

    #[test]
    fn first_person_separated_taps_do_not_turn_the_camera() {
        use egui::{Event, TouchPhase};
        let _guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if rustudio_core::default_scripts::studio_dir().is_none() {
            return;
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                rustudio_engine::mouse_lock::set_virtual_mouse_active(false);
            }
        }
        let _reset = Reset;
        rustudio_engine::mouse_lock::set_virtual_mouse_active(true);
        let mut game = Game::new(None);
        game.force_native_touch = true;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(926., 428.));
        game.viewport_rect = rect;
        game.show_core_gui = false;
        game.start_play_joined();
        let ctx = egui::Context::default();
        let frame = |g: &mut Game, events: Vec<Event>| {
            let raw = egui::RawInput { focused: true, screen_rect: Some(rect), events, ..Default::default() };
            ctx.run_ui(raw, |ui| {
                let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
                g.update_game_mouse(&ctx, &resp, ui.input(|i| i.pointer.delta()), &[]);
                let took = g.draw_view_gui(&ctx, &ui.painter_at(rect), rect, &resp, true);
                g.finish_view_gui(&ctx, rect, 1. / 60.);
                g.game_viewport(ui, rect, &resp, took);
            }).textures_delta.clear();
            g.play_tick(&ctx, 1. / 60., &mut (), true, false);
        };
        let a = egui::pos2(740., 110.);
        let b = egui::pos2(490., 275.);
        frame(&mut game, vec![Event::PointerMoved(a)]);
        for _ in 0..20 { frame(&mut game, vec![]); }
        assert_eq!(game.run_luau(Side::Client, "game.Players.LocalPlayer.CameraMode = Enum.CameraMode.LockFirstPerson"), None);
        for _ in 0..50 { frame(&mut game, vec![]); }
        assert!(game.lock_center_held());
        let look = |g: &mut Game| client_string(g, r#"
            local v = workspace.CurrentCamera.CFrame.LookVector
            _G.out = string.format("%.4f %.4f %.4f", v.X, v.Y, v.Z)
        "#);
        let touch = |phase, pos| Event::Touch {
            device_id: egui::TouchDeviceId(1), id: egui::TouchId(1), phase, pos, force: None,
        };
        let button = |pressed, pos| Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
        };
        let start = look(&mut game);
        // The compatibility pointer can arrive one frame before TouchStarted.
        for pos in [b, a] {
            frame(&mut game, vec![Event::PointerMoved(pos), button(true, pos)]);
            assert_eq!(look(&mut game), start);
            frame(&mut game, vec![touch(TouchPhase::Start, pos)]);
            frame(&mut game, vec![touch(TouchPhase::End, pos), button(false, pos)]);
            assert_eq!(look(&mut game), start);
        }
        frame(&mut game, vec![touch(TouchPhase::Start, a)]);
        frame(&mut game, vec![touch(TouchPhase::Move, a - egui::vec2(35., 0.))]);
        frame(&mut game, vec![]);
        assert_ne!(look(&mut game), start, "a real drag must still turn the camera");
    }

    #[test]
    fn native_touch_pointerdown_before_touchstart_rotates_camera() {
        let _touch_guard = crate::game::TOUCH_VM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if rustudio_core::default_scripts::studio_dir().is_none() {
            return;
        }
        // Replays eframe's exact web touch event sequence: browsers fire
        // `pointerdown` (synchronously calling runner.logic()) BEFORE
        // `touchstart`. On real touchscreens (`native_touch_mode`), that
        // pre-touchstart frame must NEVER emit a mouse-emulated TouchEmu
        // finger, or the real finger turns into a 2-finger pinch-zoom!
        let mut game = Game::new(None);
        game.force_native_touch = true;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(926.0, 428.0));
        game.viewport_rect = rect;
        game.show_core_gui = false;
        game.start_play(RunMode::Play, &mut (), false, None);
        let ctx = egui::Context::default();
        let run_frame = |game: &mut Game, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                focused: true,
                screen_rect: Some(rect),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
                let painter = ui.painter_at(rect);
                let gui_took = game.draw_view_gui(ui.ctx(), &painter, rect, &resp, true);
                game.finish_view_gui(ui.ctx(), rect, 1.0 / 60.0);
                game.game_viewport(ui, rect, &resp, gui_took);
            })
            .textures_delta
            .clear();
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        };
        for _ in 0..20 {
            run_frame(&mut game, vec![]);
        }
        let read_cam = |game: &mut Game| -> (f32, f32, f32) {
            let s = client_string(game, r#"
                local cf = workspace.CurrentCamera.CFrame
                local c = game:GetService("Players").LocalPlayer.Character
                local hrp = c and c:FindFirstChild("HumanoidRootPart")
                local dist = hrp and (cf.Position - hrp.Position).Magnitude or 0
                local lv = cf.LookVector
                _G.out = string.format("%.3f,%.3f,%.3f", lv.X, lv.Z, dist)
            "#);
            let p: Vec<f32> = s.split(',').filter_map(|v| v.parse().ok()).collect();
            (p[0], p[1], p[2])
        };
        let (lx0, lz0, dist0) = read_cam(&mut game);
        let mk_t = |id: u64, phase: egui::TouchPhase, pos: egui::Pos2| egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos,
            force: Some(1.0),
        };
        let p0 = egui::pos2(700.0, 200.0);
        // Frame A: eframe's synchronous `pointerdown` frame BEFORE `touchstart`!
        run_frame(&mut game, vec![
            egui::Event::PointerButton {
                pos: p0,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ]);
        // Frame B: `touchstart` arrives.
        run_frame(&mut game, vec![mk_t(1, egui::TouchPhase::Start, p0)]);
        // Frames C..: 1-finger horizontal drag while standing still.
        for i in 1..=8 {
            let p = egui::pos2(700.0 - i as f32 * 20.0, 200.0);
            run_frame(&mut game, vec![
                egui::Event::PointerMoved(p),
                mk_t(1, egui::TouchPhase::Move, p),
            ]);
        }
        let p_end = egui::pos2(540.0, 200.0);
        // `pointerup` frame before `touchend`, then `touchend`.
        run_frame(&mut game, vec![
            egui::Event::PointerButton {
                pos: p_end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ]);
        run_frame(&mut game, vec![
            egui::Event::PointerGone,
            mk_t(1, egui::TouchPhase::End, p_end),
        ]);
        for _ in 0..3 {
            run_frame(&mut game, vec![]);
        }
        let (lx1, lz1, dist1) = read_cam(&mut game);
        let rot_change = ((lx1 - lx0).powi(2) + (lz1 - lz0).powi(2)).sqrt();
        eprintln!("Native touch cam: before=({lx0:.3},{lz0:.3} d={dist0:.2}) after=({lx1:.3},{lz1:.3} d={dist1:.2}) rot={rot_change:.3}");
        assert!(rot_change > 0.3, "1-finger drag while standing still must rotate camera (got rot={rot_change})");
        assert!(
            (dist1 - dist0).abs() < 2.0,
            "1-finger drag must NOT pinch-zoom camera (before={dist0:.2}, after={dist1:.2})"
        );
    }

    #[test]
    fn engine_join_and_spawn_notify_server_scripts_before_client_gui() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sss = game.doc.find_child(root, "ServerScriptService").unwrap();
        let sg = game.doc.find_child(root, "StarterGui").unwrap();
        game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", r#"
            local players = game:GetService("Players")
            players.ChildAdded:Connect(function(player)
                assert(player:IsA("Player") and player:FindFirstChildOfClass("Backpack"))
                Instance.new("Folder", player).Name = "Joined"
            end)
            players.PlayerAdded:Connect(function(player)
                player.Changed:Connect(function(property)
                    if property == "Character" then
                        Instance.new("Folder", player.Character).Name = "Assigned"
                        local tool = Instance.new("Tool")
                        tool.TextureId = "rbxassetid://123"
                        tool.Parent = player.Backpack
                    end
                end)
            end)
            workspace.ChildAdded:Connect(function(model)
                if players:GetPlayerFromCharacter(model) then
                    Instance.new("Folder", model).Name = "Parented"
                end
            end)
        "#.to_string()));
        let gui = game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui"));
        game.doc.dom.insert(gui, InstanceBuilder::new("LocalScript").with_property("Source", r#"
            local player = game:GetService("Players").LocalPlayer
            assert(player:FindFirstChild("Joined"), "join data missing when GUI started")
            assert(player.Character:FindFirstChild("Assigned"), "Character Changed data missing when GUI started")
            assert(player.Character:FindFirstChild("Parented"), "Workspace ChildAdded data missing when GUI started")
            local tool = player.Backpack:FindFirstChildOfClass("Tool")
            assert(tool and tool.TextureId == "rbxassetid://123", "spawn loadout missing when GUI started")
            _G.spawnReady = true
        "#.to_string()));
        game.start_play_joined();
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local player = game:GetService("Players").LocalPlayer
                assert(player.Character == nil and _G.spawnReady == nil, "character or GUI ran at join")
                assert(not player:FindFirstChild("Joined"), "join data arrived in the bootstrap snapshot")
            "#),
            None
        );
        tick(&mut game, 5);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local player = game:GetService("Players").LocalPlayer
                assert(player:FindFirstChild("Joined"), "join data did not replicate")
                assert(player.Character == nil and _G.spawnReady == nil, "character or GUI ran before the sixth heartbeat")
            "#),
            None
        );
        tick(&mut game, 1);
        assert_eq!(
            game.run_luau(Side::Client, r#"assert(_G.spawnReady == true, "spawn GUI did not see initialized data")"#),
            None
        );
    }

    #[test]
    fn legacy_player_gui_clicks_reach_server_scripts() {
        use rustudio_engine::gui::{GuiArg, GuiEvent};

        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sg = game.doc.find_child(root, "StarterGui").unwrap();
        game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_child(
            InstanceBuilder::new("TextButton").with_child(
                InstanceBuilder::new("Script").with_property("Source", r#"
                    _G.events = {}
                    script.Parent.MouseButton1Down:Connect(function(x, y)
                        table.insert(_G.events, x .. "," .. y)
                    end)
                    script.Parent.MouseButton1Click:Connect(function()
                        table.insert(_G.events, "clicked")
                    end)
                    script.Parent.Activated:Connect(function()
                        table.insert(_G.events, "activated")
                    end)
                "#.to_string()),
            ),
        ));
        game.play_shows_client = false;
        game.start_play_joined();
        tick(&mut game, 6);
        let s = game.play.as_ref().unwrap();
        let gui = game.doc.find_child(s.player, "PlayerGui").unwrap();
        let button = game.doc.dom.descendants_of(gui).find(|i| i.class == "TextButton").unwrap().referent();
        let client = s.map.s2c[&button];
        game.fire_server_gui_buttons(vec![
            GuiEvent::Fire(client, "MouseButton1Down", vec![GuiArg::Num(12.0), GuiArg::Num(34.0)]),
            GuiEvent::Fire(client, "MouseButton1Click", vec![]),
            GuiEvent::Fire(client, "Activated", vec![]),
        ]);
        assert_eq!(
            game.run_luau(Side::Server, r#"assert(table.concat(_G.events, ";") == "12,34;clicked")"#),
            None,
        );
    }

    /// Studio Play (measured): ReplicatedFirst, then StarterPlayerScripts
    /// (no character yet), then CharacterAdded, and only then StarterGui's
    /// LocalScripts, copied into PlayerGui when the character spawns. A
    /// CharacterAdded handler's deferred work runs before they start.
    #[test]
    fn starter_gui_copies_in_after_character_added() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ls = |src: &str| InstanceBuilder::new("LocalScript").with_property("Source", src.to_string());
        let sp = game.doc.find_child(root, "StarterPlayer")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer")));
        let sps = game.doc.find_child(sp, "StarterPlayerScripts")
            .unwrap_or_else(|| game.doc.dom.insert(sp, InstanceBuilder::new("StarterPlayerScripts").with_name("StarterPlayerScripts")));
        let sg = game.doc.find_child(root, "StarterGui")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterGui").with_name("StarterGui")));
        let gui = game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("G"));
        let sss = game.doc.find_child(root, "ServerScriptService")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ServerScriptService")));
        game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", r#"
            local heartbeat = game:GetService("RunService").Heartbeat
            game:GetService("Players").PlayerAdded:Connect(function(player)
                local early = Instance.new("Folder")
                early.Name = "Early"
                early.Parent = player
                for _ = 1, 5 do heartbeat:Wait() end
                local afterBeat = Instance.new("Folder")
                afterBeat.Name = "AfterBeat"
                afterBeat.Parent = player
            end)
        "#.to_string()));
        game.doc.dom.insert(sps, ls(r#"
            local p = game:GetService("Players").LocalPlayer
            _G.log = { "sps char=" .. tostring(p.Character ~= nil) .. " g=" .. tostring(p.PlayerGui:FindFirstChild("G") ~= nil) }
            assert(not p:FindFirstChild("Early"), "PlayerAdded changes arrived in the bootstrap packet")
            p.ChildAdded:Connect(function(child)
                if child.Name == "Early" or child.Name == "AfterBeat" then
                    table.insert(_G.log, child.Name)
                end
            end)
            -- made before the first spawn: Studio keeps both through it
            Instance.new("ScreenGui", p.PlayerGui).Name = "PreGui"
            Instance.new("Folder", p.PlayerGui).Name = "PreFolder"
            p.CharacterAdded:Connect(function()
                table.insert(_G.log, "added")
                task.defer(function() table.insert(_G.log, "deferred") end)
            end)
        "#));
        game.doc.dom.insert(gui, ls(r#"
            local p = game:GetService("Players").LocalPlayer
            assert(p:FindFirstChild("AfterBeat"), "the GUI started before the player's replicated data")
            table.insert(_G.log, "gui char=" .. tostring(p.Character ~= nil))
        "#));
        game.start_play_joined();
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local got = table.concat(_G.log, ",")
                assert(got == "sps char=false g=false,Early,AfterBeat,added,deferred,gui char=true", got)
                local pg = game:GetService("Players").LocalPlayer.PlayerGui
                assert(pg:FindFirstChild("PreGui") and pg:FindFirstChild("PreFolder"), "first spawn reset PlayerGui")
            "#),
            None
        );
    }

    #[test]
    fn appearance_ready_follows_avatar_loading_and_resets_on_respawn() {
        let mut game = Game::new(None);
        // Negative test IDs skip asynchronous account avatar lookups.
        game.start_play_multi_joined(1);
        tick(&mut game, 30);
        // (CoreScript identity: the command bar holds no WritePlayer to make
        // a Player, REE identity_four)
        assert_eq!(game.run_luau_as(Side::Server, r#"
            local p = game.Players:GetPlayers()[1]
            assert(not Instance.new("Player"):HasAppearanceLoaded())
            assert(p:HasAppearanceLoaded(), tostring(p.Character) .. " appearance not ready")
            _G.ready = {}
            p.CharacterAdded:Connect(function()
                table.insert(_G.ready, "add=" .. tostring(p:HasAppearanceLoaded()))
            end)
            p.CharacterAppearanceLoaded:Connect(function(c)
                table.insert(_G.ready, "ready=" .. tostring(c == p.Character and p:HasAppearanceLoaded()))
            end)
            p:LoadCharacter()
        "#, rustudio_engine::runtime::security::CORE), None);
        tick(&mut game, 30);
        assert_eq!(game.run_luau(Side::Server, r#"
            assert(table.concat(_G.ready, ",") == "add=false,ready=true", table.concat(_G.ready, ","))
        "#), None);
        assert_eq!(game.run_luau(Side::Client, "assert(game.Players.LocalPlayer:HasAppearanceLoaded())"), None);
    }

    /// With `StarterPlayer.LoadCharacterAppearance` or the player's
    /// `CanLoadCharacterAppearance` off, the character is the plain grey body
    /// and nothing of the signed-in avatar is on it.
    #[test]
    fn a_character_without_the_appearance_is_plain_grey() {
        use rbx_dom_weak::{types::Variant, ustr};
        use rustudio_engine::rig::{BodyColors, RigType};
        for rig in [RigType::R6, RigType::R15] {
            let mut game = Game::new(None);
            game.play_rig = Some(rig);
            let red = [200, 20, 20];
            game.account.set_test_avatar(rustudio_engine::avatar::AvatarLook {
                user_id: 1,
                r15: rig == RigType::R15,
                colors: BodyColors { head: red, torso: red, left_arm: red, right_arm: red, left_leg: red, right_leg: red },
                shirt: Some("rbxassetid://1".into()),
                pants: Some("rbxassetid://2".into()),
                emotes: vec![("Wave".into(), 3, 1)],
                ..Default::default()
            });
            game.doc.ensure_services();
            let root = game.doc.dom.root_ref();
            let sp = game.doc.find_child(root, "StarterPlayer").unwrap();
            game.doc
                .dom
                .get_by_ref_mut(sp)
                .unwrap()
                .properties
                .insert(ustr("LoadCharacterAppearance"), Variant::Bool(false));
            game.start_play_joined();
            tick(&mut game, 30);
            let look = |game: &mut Game, setup: &str, plain: bool| {
                assert_eq!(game.run_luau(Side::Server, &format!("{setup}\ngame.Players:GetPlayers()[1]:LoadCharacter()")), None);
                tick(game, 30);
                let check = format!(
                    r#"
                        local plain, c = {plain}, game:GetService("Players"):GetPlayers()[1].Character
                        local color = plain and Color3.fromRGB(163, 162, 165) or Color3.fromRGB(200, 20, 20)
                        for _, v in c:GetChildren() do
                            if v:IsA("BasePart") and v.Name ~= "HumanoidRootPart" then
                                assert(v.Color == color, v.Name .. " is " .. v.Color:ToHex())
                            end
                        end
                        for _, class in {{"Shirt", "Pants", "BodyColors"}} do
                            assert((c:FindFirstChildOfClass(class) == nil) == plain, class)
                        end
                        assert((c.Humanoid:FindFirstChildOfClass("HumanoidDescription") == nil) == plain, "description")
                    "#
                );
                assert_eq!(game.run_luau(Side::Server, &check), None, "{rig:?} server, {setup}");
                assert_eq!(game.run_luau(Side::Client, &check), None, "{rig:?} client, {setup}");
            };
            look(&mut game, "", true);
            look(&mut game, "game.StarterPlayer.LoadCharacterAppearance = true", false);
            look(&mut game, "game.Players:GetPlayers()[1].CanLoadCharacterAppearance = false", true);
        }
    }

    #[test]
    fn client_join_sees_appearance_ready_and_character_at_persistent_loaded() {
        use rbx_dom_weak::{types::Variant, ustr};
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ws = game.doc.workspace().unwrap();
        {
            let props = &mut game.doc.dom.get_by_ref_mut(ws).unwrap().properties;
            props.insert(ustr("StreamingEnabled"), Variant::Bool(true));
            props.insert(ustr("StreamingMinRadius"), Variant::Int32(64));
            props.insert(ustr("StreamingTargetRadius"), Variant::Int32(128));
            props.insert(
                ustr("StreamOutBehavior"),
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2)),
            );
            props.insert(
                ustr("SignalBehavior2"),
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2)),
            );
        }
        let sp = game
            .doc
            .find_child(root, "StarterPlayer")
            .unwrap_or_else(|| {
                game.doc
                    .dom
                    .insert(root, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer"))
            });
        game.doc
            .dom
            .get_by_ref_mut(sp)
            .unwrap()
            .properties
            .insert(ustr("LoadCharacterAppearance"), Variant::Bool(false));
        let rf = game
            .doc
            .find_child(root, "ReplicatedFirst")
            .unwrap_or_else(|| {
                game.doc
                    .dom
                    .insert(root, InstanceBuilder::new("ReplicatedFirst").with_name("ReplicatedFirst"))
            });
        game.doc.dom.insert(
            rf,
            InstanceBuilder::new("LocalScript")
                .with_name("FirstProbe")
                .with_property(
                    "Source",
                    r#"
                        local p = game:GetService("Players").LocalPlayer
                        _G.join = {}
                        local function record(tag)
                            _G.join[tag] = string.format(
                                "%s %s %s",
                                tostring(game:IsLoaded()),
                                tostring(p.Character ~= nil),
                                tostring(p:HasAppearanceLoaded())
                            )
                        end
                        game.Loaded:Connect(function() record("loaded") end)
                        workspace.PersistentLoaded:Connect(function() record("persistent") end)
                        p.CharacterAdded:Connect(function() record("character") end)
                        record("entry")
                    "#,
                ),
        );
        // Single-player Play uses positive UserId = 1 (like --play-only),
        // exercising StarterPlayer.LoadCharacterAppearance = false without
        // relying on negative multi-client test IDs.
        game.start_play_joined();
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                    assert(game:GetService("Players").LocalPlayer.UserId > 0)
                    assert(_G.join.character == "true true true", "character=" .. tostring(_G.join.character))
                    assert(_G.join.persistent == "true true true", "persistent=" .. tostring(_G.join.persistent))
                "#
            ),
            None
        );

        // With CharacterAutoLoads = false, PersistentLoaded must still fire without a character.
        let mut manual = Game::new(None);
        let mroot = manual.doc.dom.root_ref();
        let mws = manual.doc.workspace().unwrap();
        {
            let props = &mut manual.doc.dom.get_by_ref_mut(mws).unwrap().properties;
            props.insert(ustr("StreamingEnabled"), Variant::Bool(true));
            props.insert(ustr("StreamingMinRadius"), Variant::Int32(64));
            props.insert(ustr("StreamingTargetRadius"), Variant::Int32(128));
        }
        let players = manual
            .doc
            .find_child(mroot, "Players")
            .unwrap_or_else(|| {
                manual
                    .doc
                    .dom
                    .insert(mroot, InstanceBuilder::new("Players").with_name("Players"))
            });
        manual
            .doc
            .dom
            .get_by_ref_mut(players)
            .unwrap()
            .properties
            .insert(ustr("CharacterAutoLoads"), Variant::Bool(false));
        let mrf = manual
            .doc
            .find_child(mroot, "ReplicatedFirst")
            .unwrap_or_else(|| {
                manual
                    .doc
                    .dom
                    .insert(mroot, InstanceBuilder::new("ReplicatedFirst").with_name("ReplicatedFirst"))
            });
        manual.doc.dom.insert(
            mrf,
            InstanceBuilder::new("LocalScript")
                .with_name("FirstProbe")
                .with_property(
                    "Source",
                    r#"
                        _G.persistent = 0
                        workspace.PersistentLoaded:Connect(function() _G.persistent += 1 end)
                    "#,
                ),
        );
        manual.start_play_multi_joined(1);
        tick(&mut manual, 30);
        assert_eq!(
            manual.run_luau(Side::Client, "assert(_G.persistent == 1, tostring(_G.persistent))"),
            None
        );
    }

    /// Studio Play's respawn (measured): a ResetOnSpawn ScreenGui in PlayerGui
    /// is replaced by a fresh StarterGui copy, one a LocalScript made goes, a
    /// Folder too; a ResetOnSpawn false one (copied or made) stays, never
    /// copied twice.
    #[test]
    fn respawn_resets_player_gui() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sg = game.doc.find_child(root, "StarterGui")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("StarterGui").with_name("StarterGui")));
        game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("Resets"));
        game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("Keeps").with_property("ResetOnSpawn", false));
        game.start_play_joined();
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local pg = game:GetService("Players").LocalPlayer.PlayerGui
                _G.r, _G.k = pg:WaitForChild("Resets"), pg:WaitForChild("Keeps")
                local a = Instance.new("ScreenGui"); a.Name = "MadeResets"; a.Parent = pg
                local b = Instance.new("ScreenGui"); b.Name = "MadeKeeps"; b.ResetOnSpawn = false; b.Parent = pg
                local f = Instance.new("Folder"); f.Name = "MadeFolder"; f.Parent = pg
            "#),
            None
        );
        assert_eq!(game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()"), None);
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local pg = game:GetService("Players").LocalPlayer.PlayerGui
                local function n(name) local k = 0 for _, c in pg:GetChildren() do if c.Name == name then k += 1 end end return k end
                assert(n("Resets") == 1 and pg.Resets ~= _G.r, "Resets not replaced")
                assert(n("Keeps") == 1 and pg.Keeps == _G.k, "Keeps copied again or replaced")
                assert(n("MadeResets") == 0, "MadeResets survived")
                assert(n("MadeKeeps") == 1, "MadeKeeps went")
                assert(n("MadeFolder") == 0, "MadeFolder survived")
            "#),
            None
        );
    }

    /// What a client's CharacterAdded handler puts in PlayerGui survives the
    /// respawn: the client's own PlayerGui reset runs as the Character
    /// change reaches it, before CharacterAdded fires (as in Roblox), not
    /// after it. It used to run after, and took
    /// the HUD such a handler had just cloned in.
    #[test]
    fn character_added_gui_survives_the_respawn_reset() {
        let mut game = Game::new(None);
        game.start_play_joined();
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local lp = game:GetService("Players").LocalPlayer
                _G.adds = 0
                lp.CharacterAdded:Connect(function()
                    _G.adds += 1
                    local g = Instance.new("ScreenGui"); g.Name = "Hud" .. _G.adds; g.Parent = lp.PlayerGui
                end)
                local old = Instance.new("ScreenGui"); old.Name = "Old"; old.Parent = lp.PlayerGui
            "#),
            None
        );
        assert_eq!(game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()"), None);
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local pg = game:GetService("Players").LocalPlayer.PlayerGui
                assert(_G.adds == 1, "CharacterAdded " .. _G.adds)
                assert(pg:FindFirstChild("Hud1"), "the HUD CharacterAdded made went")
                assert(pg:FindFirstChild("Old") == nil, "the old GUI survived")
            "#),
            None
        );
    }

    #[test]
    fn chat_modules_folder_added_when_load_default_chat_enabled() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        if game.doc.find_child(root, "Chat").is_none() {
            game.doc.dom.insert(root, InstanceBuilder::new("Chat").with_name("Chat"));
        }
        game.start_play_joined();
        assert_eq!(
            game.run_luau(Side::Server, r#"assert(game:GetService("Chat"):FindFirstChild("ChatModules") ~= nil, "missing ChatModules")"#),
            None
        );

        let mut game_off = Game::new(None);
        let root_off = game_off.doc.dom.root_ref();
        let chat_off = game_off
            .doc
            .find_child(root_off, "Chat")
            .unwrap_or_else(|| game_off.doc.dom.insert(root_off, InstanceBuilder::new("Chat").with_name("Chat")));
        game_off
            .doc
            .dom
            .get_by_ref_mut(chat_off)
            .unwrap()
            .properties
            .insert(rbx_dom_weak::ustr("LoadDefaultChat"), rbx_dom_weak::types::Variant::Bool(false));
        game_off.start_play_joined();
        assert_eq!(
            game_off.run_luau(Side::Server, r#"assert(game:GetService("Chat"):FindFirstChild("ChatModules") == nil, "unexpected ChatModules")"#),
            None
        );
    }
}

#[cfg(test)]
mod character_weld_and_fall_tests {
    use crate::game::Game;
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_engine::runtime::{RunMode, Side};

    fn tick(game: &mut Game, n: usize) {
        let ctx = egui::Context::default();
        for _ in 0..n {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
    }

    fn with_floor() -> Game {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().expect("workspace");
        game.doc.dom.insert(ws, InstanceBuilder::new("Part").with_name("Floor")
            .with_property("Anchored", true)
            .with_property("Size", rbx_dom_weak::types::Vector3::new(200.0, 2.0, 200.0))
            .with_property("CFrame", rbx_dom_weak::types::CFrame::new(rbx_dom_weak::types::Vector3::new(0.0, -1.0, 0.0), rbx_dom_weak::types::Matrix3::identity())));
        game
    }

    /// Another character, moved by the server, that the client's Animator
    /// animates: in the published frame (the client's DataModel when the
    /// step ends) every limb is where its joint puts it. With the world's
    /// step a job beside the gameplay thread (a networked client's, physics.rs
    /// `start_frame`), a step finishes the last frame (its client half,
    /// whose joints solve ends after RenderStepped) and then begins the next
    /// one up to the world's step: PreAnimation, the Animator, Stepped. The
    /// Animator's new Transforms were published with the limbs the last
    /// solve placed (up to 1.6 studs off for a running character).
    #[test]
    fn animated_limbs_are_published_where_their_joints_put_them() {
        use rbx_dom_weak::types::Variant;
        use rustudio_core::math::Xform;
        let mut game = with_floor();
        game.start_play_joined();
        // A networked client's world: the server's parts fixed colliders it
        // moves, its step a job the next step takes (taken here before each
        // step).
        game.server_front();
        let s = game.play.as_mut().unwrap();
        s.physics.make_all_external(&mut game.doc);
        game.shown_front();
        let step = |game: &mut Game| {
            game.wait_for_play_physics();
            tick(game, 1);
            assert!(
                game.play.as_ref().unwrap().pending_frame.as_ref().is_some_and(|p| p.job.is_some()),
                "the world's step is not a job"
            );
        };
        for _ in 0..10 {
            step(&mut game);
        }
        assert_eq!(game.run_luau(Side::Server, r#"
            local m = Instance.new("Model")
            m.Name = "Other"
            Instance.new("Animator", Instance.new("Humanoid", m))
            local root = Instance.new("Part")
            root.Name = "HumanoidRootPart"; root.Anchored = true; root.Size = Vector3.new(2, 2, 1)
            root.CFrame = CFrame.new(10, 5, 0); root.Parent = m
            local head = Instance.new("Part")
            head.Name = "Head"; head.Size = Vector3.new(2, 1, 1); head.CanCollide = false
            head.CFrame = root.CFrame * CFrame.new(0, 1.5, 0); head.Parent = m
            local neck = Instance.new("Motor6D")
            neck.Name = "Neck"; neck.Part0 = root; neck.Part1 = head; neck.C0 = CFrame.new(0, 1.5, 0)
            neck.Parent = root
            m.PrimaryPart = root
            m.Parent = workspace
        "#), None);
        for _ in 0..10 {
            step(&mut game);
        }
        assert_eq!(game.run_luau(Side::Client, r#"
            local seq = Instance.new("KeyframeSequence")
            seq.Loop = true
            for _, t in {0, 1} do
                local k = Instance.new("Keyframe", seq); k.Time = t
                local p = Instance.new("Pose", k); p.Name = "HumanoidRootPart"
                local head = Instance.new("Pose", p); head.Name = "Head"
                head.CFrame = CFrame.new(3 * t, 0, 0) * CFrame.Angles(0, t, 0)
            end
            local a = Instance.new("Animation")
            a.AnimationId = game:GetService("KeyframeSequenceProvider"):RegisterKeyframeSequence(seq)
            workspace.Other.Humanoid.Animator:LoadAnimation(a):Play(0)
        "#), None);
        // (An unset C1 / Transform is the identity.)
        let frame = |doc: &rustudio_core::doc::Document, r, k: &str| match doc.prop(r, k) {
            Some(Variant::CFrame(c)) => Xform::from_cframe(&c),
            None => Xform { pos: glam::Vec3::ZERO, rot: glam::Mat3::IDENTITY },
            other => panic!("{k}: {other:?}"),
        };
        let then = |a: Xform, b: Xform| Xform { pos: a.apply(b.pos), rot: a.rot * b.rot };
        let mut animated = false;
        for n in 0..30 {
            assert_eq!(
                game.run_luau(Side::Server, "workspace.Other.HumanoidRootPart.CFrame += Vector3.new(0.25, 0, 0)"),
                None
            );
            step(&mut game);
            game.server_front();
            let cd = game.play.as_ref().and_then(|s| s.other_doc.as_ref()).expect("client DataModel");
            let ws = cd.workspace().expect("workspace");
            let model = cd.find_named(ws, "Other").expect("the character reached the client");
            let root = cd.find_named(model, "HumanoidRootPart").unwrap();
            let head = cd.find_named(model, "Head").unwrap();
            let neck = cd.find_named(root, "Neck").unwrap();
            let transform = frame(cd, neck, "Transform");
            animated |= transform.pos.x > 0.1;
            let want = then(then(frame(cd, root, "CFrame"), frame(cd, neck, "C0")), then(transform, frame(cd, neck, "C1").inverse()));
            let off = (want.pos - frame(cd, head, "CFrame").pos).length();
            game.shown_front();
            assert!(off < 1e-3, "step {n}: the Head is {off} studs off its Neck (Transform {:?})", transform.pos);
        }
        assert!(animated, "the Animator never moved the Neck");
    }

    /// A part a server script welds onto the character after it spawned
    /// (the weld made while the part is still unparented, then the part put
    /// in the character, as a game's accessory copy does) moves with the
    /// character as one assembly, as in Studio. It used to be simulated loose
    /// as well, fell away and was culled at FallenPartsDestroyHeight.
    #[test]
    fn part_welded_onto_character_after_spawn_rides_with_it() {
        let mut game = with_floor();
        game.start_play_joined();
        tick(&mut game, 60);
        assert_eq!(game.run_luau(Side::Server, r#"
            local ch = game:GetService("Players"):GetPlayers()[1].Character
            assert(ch, "no character")
            local head = ch:FindFirstChild("Head")
            local p = Instance.new("Part")
            p.Name = "Carried"; p.Size = Vector3.new(1, 1, 1); p.CanCollide = false; p.Massless = true
            p.CFrame = head.CFrame
            local w = Instance.new("Weld"); w.Part0 = head; w.Part1 = p; w.Parent = p
            p.Parent = ch
        "#), None);
        tick(&mut game, 180);
        assert_eq!(game.run_luau(Side::Server, r#"
            local ch = game:GetService("Players"):GetPlayers()[1].Character
            local p = ch:FindFirstChild("Carried")
            assert(p, "the welded part left the character")
            local d = (p.Position - ch.Head.Position).Magnitude
            assert(d < 0.5, "welded part " .. d .. " studs from the head")
        "#), None);
    }

    #[test]
    fn player_uses_workspace_fallen_parts_height() {
        let mut game = with_floor();
        let workspace = game.doc.workspace().unwrap();
        game.doc.set_prop_live(workspace, "FallenPartsDestroyHeight".into(), (-1000.0f32).into());
        game.start_play_joined();
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, r#"
            local character = game:GetService("Players"):GetPlayers()[1].Character
            character:PivotTo(CFrame.new(0, -600, 0))
        "#), None);
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, r#"
            local character = game:GetService("Players"):GetPlayers()[1].Character
            assert(character.HumanoidRootPart.Position.Y < -500)
            assert(character.Humanoid.Health > 0)
            character:PivotTo(CFrame.new(0, -1100, 0))
        "#), None);
        tick(&mut game, 10);
        assert!(game.play.as_ref().unwrap().character.as_ref().unwrap().dead);
    }

    /// Studio (measured in Play): a part below FallenPartsDestroyHeight goes
    /// to Parent nil: ChildRemoved and AncestryChanged fire, Destroying does
    /// not, and it can be parented back.
    #[test]
    fn fallen_part_is_unparented_with_signals() {
        let mut game = with_floor();
        game.start_play_joined();
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, r#"
            _G.fall = {}
            local m = Instance.new("Model"); m.Name = "FallTest"; m.Parent = workspace
            local p = Instance.new("Part"); p.Size = Vector3.new(1, 1, 1)
            p.Position = Vector3.new(50, -490, 50); p.Parent = m
            p.AncestryChanged:Connect(function(_, par) table.insert(_G.fall, "ancestry " .. tostring(par)) end)
            p.Destroying:Connect(function() table.insert(_G.fall, "destroying") end)
            m.ChildRemoved:Connect(function(c) table.insert(_G.fall, "removed " .. c.Name) end)
            _G.fallPart = p
        "#), None);
        tick(&mut game, 180);
        assert_eq!(game.run_luau(Side::Server, r#"
            local got = table.concat(_G.fall, ",")
            assert(_G.fallPart.Parent == nil, "still parented: " .. got)
            assert(string.find(got, "removed Part", 1, true), got)
            assert(string.find(got, "ancestry nil", 1, true), got)
            assert(not string.find(got, "destroying", 1, true), got)
            _G.fallPart.Parent = workspace
            assert(_G.fallPart.Parent == workspace)
        "#), None);
    }

    /// When a Model's PrimaryPart falls below FallenPartsDestroyHeight,
    /// PrimaryPart clears to nil and an ancestor Model left without BaseParts
    /// is removed from the tree (matching Studio).
    #[test]
    fn fallen_primary_part_clears_primary_part_and_empty_model() {
        let mut game = Game::new(None);
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local m = Instance.new("Model"); m.Name = "FallModel"
                local p = Instance.new("Part"); p.Name = "Handle"; p.Size = Vector3.new(1, 1, 1)
                p.Position = Vector3.new(80, -490, 80); p.Parent = m
                m.PrimaryPart = p
                m.Parent = workspace
                _G.fm = m
                _G.fp = p
            "#),
            None
        );
        tick(&mut game, 180);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                assert(_G.fp.Parent == nil, "Handle should unparent")
                assert(_G.fm.PrimaryPart == nil, "PrimaryPart should clear to nil")
                assert(_G.fm.Parent == nil, "empty Model should unparent after last BasePart fell")
            "#),
            None
        );
    }
}

#[cfg(test)]
mod spawn_script_order_tests {
    use crate::game::Game;
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_engine::runtime::{RunMode, Side};

    /// Studio Play: on each spawn the client
    /// runs CharacterAdded, then the new ResetOnSpawn GUI's LocalScript, then the
    /// new character's LocalScript (StarterCharacterScripts). rustudio started the
    /// character's scripts with CharacterAdded, before the GUI's.
    #[test]
    fn gui_local_scripts_start_before_the_characters() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ls = |src: &str| InstanceBuilder::new("LocalScript").with_property("Source", src.to_string());
        let child = |game: &mut Game, parent, class: &str| {
            game.doc.find_child(parent, class)
                .unwrap_or_else(|| game.doc.dom.insert(parent, InstanceBuilder::new(class).with_name(class)))
        };
        let sp = child(&mut game, root, "StarterPlayer");
        let scs = child(&mut game, sp, "StarterCharacterScripts");
        let sps = child(&mut game, sp, "StarterPlayerScripts");
        let sg = child(&mut game, root, "StarterGui");
        let gui = game.doc.dom.insert(sg, InstanceBuilder::new("ScreenGui").with_name("G"));
        game.doc.dom.insert(sps, ls(r#"
            _G.log = {}
            game:GetService("Players").LocalPlayer.CharacterAdded:Connect(function() table.insert(_G.log, "added") end)
        "#));
        game.doc.dom.insert(gui, ls(r#"table.insert(_G.log, "gui")"#));
        game.doc.dom.insert(scs, ls(r#"table.insert(_G.log, "char")"#).with_name("Probe"));
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local got = table.concat(_G.log, ",")
                assert(got == "added,gui,char", got)
            "#),
            None
        );
        assert_eq!(game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()"), None);
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local got = table.concat(_G.log, ",")
                assert(got == "added,gui,char,added,gui,char", got)
            "#),
            None
        );
    }
}

/// Unparent parts that fell below `Workspace.FallenPartsDestroyHeight`.
/// Matches Studio: clears `PrimaryPart` (preserving `WorldPivotData`) on any
/// ancestor `Model` whose `PrimaryPart` fell, unparents the fallen part, and
/// also unparents ancestor `Model`s (other than Workspace/characters) left
/// with no remaining `BasePart` descendants. Returns `(signals, removed)`.
fn unparent_fallen_parts(doc: &mut Document, fallen: &[Ref]) -> (Vec<(Ref, Ref, Vec<Ref>)>, Vec<Ref>) {
    let mut signals: Vec<(Ref, Ref, Vec<Ref>)> = Vec::new();
    let mut removed: Vec<Ref> = Vec::new();
    for &r in fallen {
        let Some(old) = doc.dom.get_by_ref(r).map(|i| i.parent()) else { continue };
        if old.is_none() {
            continue;
        }
        // Clear PrimaryPart on any ancestor Model pointing to `r` or its subtree.
        let mut clear_models: Vec<(Ref, Option<rbx_dom_weak::types::CFrame>)> = Vec::new();
        let mut cur = old;
        while cur.is_some() {
            let Some(inst) = doc.dom.get_by_ref(cur) else { break };
            if doc::is_a(&inst.class, "Model") {
                if let Some(Variant::Ref(pp)) = doc.prop(cur, "PrimaryPart") {
                    if pp.is_some() && (pp == r || doc.is_ancestor(r, pp)) {
                        let cf = match doc.prop(pp, "CFrame") {
                            Some(Variant::CFrame(c)) => Some(c),
                            _ => None,
                        };
                        clear_models.push((cur, cf));
                    }
                }
            }
            cur = inst.parent();
        }
        for (model, cf) in clear_models {
            doc.set_prop_live(model, "PrimaryPart".into(), Variant::Ref(Ref::none()));
            if let Some(c) = cf {
                doc.set_prop_live(model, "WorldPivotData".into(), Variant::OptionalCFrame(Some(c)));
            }
        }
        let below: Vec<Ref> = std::iter::once(r)
            .chain(doc.dom.descendants_of(r).map(|i| i.referent()).filter(|d| *d != r))
            .collect();
        doc.dom.transfer_within(r, Ref::none());
        doc.mark_tree(r);
        signals.push((r, old, below));
        removed.push(r);

        // Studio removes ancestor Models left without any BasePart descendants
        // after a part falls below FallenPartsDestroyHeight (excluding Workspace
        // and character models carrying a Humanoid).
        let mut anc = old;
        while anc.is_some() {
            let Some(inst) = doc.dom.get_by_ref(anc) else { break };
            if inst.class != "Model" {
                break;
            }
            let has_part_or_hum = doc
                .dom
                .descendants_of(anc)
                .any(|d| d.referent() != anc && (doc::is_a(&d.class, "BasePart") || d.class == "Humanoid"));
            if has_part_or_hum {
                break;
            }
            let m_old = inst.parent();
            let m_below: Vec<Ref> = std::iter::once(anc)
                .chain(doc.dom.descendants_of(anc).map(|i| i.referent()).filter(|d| *d != anc))
                .collect();
            doc.dom.transfer_within(anc, Ref::none());
            doc.mark_tree(anc);
            if m_old.is_some() {
                signals.push((anc, m_old, m_below));
            }
            removed.push(anc);
            anc = m_old;
        }
    }
    (signals, removed)
}

#[cfg(test)]
mod respawn_gui_tests {
    use crate::game::Game;
    use rbx_dom_weak::types::{self as rbx_types, Variant};
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_engine::runtime::{RunMode, Side};

    /// Studio 0.748 (a test place's HP bar): on each
    /// spawn after the first, PlayerGui's ResetOnSpawn children are destroyed and
    /// StarterGui's copied in again, with Player.Character already the new model, so
    /// the copy's LocalScript reads the new Humanoid (100 / 100). rustudio kept the
    /// first copy, still bound to the dead Humanoid (HP 0 / 100).
    #[test]
    fn respawn_recopies_reset_on_spawn_guis_bound_to_the_new_humanoid() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let sg = match game.doc.find_child(root, "StarterGui") {
            Some(s) => s,
            None => game.doc.dom.insert(root, InstanceBuilder::new("StarterGui").with_name("StarterGui")),
        };
        let script = |counter: &str| {
            format!(
                r#"local p = game:GetService("Players").LocalPlayer
                local c = p.Character or p.CharacterAdded:Wait()
                local h = c:WaitForChild("Humanoid")
                script.Parent:SetAttribute("hp", h.Health)
                _G.{counter} = (_G.{counter} or 0) + 1"#
            )
        };
        for (name, reset) in [("Reset", true), ("Keep", false)] {
            let g = game.doc.dom.insert(
                sg,
                InstanceBuilder::new("ScreenGui").with_name(name).with_property("ResetOnSpawn", reset),
            );
            game.doc.dom.insert(
                g,
                InstanceBuilder::new("LocalScript").with_name("Bind").with_property("Source", script(name)),
            );
        }
        game.start_play_joined();
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                if not plr.Character then plr:LoadCharacter() end
            "#),
            None
        );
        tick(&mut game, 60);
        assert_eq!(
            game.run_luau(Side::Client, "local pg = game:GetService('Players').LocalPlayer.PlayerGui
                assert(pg.Reset:GetAttribute('hp') == 100, 'first hp ' .. tostring(pg.Reset:GetAttribute('hp')))
                _G.keepGui = pg.Keep"),
            None
        );
        // Dies (Health 0), then respawns.
        assert_eq!(
            game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1].Character.Humanoid.Health = 0"),
            None
        );
        tick(&mut game, 10);
        assert_eq!(game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()"), None);
        tick(&mut game, 60);
        assert_eq!(
            game.run_luau(Side::Client, "local pg = game:GetService('Players').LocalPlayer.PlayerGui
                local n = 0
                for _, g in pg:GetChildren() do if g.Name == 'Reset' then n += 1 end end
                assert(n == 1, n .. ' Reset guis')
                assert(_G.Reset == 2, 'Reset ran ' .. tostring(_G.Reset))
                assert(pg.Reset:GetAttribute('hp') == 100, 'hp after respawn ' .. tostring(pg.Reset:GetAttribute('hp')))
                assert(_G.Keep == 1, 'Keep ran ' .. tostring(_G.Keep))
                assert(pg.Keep == _G.keepGui, 'Keep was replaced')"),
            None
        );
    }

    /// Sitting in an unanchored VehicleSeat moves the character onto the seat
    /// without pulling the vehicle toward the character, switches
    /// CurrentCamera.CameraSubject to the VehicleSeat on the client, and
    /// unseating zeroes Throttle/Steer and restores CameraSubject to Humanoid.
    #[test]
    fn vehicle_seat_seating_camera_subject_and_unseat() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ws = game.doc.workspace().unwrap();
        let car = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Car"));
        let chassis = game.doc.dom.insert(
            car,
            InstanceBuilder::new("Part")
                .with_name("Chassis")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(6.0, 1.0, 10.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(40.0, 3.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(false)),
        );
        let seat = game.doc.dom.insert(
            car,
            InstanceBuilder::new("VehicleSeat")
                .with_name("DriveSeat")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(2.0, 1.0, 2.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(40.0, 4.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(false)),
        );
        game.doc.dom.insert(
            seat,
            InstanceBuilder::new("WeldConstraint")
                .with_name("SeatToChassis")
                .with_property("Part0", Variant::Ref(chassis))
                .with_property("Part1", Variant::Ref(seat)),
        );
        // Floor under spawn and car.
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(20.0, 0.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        let _ = root;
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                local hum = plr.Character:WaitForChild("Humanoid")
                workspace.Car.DriveSeat:Sit(hum)
            "#),
            None
        );
        tick(&mut game, 15);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local seat = workspace.Car.DriveSeat
                local ch = workspace.Car.Chassis
                assert(seat.Occupant ~= nil, "Occupant should be set")
                assert(ch.Position.X > 35, "unanchored car must not teleport to spawn: " .. tostring(ch.Position))
                local cam = workspace.CurrentCamera
                assert(cam.CameraSubject == seat, "CameraSubject should switch to VehicleSeat, got " .. tostring(cam.CameraSubject))
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local plr = game:GetService("Players"):GetPlayers()[1]
                plr.Character.Humanoid.Sit = false
            "#),
            None
        );
        tick(&mut game, 15);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local plr = game:GetService("Players").LocalPlayer
                local hum = plr.Character.Humanoid
                local seat = workspace.Car.DriveSeat
                assert(seat.Occupant == nil, "Occupant should clear on unseat")
                assert(seat.Throttle == 0 and seat.Steer == 0, "Throttle/Steer should zero on unseat")
                local cam = workspace.CurrentCamera
                assert(cam.CameraSubject == hum, "CameraSubject should restore to Humanoid, got " .. tostring(cam.CameraSubject))
            "#),
            None
        );
    }

    /// A SeatWeld a server script makes under a Disabled VehicleSeat (how a
    /// car game seats its driver) seats the humanoid: Occupant, SeatPart
    /// and Sit, as a Roblox Seat does for any Weld named SeatWeld.
    #[test]
    fn a_scripted_seat_weld_seats_the_humanoid() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("VehicleSeat")
                .with_name("DriveSeat")
                .with_property("Disabled", Variant::Bool(true))
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(2.0, 1.0, 2.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(30.0, 1.5, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(0.0, 0.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local root = game:GetService("Players"):GetPlayers()[1].Character:WaitForChild("HumanoidRootPart")
                local seat = workspace.DriveSeat
                local w = Instance.new("Weld")
                w.Name = "SeatWeld"
                w.Part0 = seat
                w.Part1 = root
                w.C0 = CFrame.new(0, 0.5, 0)
                w.C1 = CFrame.new(0, -1.5, 0)
                w.Parent = seat
            "#),
            None
        );
        tick(&mut game, 15);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character.Humanoid
                local seat = workspace.DriveSeat
                assert(seat.Occupant == hum, "Occupant: " .. tostring(seat.Occupant))
                assert(hum.SeatPart == seat, "SeatPart: " .. tostring(hum.SeatPart))
                assert(hum.Sit, "Sit")
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local cam = workspace.CurrentCamera
                assert(cam.CameraSubject == workspace.DriveSeat, "CameraSubject: " .. tostring(cam.CameraSubject))
            "#),
            None
        );
    }

    /// The driver's client sets its seat's ThrottleFloat / SteerFloat each
    /// frame (as the PlayerModule's VehicleController does) and the server's
    /// seat follows, its Throttle / Steer the floats rounded half away from
    /// zero (a Roblox server takes those two floats from a client).
    #[test]
    fn a_drivers_seat_floats_reach_the_server() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        for (name, class, pos, size) in [
            ("DriveSeat", "VehicleSeat", rbx_types::Vector3::new(30.0, 1.5, 0.0), rbx_types::Vector3::new(2.0, 1.0, 2.0)),
            ("Floor", "Part", rbx_types::Vector3::new(0.0, 0.0, 0.0), rbx_types::Vector3::new(200.0, 2.0, 200.0)),
        ] {
            game.doc.dom.insert(
                ws,
                InstanceBuilder::new(class)
                    .with_name(name)
                    .with_property("Size", Variant::Vector3(size))
                    .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(pos, rbx_types::Matrix3::identity())))
                    .with_property("Anchored", Variant::Bool(true)),
            );
        }
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character:WaitForChild("Humanoid")
                workspace.DriveSeat:Sit(hum)
            "#),
            None
        );
        tick(&mut game, 15);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local seat = workspace.DriveSeat
                _G.changed_props = {}
                seat.Changed:Connect(function(p)
                    if p == "Throttle" or p == "Steer" then
                        table.insert(_G.changed_props, p .. "=" .. tostring(seat[p]))
                    end
                end)
                -- after the PlayerModule's VehicleController, which writes
                -- the seat each render step from the (idle) keys
                game:GetService("RunService"):BindToRenderStep("Drive", Enum.RenderPriority.Last.Value, function()
                    seat.ThrottleFloat = 0.7
                    seat.SteerFloat = -0.3
                end)
            "#),
            None
        );
        tick(&mut game, 3);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local seat = workspace.DriveSeat
                local hum = game:GetService("Players").LocalPlayer.Character.Humanoid
                assert(hum.SeatPart == seat, "client SeatPart " .. tostring(hum.SeatPart))
                assert(math.abs(seat.ThrottleFloat - 0.7) < 1e-4, "client ThrottleFloat " .. seat.ThrottleFloat)
                assert(seat.Throttle == 1, "client Throttle must couple immediately: " .. seat.Throttle)
                assert(seat.Steer == 0, "client Steer must couple immediately: " .. seat.Steer)
                assert(#_G.changed_props >= 1 and _G.changed_props[1] == "Throttle=1",
                    "client Changed('Throttle') must fire for LocalCarScript: " .. table.concat(_G.changed_props, ","))
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local seat = workspace.DriveSeat
                assert(math.abs(seat.ThrottleFloat - 0.7) < 1e-4, "ThrottleFloat " .. seat.ThrottleFloat)
                assert(math.abs(seat.SteerFloat + 0.3) < 1e-4, "SteerFloat " .. seat.SteerFloat)
                assert(seat.Throttle == 1, "Throttle " .. seat.Throttle)
                assert(seat.Steer == 0, "Steer " .. seat.Steer)
            "#),
            None
        );
    }

    /// The seated driver's client simulates its car with its own values: a
    /// LocalScript setting the car's HingeConstraint motors drives it,
    /// though the server's motors never change (the client owns the whole
    /// mechanism, the wheels on their hinges included).
    #[test]
    fn a_drivers_client_motors_drive_its_car() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        let cf = |x: f32, y: f32, z: f32| Variant::CFrame(rbx_types::CFrame::new(rbx_types::Vector3::new(x, y, z), rbx_types::Matrix3::identity()));
        let v3 = |x: f32, y: f32, z: f32| Variant::Vector3(rbx_types::Vector3::new(x, y, z));
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", v3(400.0, 2.0, 400.0))
                .with_property("CFrame", cf(0.0, 0.0, 0.0))
                .with_property("Anchored", Variant::Bool(true)),
        );
        let car = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Car"));
        let chassis = game.doc.dom.insert(
            car,
            InstanceBuilder::new("Part")
                .with_name("Chassis")
                .with_property("Size", v3(6.0, 1.0, 10.0))
                .with_property("CFrame", cf(30.0, 3.0, 0.0))
                .with_property("Anchored", Variant::Bool(false)),
        );
        let seat = game.doc.dom.insert(
            car,
            InstanceBuilder::new("VehicleSeat")
                .with_name("DriveSeat")
                .with_property("Size", v3(2.0, 1.0, 2.0))
                .with_property("CFrame", cf(30.0, 4.0, 1.0))
                .with_property("Anchored", Variant::Bool(false)),
        );
        game.doc.dom.insert(
            seat,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0", Variant::Ref(chassis))
                .with_property("Part1", Variant::Ref(seat)),
        );
        for (x, z) in [(-3.5, -3.5), (3.5, -3.5), (-3.5, 3.5), (3.5, 3.5)] {
            let a0 = game.doc.dom.insert(
                chassis,
                InstanceBuilder::new("Attachment").with_property("CFrame", cf(x, -0.5, z)),
            );
            let wheel = game.doc.dom.insert(
                car,
                InstanceBuilder::new("Part")
                    .with_name("Wheel")
                    .with_property("Shape", Variant::Enum(rbx_types::Enum::from_u32(2)))
                    .with_property("Size", v3(1.0, 3.0, 3.0))
                    .with_property("CFrame", cf(30.0 + x, 2.5, z))
                    .with_property("Anchored", Variant::Bool(false)),
            );
            let a1 = game.doc.dom.insert(wheel, InstanceBuilder::new("Attachment").with_property("CFrame", cf(0.0, 0.0, 0.0)));
            game.doc.dom.insert(
                chassis,
                InstanceBuilder::new("HingeConstraint")
                    .with_name("Motor")
                    .with_property("Attachment0", Variant::Ref(a0))
                    .with_property("Attachment1", Variant::Ref(a1))
                    .with_property("ActuatorType", Variant::Enum(rbx_types::Enum::from_u32(1)))
                    .with_property("MotorMaxTorque", Variant::Float32(20000.0))
                    .with_property("AngularVelocity", Variant::Float32(0.0)),
            );
        }
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character:WaitForChild("Humanoid")
                workspace.Car.DriveSeat:Sit(hum)
            "#),
            None
        );
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Client, r#"
                for _, h in workspace.Car.Chassis:GetChildren() do
                    if h:IsA("HingeConstraint") then h.AngularVelocity = -10 end
                end
            "#),
            None
        );
        tick(&mut game, 90);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local car = workspace.Car
                assert(car.DriveSeat.Occupant ~= nil, "seated")
                assert(car.Chassis.Motor.AngularVelocity == 0, "the server's motors stay")
                assert(car.Chassis.Position.Z < -4, "the car drove forward: " .. tostring(car.Chassis.Position))
            "#),
            None
        );
    }

    /// A car driven by legacy BodyMovers its driver's LocalScript sets each
    /// frame (a BodyForce pushing the chassis, a BodyAngularVelocity turning
    /// it), its wheels on free CylindricalConstraints with springs: the
    /// seated driver's client drives it with its own values.
    #[test]
    fn a_drivers_client_body_movers_drive_its_car() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        let cf = |x: f32, y: f32, z: f32| Variant::CFrame(rbx_types::CFrame::new(rbx_types::Vector3::new(x, y, z), rbx_types::Matrix3::identity()));
        let v3 = |x: f32, y: f32, z: f32| Variant::Vector3(rbx_types::Vector3::new(x, y, z));
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", v3(400.0, 2.0, 400.0))
                .with_property("CFrame", cf(0.0, 0.0, 0.0))
                .with_property("Anchored", Variant::Bool(true)),
        );
        let car = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Car"));
        let chassis = game.doc.dom.insert(
            car,
            InstanceBuilder::new("Part")
                .with_name("Chassis")
                .with_property("Size", v3(6.0, 1.0, 10.0))
                .with_property("CFrame", cf(30.0, 4.0, 0.0))
                .with_property("CanCollide", Variant::Bool(false)),
        );
        game.doc.dom.insert(chassis, InstanceBuilder::new("BodyForce"));
        game.doc.dom.insert(
            chassis,
            InstanceBuilder::new("BodyAngularVelocity")
                .with_property("MaxTorque", v3(0.0, 400000.0, 0.0))
                .with_property("AngularVelocity", v3(0.0, 0.0, 0.0)),
        );
        let seat = game.doc.dom.insert(
            car,
            InstanceBuilder::new("VehicleSeat")
                .with_name("DriveSeat")
                .with_property("Size", v3(2.0, 1.0, 2.0))
                .with_property("CFrame", cf(30.0, 5.0, 1.0))
                .with_property("CanCollide", Variant::Bool(false)),
        );
        game.doc.dom.insert(
            seat,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0", Variant::Ref(chassis))
                .with_property("Part1", Variant::Ref(seat)),
        );
        let knuckle = game.doc.dom.insert(
            car,
            InstanceBuilder::new("Part")
                .with_name("Knuckle")
                .with_property("Size", v3(1.0, 1.0, 1.0))
                .with_property("CFrame", cf(30.0, 5.0, -4.0))
                .with_property("CanCollide", Variant::Bool(false)),
        );
        game.doc.dom.insert(
            chassis,
            InstanceBuilder::new("Weld")
                .with_name("KnuckleWeld")
                .with_property("Part0", Variant::Ref(chassis))
                .with_property("Part1", Variant::Ref(knuckle))
                .with_property("C0", cf(0.0, 1.0, -4.0)),
        );
        // The slider runs down Attachment0's X; InclinationAngle 90 turns
        // the wheel about Attachment0's Y, the axle.
        let down = rbx_types::Matrix3::new(
            rbx_types::Vector3::new(0.0, 1.0, 0.0),
            rbx_types::Vector3::new(-1.0, 0.0, 0.0),
            rbx_types::Vector3::new(0.0, 0.0, 1.0),
        );
        for (x, z) in [(-3.5, -3.5), (3.5, -3.5), (-3.5, 3.5), (3.5, 3.5)] {
            let a0 = game.doc.dom.insert(
                chassis,
                InstanceBuilder::new("Attachment")
                    .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(rbx_types::Vector3::new(x, -0.5, z), down))),
            );
            let wheel = game.doc.dom.insert(
                car,
                InstanceBuilder::new("Part")
                    .with_name("Wheel")
                    .with_property("Shape", Variant::Enum(rbx_types::Enum::from_u32(0)))
                    .with_property("Size", v3(3.0, 3.0, 3.0))
                    .with_property("CFrame", cf(30.0 + x, 1.5, z)),
            );
            let a1 = game.doc.dom.insert(wheel, InstanceBuilder::new("Attachment").with_property("CFrame", cf(0.0, 0.0, 0.0)));
            game.doc.dom.insert(
                chassis,
                InstanceBuilder::new("CylindricalConstraint")
                    .with_property("Attachment0", Variant::Ref(a0))
                    .with_property("Attachment1", Variant::Ref(a1))
                    .with_property("InclinationAngle", Variant::Float32(90.0))
                    .with_property("LimitsEnabled", Variant::Bool(true))
                    .with_property("LowerLimit", Variant::Float32(1.0))
                    .with_property("UpperLimit", Variant::Float32(3.0)),
            );
            game.doc.dom.insert(
                chassis,
                InstanceBuilder::new("SpringConstraint")
                    .with_property("Attachment0", Variant::Ref(a0))
                    .with_property("Attachment1", Variant::Ref(a1))
                    .with_property("Stiffness", Variant::Float32(20000.0))
                    .with_property("Damping", Variant::Float32(500.0))
                    .with_property("FreeLength", Variant::Float32(3.5)),
            );
        }
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character:WaitForChild("Humanoid")
                workspace.Car.DriveSeat:Sit(hum)
            "#),
            None
        );
        // Long enough to settle asleep on its springs.
        tick(&mut game, 240);
        let at = |game: &mut Game| {
            game.run_luau(Side::Server, "error(tostring(workspace.Car.Chassis.Position))").unwrap_or_default()
        };
        eprintln!("seated at {}", at(&mut game));
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local c = workspace.Car.Chassis
                _G.push = -2000
                game:GetService("RunService").Heartbeat:Connect(function()
                    c.BodyForce.Force = Vector3.new(0, 0, _G.push)
                end)
            "#),
            None
        );
        for _ in 0..4 {
            tick(&mut game, 15);
            eprintln!("driving at {}", at(&mut game));
        }
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local car = workspace.Car
                assert(car.DriveSeat.Occupant ~= nil, "seated")
                assert(car.Chassis.Position.Z < -4, "the car drove forward: " .. tostring(car.Chassis.Position))
            "#),
            None
        );
        // The client turns it with its BodyAngularVelocity, and swings its
        // knuckle by the weld's C1: both act for the server too.
        assert_eq!(
            game.run_luau(Side::Client, r#"
                _G.push = 0
                local c = workspace.Car.Chassis
                c.BodyAngularVelocity.AngularVelocity = Vector3.new(0, 1, 0)
                c.KnuckleWeld.C1 = CFrame.Angles(0, math.rad(30), 0)
            "#),
            None
        );
        tick(&mut game, 60);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local car = workspace.Car
                local look = car.Chassis.CFrame.LookVector
                assert(look.X < -0.3, "the car turned left: " .. tostring(look))
                local rel = car.Chassis.CFrame:ToObjectSpace(car.Knuckle.CFrame)
                local _, y = rel:ToOrientation()
                assert(math.abs(math.deg(y) + 30) < 1, "the knuckle turned by the client's C1: " .. math.deg(y))
                assert(car.Chassis.KnuckleWeld.C1 == CFrame.new(), "the server's C1 stays")
            "#),
            None
        );
    }

    /// Seat:Sit seats a humanoid in a Disabled seat, and it stays seated
    /// (as in Roblox, which never reads Disabled there).
    #[test]
    fn sit_takes_a_disabled_seat() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        for (name, class, size, pos) in [
            ("Seat", "Seat", (2.0, 1.0, 2.0), (20.0, 1.5, 0.0)),
            ("Floor", "Part", (200.0, 2.0, 200.0), (0.0, 0.0, 0.0)),
        ] {
            let b = InstanceBuilder::new(class)
                .with_name(name)
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(size.0, size.1, size.2)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(pos.0, pos.1, pos.2),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true));
            game.doc.dom.insert(ws, if class == "Seat" { b.with_property("Disabled", Variant::Bool(true)) } else { b });
        }
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                workspace.Seat:Sit(game:GetService("Players"):GetPlayers()[1].Character:WaitForChild("Humanoid"))
            "#),
            None
        );
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character.Humanoid
                assert(workspace.Seat.Disabled, "still disabled")
                assert(hum.SeatPart == workspace.Seat, "SeatPart " .. tostring(hum.SeatPart))
                assert(workspace.Seat.Occupant == hum, "Occupant " .. tostring(workspace.Seat.Occupant))
            "#),
            None
        );
    }

    /// A seated character stays in its seat when it jumps with its Jumping
    /// state disabled or with a JumpHeight of 0, and gets up once it can
    /// jump again (Studio 0.749: a car game's Space as a handbrake).
    #[test]
    fn seated_jump_needs_jumping_enabled_and_height() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Seat")
                .with_name("Seat")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(2.0, 1.0, 2.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(20.0, 1.5, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(0.0, 0.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character:WaitForChild("Humanoid")
                workspace.Seat:Sit(hum)
                hum:SetStateEnabled(Enum.HumanoidStateType.Jumping, false)
            "#),
            None
        );
        tick(&mut game, 15);
        let jump = |game: &mut Game, setup: &str| {
            assert_eq!(
                game.run_luau(Side::Client, &format!(
                    "local hum = game.Players.LocalPlayer.Character.Humanoid
                    {setup}
                    hum.Jump = true"
                )),
                None
            );
            tick(game, 20);
        };
        let seated = |game: &mut Game| {
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character.Humanoid
                assert(hum.SeatPart == workspace.Seat, "got up: SeatPart " .. tostring(hum.SeatPart))
            "#)
        };
        // Jumping disabled: stays seated.
        jump(&mut game, "hum:SetStateEnabled(Enum.HumanoidStateType.Jumping, false)");
        assert_eq!(seated(&mut game), None);
        // Jumping enabled, but no jump height: stays seated.
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character.Humanoid
                hum:SetStateEnabled(Enum.HumanoidStateType.Jumping, true)
                hum.UseJumpPower = false
                hum.JumpHeight = 0
            "#),
            None
        );
        jump(
            &mut game,
            "hum:SetStateEnabled(Enum.HumanoidStateType.Jumping, true) hum.UseJumpPower = false hum.JumpHeight = 0",
        );
        assert_eq!(seated(&mut game), None);
        // Able to jump: gets up.
        assert_eq!(
            game.run_luau(Side::Server, "game:GetService('Players'):GetPlayers()[1].Character.Humanoid.JumpHeight = 7.2"),
            None
        );
        jump(&mut game, "hum.JumpHeight = 7.2");
        assert!(seated(&mut game).is_some(), "a jump that can happen gets the character up");
    }

    /// A client's Humanoid:ChangeState(Dead) kills its character (a game's
    /// reset button): Roblox queues Dead like any
    /// other state. It used to be ignored, so the character stood on and
    /// its server never heard of a death.
    #[test]
    fn change_state_dead_kills_the_character() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(
                Side::Client,
                "game.Players.LocalPlayer.Character.Humanoid:ChangeState(Enum.HumanoidStateType.Dead)"
            ),
            None
        );
        tick(&mut game, 5);
        assert!(game.play.as_ref().and_then(|s| s.character.as_ref()).is_some_and(|c| c.dead), "the character died");
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character.Humanoid
                assert(hum.Health == 0, "server Health " .. hum.Health)
            "#),
            None
        );
    }

    /// A death schedules and executes respawn at Players.RespawnTime (default
    /// 5 s, .rbxl property value, and live Luau updates; negative clamps to 0).
    #[test]
    fn respawn_delay_follows_players_respawn_time() {
        for (configured, expected_luau, seconds, expected_warn) in [
            (Some(0.5f32), 0.5f64, 0.5f64, "respawning in 0.5 s"),
            (None, 5.0, 5.0, "respawning in 5 s"),
        ] {
            let mut game = Game::new(None);
            let root = game.doc.dom.root_ref();
            let players = match game.doc.find_child(root, "Players") {
                Some(p) => p,
                None => game
                    .doc
                    .dom
                    .insert(root, InstanceBuilder::new("Players").with_name("Players")),
            };
            if let Some(t) = configured {
                if let Some(i) = game.doc.dom.get_by_ref_mut(players) {
                    i.properties
                        .insert(rbx_dom_weak::ustr("RespawnTime"), Variant::Float32(t));
                }
            }
            let ws = game.doc.workspace().unwrap();
            game.doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("Floor")
                    .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                    .with_property("Anchored", Variant::Bool(true)),
            );
            game.start_play_joined();
            let ctx = egui::Context::default();
            let tick = |game: &mut Game| game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            let time = |game: &Game| game.play.as_ref().expect("playing").time;
            let dead = |game: &Game| game.play.as_ref().and_then(|s| s.character.as_ref()).is_some_and(|c| c.dead);
            for _ in 0..30 {
                tick(&mut game);
            }
            assert_eq!(
                game.run_luau(
                    Side::Server,
                    &format!(
                        "local rt = game:GetService('Players').RespawnTime; assert(math.abs(rt - {expected_luau}) < 1e-4, 'got ' .. tostring(rt))"
                    ),
                ),
                None
            );
            assert_eq!(
                game.run_luau(
                    Side::Client,
                    "game.Players.LocalPlayer.Character.Humanoid:ChangeState(Enum.HumanoidStateType.Dead)"
                ),
                None
            );
            let mut bracket = None;
            for _ in 0..30 {
                let before = time(&game);
                tick(&mut game);
                if dead(&game) {
                    bracket = Some((before, time(&game)));
                    break;
                }
            }
            let (before, after) = bracket.expect("the character died");
            let due = game
                .play
                .as_ref()
                .and_then(|s| s.respawn_at)
                .expect("auto-loading character schedules a respawn");
            assert!(
                due >= before + seconds - 1e-9 && due <= after + seconds + 1e-9,
                "RespawnTime {configured:?}: respawn due at {due}, death within [{before}, {after}]"
            );
            assert!(
                game.log.iter().any(|e| e.text.contains(expected_warn)),
                "expected warning containing {expected_warn:?}, log: {:?}",
                game.log.iter().map(|e| e.text.as_str()).collect::<Vec<_>>()
            );
            if configured == Some(0.5) {
                // Wait for the 0.5 s respawn to finish, then update RespawnTime
                // from Luau at runtime and confirm the next death uses 0.25 s.
                for _ in 0..45 {
                    tick(&mut game);
                    if !dead(&game) {
                        break;
                    }
                }
                assert!(!dead(&game), "character should have respawned after 0.5 s");
                assert_eq!(
                    game.run_luau(
                        Side::Server,
                        "game:GetService('Players').RespawnTime = 0.25; assert(math.abs(game:GetService('Players').RespawnTime - 0.25) < 1e-4)"
                    ),
                    None
                );
                assert_eq!(
                    game.run_luau(
                        Side::Server,
                        "game:GetService('Players'):GetPlayers()[1].Character.Humanoid.Health = 0"
                    ),
                    None
                );
                let mut bracket2 = None;
                for _ in 0..30 {
                    let before2 = time(&game);
                    tick(&mut game);
                    if dead(&game) {
                        bracket2 = Some((before2, time(&game)));
                        break;
                    }
                }
                let (b2, a2) = bracket2.expect("second death");
                let due2 = game.play.as_ref().and_then(|s| s.respawn_at).expect("second respawn_at");
                assert!(
                    due2 >= b2 + 0.25 - 1e-9 && due2 <= a2 + 0.25 + 1e-9,
                    "live RespawnTime 0.25: due at {due2}, death within [{b2}, {a2}]"
                );
                assert!(
                    game.log.iter().any(|e| e.text.contains("respawning in 0.25 s")),
                    "expected 0.25 s warning in log"
                );
            }
        }
    }

    #[test]
    fn respawn_time_clamps_negative_values_to_zero() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let players = match game.doc.find_child(root, "Players") {
            Some(p) => p,
            None => game
                .doc
                .dom
                .insert(root, InstanceBuilder::new("Players").with_name("Players")),
        };
        if let Some(i) = game.doc.dom.get_by_ref_mut(players) {
            i.properties
                .insert(rbx_dom_weak::ustr("RespawnTime"), Variant::Float32(-2.0));
        }
        assert_eq!(game.respawn_time(), 0.0);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            if let Some(i) = game.doc.dom.get_by_ref_mut(players) {
                i.properties
                    .insert(rbx_dom_weak::ustr("RespawnTime"), Variant::Float32(bad));
            }
            assert_eq!(game.respawn_time(), 5.0);
        }
    }

    /// The server sees its player's Humanoid as the client drives it: the
    /// client's MoveDirection and Jump reach the server's Humanoid, with
    /// Changed there (MoveDirectionInternal / JumpReplicate), and the client
    /// keeps its own. The server's MoveDirection used to read zero.
    #[test]
    fn the_server_hears_the_clients_move_direction_and_jump() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.start_play_joined();
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 30);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character.Humanoid
                _G.moves, _G.jumps = 0, {}
                hum:GetPropertyChangedSignal("MoveDirection"):Connect(function() _G.moves += 1 end)
                hum:GetPropertyChangedSignal("Jump"):Connect(function() table.insert(_G.jumps, hum.Jump) end)
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local hum = game.Players.LocalPlayer.Character.Humanoid
                game:GetService("RunService").RenderStepped:Connect(function() hum:Move(Vector3.new(1, 0, 0)) end)
                hum.Jump = true
            "#),
            None
        );
        tick(&mut game, 5);
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character.Humanoid
                assert(hum.MoveDirection.X > 0.99, "server MoveDirection " .. tostring(hum.MoveDirection))
                assert(_G.moves >= 1, "no MoveDirection Changed on the server")
                assert(_G.jumps[1] == true, "server Jump changes: " .. #_G.jumps)
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local hum = game.Players.LocalPlayer.Character.Humanoid
                assert(hum.MoveDirection.X > 0.99, "client MoveDirection " .. tostring(hum.MoveDirection))
            "#),
            None
        );
    }

    /// In streaming integrity mode PauseOutsideLoadedArea a player joins
    /// with GameplayPaused set by the server, and its client clears it once
    /// its first stream is in; the server's copy follows the client's.
    /// Before, the server's copy never changed and the client's was never
    /// set at the join.
    #[test]
    fn gameplay_paused_is_set_at_the_join_and_cleared_by_the_client() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let ws = game.doc.workspace().unwrap();
        if let Some(i) = game.doc.dom.get_by_ref_mut(ws) {
            i.properties.insert(rbx_dom_weak::ustr("StreamingEnabled"), Variant::Bool(true));
            i.properties.insert(rbx_dom_weak::ustr("StreamingIntegrityMode"), Variant::Enum(rbx_dom_weak::types::Enum::from_u32(3)));
        }
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("Anchored", Variant::Bool(true)),
        );
        let sss = game.doc.find_child(root, "ServerScriptService").unwrap();
        game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", r#"
            _G.paused = {}
            game:GetService("Players").PlayerAdded:Connect(function(p)
                table.insert(_G.paused, "join " .. tostring(p.GameplayPaused))
                p:GetPropertyChangedSignal("GameplayPaused"):Connect(function()
                    table.insert(_G.paused, tostring(p.GameplayPaused))
                end)
            end)
        "#.to_string()));
        game.start_play_joined();
        let ctx = egui::Context::default();
        for _ in 0..120 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local log = table.concat(_G.paused, ",")
                assert(log == "join true,false", "server saw " .. log)
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, "assert(game.Players.LocalPlayer.GameplayPaused == false, 'client still paused')"),
            None
        );
    }

    /// Custom StarterPlayer.StarterCharacter models keep their authored Motor6D
    /// joints rather than being upgraded to read-only-C0 AnimationConstraints.
    #[test]
    fn custom_starter_character_keeps_motor6ds() {
        let mut game = Game::new(None);
        let sp = game.doc.find_child(game.doc.dom.root_ref(), "StarterPlayer").unwrap();
        let sc = rustudio_engine::rig::insert_character(
            &mut game.doc.dom,
            sp,
            "StarterCharacter",
            rustudio_engine::rig::RigType::R15,
            &rustudio_engine::rig::BodyColors::default(),
            &rustudio_engine::rig::Scales::default(),
            rbx_dom_weak::InstanceBuilder::new("Humanoid"),
        );
        assert!(game.doc.dom.descendants_of(sc).any(|i| i.class == "Motor6D"));
        game.start_play_joined();
        let ctx = egui::Context::default();
        for _ in 0..30 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local ch = game:GetService("Players").LocalPlayer.Character
                assert(ch, "character missing")
                local waist = ch.UpperTorso:FindFirstChild("Waist")
                assert(waist and waist:IsA("Motor6D"), "expected Motor6D Waist, got " .. tostring(waist and waist.ClassName))
                local c0 = waist.C0
                waist.C0 = c0 * CFrame.Angles(0.1, 0, 0)
            "#),
            None
        );
    }

    #[test]
    fn first_character_load_resets_camera_type_to_custom_but_respawn_preserves_scriptable() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let players = match game.doc.find_child(root, "Players") {
            Some(p) => p,
            None => game
                .doc
                .dom
                .insert(root, InstanceBuilder::new("Players").with_name("Players")),
        };
        if let Some(i) = game.doc.dom.get_by_ref_mut(players) {
            i.properties.insert(
                rbx_dom_weak::ustr("CharacterAutoLoads"),
                rbx_dom_weak::types::Variant::Bool(false),
            );
        }
        game.start_play_joined();
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 5);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"local cam = workspace.CurrentCamera
                cam.CameraType = Enum.CameraType.Scriptable
                assert(cam.CameraType == Enum.CameraType.Scriptable)"#,
            ),
            None
        );
        assert_eq!(
            game.run_luau(
                Side::Server,
                "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()",
            ),
            None
        );
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"local cam = workspace.CurrentCamera
                assert(cam.CameraType == Enum.CameraType.Custom, 'first load should reset to Custom, got ' .. tostring(cam.CameraType))
                assert(cam.CameraSubject ~= nil and cam.CameraSubject:IsA('Humanoid'), 'subject should be Humanoid')
                cam.CameraType = Enum.CameraType.Scriptable"#,
            ),
            None
        );
        assert_eq!(
            game.run_luau(
                Side::Server,
                "game:GetService('Players'):GetPlayers()[1]:LoadCharacter()",
            ),
            None
        );
        tick(&mut game, 10);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"local cam = workspace.CurrentCamera
                assert(cam.CameraType == Enum.CameraType.Scriptable, 'respawn should preserve Scriptable, got ' .. tostring(cam.CameraType))"#,
            ),
            None
        );
    }

    #[test]
    fn remote_event_fire_before_client_connect_is_delivered_on_connect() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let rs = game
            .doc
            .find_child(root, "ReplicatedStorage")
            .unwrap_or_else(|| {
                game.doc
                    .dom
                    .insert(root, InstanceBuilder::new("ReplicatedStorage").with_name("ReplicatedStorage"))
            });
        game.doc
            .dom
            .insert(rs, InstanceBuilder::new("RemoteEvent").with_name("WaveEvent"));
        let sss = game
            .doc
            .find_child(root, "ServerScriptService")
            .unwrap_or_else(|| {
                game.doc.dom.insert(
                    root,
                    InstanceBuilder::new("ServerScriptService").with_name("ServerScriptService"),
                )
            });
        game.doc.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("WaveSender")
                .with_property(
                    "Source",
                    r#"
                    local Players = game:GetService("Players")
                    local re = game:GetService("ReplicatedStorage"):WaitForChild("WaveEvent")
                    -- Fired before any player has joined: must reach zero clients.
                    re:FireAllClients("pre-join-ignored")
                    Players.PlayerAdded:Connect(function(p)
                        re:FireClient(p, "early-1")
                        re:FireClient(p, "early-2")
                    end)
                    "#,
                ),
        );
        let sp = game
            .doc
            .find_child(root, "StarterPlayer")
            .unwrap_or_else(|| {
                game.doc
                    .dom
                    .insert(root, InstanceBuilder::new("StarterPlayer").with_name("StarterPlayer"))
            });
        let sps = game
            .doc
            .find_child(sp, "StarterPlayerScripts")
            .unwrap_or_else(|| {
                game.doc.dom.insert(
                    sp,
                    InstanceBuilder::new("StarterPlayerScripts")
                        .with_name("StarterPlayerScripts"),
                )
            });
        game.doc.dom.insert(
            sps,
            InstanceBuilder::new("LocalScript")
                .with_name("LateListener")
                .with_property(
                    "Source",
                    r#"
                    local re = game:GetService("ReplicatedStorage"):WaitForChild("WaveEvent")
                    -- Delay connecting past the first frames, like Knit bootstrapping controllers.
                    task.wait(0.1)
                    _G.received = {}
                    re.OnClientEvent:Connect(function(tag)
                        table.insert(_G.received, tag)
                    end)
                    "#,
                ),
        );

        game.start_play_joined();
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        for _ in 0..20 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"local got = table.concat(_G.received or {}, ",")
                assert(got == "early-1,early-2", "expected queued remotes, got: " .. got)"#,
            ),
            None
        );
    }

    #[test]
    fn client_anchored_toggle_updates_replicated_parts() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(0.0, 0.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("AnchoredBox")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(4.0, 4.0, 4.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(20.0, 80.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("FallingBox")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(4.0, 4.0, 4.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(-20.0, 500.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(false)),
        );

        game.start_play_joined();
        assert!(game.is_playing());
        assert_eq!(game.play.as_ref().unwrap().showing, Side::Client);
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        let client_y = |game: &Game, name: &str| {
            let ws = game.doc.workspace().unwrap();
            let r = game.doc.find_named(ws, name).unwrap();
            match game.doc.prop(r, "CFrame") {
                Some(Variant::CFrame(cf)) => cf.position.y,
                other => panic!("missing CFrame for {name}: {other:?}"),
            }
        };

        tick(&mut game, 15);
        assert!((client_y(&game, "AnchoredBox") - 80.0).abs() < 0.01, "AnchoredBox should start stationary");
        let falling_y0 = client_y(&game, "FallingBox");
        assert!(falling_y0 < 499.0, "FallingBox should be falling, got {falling_y0}");

        // 1. Unanchoring a server-anchored part in Client view makes it fall locally.
        let ws_c = game.doc.workspace().unwrap();
        let anchored_c = game.doc.find_named(ws_c, "AnchoredBox").unwrap();
        game.doc.set_prop_live(anchored_c, rbx_dom_weak::ustr("Anchored"), Variant::Bool(false));
        tick(&mut game, 30);
        let unanchored_y = client_y(&game, "AnchoredBox");
        assert!(unanchored_y < 75.0, "Client-unanchored part should fall under gravity, got {unanchored_y}");

        // Re-anchoring it back to match server freezes it cleanly.
        game.doc.set_prop_live(anchored_c, rbx_dom_weak::ustr("Anchored"), Variant::Bool(true));
        tick(&mut game, 2);
        let reanchored_y = client_y(&game, "AnchoredBox");
        tick(&mut game, 20);
        assert!(
            (client_y(&game, "AnchoredBox") - reanchored_y).abs() < 0.05,
            "Re-anchored part should stop falling: {reanchored_y} -> {}",
            client_y(&game, "AnchoredBox")
        );

        // 2. Anchoring a falling replicated part in Client view freezes it despite server updates.
        let falling_c = game.doc.find_named(ws_c, "FallingBox").unwrap();
        game.doc.set_prop_live(falling_c, rbx_dom_weak::ustr("Anchored"), Variant::Bool(true));
        let frozen_y = client_y(&game, "FallingBox");
        tick(&mut game, 30);
        assert!(
            (client_y(&game, "FallingBox") - frozen_y).abs() < 1e-3,
            "Client-anchored falling part must stay frozen at {frozen_y}, got {}",
            client_y(&game, "FallingBox")
        );

        // Toggling back to Anchored = false resumes synced behavior with the server
        // (as of the server's last frame: the client takes it in at its frame's start).
        game.doc.set_prop_live(falling_c, rbx_dom_weak::ustr("Anchored"), Variant::Bool(false));
        tick(&mut game, 9);
        let server_y = {
            let sdoc = game.play.as_ref().unwrap().other_doc.as_ref().unwrap();
            let ws_s = sdoc.workspace().unwrap();
            let r = sdoc.find_named(ws_s, "FallingBox").unwrap();
            match sdoc.prop(r, "CFrame") {
                Some(Variant::CFrame(cf)) => cf.position.y,
                other => panic!("missing server CFrame: {other:?}"),
            }
        };
        tick(&mut game, 1);
        let resumed_y = client_y(&game, "FallingBox");
        assert!(
            resumed_y < frozen_y - 5.0 && (resumed_y - server_y).abs() < 0.05,
            "Unanchoring back to match server should resume synced CFrame (frozen {frozen_y}, resumed {resumed_y}, server {server_y})"
        );
    }

    #[test]
    fn proximity_prompt_fallback_ui_shows_and_hides() {
        struct PromptUiGuard(bool);
        impl Drop for PromptUiGuard {
            fn drop(&mut self) {
                rustudio_engine::runtime::domains::gui_input::set_disable_studio_prompt_ui(self.0);
            }
        }
        let _guard = PromptUiGuard(
            rustudio_engine::runtime::domains::gui_input::set_disable_studio_prompt_ui(true),
        );

        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(0.0, 0.0, 0.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        let door = game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("PromptHost")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(2.0, 2.0, 2.0)))
                .with_property("CFrame", Variant::CFrame(rbx_types::CFrame::new(
                    rbx_types::Vector3::new(0.0, 5.0, -5.0),
                    rbx_types::Matrix3::identity(),
                )))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.doc.dom.insert(
            door,
            InstanceBuilder::new("ProximityPrompt")
                .with_name("DoorPrompt")
                .with_property("Enabled", Variant::Bool(true))
                .with_property("ActionText", Variant::String("Open Door".into()))
                .with_property("ObjectText", Variant::String("Vault".into()))
                .with_property("MaxActivationDistance", Variant::Float32(15.0))
                .with_property("RequiresLineOfSight", Variant::Bool(false)),
        );

        game.start_play(RunMode::Play, &mut (), false, None);
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 15);

        // Place PromptHost directly in front of the character and camera so it is in range and on screen.
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local plr = game:GetService("Players").LocalPlayer
                local root = plr.Character:WaitForChild("HumanoidRootPart")
                local host = workspace:WaitForChild("PromptHost")
                local target = root.Position + Vector3.new(0, 1, -6)
                host.CFrame = CFrame.new(target)
                local cam = workspace.CurrentCamera
                cam.CameraType = Enum.CameraType.Scriptable
                cam.CFrame = CFrame.lookAt(root.Position + Vector3.new(0, 2, 4), target)
                "#,
            ),
            None
        );
        tick(&mut game, 5);

        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local pg = game:GetService("Players").LocalPlayer:FindFirstChildOfClass("PlayerGui")
                assert(pg, "PlayerGui missing")
                local sg = pg:FindFirstChild("ProximityPrompts")
                assert(sg and sg:IsA("ScreenGui"), "ProximityPrompts ScreenGui missing")
                local bb = sg:FindFirstChildOfClass("BillboardGui")
                assert(bb, "fallback BillboardGui missing under PlayerGui.ProximityPrompts")
                assert(bb.Adornee == workspace.PromptHost, "BillboardGui Adornee mismatch")
                local foundAction = false
                for _, d in bb:GetDescendants() do
                    if d:IsA("TextLabel") and d.Text == "Open Door" then
                        foundAction = true
                    end
                end
                assert(foundAction, "ActionText 'Open Door' not found in fallback BillboardGui")
                "#,
            ),
            None
        );

        // Rapid presses interrupt the reusable fade tweens. Count actual
        // prompt events and check the visible text after both fast and slow taps.
        assert_eq!(game.run_luau(Side::Client, r#"
            local p = workspace.PromptHost.DoorPrompt
            p.HoldDuration = 0
            p.KeyboardKeyCode = Enum.KeyCode.E
            shared.promptTriggers, shared.promptEnds = 0, 0
            p.Triggered:Connect(function() shared.promptTriggers += 1 end)
            p.TriggerEnded:Connect(function() shared.promptEnds += 1 end)
            shared.promptLabel = function()
                local pg = game:GetService("Players").LocalPlayer:FindFirstChildOfClass("PlayerGui")
                local sg = pg:FindFirstChild("ProximityPrompts")
                local bb = sg:FindFirstChildOfClass("BillboardGui")
                assert(bb and bb.Enabled, "prompt BillboardGui missing or disabled")
                for _, d in bb:GetDescendants() do
                    if d:IsA("TextLabel") and d.Text == "Open Door" then return d end
                end
                error("prompt action text missing")
            end
        "#), None);
        tick(&mut game, 20);
        for i in 1..=100 {
            assert_eq!(game.run_luau(Side::Client,
                r#"__rs_input_event("Begin", "Keyboard", "E", 0, 0, 0, 0, 0, false)"#), None);
            // After the first interrupted fade, verify that the same fade-out
            // can be played again. Also settle periodically during the burst.
            let settle = i == 2 || i % 10 == 0;
            tick(&mut game, if settle { 20 } else { 1 });
            if settle {
                assert_eq!(game.run_luau(Side::Client,
                    r#"assert(shared.promptLabel().TextTransparency > 0.99, "fade-out lost its goal")"#), None);
            }
            assert_eq!(game.run_luau(Side::Client,
                r#"__rs_input_event("End", "Keyboard", "E", 0, 0, 0, 0, 0, false)"#), None);
            tick(&mut game, if settle { 20 } else { 1 });
            if settle {
                assert_eq!(game.run_luau(Side::Client,
                    r#"assert(shared.promptLabel().TextTransparency < 0.01, "fade-in lost its goal")"#), None);
            }
        }
        tick(&mut game, 20);
        assert_eq!(game.run_luau(Side::Client, r#"
            assert(shared.promptTriggers == 100, "Triggered: " .. shared.promptTriggers)
            assert(shared.promptEnds == 100, "TriggerEnded: " .. shared.promptEnds)
            assert(shared.promptLabel().TextTransparency < 0.01, "prompt stayed invisible")
            assert(workspace.PromptHost.DoorPrompt.Enabled)
        "#), None);

        // Move PromptHost out of MaxActivationDistance and verify the BillboardGui is cleaned up.
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"workspace.PromptHost.CFrame = CFrame.new(0, 5, -200)"#,
            ),
            None
        );
        tick(&mut game, 5);

        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local pg = game:GetService("Players").LocalPlayer:FindFirstChildOfClass("PlayerGui")
                local sg = pg and pg:FindFirstChild("ProximityPrompts")
                local bb = sg and sg:FindFirstChildOfClass("BillboardGui")
                assert(bb == nil, "fallback BillboardGui should be removed when out of range")
                "#,
            ),
            None
        );
    }

    /// A prompt is offered from its part's Position, its attachment's
    /// WorldPosition or its model's pivot; not while disabled, out of
    /// reach, or outside the Workspace (gui_input.rs prompts_in_reach).
    #[test]
    fn proximity_prompts_shown_by_their_holders() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Floor")
                .with_property("Size", Variant::Vector3(rbx_types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property("Anchored", Variant::Bool(true)),
        );
        game.start_play(RunMode::Play, &mut (), false, None);
        let ctx = egui::Context::default();
        let tick = |game: &mut Game, n: usize| {
            for _ in 0..n {
                game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            }
        };
        tick(&mut game, 15);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local root = game:GetService("Players").LocalPlayer.Character:WaitForChild("HumanoidRootPart")
                local target = root.Position + Vector3.new(0, 1, -6)
                local cam = workspace.CurrentCamera
                cam.CameraType = Enum.CameraType.Scriptable
                cam.CFrame = CFrame.lookAt(root.Position + Vector3.new(0, 2, 4), target)
                local shown = Instance.new("Folder")
                shown.Name = "Shown"
                shown.Parent = workspace
                game:GetService("ProximityPromptService").PromptShown:Connect(function(p)
                    local v = Instance.new("BoolValue")
                    v.Name = p.Name
                    v.Parent = shown
                end)
                local function prompt(name, parent, props)
                    local p = Instance.new("ProximityPrompt")
                    p.Name = name
                    p.RequiresLineOfSight = false
                    p.Exclusivity = Enum.ProximityPromptExclusivity.AlwaysShow
                    for k, v in props or {} do p[k] = v end
                    p.Parent = parent
                end
                local function part(at)
                    local x = Instance.new("Part")
                    x.Anchored = true
                    x.CFrame = CFrame.new(at)
                    return x
                end
                local host = part(target)
                host.Parent = workspace
                prompt("OnPart", host)
                prompt("Disabled", host, { Enabled = false })
                prompt("TooFar", host, { MaxActivationDistance = 1 })
                local att = Instance.new("Attachment")
                att.Position = Vector3.new(1, 0, 0)
                att.Parent = host
                prompt("OnAttachment", att)
                local model = Instance.new("Model")
                local mp = part(target + Vector3.new(-1, 0, 0))
                mp.Parent = model
                model.PrimaryPart = mp
                model.Parent = workspace
                prompt("OnModel", model)
                prompt("Outside", Instance.new("Folder"))
                prompt("FarPart", part(target + Vector3.new(0, 0, -100)))
                "#,
            ),
            None
        );
        tick(&mut game, 5);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local shown = workspace.Shown
                for _, name in { "OnPart", "OnAttachment", "OnModel" } do
                    assert(shown:FindFirstChild(name), name .. " not shown")
                end
                for _, name in { "Disabled", "TooFar", "Outside", "FarPart" } do
                    assert(not shown:FindFirstChild(name), name .. " shown")
                end
                "#,
            ),
            None
        );
    }
}

#[cfg(test)]
mod autoplay_sound_tests {
    use crate::game::Game;
    use rbx_dom_weak::types::{ContentId, Variant};
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_engine::runtime::{RunMode, Side};

    /// A Sound saved with Playing = true starts when Play begins, on both
    /// sides. Start_autoplay_sounds used to run with the client's DataModel
    /// in front (start_play switches to it first), treat its client refs as
    /// the server's, and set neither side's IsPlaying.
    #[test]
    fn saved_playing_sound_autoplays_on_both_sides() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        let speaker = game
            .doc
            .dom
            .insert(ws, InstanceBuilder::new("Part").with_name("Speaker"));
        game.doc.dom.insert(
            speaker,
            InstanceBuilder::new("Sound")
                .with_name("Theme")
                .with_property("Playing", Variant::Bool(true))
                .with_property("SoundId", ContentId::from("rbxasset://sounds/autoplay-probe.wav")),
        );
        game.start_play_joined();
        assert!(game.is_playing());
        let ctx = egui::Context::default();
        for _ in 0..10 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        for side in [Side::Server, Side::Client] {
            assert_eq!(
                game.run_luau(
                    side,
                    r#"local s = workspace.Speaker.Theme
                    assert(s.Playing == true, "Sound.Playing is not true")
                    assert(s.IsPlaying == true, "Sound.IsPlaying is not true")"#,
                ),
                None,
                "{side:?}"
            );
        }
    }

    /// Studio Sound playback & channel lifecycle parity:
    /// - `Sound:Resume()` on a fresh or stopped Sound starts playback from its
    ///   current `TimePosition` (Aquarius's music controller starts every zone
    ///   track with `:Resume()` without ever calling `:Play()`).
    /// - `Resume()` while playing, `Pause()` while paused, and `Stop()` while
    ///   stopped/paused are no-ops (no events, no work queued).
    /// - `Pause()` and `Stop()` release the audio channel and disconnect
    ///   per-frame tracking (0 active voices and 0 tracked entries while idle),
    ///   while `Pause()` preserves `TimePosition` for the next `Resume()`.
    #[test]
    fn sound_resume_starts_playback_and_pause_releases_channel() {
        let dir = rustudio_core::assets::content_dir().join("sounds");
        let _ = std::fs::create_dir_all(&dir);
        let rate = 8000u32;
        let samples = rate * 2; // 2 s silent 16-bit mono WAV
        let data_len = samples * 2;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0);
        let fname = "resume-parity-probe.wav";
        std::fs::write(dir.join(fname), &wav).expect("write probe wav");

        let mut game = Game::new(None);
        game.start_play_joined();
        game.play.as_mut().unwrap().game.init_silent_audio();
        let ctx = egui::Context::default();
        let id = format!("rbxasset://sounds/{fname}");

        // Fresh Sound started via Resume() (never Play()).
        assert_eq!(
            game.run_luau(
                Side::Client,
                &format!(
                    r#"
                    local SS = game:GetService("SoundService")
                    local s = Instance.new("Sound")
                    s.Name = "Music"
                    s.SoundId = "{id}"
                    s.Looped = true
                    s.Volume = 0
                    s.Parent = SS
                    _G.evs = {{}}
                    for _, ev in {{ "Played", "Paused", "Resumed", "Stopped" }} do
                        s[ev]:Connect(function() table.insert(_G.evs, ev) end)
                    end
                    s:Pause()  -- no-op while not playing
                    s:Stop()   -- no-op while not playing
                    s:Resume() -- starts from 0
                    s:Resume() -- no-op while already playing
                    assert(s.Playing and s.IsPlaying and not s.IsPaused)
                    assert(table.concat(_G.evs, ",") == "Resumed", "got: " .. table.concat(_G.evs, ","))
                    "#
                ),
            ),
            None
        );
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        {
            let g = &game.play.as_ref().unwrap().game;
            assert_eq!(g.audio_voices(), 1, "fresh Sound:Resume() must start an audio voice");
            assert_eq!(g.active_track_count(), 1);
            assert_eq!(g.audio_starts_by_id.get(&id).copied().unwrap_or(0), 1);
        }

        // Let playback advance, then Pause() and verify channel + track release.
        std::thread::sleep(std::time::Duration::from_millis(80));
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").Music
                assert(s.TimePosition > 0.02, "TimePosition did not advance: " .. tostring(s.TimePosition))
                _G.pausedAt = s.TimePosition
                s:Pause()
                s:Pause() -- no-op
                s:Stop()  -- no-op while paused
                assert(not s.Playing and not s.IsPlaying and s.IsPaused)
                assert(math.abs(s.TimePosition - _G.pausedAt) < 1e-4, "Pause/no-op Stop changed TimePosition")
                assert(table.concat(_G.evs, ",") == "Resumed,Paused", "got: " .. table.concat(_G.evs, ","))
                "#,
            ),
            None
        );
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        {
            let g = &game.play.as_ref().unwrap().game;
            assert_eq!(g.audio_voices(), 0, "Pause() must release the audio voice");
            assert_eq!(g.active_track_count(), 0, "Pause() must disconnect per-frame tracking");
        }

        // Resume() picks up from the saved paused TimePosition.
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").Music
                s:Resume()
                assert(s.Playing and s.IsPlaying and not s.IsPaused)
                assert(s.TimePosition >= _G.pausedAt - 1e-4, "Resume lost paused position")
                assert(table.concat(_G.evs, ",") == "Resumed,Paused,Resumed", "got: " .. table.concat(_G.evs, ","))
                "#,
            ),
            None
        );
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        {
            let g = &game.play.as_ref().unwrap().game;
            assert_eq!(g.audio_voices(), 1);
            assert_eq!(g.active_track_count(), 1);
            assert_eq!(g.audio_starts_by_id.get(&id).copied().unwrap_or(0), 2);
        }
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").Music
                assert(s.TimePosition >= _G.pausedAt - 1e-4, "Audio position jumped back after Resume: " .. tostring(s.TimePosition))
                -- Play() while already playing restarts from 0 without firing Played again.
                s:Play()
                assert(s.TimePosition < 0.05, "Play() while playing must restart from 0")
                assert(table.concat(_G.evs, ",") == "Resumed,Paused,Resumed", "Play() while playing must not fire Played: " .. table.concat(_G.evs, ","))
                s:Stop()
                assert(not s.Playing and not s.IsPlaying and s.IsPaused and s.TimePosition == 0)
                assert(table.concat(_G.evs, ",") == "Resumed,Paused,Resumed,Stopped", "got: " .. table.concat(_G.evs, ","))
                "#,
            ),
            None
        );
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        {
            let g = &game.play.as_ref().unwrap().game;
            assert_eq!(g.audio_voices(), 0, "Stop() must release the audio voice");
            assert_eq!(g.active_track_count(), 0, "Stop() must disconnect per-frame tracking");
        }

        // Set TimePosition while stopped, then Resume() starts from that offset.
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").Music
                s.TimePosition = 0.5
                s:Resume()
                assert(s.Playing and s.IsPlaying and s.TimePosition >= 0.5 - 1e-4)
                "#,
            ),
            None
        );
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        {
            let g = &game.play.as_ref().unwrap().game;
            assert_eq!(g.audio_voices(), 1);
            assert_eq!(g.active_track_count(), 1);
        }
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").Music
                assert(s.TimePosition >= 0.5 - 1e-4, "Resume after Stop+TimePosition started at: " .. tostring(s.TimePosition))
                "#,
            ),
            None
        );
        let _ = std::fs::remove_file(dir.join(fname));
    }

    /// `trim_play_memory` is called from the host frame loop while the client
    /// DataModel is in `self.doc` (`shown_front()`). It must swap the server
    /// document back to front before entering `with_side`, otherwise the client
    /// collector looks up client orphan Refs in the server DOM, drops them from
    /// `w.orphans`, and leaks their destroyed instances in `client_doc` forever.
    #[test]
    fn trim_play_memory_reclaims_client_orphans_while_showing_client() {
        let mut game = Game::new(None);
        game.start_play_joined();
        assert!(game.is_playing());
        assert_eq!(game.play.as_ref().unwrap().showing, Side::Client);
        let before_dom = game.doc.dom.descendants().count();
        let (orph_init, dest_init, slots_init, _) = game.play.as_ref().unwrap().play_diag_counts();
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local folder = Instance.new("Folder")
                folder.Name = "TempZone"
                for i = 1, 200 do
                    local p = Instance.new("Part")
                    p.Name = "P" .. i
                    p.Parent = folder
                end
                folder.Parent = workspace
                folder:Destroy()
                "#,
            ),
            None
        );
        let (orph_before, dest_before, slots_before, _) = game.play.as_ref().unwrap().play_diag_counts();
        assert!(
            orph_before >= orph_init + 200,
            "expected >=200 new client orphans before trim: init={orph_init}, before={orph_before}"
        );
        assert!(
            dest_before >= dest_init + 200,
            "expected >=200 new client destroyed before trim: init={dest_init}, before={dest_before}"
        );

        game.trim_play_memory();

        let (orph_after, dest_after, slots_after, _) = game.play.as_ref().unwrap().play_diag_counts();
        assert_eq!(
            dest_after, 0,
            "all destroyed client instances should be freed from client_doc and w.destroyed: init=({orph_init},{dest_init},{slots_init}) before=({orph_before},{dest_before},{slots_before}) after=({orph_after},{dest_after},{slots_after})"
        );
        assert!(
            slots_after <= slots_init,
            "all 201 destroyed client Lua slots should be reclaimed: init={slots_init}, after={slots_after}"
        );
        // Verify the client document is still in front and its DOM didn't leak the 201 instances.
        assert_eq!(game.play.as_ref().unwrap().showing, Side::Client);
        assert_eq!(game.doc.dom.descendants().count(), before_dom);
    }

    #[test]
    fn burst_gc_gate_backs_off_on_steady_live_heap_and_reacts_to_growth() {
        let mut gate = super::BurstGcGate::default();
        let t0 = std::time::Instant::now();
        // Below threshold -> never triggers.
        assert!(!gate.should_collect(t0, 100 << 20, 100 << 20));
        // Crossing threshold triggers immediately.
        assert!(gate.should_collect(t0, 230 << 20, 40 << 20));
        // Suppose GC couldn't shrink live memory below 265 MiB.
        gate.note_after_collect(225 << 20, 40 << 20);
        // 1 s later with no growth -> backed off (must not hitch every 750 ms!).
        assert!(!gate.should_collect(t0 + std::time::Duration::from_secs(1), 226 << 20, 40 << 20));
        assert!(!gate.should_collect(t0 + std::time::Duration::from_secs(10), 230 << 20, 40 << 20));
        // Growing by >= 32 MiB above post-GC floor reacts after 750 ms fast cooldown.
        assert!(gate.should_collect(t0 + std::time::Duration::from_secs(11), 260 << 20, 40 << 20));
        gate.note_after_collect(225 << 20, 40 << 20);
        // After steady cooldown (20 s), a periodic safety pass is allowed again.
        assert!(gate.should_collect(t0 + std::time::Duration::from_secs(32), 225 << 20, 40 << 20));
    }

    #[test]
    fn simulated_rtt_delays_round_trip_and_reports_network_ping() {
        let mut game = Game::new(None);
        let root = game.doc.dom.root_ref();
        let rs = game.doc.find_child(root, "ReplicatedStorage")
            .unwrap_or_else(|| game.doc.dom.insert(root, InstanceBuilder::new("ReplicatedStorage").with_name("ReplicatedStorage")));
        game.doc.dom.insert(rs, InstanceBuilder::new("RemoteEvent").with_name("PingPong"));
        game.start_play_joined();
        assert!(game.is_playing());
        // Enable 100 ms RTT (50 ms one-way) directly on this session so parallel tests stay isolated.
        if let Some(s) = game.play.as_mut() {
            s.map.set_one_way_lag(0.05);
            for w in [
                s.server.as_mut().and_then(|x| x.world.as_mut()),
                s.client.as_mut().and_then(|x| x.world.as_mut()),
            ]
            .into_iter()
            .flatten()
            {
                w.network_ping = 0.1;
            }
        }
        let ctx = egui::Context::default();
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local re = game:GetService("ReplicatedStorage").PingPong
                re.OnServerEvent:Connect(function(plr, token)
                    game:GetService("ReplicatedStorage"):SetAttribute("LastToken", token)
                    re:FireClient(plr, token)
                end)
            "#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local p = game:GetService("Players").LocalPlayer
                assert(math.abs(p:GetNetworkPing() - 0.1) < 1e-6, "ping=" .. tostring(p:GetNetworkPing()))
                local re = game:GetService("ReplicatedStorage").PingPong
                _G.got = nil
                re.OnClientEvent:Connect(function(token)
                    _G.got = token
                    _G.attr = game:GetService("ReplicatedStorage"):GetAttribute("LastToken")
                end)
                re:FireServer("hello")
            "#),
            None
        );
        // 4 frames (66.7 ms < 100 ms RTT): reply must not have arrived yet.
        for _ in 0..4 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Client, r#"assert(_G.got == nil, "arrived too early: " .. tostring(_G.got))"#),
            None
        );
        // Advance 4 more frames (total 133 ms > 100 ms RTT): reply + replicated attribute arrive in order.
        for _ in 0..4 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Client, r#"
                assert(_G.got == "hello", "got=" .. tostring(_G.got))
                assert(_G.attr == "hello", "attr=" .. tostring(_G.attr))
            "#),
            None
        );
    }

    #[test]
    fn spawn_effect_api_and_play_lifecycle_match_studio() {
        let encode = |dom: &rbx_dom_weak::WeakDom| -> Vec<u8> {
            let mut b = Vec::new();
            rustudio_core::doc::binary_serializer().serialize(&mut b, dom, dom.root().children()).unwrap();
            b
        };
        // Fixture shaped like real Roblox "Sunring" (114883751886011):
        // Folder -> 2 Attachments -> ParticleEmitters with Enabled = false.
        let fx_dom = rbx_dom_weak::WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(
                InstanceBuilder::new("Folder")
                    .with_name("Sunring")
                    .with_child(
                        InstanceBuilder::new("Attachment")
                            .with_name("AttA")
                            .with_child(
                                InstanceBuilder::new("ParticleEmitter")
                                    .with_name("Swirl")
                                    .with_property("Enabled", false),
                            )
                            .with_child(
                                InstanceBuilder::new("ParticleEmitter")
                                    .with_name("Godrays")
                                    .with_property("Enabled", false),
                            ),
                    )
                    .with_child(
                        InstanceBuilder::new("Attachment")
                            .with_name("AttB")
                            .with_child(
                                InstanceBuilder::new("ParticleEmitter")
                                    .with_name("Embers")
                                    .with_property("Enabled", false),
                            ),
                    ),
            ),
        );
        let fx_bytes = encode(&fx_dom);
        let make_look = || rustudio_engine::avatar::AvatarLook {
            user_id: 1,
            r15: true,
            spawn_effect: Some((114883751886011, fx_bytes.clone())),
            ..Default::default()
        };

        let set_spawn_duration = |game: &mut Game, dur: i32| {
            if let Some(ws) = game.doc.workspace() {
                if let Some(sp) = game.doc.find_child(ws, "SpawnLocation") {
                    if let Some(inst) = game.doc.dom.get_by_ref_mut(sp) {
                        inst.properties.insert(rbx_dom_weak::ustr("Duration"), Variant::Int32(dur));
                    }
                }
            }
        };

        // Case 1: Normal spawn (Duration = 0, EnableSpawnEffects = true) plays,
        // latches HasSpawnEffectPlayed() = true, disables after 0.25 s, destroys after 5.25 s.
        let mut game = Game::new(None);
        set_spawn_duration(&mut game, 0);
        game.account.set_test_avatar(make_look());
        game.start_play_joined();
        let ctx = egui::Context::default();
        for _ in 0..8 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Server, r#"
                assert(Enum.AssetType.SpawnEffect.Value == 97, "AssetType.SpawnEffect")
                assert(Enum.AvatarAssetType.SpawnEffect.Value == 97, "AvatarAssetType.SpawnEffect")
                assert(Enum.AvatarEffectType.None.Value == 0, "AvatarEffectType.None")
                assert(Enum.AvatarEffectType.Spawn.Value == 1, "AvatarEffectType.Spawn")

                local aed = Instance.new("AvatarEffectDescription")
                assert(aed.AssetId == 0 and aed.EffectType == Enum.AvatarEffectType.None)
                aed.AssetId = 12345
                aed.EffectType = Enum.AvatarEffectType.Spawn
                assert(aed.AssetId == 12345 and aed.EffectType == Enum.AvatarEffectType.Spawn)

                local rules = Instance.new("AvatarAccessoryRules")
                assert(rules.EnableSpawnEffects == true)
                rules.EnableSpawnEffects = false
                assert(rules.EnableSpawnEffects == false)

                local plr = game:GetService("Players"):GetPlayers()[1]
                -- RobloxScriptSecurity: normal scripts lack capability RobloxScript.
                local ok_sec, err_sec = pcall(function() return plr:HasSpawnEffectPlayed() end)
                assert(not ok_sec and tostring(err_sec):find("RobloxScript", 1, true), tostring(err_sec))

                local hrp = plr.Character.HumanoidRootPart
                local roots, enabled = 0, 0
                for _, c in hrp:GetChildren() do
                    if c:GetAttribute("RBX_spawnEffect") == true then
                        roots += 1
                        for _, d in c:GetDescendants() do
                            if d:IsA("ParticleEmitter") and d.Enabled then
                                enabled += 1
                            end
                        end
                    end
                end
                assert(roots == 2 and enabled == 3, string.format("roots=%d enabled=%d", roots, enabled))
            "#),
            None
        );
        assert_eq!(
            game.run_luau_as(
                Side::Server,
                r#"
                    local plr = game:GetService("Players"):GetPlayers()[1]
                    assert(plr:HasSpawnEffectPlayed() == true, "HasSpawnEffectPlayed should be true")
                "#,
                rustudio_engine::runtime::security::CORE,
            ),
            None
        );
        // Advance past SPAWN_EFFECT_LIFETIME_S (0.25 s), before destroy (5.25 s):
        // roots stay parented while particles fade, but all emitters are Enabled == false.
        for _ in 0..30 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hrp = game:GetService("Players"):GetPlayers()[1].Character.HumanoidRootPart
                local roots, enabled = 0, 0
                for _, c in hrp:GetChildren() do
                    if c:GetAttribute("RBX_spawnEffect") == true then
                        roots += 1
                        for _, d in c:GetDescendants() do
                            if d:IsA("ParticleEmitter") and d.Enabled then
                                enabled += 1
                            end
                        end
                    end
                end
                assert(roots == 2 and enabled == 0, string.format("at t~0.55s: roots=%d enabled=%d", roots, enabled))
            "#),
            None
        );
        // Advance past SPAWN_EFFECT_LIFETIME_S + SPAWN_EFFECT_DESTROY_DELAY_S (5.25 s):
        // RBX_spawnEffect instances are destroyed.
        for _ in 0..330 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hrp = game:GetService("Players"):GetPlayers()[1].Character.HumanoidRootPart
                local roots = 0
                for _, c in hrp:GetChildren() do
                    if c:GetAttribute("RBX_spawnEffect") == true then roots += 1 end
                end
                assert(roots == 0, "expected 0 roots after 5.25s, got " .. roots)
            "#),
            None
        );

        // Case 2: SpawnLocation.Duration > 0 creates ForceField -> spawn effect is skipped & cleared.
        let mut game_ff = Game::new(None);
        set_spawn_duration(&mut game_ff, 10);
        game_ff.account.set_test_avatar(make_look());
        game_ff.start_play_joined();
        for _ in 0..10 {
            game_ff.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game_ff.run_luau_as(
                Side::Server,
                r#"
                    local plr = game:GetService("Players"):GetPlayers()[1]
                    assert(plr.Character:FindFirstChildOfClass("ForceField") ~= nil, "expected ForceField")
                    assert(plr:HasSpawnEffectPlayed() == false, "ForceField should suppress spawn effect")
                    local hrp = plr.Character.HumanoidRootPart
                    for _, c in hrp:GetChildren() do
                        assert(c:GetAttribute("RBX_spawnEffect") ~= true, "RBX_spawnEffect should be cleared on ForceField spawn")
                    end
                "#,
                rustudio_engine::runtime::security::CORE,
            ),
            None
        );

        // Case 3: AvatarAccessoryRules.EnableSpawnEffects = false -> spawn effect is skipped & cleared.
        let mut game_off = Game::new(None);
        set_spawn_duration(&mut game_off, 0);
        let root_ref = game_off.doc.dom.root_ref();
        let avs = game_off
            .doc
            .find_child(root_ref, "AvatarSettings")
            .unwrap_or_else(|| game_off.doc.dom.insert(root_ref, InstanceBuilder::new("AvatarSettings").with_name("AvatarSettings")));
        let ar = game_off
            .doc
            .dom
            .insert(avs, InstanceBuilder::new("AvatarRules").with_name("DefaultAvatarRules"));
        game_off.doc.dom.insert(
            ar,
            InstanceBuilder::new("AvatarAccessoryRules")
                .with_name("AvatarAccessoryRules")
                .with_property("EnableSpawnEffects", false),
        );
        game_off.account.set_test_avatar(make_look());
        game_off.start_play_joined();
        for _ in 0..10 {
            game_off.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game_off.run_luau_as(
                Side::Server,
                r#"
                    local plr = game:GetService("Players"):GetPlayers()[1]
                    assert(plr.Character:FindFirstChildOfClass("ForceField") == nil, "no ForceField when Duration=0")
                    assert(plr:HasSpawnEffectPlayed() == false, "EnableSpawnEffects=false should suppress spawn effect")
                    local hrp = plr.Character.HumanoidRootPart
                    for _, c in hrp:GetChildren() do
                        assert(c:GetAttribute("RBX_spawnEffect") ~= true, "RBX_spawnEffect should be cleared when disabled")
                    end
                "#,
                rustudio_engine::runtime::security::CORE,
            ),
            None
        );
    }

    /// A spawn's ForceField goes after its Duration; a script that holds it,
    /// or a part it put inside, can go on using them, as after Destroy.
    #[test]
    fn what_a_script_put_in_the_spawn_forcefield_outlives_it() {
        let mut game = Game::new(None);
        let ws = game.doc.workspace().unwrap();
        let spawn = game.doc.find_child(ws, "SpawnLocation").unwrap();
        game.doc.dom.get_by_ref_mut(spawn).unwrap().properties.insert(rbx_dom_weak::ustr("Duration"), Variant::Int32(1));
        game.start_play_joined();
        let ctx = egui::Context::default();
        for _ in 0..10 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        let hold = "local c = game.Players:GetPlayers()[1].Character
            _G.ff = assert(c:FindFirstChildOfClass('ForceField')) _G.part = Instance.new('Part', _G.ff)
            _G.gone = 0 _G.ff.Destroying:Connect(function() _G.gone += 1 end)";
        assert_eq!(game.run_luau(Side::Server, hold), None);
        for _ in 0..90 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        let used = "assert(not game.Players:GetPlayers()[1].Character:FindFirstChildOfClass('ForceField'))
            assert(_G.ff.Parent == nil and _G.gone == 1, `{_G.ff.Parent} {_G.gone}`)
            _G.part.Transparency = 0.5 _G.part:Clone().Parent = workspace _G.part:Destroy()";
        assert_eq!(game.run_luau(Side::Server, used), None);
        game.stop_play(&mut ());
    }

    #[test]
    fn play_avatar_effect_async_and_apply_description_work() {
        let encode = |dom: &rbx_dom_weak::WeakDom| -> Vec<u8> {
            let mut b = Vec::new();
            rustudio_core::doc::binary_serializer().serialize(&mut b, dom, dom.root().children()).unwrap();
            b
        };
        let fx_dom = rbx_dom_weak::WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(
                InstanceBuilder::new("Attachment")
                    .with_name("BurstAtt")
                    .with_child(
                        InstanceBuilder::new("ParticleEmitter")
                            .with_name("Burst")
                            .with_property("Enabled", false),
                    ),
            ),
        );
        let bad_dom = rbx_dom_weak::WeakDom::new(
            InstanceBuilder::new("DataModel").with_child(InstanceBuilder::new("Part").with_name("NotAnEffect")),
        );
        rustudio_engine::runtime::domains::avatar::web::seed_asset_for_test(9100001, encode(&fx_dom));
        rustudio_engine::runtime::domains::avatar::web::seed_asset_for_test(9100002, encode(&bad_dom));

        let mut game = Game::new(None);
        if let Some(ws) = game.doc.workspace() {
            if let Some(sp) = game.doc.find_child(ws, "SpawnLocation") {
                if let Some(inst) = game.doc.dom.get_by_ref_mut(sp) {
                    inst.properties.insert(rbx_dom_weak::ustr("Duration"), Variant::Int32(0));
                }
            }
        }
        game.start_play_joined();
        let ctx = egui::Context::default();
        for _ in 0..10 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        // Verify PlayAvatarEffectAsync enforces RobloxScriptSecurity at normal identity.
        assert_eq!(
            game.run_luau(Side::Server, r#"
                local hum = game:GetService("Players"):GetPlayers()[1].Character.Humanoid
                local ok, err = pcall(function() hum:PlayAvatarEffectAsync(9100001) end)
                assert(not ok and tostring(err):find("RobloxScript", 1, true), tostring(err))
            "#),
            None
        );
        assert_eq!(
            game.run_luau_as(Side::Server, r#"
                _G.fx_done = false
                _G.fx_err = nil
                task.spawn(function()
                    local ok, err = pcall(function()
                        local char = game:GetService("Players"):GetPlayers()[1].Character
                        local hum = char.Humanoid

                        -- Error checks matching Studio 0.750:
                        local ok0, err0 = pcall(function() hum:PlayAvatarEffectAsync(0) end)
                        assert(not ok0 and tostring(err0):find("Asset ID must be greater than 0", 1, true), tostring(err0))

                        local loose = Instance.new("Humanoid")
                        local ok2, err2 = pcall(function() loose:PlayAvatarEffectAsync(9100001) end)
                        assert(not ok2 and tostring(err2):find("Humanoid must be parented to a character model", 1, true), tostring(err2))

                        -- ApplyDescription attaches RBX_spawnEffect with Enabled = false:
                        local hd = Instance.new("HumanoidDescription")
                        local aed = Instance.new("AvatarEffectDescription", hd)
                        aed.AssetId = 9100001
                        aed.EffectType = Enum.AvatarEffectType.Spawn
                        hum:ApplyDescription(hd)
                        local att = char.HumanoidRootPart:FindFirstChild("BurstAtt")
                        assert(att ~= nil and att:GetAttribute("RBX_spawnEffect") == true, "ApplyDescription must attach BurstAtt")
                        assert(att.Burst.Enabled == false, "ApplyDescription must leave emitters Enabled = false")

                        -- ApplyDescriptionReset without AvatarEffectDescription clears RBX_spawnEffect:
                        hum:ApplyDescriptionReset(Instance.new("HumanoidDescription"))
                        assert(char.HumanoidRootPart:FindFirstChild("BurstAtt") == nil, "ApplyDescriptionReset must clear RBX_spawnEffect")

                        -- PlayAvatarEffectAsync attaches with Enabled = true and returns {Instance}:
                        local res = hum:PlayAvatarEffectAsync(9100001)
                        assert(type(res) == "table" and #res == 1 and res[1].Name == "BurstAtt", "PlayAvatarEffectAsync return")
                        assert(res[1]:GetAttribute("RBX_spawnEffect") == true and res[1].Burst.Enabled == true, "enabled on play")

                        -- Invalid bundle errors:
                        local ok3, err3 = pcall(function() hum:PlayAvatarEffectAsync(9100002) end)
                        assert(not ok3 and tostring(err3):find("Avatar effect bundle contained no valid effect instances", 1, true), tostring(err3))
                    end)
                    if not ok then _G.fx_err = tostring(err) end
                    _G.fx_done = true
                end)
            "#, rustudio_engine::runtime::security::CORE),
            None
        );
        for _ in 0..30 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Server, r#"
                assert(_G.fx_done, "async spawn effect test did not finish")
                assert(_G.fx_err == nil, "async spawn effect test failed: " .. tostring(_G.fx_err))
            "#),
            None
        );
    }

    #[test]
    fn client_run_service_step_order_matches_studio() {
        let mut game = Game::new(None);
        game.start_play_joined();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(Side::Client, r#"
                local rs = game:GetService("RunService")
                local uis = game:GetService("UserInputService")
                _G.log = {}
                local function push(tag) table.insert(_G.log, tag) end
                rs:BindToRenderStep("OrderCheck", Enum.RenderPriority.Camera.Value, function() push("BindToRenderStep") end)
                rs.RenderStepped:Connect(function()
                    push("RenderStepped")
                    task.defer(function() push("RenderSteppedDefer") end)
                end)
                rs.PreRender:Connect(function() push("PreRender") end)
                rs.PreAnimation:Connect(function() push("PreAnimation") end)
                rs.Stepped:Connect(function()
                    push("Stepped")
                    task.defer(function() push("SteppedDefer") end)
                end)
                rs.PreSimulation:Connect(function() push("PreSimulation") end)
                rs.PostSimulation:Connect(function() push("PostSimulation") end)
                rs.Heartbeat:Connect(function() push("Heartbeat") end)
                uis.InputBegan:Connect(function(inp)
                    if inp.KeyCode == Enum.KeyCode.Space then
                        push("InputBegan")
                    end
                end)
            "#),
            None
        );
        // Press Space during the tick: InputBegan must fire AFTER Heartbeat and BEFORE BindToRenderStep.
        let mut raw = egui::RawInput { focused: true, ..Default::default() };
        raw.events.push(egui::Event::Key {
            key: egui::Key::Space,
            physical_key: Some(egui::Key::Space),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        ctx.begin_pass(raw);
        game.game_keys(&ctx, true);
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        ctx.end_pass().textures_delta.clear();
        // One more quiet tick so we verify the full cyclic ring across frames.
        ctx.begin_pass(egui::RawInput { focused: true, ..Default::default() });
        game.game_keys(&ctx, true);
        game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        ctx.end_pass().textures_delta.clear();

        assert_eq!(
            game.run_luau(Side::Client, r#"
                local seq = table.concat(_G.log, ",")
                local expected = table.concat({
                    "PreAnimation", "Stepped", "PreSimulation", "SteppedDefer", "PostSimulation", "Heartbeat",
                    "InputBegan", "BindToRenderStep", "RenderStepped", "PreRender", "RenderSteppedDefer",
                    "PreAnimation", "Stepped", "PreSimulation", "SteppedDefer", "PostSimulation", "Heartbeat",
                    "BindToRenderStep", "RenderStepped", "PreRender", "RenderSteppedDefer",
                }, ",")
                assert(seq == expected, "unexpected client step order:\n got: " .. seq .. "\nwant: " .. expected)
            "#),
            None
        );
    }

    #[test]
    fn multi_window_azerty_physical_keys_no_double_bind() {
        use super::{ClientWindowState, PlayKeyboard, PlayKeys};
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        game.start_play(RunMode::Play, &mut (), false, None);
        let ctx = egui::Context::default();
        for _ in 0..30 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        {
            let s = game.play.as_mut().unwrap();
            s.multi_window = true;
            s.focused_client = Some(0);
            s.client_windows = vec![ClientWindowState::new(1, "Client".into())];
        }
        let started = rustudio_core::sim_clock::now();
        let step_window = |game: &mut Game, events: Vec<egui::Event>| -> PlayKeys {
            let raw = egui::RawInput {
                focused: true,
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    game.render_client_window_opts(ui, 0, started, 1.0 / 60.0, true, true);
                });
            });
            out.textures_delta.clear();
            let (kb, phys, taps) = {
                let s = game.play.as_mut().unwrap();
                let w = &mut s.client_windows[0];
                (
                    w.pending_keyboard.take().unwrap_or_else(PlayKeyboard::unfocused),
                    w.phys.clone(),
                    std::mem::take(&mut w.pending_key_taps),
                )
            };
            game.phys = phys;
            game.play.as_mut().unwrap().game.key_taps.extend(taps);
            game.capture_play_keys(&kb)
        };

        // AZERTY physical KeyA (logical Q): must report ONLY "A", never "Q".
        let pk = step_window(
            &mut game,
            vec![egui::Event::Key {
                key: egui::Key::Q,
                physical_key: Some(egui::Key::A),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(pk.keys.contains("A"), "expected physical A held: {:?}", pk.keys);
        assert!(!pk.keys.contains("Q"), "logical Q must not leak: {:?}", pk.keys);
        assert_eq!(pk.began, vec![("A".to_string(), false)]);

        // Release physical KeyA (logical Q).
        let pk = step_window(
            &mut game,
            vec![egui::Event::Key {
                key: egui::Key::Q,
                physical_key: Some(egui::Key::A),
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(pk.keys.is_empty());
        assert_eq!(pk.ended, vec![("A".to_string(), false)]);

        // AZERTY physical KeyQ (logical A): must report ONLY "Q", never "A".
        let pk = step_window(
            &mut game,
            vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: Some(egui::Key::Q),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(pk.keys.contains("Q"), "expected physical Q held: {:?}", pk.keys);
        assert!(!pk.keys.contains("A"), "logical A must not leak: {:?}", pk.keys);
        assert_eq!(pk.began, vec![("Q".to_string(), false)]);

        // Release physical KeyQ (logical A).
        let _ = step_window(
            &mut game,
            vec![egui::Event::Key {
                key: egui::Key::A,
                physical_key: Some(egui::Key::Q),
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );

        // Same-frame tap on physical KeyA (logical Q): unprocessed gameplay taps
        // are held through frame N so `InputBegan` reaches RenderStepped before
        // `InputEnded` fires on frame N+1; must report ONLY "A", never "Q".
        let pk = step_window(
            &mut game,
            vec![
                egui::Event::Key {
                    key: egui::Key::Q,
                    physical_key: Some(egui::Key::A),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key: egui::Key::Q,
                    physical_key: Some(egui::Key::A),
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert!(pk.keys.contains("A"), "expected tapped physical A held on frame N: {:?}", pk.keys);
        assert!(!pk.keys.contains("Q"), "logical Q must not leak on tap: {:?}", pk.keys);
        assert_eq!(pk.began, vec![("A".to_string(), false)]);
        assert!(pk.ended.is_empty(), "unprocessed gameplay tap must defer InputEnded to frame N+1: {:?}", pk.ended);

        // Next frame with no keys down fires InputEnded for physical "A" only.
        let pk = step_window(&mut game, vec![]);
        assert!(pk.keys.is_empty());
        assert!(pk.began.is_empty());
        assert_eq!(pk.ended, vec![("A".to_string(), false)]);

        game.stop_play(&mut ());
    }

    #[test]
    fn solo_client_sensor_does_not_leak_to_server_touched() {
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        let ws = game.doc.workspace().unwrap();
        let sss = game.doc.find_child(game.doc.dom.root_ref(), "ServerScriptService").unwrap();
        let ball = game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("KillBall")
                .with_property("Anchored", false)
                .with_property("CanCollide", true)
                .with_property("Size", rbx_dom_weak::types::Vector3::new(4.0, 4.0, 4.0))
                .with_property(
                    "CFrame",
                    rbx_dom_weak::types::CFrame::new(
                        rbx_dom_weak::types::Vector3::new(0.0, 14.0, 0.0),
                        rbx_dom_weak::types::CFrame::identity().orientation,
                    ),
                ),
        );
        let _ = ball;
        game.doc.dom.insert(
            sss,
            InstanceBuilder::new("Script")
                .with_name("KillballScript")
                .with_property(
                    "Source",
                    r#"
                    local ball = workspace:WaitForChild("KillBall")
                    local hits = 0
                    ball:SetAttribute("Hits", 0)
                    ball.Touched:Connect(function(hit)
                        if not hit.Parent then return end
                        if hit.Name == "ClientOnlySensor" then
                            hits += 1
                            ball:SetAttribute("Hits", hits)
                        end
                    end)
                    "#,
                ),
        );
        game.start_play_joined();
        let ctx = egui::Context::default();
        for _ in 0..10 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        // Create a client-local solid floor (activates ClientSim) plus a client-only
        // CanCollide=false sensor right where KillBall falls, and place the character inside it.
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
                local floor = Instance.new("Part")
                floor.Name = "ClientOnlyFloor"
                floor.Anchored = true
                floor.CanCollide = true
                floor.Size = Vector3.new(24, 2, 24)
                floor.CFrame = CFrame.new(0, 1, 0)
                floor.Parent = workspace

                local sensor = Instance.new("Part")
                sensor.Name = "ClientOnlySensor"
                sensor.Anchored = true
                sensor.CanCollide = false
                sensor.Size = Vector3.new(24, 12, 12)
                sensor.CFrame = CFrame.new(0, 8, 0)
                sensor.Parent = workspace
                sensor:SetAttribute("CharTouched", 0)
                sensor.Touched:Connect(function(hit)
                    if not hit.Parent then return end
                    local plr = game:GetService("Players"):GetPlayerFromCharacter(hit.Parent)
                    if plr then
                        sensor:SetAttribute("CharTouched", (sensor:GetAttribute("CharTouched") or 0) + 1)
                    end
                end)
                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                if root then
                    root.CFrame = CFrame.new(0, 8, 0)
                end
                "#,
            ),
            None
        );
        // Step a few ticks so ClientSim & ClientLink mirror ClientOnlySensor, then drop KillBall through it.
        for _ in 0..8 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        assert_eq!(
            game.run_luau(
                Side::Server,
                r#"
                local ball = workspace.KillBall
                ball.CFrame = CFrame.new(8, 14, 0)
                ball.AssemblyLinearVelocity = Vector3.zero
                "#,
            ),
            None
        );
        for _ in 0..30 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        // Zero server errors ("attempt to use an Instance that no longer exists") and zero hits on the client-only sensor.
        let errs: Vec<&str> = game
            .log
            .iter()
            .filter(|e| e.level == rustudio_core::log::Level::Error && e.text.contains("no longer exists"))
            .map(|e| e.text.as_str())
            .collect();
        assert!(errs.is_empty(), "server Touched must not error on client-only sensor: {errs:?}");
        assert_eq!(
            game.run_luau(
                Side::Server,
                r#"
                assert(workspace.KillBall.Position.Y < 8, "KillBall should have fallen through sensor band")
                assert(workspace.KillBall:GetAttribute("Hits") == 0)
                "#,
            ),
            None
        );
        // Character touching the client-only sensor still fires Touched on the Client.
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"assert((workspace.ClientOnlySensor:GetAttribute("CharTouched") or 0) > 0, "expected client character Touched on ClientOnlySensor")"#,
            ),
            None
        );
        game.stop_play(&mut ());
    }

    /// Direct realtime Play (`fixed_dt = None`, as on iOS or `RUSTUDIO_PLAY_WORKER=0`)
    /// must keep `server_front()` / `shown_front()` balanced around
    /// `before_async_physics`; otherwise `self.doc` and `other_doc` swap
    /// backwards on frame 1 and panic in `Physics::set_client_movers`.
    #[test]
    fn realtime_direct_play_keeps_client_and_server_docs_aligned() {
        let mut game = Game::new(None);
        game.fixed_dt = None;
        game.play_shows_client = true;
        game.start_play_joined();
        let ctx = egui::Context::default();
        for _ in 0..12 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
            // Allow async physics to complete between frames so pending_frame
            // finishes and starts a fresh realtime frame every iteration.
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let errs: Vec<&str> = game
            .log
            .iter()
            .filter(|e| e.level == rustudio_core::log::Level::Error)
            .map(|e| e.text.as_str())
            .collect();
        assert!(errs.is_empty(), "direct realtime play must not swap server/client docs: {errs:?}");
        assert_eq!(
            game.run_luau(Side::Client, r#"assert(game.Players.LocalPlayer and game.Players.LocalPlayer.Character)"#),
            None
        );
        assert_eq!(
            game.run_luau(Side::Server, r#"assert(#game.Players:GetPlayers() == 1)"#),
            None
        );
        game.stop_play(&mut ());
    }

    #[test]
    fn forward_server_char_impulses_preserves_single_and_double_apply_impulse_as_additive() {
        use glam::Vec3;
        use rbx_dom_weak::types::Vector3;
        use rustudio_engine::runtime::{PeerCharImpulse, PeerCharMode};

        let mut game = Game::new(None);
        game.default_player_scripts = false;
        game.start_play_solo_hosted(RunMode::Play, &mut (), false, None);
        let slot = game.add_play_slot(&mut (), true).expect("add proxy slot");
        game.swap_client(slot);

        let ws = game.doc.workspace().unwrap();
        let model = game.doc.dom.insert(ws, InstanceBuilder::new("Model").with_name("Char"));
        let hrp = game.doc.dom.insert(
            model,
            InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("Size", Vector3::new(2.0, 2.0, 1.0))
                .with_property("Anchored", false),
        );
        let loose = game.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("UnownedPart")
                .with_property("Anchored", false),
        );

        {
            let s = game.play.as_mut().unwrap();
            let peer = s
                .client
                .as_mut()
                .and_then(|c| c.world.as_mut())
                .and_then(|w| w.play_peer.as_deref_mut())
                .expect("proxy peer");
            peer.char_owner.mode = PeerCharMode::ClientOwned;
            peer.char_owner.character = Some(model);
            peer.char_owner.root = Some(hrp);
        }

        // Single server ApplyImpulse: must forward as AddLinear (not SetLinear).
        assert_eq!(
            game.run_luau(
                Side::Server,
                r#"
                    local hrp = workspace.Char.HumanoidRootPart
                    local m = hrp.AssemblyMass
                    hrp:ApplyImpulse(Vector3.new(10 * m, 0, 0))
                "#,
            ),
            None
        );
        game.forward_server_char_impulses();
        {
            let s = game.play.as_mut().unwrap();
            let peer = s
                .client
                .as_mut()
                .and_then(|c| c.world.as_mut())
                .and_then(|w| w.play_peer.as_deref_mut())
                .unwrap();
            assert_eq!(peer.char_owner.pending_impulses.len(), 1);
            match peer.char_owner.pending_impulses.pop().unwrap() {
                PeerCharImpulse::AddLinear { model: m, delta } => {
                    assert_eq!(m, model);
                    assert!((delta.x - 10.0).abs() < 1e-2, "expected +10 delta, got {delta:?}");
                }
                other => panic!("single ApplyImpulse must emit AddLinear, got {other:?}"),
            }
        }

        // Two ApplyImpulse calls in one frame + an unrelated part velocity write:
        // both character impulses must emit AddLinear (total delta = +15) and the
        // unowned part's velocity request must stay in server `velocity_requests`.
        assert_eq!(
            game.run_luau(
                Side::Server,
                r#"
                    local hrp = workspace.Char.HumanoidRootPart
                    local m = hrp.AssemblyMass
                    hrp:ApplyImpulse(Vector3.new(6 * m, 0, 0))
                    hrp:ApplyImpulse(Vector3.new(9 * m, 4 * m, 0))
                    workspace.UnownedPart.AssemblyLinearVelocity = Vector3.new(1, 2, 3)
                "#,
            ),
            None
        );
        game.forward_server_char_impulses();
        {
            let s = game.play.as_mut().unwrap();
            let peer = s
                .client
                .as_mut()
                .and_then(|c| c.world.as_mut())
                .and_then(|w| w.play_peer.as_deref_mut())
                .unwrap();
            let mut sum = Vec3::ZERO;
            assert!(
                !peer.char_owner.pending_impulses.is_empty(),
                "double ApplyImpulse must produce AddLinear impulse(s)"
            );
            for imp in peer.char_owner.pending_impulses.drain(..) {
                match imp {
                    PeerCharImpulse::AddLinear { model: m, delta } => {
                        assert_eq!(m, model);
                        sum += delta;
                    }
                    other => panic!("double ApplyImpulse must never downgrade to SetLinear: {other:?}"),
                }
            }
            assert!(
                (sum.x - 15.0).abs() < 1e-2 && (sum.y - 4.0).abs() < 1e-2,
                "expected combined additive delta (15, 4, 0), got {sum:?}"
            );
            let sv_world = s.server.as_ref().unwrap().world.as_ref().unwrap();
            assert!(
                sv_world.velocity_requests.iter().any(|(r, _)| *r == loose),
                "unmatched part velocity write must remain in velocity_requests"
            );
        }
        game.stop_play(&mut ());
    }
}
