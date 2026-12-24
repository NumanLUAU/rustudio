//! A Play peer sees the already filtered host-side client document. Its IDs
//! are the wire IDs. Neither server refs nor guest-local refs are trusted
//! as names for objects in a different DataModel.
use super::*;
use rbx_dom_weak::{Ustr, WeakDom};
use rustudio_core::doc::{Mark, Marks, Reader};
use rustudio_core::{terrain::Voxels, terrain_store};
use rustudio_engine::runtime::{RemoteMsg, Xfer};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(super) enum CallKind {
    Event,
    Unreliable,
    Invoke(u64),
    Reply(u64, bool),
    Tool(bool),
    /// A client's grip of its player's own tool (`RemoteKind::ToolGrip`):
    /// the model holding it is the call's argument.
    Grip,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Call {
    pub inst: Ref,
    pub kind: CallKind,
    pub args: Vec<Xfer>,
}

impl Call {
    pub fn from_vm(msg: RemoteMsg, refs: &rustudio_core::RefMap) -> Option<Self> {
        let kind = match msg.kind {
            RemoteKind::Event => CallKind::Event,
            RemoteKind::UnreliableEvent => CallKind::Unreliable,
            RemoteKind::Invoke(id) => CallKind::Invoke(id),
            RemoteKind::Reply(id, ok) => CallKind::Reply(id, ok),
            RemoteKind::ToolEvent(name) => CallKind::Tool(name == "Activated"),
            RemoteKind::ToolGrip => CallKind::Grip,
        };
        let inst = if matches!(kind, CallKind::Reply(..)) {
            Ref::none()
        } else {
            *refs.get(&msg.inst)?
        };
        let mut args = msg.args;
        for arg in &mut args {
            arg.remap_refs(&|r| refs.get(&r).copied());
        }
        Some(Self { inst, kind, args })
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Motion {
    Pose(Xform),
    Linear(Vec3),
    Angular(Vec3, bool),
}

/// Steady-state client-owned Humanoid properties synced in `CharacterControl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct HumanoidState {
    pub walk_speed: Option<f32>,
    pub jump_power: Option<f32>,
    pub jump_height: Option<f32>,
    pub use_jump_power: Option<bool>,
    pub hip_height: Option<f32>,
    pub max_slope_angle: Option<f32>,
    pub auto_rotate: bool,
    pub platform_stand: bool,
    pub sit: bool,
    pub evaluate_state_machine: bool,
    pub health: Option<f32>,
    pub move_direction: [f32; 3],
    pub states_off: Vec<String>,
}

/// Steady-state client character control envelope (diff-gated on Guest).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct CharacterState {
    #[serde(default)]
    pub character: Option<Ref>,
    pub workspace_gravity: Option<f32>,
    pub gameplay_paused: bool,
    pub camera_yaw: Option<f32>,
    pub humanoid: Option<HumanoidState>,
    pub root_anchored: Option<bool>,
    pub in_workspace: bool,
    pub collision_group: Option<String>,
    pub movers: Vec<rustudio_physics::physics::ClientMoverSpec>,
    pub vehicle_input: Option<(Ref, f32, f32)>,
}

/// One-shot client character impulses/requests carried alongside `CharacterState`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct CharacterImpulse {
    pub jump: bool,
    pub forced_state: Option<String>,
    pub move_target: Option<[f32; 3]>,
    pub sit_on: Option<Ref>,
    pub root_pose: Option<Xform>,
    pub linear_velocity: Option<[f32; 3]>,
    /// Base velocity read before a read-modify-write (`+=` / `ApplyImpulse`),
    /// or `None` for a pure absolute `AssemblyLinearVelocity` assignment.
    #[serde(default)]
    pub linear_velocity_base: Option<[f32; 3]>,
    /// True only for true additive impulses (`ApplyImpulse` / `ApplyImpulseAtPosition`);
    /// false for `AssemblyLinearVelocity` / `Velocity` property assignments.
    #[serde(default)]
    pub linear_velocity_additive: bool,
    /// Client-observed `Humanoid:GetState()` when `linear_velocity` was written.
    #[serde(default)]
    pub linear_velocity_state: Option<State>,
    /// Latest host `state_sim_gen` observed by the guest when `linear_velocity` was written.
    #[serde(default)]
    pub observed_sim_gen: u64,
    pub angular_velocity: Option<[f32; 3]>,
}

impl CharacterImpulse {
    pub fn is_empty(&self) -> bool {
        !self.jump
            && self.forced_state.is_none()
            && self.move_target.is_none()
            && self.sit_on.is_none()
            && self.root_pose.is_none()
            && self.linear_velocity.is_none()
            && self.angular_velocity.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct CharacterControl {
    pub state: CharacterState,
    pub impulse: CharacterImpulse,
}

/// Who authoritatively simulates the local player's character assembly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum CharOwnerMode {
    ClientOwned,
    ServerOwned,
}

/// Host -> Guest authoritative character ownership grant / teleport fence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct CharacterGrant {
    pub character: Ref,
    pub root: Ref,
    pub epoch: u64,
    pub mode: CharOwnerMode,
    pub pose: Xform,
    pub linear_velocity: [f32; 3],
    pub angular_velocity: [f32; 3],
    pub state: State,
    pub snap_pose: bool,
}

/// Host -> Guest server-authored velocity or impulse write on a ClientOwned
/// character without snapping the client's position backward.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) enum ServerCharImpulse {
    SetLinearVelocity { character: Ref, vel: [f32; 3] },
    AddLinearVelocity { character: Ref, delta: [f32; 3] },
    SetAngularVelocity { character: Ref, vel: [f32; 3] },
    AddAngularVelocity { character: Ref, delta: [f32; 3] },
}

/// Guest -> Host authoritative physics sample for a ClientOwned character.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct CharacterPose {
    pub character: Ref,
    pub epoch: u64,
    pub root_pose: Xform,
    pub linear_velocity: [f32; 3],
    pub angular_velocity: [f32; 3],
    pub state: State,
    pub state_changes: Vec<(State, State)>,
    pub running_speed: Option<f32>,
    pub move_event: Option<(State, f32)>,
    pub limb_poses: Vec<(Ref, Xform)>,
    pub died: bool,
    pub sub_positions: Vec<[f32; 3]>,
}

/// Guest -> Host touch edge between a ClientOwned character part and a
/// replicated BasePart (wire refs only; client-only parts never cross).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ClientTouchEdge {
    pub char_part: Ref,
    pub other_part: Ref,
    pub began: bool,
}

/// Guest world/UI interaction events forwarded to the host server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(in crate::play) enum GuestAction {
    ClickDetector {
        det: Ref,
        event: String,
    },
    DragStart {
        part: Ref,
        origin: [f32; 3],
        dir: [f32; 3],
        hit: [f32; 3],
        normal: [f32; 3],
        view: Xform,
        mode: bool,
    },
    DragContinue {
        origin: [f32; 3],
        dir: [f32; 3],
        view: Xform,
        mode: bool,
    },
    DragEnd,
    EquipTool {
        tool: Option<Ref>,
        by_parent: bool,
    },
    DropTool,
    ToolActivate {
        tool: Ref,
        activated: bool,
    },
    Chat(String),
    Idled(f64),
    ResetCharacter,
    GuiButton {
        button: Ref,
        click: bool,
        args: Vec<f64>,
    },
}

#[derive(Serialize, Deserialize)]
pub(super) enum ToHost {
    Simulated(Vec<super::bodies::State>),
    Predict(Vec<Ref>),
    Input(rustudio_engine::input_stream::InputFrame),
    Bodies(Vec<(Ref, Motion)>),
    Calls(Vec<Call>),
    Movement([f32; 3], bool),
    CharacterControl(Box<CharacterControl>),
    CharacterPose(Box<CharacterPose>),
    ClientTouch(Vec<ClientTouchEdge>),
    ClientLinkSync(Box<rustudio_physics::physics::ClientLinkSync>),
    Action(Vec<GuestAction>),
    Stream(u64, [f32; 3]),
    CancelStream(u64),
    Tracks(Ref, Vec<rustudio_engine::anim_replicate::ClientTrackSnap>),
    MemoryPressure(bool),
    TouchInterest(Vec<Ref>),
    Collected(Vec<(Ref, u64)>),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Update {
    pub simulation: Option<Box<super::simulation::Frame>>,
    pub lifecycle: Vec<(Ref, PlayerSignal, Ref)>,
    pub bodies: Vec<super::bodies::Grant>,
    pub ack: Option<super::sync::Ack>,
    pub schemas: super::input::Schemas,
    pub welcome: Option<(String, Ref)>,
    pub rtt: Option<f32>,
    pub persistent_loaded: bool,
    pub changes: Vec<Change>,
    pub scripts: Vec<Ref>,
    pub calls: Vec<Call>,
    pub streamed: Vec<u64>,
    /// More join snapshot frames follow this one: a large place's initial
    /// snapshot crosses in parent-before-child chunks of `Change::Create`.
    /// Only the first carries `welcome`; the guest joins on the last.
    #[serde(default)]
    pub welcome_more: bool,
    /// Authoritative server fixed-simulation frame (`FixedSim::frame()`) when
    /// `Workspace.UseFixedSimulation` or `AuthorityMode == Server` is active.
    #[serde(default)]
    pub server_frame: Option<u64>,
    /// Server's queued input count for this peer (input latency feedback).
    #[serde(default)]
    pub server_input_depth: Option<u8>,
    /// Host simulation clock (`PlaySession::time`, seconds) when this update was published.
    #[serde(default)]
    pub host_time: f64,
    /// The host's last step in its own seconds. The time between two updates
    /// is no measure of it: a step with nothing to tell sends none.
    #[serde(default)]
    pub host_step: f32,
    /// Authoritative character ownership grant / teleport fence for the owning guest.
    #[serde(default)]
    pub char_grant: Option<CharacterGrant>,
    /// Server-authored velocity/impulse writes targeting a ClientOwned character.
    #[serde(default)]
    pub char_impulses: Vec<ServerCharImpulse>,
    /// `Player:Kick`'s message, when the server kicked this guest.
    #[serde(default)]
    pub kicked: Option<String>,
}

impl Update {
    /// An update carrying nothing.
    pub fn empty() -> Self {
        Self {
            simulation: None,
            lifecycle: Vec::new(),
            bodies: Vec::new(),
            ack: None,
            schemas: Vec::new(),
            welcome: None,
            rtt: None,
            persistent_loaded: false,
            changes: Vec::new(),
            scripts: Vec::new(),
            calls: Vec::new(),
            streamed: Vec::new(),
            welcome_more: false,
            server_frame: None,
            server_input_depth: None,
            host_time: 0.0,
            host_step: 0.0,
            char_grant: None,
            char_impulses: Vec::new(),
            kicked: None,
        }
    }

    /// Whether this update carries only join snapshot data (`welcome`,
    /// `welcome_more` and `changes`), as a partial join frame must.
    pub fn bootstrap_only(&self) -> bool {
        self.simulation.is_none()
            && self.lifecycle.is_empty()
            && self.bodies.is_empty()
            && self.ack.is_none()
            && self.schemas.is_empty()
            && self.rtt.is_none()
            && !self.persistent_loaded
            && self.scripts.is_empty()
            && self.calls.is_empty()
            && self.streamed.is_empty()
            && self.char_grant.is_none()
            && self.char_impulses.is_empty()
            && self.kicked.is_none()
    }
}

/// Places with more instances than this join in several snapshot frames.
pub(super) const JOIN_CHUNK_INSTANCES: usize = 4096;
/// A snapshot frame stops growing once its estimated plain size reaches
/// this (a single larger instance, such as a big terrain grid, still goes).
pub(super) const JOIN_CHUNK_MAX_PLAIN_BYTES: usize = 4 * 1024 * 1024;
/// Largest number of instances a guest accepts in its join snapshot.
const MAX_BOOTSTRAP_INSTANCES: usize = 4_000_000;

#[derive(Serialize, Deserialize)]
pub(super) enum Change {
    Create {
        id: Ref,
        parent: Ref,
        class: String,
        name: String,
        props: Vec<(String, Variant)>,
    },
    Refresh(Ref, String, Vec<(String, Variant)>),
    Set(Ref, String, Option<Variant>),
    /// Solver motion bypasses Changed and respects guest-local anchoring.
    Moved(Ref, rbx_dom_weak::types::CFrame),
    Attribute(Ref, String, Option<Variant>),
    Parent(Ref, Ref),
    Remove(Ref),
    Park(Ref, u64),
    Departure(replicate::Departure),
    /// A replicated event (`Played`, `Paused`, `Resumed`, `Stopped`, or
    /// `CharacterWrite`) recorded on the server: the guest's copy handles it
    /// ahead of property writes in the same publication (`RepOp::Event`).
    Event(Ref, String),
    /// A server script's ParticleEmitter:Emit or :Clear
    /// (`RepOp::Particles`).
    Particles(Ref, Option<u32>),
    Terrain(
        Ref,
        Vec<[i32; 3]>,
        #[serde(serialize_with = "blob")] Vec<u8>,
    ),
}

fn blob<S: serde::Serializer>(v: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(v)
}

/// First byte of a compressed frame: MessagePack never uses it, so no plain
/// frame starts with it.
const COMPRESSED: u8 = 0xc1;
/// Frames from this size go compressed: a join snapshot of a big place is
/// many times the link's message limit as plain MessagePack.
const COMPRESS_FROM: usize = 64 * 1024;
/// Largest frame a compressed one may expand to.
const MAX_FRAME_BYTES: usize = 1024 * 1024 * 1024;

pub(super) fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let plain = rmp_serde::to_vec(value).map_err(|e| format!("Cannot encode Play frame: {e}"))?;
    if plain.len() < COMPRESS_FROM {
        return Ok(plain);
    }
    let bound = zstd::zstd_safe::compress_bound(plain.len());
    let mut out = Vec::with_capacity(1 + bound);
    out.push(COMPRESSED);
    out.resize(1 + bound, 0);
    let n = zstd::bulk::compress_to_buffer(&plain, &mut out[1..], 1).map_err(|e| format!("Cannot compress Play frame: {e}"))?;
    if 1 + n >= plain.len() {
        return Ok(plain);
    }
    out.truncate(1 + n);
    Ok(out)
}

pub(super) fn decode<T: serde::de::DeserializeOwned + Send>(data: &[u8]) -> Result<T, String> {
    decode_within(data, MAX_FRAME_BYTES)
}

/// Bytes a frame expands to when decoded.
pub(super) fn decoded_len(data: &[u8]) -> usize {
    match data.split_first() {
        Some((&COMPRESSED, z)) => {
            zstd::zstd_safe::get_frame_content_size(z).ok().flatten().map_or(data.len(), |n| n as usize)
        }
        _ => data.len(),
    }
}

/// Decodes a frame that may expand to at most `limit` bytes.
pub(super) fn decode_within<T: serde::de::DeserializeOwned + Send>(data: &[u8], limit: usize) -> Result<T, String> {
    let plain;
    let data = match data.split_first() {
        Some((&COMPRESSED, z)) => {
            let size = zstd::zstd_safe::get_frame_content_size(z)
                .ok()
                .flatten()
                .ok_or("Invalid Play frame: compressed frame without its size")?;
            if size > limit as u64 {
                return Err(format!("Invalid Play frame: expands to {size} bytes, limit {limit}"));
            }
            plain = zstd::bulk::decompress(z, size as usize).map_err(|e| format!("Invalid Play frame: {e}"))?;
            plain.as_slice()
        }
        _ => data,
    };
    let parsed = match parse(data, SHALLOW_DEPTH) {
        // A remote may carry tables nested far deeper than anything else in a
        // frame; those are read again on a thread with stack for them.
        Err(rmp_serde::decode::Error::DepthLimitExceeded) => std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(DEEP_STACK)
                .spawn_scoped(scope, || parse(data, DEEP_DEPTH))
                .map_err(|e| format!("Cannot decode Play frame: {e}"))?
                .join()
                .map_err(|_| "Cannot decode Play frame".to_string())
        })?,
        other => other,
    };
    parsed.map_err(|e| format!("Invalid Play frame: {e}"))
}

/// MessagePack nesting of an ordinary frame.
const SHALLOW_DEPTH: usize = 128;
/// `Xfer` itself stops at 300 tables, each up to three MessagePack levels.
const DEEP_DEPTH: usize = 1024;
const DEEP_STACK: usize = 32 * 1024 * 1024;

fn parse<T: serde::de::DeserializeOwned + Send>(data: &[u8], depth: usize) -> Result<T, rmp_serde::decode::Error> {
    let mut codec = rmp_serde::Deserializer::from_read_ref(data);
    codec.set_max_depth(depth);
    T::deserialize(&mut codec)
}

/// Largest frame a guest takes from a server it does not trust.
pub(super) const UNTRUSTED_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// What a guest removes from an unknown server's changes.
#[derive(Default)]
pub(super) struct Untrusted {
    /// CoreGui, CorePackages and everything refused inside them: CoreScripts
    /// require modules from there at their own identity.
    client_only: HashSet<Ref>,
}

/// Luau tells bytecode from text by its first byte.
fn is_bytecode(v: &Variant) -> bool {
    let first = match v {
        Variant::String(s) => s.as_bytes().first().copied(),
        Variant::BinaryString(b) => AsRef::<[u8]>::as_ref(b).first().copied(),
        _ => None,
    };
    first.is_some_and(|b| b < b' ' && !matches!(b, b'\t' | b'\n' | b'\r'))
}

fn strip_bytecode(key: &str, value: &mut Variant) {
    if key == "Source" && is_bytecode(value) {
        *value = Variant::String(String::new());
    }
}

impl Untrusted {
    pub fn screen(&mut self, changes: &mut Vec<Change>) {
        changes.retain_mut(|change| match change {
            Change::Create { id, parent, class, props, .. } => {
                for (key, value) in props.iter_mut() {
                    strip_bytecode(key, value);
                }
                if self.client_only.contains(parent) || class == "CoreScript" {
                    self.client_only.insert(*id);
                    return false;
                }
                if class == "CoreGui" || class == "CorePackages" {
                    self.client_only.insert(*id);
                }
                true
            }
            Change::Refresh(id, _, props) => {
                for (key, value) in props.iter_mut() {
                    strip_bytecode(key, value);
                }
                !self.client_only.contains(id)
            }
            Change::Set(id, key, value) => {
                if let Some(value) = value {
                    strip_bytecode(key, value);
                }
                !self.client_only.contains(id)
            }
            Change::Parent(id, parent) => !self.client_only.contains(parent) && !self.client_only.contains(id),
            // The same cap ParticleEmitter:Emit has in Luau.
            Change::Particles(_, count) => {
                *count = count.map(|n| n.min(100_000));
                true
            }
            _ => true,
        });
    }
}

#[derive(Default)]
pub(super) struct Publisher {
    // Child -> parent at the last publication. Only a tree edit needs
    // membership checks. Ordinary physics ticks touch changed properties.
    parents: HashMap<Ref, Ref>,
    children: HashMap<Ref, HashSet<Ref>>,
    // The last reliable publication of this peer's filtered terrain.
    // Never transmit a process-local stand-in or use another peer's base.
    terrain: Option<(Ref, u64, u64)>,
}

impl Publisher {
    fn property(&mut self, d: &Document, r: Ref, key: Ustr, incremental: bool) -> Option<Change> {
        let i = d.dom.get_by_ref(r)?;
        if key == "SmoothGrid" {
            let grid = self.terrain.take();
            if let Some(Variant::BinaryString(raw)) = i.properties.get(&key) {
                if let Some(shared) = terrain_store::resolve(raw.as_ref()) {
                    let Ok(shared) = shared else {
                        return Some(Change::Set(r, key.to_string(), None));
                    };
                    let base = grid
                        .and_then(|(old, store, rev)| (incremental && old == r && store == shared.id()).then_some(rev));
                    let patch = shared.encode_since(base);
                    self.terrain = Some((r, shared.id(), patch.revision));
                    if let Some(keys) = patch.keys {
                        return (!keys.is_empty()).then_some(Change::Terrain(r, keys, patch.bytes));
                    }
                    return Some(Change::Set(
                        r,
                        key.to_string(),
                        Some(Variant::BinaryString(patch.bytes.into())),
                    ));
                }
            }
        }
        let value = if key == "Name" {
            Some(Variant::String(i.name.clone()))
        } else if key == "Source"
            && i.class == "Script"
            && rustudio_render::scene::enum_u32(d.prop(r, "RunContext")) != Some(2)
        {
            None
        } else {
            i.properties.get(&key).cloned()
        };
        Some(Change::Set(r, key.to_string(), value))
    }

    fn visit(&mut self, d: &Document, r: Ref, resync: bool, out: &mut Vec<Change>) {
        let Some(i) = d.dom.get_by_ref(r) else { return };
        let old = self.parents.insert(r, i.parent());
        if old != Some(i.parent()) {
            if let Some(p) = old {
                self.unlink(p, r);
                out.push(Change::Parent(r, i.parent()));
            }
            self.children.entry(i.parent()).or_default().insert(r);
        }
        if old.is_none() || resync {
            let props = self.snapshot_props(d, r);
            if old.is_none() {
                out.push(Change::Create {
                    id: r,
                    parent: i.parent(),
                    class: i.class.to_string(),
                    name: i.name.clone(),
                    props,
                });
            } else {
                out.push(Change::Refresh(r, i.name.clone(), props));
            }
        }
    }

    /// Every property of `r` as a join snapshot or refresh carries it.
    fn snapshot_props(&mut self, d: &Document, r: Ref) -> Vec<(String, Variant)> {
        let Some(i) = d.dom.get_by_ref(r) else { return Vec::new() };
        i.properties
            .iter()
            .filter_map(|(key, _)| match self.property(d, r, *key, false)? {
                Change::Set(_, name, Some(v)) => Some((name, v)),
                _ => None,
            })
            .collect()
    }

    /// The next join snapshot frame of `snapshot` (a frozen copy of the
    /// replica already `seed`ed into this publisher): `Change::Create`s for
    /// the refs at the front of `pending`, in its parent-before-child order,
    /// up to `max_count` instances or about `max_bytes` of plain encoding.
    pub fn snapshot_chunk(
        &mut self,
        snapshot: &Document,
        pending: &mut std::collections::VecDeque<Ref>,
        max_count: usize,
        max_bytes: usize,
    ) -> Vec<Change> {
        let mut out = Vec::new();
        let mut bytes = 0usize;
        while out.len() < max_count {
            let Some(&r) = pending.front() else { break };
            let Some(i) = snapshot.dom.get_by_ref(r) else {
                pending.pop_front();
                continue;
            };
            let (parent, class, name) = (i.parent(), i.class.to_string(), i.name.clone());
            let props = self.snapshot_props(snapshot, r);
            let size = 48
                + class.len()
                + name.len()
                + props.iter().map(|(k, v)| k.len() + approx_variant_bytes(v)).sum::<usize>();
            if !out.is_empty() && bytes + size > max_bytes {
                break;
            }
            pending.pop_front();
            bytes += size;
            out.push(Change::Create { id: r, parent, class, name, props });
        }
        out
    }

    fn unlink(&mut self, parent: Ref, r: Ref) {
        if let Some(children) = self.children.get_mut(&parent) {
            children.remove(&r);
            if children.is_empty() {
                self.children.remove(&parent);
            }
        }
    }

    fn remove(&mut self, root: Ref, out: &mut Vec<Change>, parked: &impl Fn(Ref) -> Option<u64>) {
        let Some(&p) = self.parents.get(&root) else {
            return;
        };
        self.unlink(p, root);
        // A previously visible child may have streamed out in the same
        // tick that its parent was deleted, or vice versa. Split only at
        // boundaries and remove nested subtrees before their old parents.
        let first = out.len();
        let mut stack = vec![(root, None)];
        while let Some((r, parent_epoch)) = stack.pop() {
            let epoch = parked(r);
            if r == root || epoch != parent_epoch {
                out.push(match epoch {
                    Some(epoch) => Change::Park(r, epoch),
                    None => Change::Remove(r),
                });
            }
            self.parents.remove(&r);
            if let Some(children) = self.children.remove(&r) {
                stack.extend(children.into_iter().map(|c| (c, epoch)));
            }
        }
        out[first..].reverse();
    }

    /// Seeds incremental tracking from a document already handed directly to an
    /// in-process local guest, avoiding a 500k-instance `Change::Create` walk.
    pub fn seed(&mut self, d: &mut Document) {
        let _ = d.marks_for(Reader::PlayNetwork);
        self.parents.clear();
        self.children.clear();
        self.terrain = None;
        self.parents.reserve(d.dom.len());
        let smooth_key = rbx_dom_weak::ustr("SmoothGrid");
        for inst in d.dom.descendants() {
            let r = inst.referent();
            let p = inst.parent();
            self.parents.insert(r, p);
            self.children.entry(p).or_default().insert(r);
            if inst.class == "Terrain" {
                if let Some(Variant::BinaryString(raw)) = inst.properties.get(&smooth_key) {
                    if let Some((store, rev)) = terrain_store::stand_in_of(raw.as_ref()) {
                        self.terrain = Some((r, store, rev));
                    }
                }
            }
        }
    }

    pub fn published(&self, id: Ref) -> bool {
        self.parents.contains_key(&id)
    }

    pub fn published_count(&self) -> usize {
        self.parents.len()
    }

    #[cfg(test)]
    pub fn changes(&mut self, d: &mut Document) -> Vec<Change> {
        self.collect(d, HashMap::new(), &HashSet::new(), |_| None)
    }

    pub fn collect(
        &mut self,
        d: &mut Document,
        mut attributes: HashMap<Ref, HashSet<String>>,
        authored_poses: &HashSet<Ref>,
        parked: impl Fn(Ref) -> Option<u64>,
    ) -> Vec<Change> {
        let mut out = Vec::new();
        let mut tree = Vec::new();
        let mut props = Vec::new();
        let mut seen = HashSet::new();
        let resync = match d.marks_for(Reader::PlayNetwork) {
            Marks::All => true,
            Marks::Some(marks) => {
                for mark in marks {
                    match mark {
                        Mark::Tree(r) => tree.push(r),
                        Mark::Prop(r, key) if seen.insert((r, key)) => props.push((r, key)),
                        _ => {}
                    }
                }
                false
            }
        };
        let root = d.dom.root_ref();
        let first = self.parents.is_empty();
        if first {
            self.parents.reserve(d.dom.len());
            for i in d.dom.descendants() {
                self.visit(d, i.referent(), false, &mut out);
            }
            return out;
        }
        if resync {
            self.terrain = None;
            let mut live = HashSet::with_capacity(self.parents.len());
            for i in d.dom.descendants() {
                live.insert(i.referent());
                self.visit(d, i.referent(), true, &mut out);
            }
            // Only roots of missing subtrees need a removal on the wire.
            let removed = self
                .parents
                .iter()
                .filter_map(|(&r, p)| (!live.contains(&r) && live.contains(p)).then_some(r))
                .collect::<Vec<_>>();
            for r in removed {
                self.remove(r, &mut out, &parked);
            }
            return out;
        } else {
            // A subtree can be constructed before its root receives a parent.
            // Always transmit ancestors before children, once per batch.
            let mut visited = HashSet::new();
            for &r in &tree {
                if visited.contains(&r) || (r != root && !d.is_ancestor(root, r)) {
                    continue;
                }
                let mut top = r;
                while let Some(i) = d.dom.get_by_ref(top) {
                    if i.parent().is_none() || self.parents.contains_key(&i.parent()) {
                        break;
                    }
                    top = i.parent();
                }
                for i in d.dom.descendants_of(top) {
                    if visited.insert(i.referent()) {
                        self.visit(d, i.referent(), false, &mut out);
                    }
                }
            }
            for (r, key) in props {
                if self.parents.contains_key(&r) {
                    if key == "Attributes" {
                        // The host-side Runtime knows the exact keys. Keep the
                        // large map out of the stream for ordinary script writes.
                        if let Some(names) = attributes.remove(&r) {
                            let map = d.dom.get_by_ref(r).and_then(|i| i.properties.get(&key));
                            for name in names {
                                let value = match map {
                                    Some(Variant::Attributes(a)) => a.get(name.as_str()).cloned(),
                                    _ => None,
                                };
                                out.push(Change::Attribute(r, name, value));
                            }
                            continue;
                        }
                    }
                    if key == "CFrame" && !authored_poses.contains(&r) {
                        // Studio physics replication:
                        // skip physics CFrame replication if this part's AssemblyRootPart has
                        // not been replicated to the peer (e.g. server-only Camera CFrameLock).
                        let asm_root = rustudio_engine::runtime::domains::world::part::with_graph(d, |g| g.root(d, r));
                        if asm_root != r && !self.parents.contains_key(&asm_root) {
                            continue;
                        }
                        if let Some(Variant::CFrame(cf)) = d.dom.get_by_ref(r).and_then(|i| i.properties.get(&key)) {
                            out.push(Change::Moved(r, *cf));
                            continue;
                        }
                    }
                    out.extend(self.property(d, r, key, true));
                    if key == "RunContext" && d.class_of(r).as_deref() == Some("Script") {
                        out.extend(self.property(d, r, ustr("Source"), true));
                    }
                }
            }
        }
        // Visit surviving moves first. An object reparented out of a deleted
        // subtree in this batch must survive. Only a journal reset scans the map.
        for r in tree {
            if self.parents.contains_key(&r) && r != root && !d.is_ancestor(root, r) {
                self.remove(r, &mut out, &parked);
            }
        }
        out
    }
}

/// The replicated events carried across the Play wire (`Change::Event`):
/// Sound transport events and a server script's `Player.Character` write
/// marker (`Runtime::apply_sound_event`).
const PLAY_EVENTS: [&str; 5] = ["Played", "Paused", "Resumed", "Stopped", "CharacterWrite"];

/// Puts a publication's replicated events after the instances it makes or moves
/// and before its property writes, so a guest's Sound fires `Played` before
/// its `Playing` changes and a `CharacterWrite` marker arrives ahead of the
/// `Player.Character` property write, as a local client's does (REE
/// tools/parity/expected/loopback/sound_replication.txt, character_write.txt).
pub(super) fn insert_events(changes: &mut Vec<Change>, events: Vec<(Ref, &'static str)>) {
    if events.is_empty() {
        return;
    }
    let at = changes
        .iter()
        .position(|c| !matches!(c, Change::Create { .. } | Change::Parent(..) | Change::Refresh(..)))
        .unwrap_or(changes.len());
    changes.splice(at..at, events.into_iter().map(|(r, name)| Change::Event(r, name.to_string())));
}

/// A rough size of `v` as plain MessagePack, for splitting join frames.
fn approx_variant_bytes(v: &Variant) -> usize {
    match v {
        Variant::String(s) => s.len() + 5,
        Variant::BinaryString(b) => AsRef::<[u8]>::as_ref(b).len() + 5,
        Variant::SharedString(s) => s.data().len() + 5,
        Variant::NetAssetRef(n) => n.data().len() + 5,
        Variant::Content(_) | Variant::ContentId(_) => 64,
        Variant::Attributes(a) => 16 + a.iter().map(|(k, v)| k.len() + approx_variant_bytes(v)).sum::<usize>(),
        Variant::Tags(t) => 8 + t.iter().map(|s| s.len() + 2).sum::<usize>(),
        _ => 32,
    }
}

fn builder(id: Ref, class: String, name: String, props: Vec<(String, Variant)>) -> InstanceBuilder {
    InstanceBuilder::new(class)
        .with_referent(id)
        .with_name(name)
        .with_properties(props)
}

/// A guest's join snapshot as it arrives, frame by frame, built straight
/// into its DOM (parents before children, the root first).
pub(super) struct BootstrapAcc {
    title: String,
    dom: Option<WeakDom>,
}

impl BootstrapAcc {
    pub fn new(title: String) -> Self {
        Self { title, dom: None }
    }

    pub fn push(&mut self, changes: Vec<Change>) -> Result<(), String> {
        for change in changes {
            let Change::Create {
                id,
                parent,
                class,
                name,
                props,
            } = change
            else {
                return Err("Invalid join data".into());
            };
            match &mut self.dom {
                None => {
                    if id.is_none() || parent.is_some() || class != "DataModel" {
                        return Err("Invalid Play root".into());
                    }
                    self.dom = Some(WeakDom::new(builder(id, class, name, props)));
                }
                Some(dom) => {
                    if dom.len() >= MAX_BOOTSTRAP_INSTANCES {
                        return Err("Play join snapshot too large".into());
                    }
                    if id.is_none() || dom.get_by_ref(id).is_some() || dom.get_by_ref(parent).is_none() {
                        return Err("Invalid join tree".into());
                    }
                    dom.insert(parent, builder(id, class, name, props));
                }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Document, String> {
        let dom = self.dom.ok_or("Missing Play root")?;
        Ok(Document::from_play_dom(dom, self.title))
    }
}

pub(super) fn bootstrap(title: String, changes: Vec<Change>) -> Result<Document, String> {
    let mut acc = BootstrapAcc::new(title);
    acc.push(changes)?;
    acc.finish()
}

#[derive(Default)]
pub(super) struct Delta {
    pub ops: Vec<RepOp>,
    pub cleared: Vec<(Ref, String)>,
    pub park_roots: Vec<Ref>,
    pub parked: Vec<(Ref, u64)>,
    pub departures: Vec<replicate::Departure>,
    pub sound_candidates: Vec<Ref>,
}

fn tags(v: Option<&Variant>) -> HashSet<String> {
    match v {
        Some(Variant::Tags(t)) => t.iter().map(str::to_owned).collect(),
        Some(Variant::BinaryString(b)) => rbx_dom_weak::types::Tags::decode(b.as_ref())
            .map(|t| t.iter().map(str::to_owned).collect())
            .unwrap_or_default(),
        _ => Default::default(),
    }
}

fn set(
    d: &mut Document,
    id: Ref,
    key: String,
    v: Option<Variant>,
    ops: &mut Vec<RepOp>,
    cleared: &mut Vec<(Ref, String)>,
) {
    let Some(i) = d.dom.get_by_ref_mut(id) else { return };
    let prop = ustr(&key);
    if key == "Name" {
        let Some(Variant::String(n)) = v else { return };
        if i.name == n {
            return;
        }
        i.name = n;
        ops.push(RepOp::Name(id));
    } else {
        let old = i.properties.get(&prop);
        if old == v.as_ref() {
            return;
        }
        match key.as_str() {
            "Attributes" => {
                // Use the normal per-key path to preserve client-only keys and
                // fire AttributeChanged, including for deletions.
                let empty = rbx_dom_weak::types::Attributes::new();
                let before = match old {
                    Some(Variant::Attributes(a)) => a,
                    _ => &empty,
                };
                let after = match v.as_ref() {
                    Some(Variant::Attributes(a)) => a,
                    _ => &empty,
                };
                for (name, value) in after.iter() {
                    if !before
                        .get(name.as_str())
                        .is_some_and(|prev| rbx_dom_weak::same_variant(prev, value))
                    {
                        ops.push(RepOp::Attr(id, name.clone()));
                    }
                }
                for (name, _) in before.iter() {
                    if after.get(name.as_str()).is_none() {
                        ops.push(RepOp::Attr(id, name.clone()));
                    }
                }
            }
            "Tags" => {
                let (before, after) = (tags(old), tags(v.as_ref()));
                ops.extend(
                    before
                        .symmetric_difference(&after)
                        .map(|name| RepOp::Tag(id, name.clone())),
                );
            }
            _ if v.is_none() => cleared.push((id, key)),
            _ => ops.push(RepOp::Prop(id, key)),
        }
        if let Some(v) = v {
            i.properties.insert(prop, v);
        } else {
            i.properties.remove(&prop);
        }
    }
    d.mark_prop(id, prop);
}

/// Replaces any host-shared `terrain_store` stand-in in a directly-cloned
/// in-process welcome document with a guest-local `terrain_store::Shared`, so
/// the host and guest never mutate the same grid and incremental terrain
/// patches apply cleanly.
pub(super) fn materialize_local_terrain(d: &mut Document, terrain: &mut TerrainMirror) {
    terrain.0 = None;
    let smooth_key = rbx_dom_weak::ustr("SmoothGrid");
    let found: Option<(Ref, Arc<terrain_store::Shared>)> = d.dom.descendants().find_map(|inst| {
        if inst.class != "Terrain" {
            return None;
        }
        let Variant::BinaryString(raw) = inst.properties.get(&smooth_key)? else {
            return None;
        };
        let Ok(shared) = terrain_store::resolve(raw.as_ref())? else {
            return None;
        };
        let (voxels, _) = shared.snapshot();
        Some((inst.referent(), terrain_store::Shared::from_voxels(voxels)))
    });
    if let Some((r, local)) = found {
        if let Some(inst) = d.dom.get_by_ref_mut(r) {
            inst.properties
                .insert(smooth_key, Variant::BinaryString(local.stand_in().into()));
        }
        terrain.0 = Some((r, local));
    }
}

/// The mirror and client share a guest-local grid. Materialize the base
/// once, on the first patch, so static places keep their original blob.
#[derive(Default)]
pub(super) struct TerrainMirror(Option<(Ref, Arc<terrain_store::Shared>)>);

impl TerrainMirror {
    fn forget(&mut self, id: Ref) {
        if self.0.as_ref().is_some_and(|(r, _)| *r == id) {
            self.0 = None;
        }
    }

    fn patch(&mut self, d: &Document, id: Ref, keys: Vec<[i32; 3]>, bytes: Vec<u8>) -> Result<Variant, String> {
        let Some(Variant::BinaryString(raw)) = d.dom.get_by_ref(id).and_then(|i| i.properties.get(&ustr("SmoothGrid")))
        else {
            return Err("Missing Play terrain base".into());
        };
        if terrain_store::stand_in_of(&bytes).is_some() {
            return Err("Invalid Play terrain patch".into());
        }
        let patch = Voxels::decode(&bytes)?;
        let shared = match terrain_store::stand_in_of(raw.as_ref()) {
            Some((store, _)) => {
                &self
                    .0
                    .as_ref()
                    .filter(|(r, grid)| *r == id && grid.id() == store)
                    .ok_or("Unknown Play terrain base")?
                    .1
            }
            None => {
                &self
                    .0
                    .insert((id, terrain_store::Shared::from_voxels(Voxels::decode(raw.as_ref())?)))
                    .1
            }
        };
        shared.mirror(&patch, keys, |_| true);
        Ok(Variant::BinaryString(shared.stand_in().into()))
    }
}

pub(super) fn apply(d: &mut Document, changes: Vec<Change>, terrain: &mut TerrainMirror) -> Result<Delta, String> {
    let mut cleared = Vec::new();
    let mut departures = Vec::new();
    let mut park_roots = Vec::new();
    let mut parked = Vec::new();
    let mut sound_candidates = Vec::new();
    let mut ops = Vec::with_capacity(changes.len());
    for change in changes {
        match change {
            Change::Create {
                id,
                parent,
                class,
                name,
                props,
            } => {
                if id.is_none() || d.dom.get_by_ref(id).is_some() || d.dom.get_by_ref(parent).is_none() {
                    return Err("Invalid Play creation".into());
                }
                let is_sound = class == "Sound";
                d.dom.insert(parent, builder(id, class, name, props));
                d.mark_tree(id);
                ops.push(RepOp::Parent(id));
                if is_sound {
                    sound_candidates.push(id);
                }
            }
            Change::Refresh(id, name, props) => {
                terrain.forget(id);
                let Some(i) = d.dom.get_by_ref(id) else { continue };
                let keys: HashSet<_> = props.iter().map(|(key, _)| ustr(key)).collect();
                let removed = i
                    .properties
                    .iter()
                    .filter_map(|(k, _)| (!keys.contains(k)).then(|| k.to_string()))
                    .collect::<Vec<_>>();
                for k in removed {
                    set(d, id, k, None, &mut ops, &mut cleared);
                }
                set(
                    d,
                    id,
                    "Name".into(),
                    Some(Variant::String(name)),
                    &mut ops,
                    &mut cleared,
                );
                for (k, v) in props {
                    set(d, id, k, Some(v), &mut ops, &mut cleared);
                }
            }
            Change::Attribute(id, name, value) => {
                let Some(i) = d.dom.get_by_ref_mut(id) else { continue };
                let key = ustr("Attributes");
                if !matches!(i.properties.get(&key), Some(Variant::Attributes(_))) {
                    if value.is_none() {
                        continue;
                    }
                    i.properties.insert(key, Variant::Attributes(Default::default()));
                }
                let Some(Variant::Attributes(attrs)) = i.properties.get_mut(&key) else {
                    continue;
                };
                if attrs.get(name.as_str()) == value.as_ref() {
                    continue;
                }
                if let Some(v) = value {
                    attrs.insert(name.clone(), v);
                } else {
                    attrs.remove(name.as_str());
                }
                d.mark_prop(id, key);
                ops.push(RepOp::Attr(id, name));
            }
            Change::Terrain(id, keys, bytes) => {
                let value = terrain.patch(d, id, keys, bytes)?;
                set(d, id, "SmoothGrid".into(), Some(value), &mut ops, &mut cleared);
            }
            Change::Moved(id, frame) => {
                let Some(i) = d.dom.get_by_ref_mut(id) else { continue };
                let key = ustr("CFrame");
                let value = Variant::CFrame(frame);
                if i.properties.get(&key) != Some(&value) {
                    i.properties.insert(key, value);
                    d.mark_prop(id, key);
                    ops.push(RepOp::Moved(id));
                }
            }
            Change::Set(id, key, v) => {
                if key == "SmoothGrid" {
                    terrain.forget(id);
                }
                set(d, id, key, v, &mut ops, &mut cleared);
            }
            Change::Parent(id, p) => {
                if id == p
                    || id == d.dom.root_ref()
                    || d.dom.get_by_ref(p).is_none()
                    || d.dom.get_by_ref(id).is_none()
                    || d.is_ancestor(id, p)
                {
                    return Err("Invalid Play parent".into());
                }
                d.dom.transfer_within(id, p);
                d.mark_tree(id);
                ops.push(RepOp::Parent(id));
                for inst in d.dom.descendants_of(id) {
                    if inst.class == "Sound" {
                        sound_candidates.push(inst.referent());
                    }
                }
            }
            Change::Departure(event) => departures.push(event),
            Change::Particles(id, call) => {
                if d.dom.get_by_ref(id).is_some() {
                    ops.push(RepOp::Particles(id, call));
                }
            }
            Change::Event(id, name) => {
                let Some(&event) = PLAY_EVENTS.iter().find(|e| **e == name) else {
                    return Err("Invalid Play event".into());
                };
                if d.dom.get_by_ref(id).is_some() {
                    ops.push(RepOp::Event(id, event));
                }
            }
            Change::Remove(id) | Change::Park(id, _) => {
                if id == d.dom.root_ref() {
                    return Err("Invalid Play removal".into());
                }
                if d.dom.get_by_ref(id).is_some() {
                    if let Change::Park(_, generation) = change {
                        park_roots.push(id);
                        parked.extend(d.dom.descendants_of(id).map(|i| (i.referent(), generation)));
                    } else {
                        ops.push(RepOp::Destroy(id));
                    }
                    d.dom.destroy(id);
                    if terrain.0.as_ref().is_some_and(|(r, _)| !d.exists(*r)) {
                        terrain.0 = None;
                    }
                    d.mark_tree(id);
                }
            }
        }
    }
    Ok(Delta {
        ops,
        cleared,
        park_roots,
        parked,
        departures,
        sound_candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene() -> Document {
        Document::from_play_dom(WeakDom::new(InstanceBuilder::new("DataModel")), "play".into())
    }

    fn copy(doc: &mut Document, publisher: &mut Publisher) -> Document {
        let b = encode(&publisher.changes(doc)).unwrap();
        bootstrap("copy".into(), decode(&b).unwrap()).unwrap()
    }

    /// A guest's grip of its player's own tool crosses as a Grip call on the
    /// tool naming the model that holds it; the guest-local grip has no wire
    /// id and arrives as nil (the host's copy pairs with it on its way back:
    /// replicate.rs `own_grip`).
    #[test]
    fn a_guest_grip_crosses_the_wire_with_its_holder() {
        use rustudio_engine::runtime::{RemoteKind, RemoteMsg, Xfer};
        let (tool, holder, grip) = (Ref::new(), Ref::new(), Ref::new());
        let (wire_tool, wire_holder) = (Ref::new(), Ref::new());
        let refs: rustudio_core::RefMap = [(tool, wire_tool), (holder, wire_holder)].into_iter().collect();
        let msg = RemoteMsg { inst: tool, target: None, kind: RemoteKind::ToolGrip, args: vec![Xfer::Inst(holder), Xfer::Inst(grip)] };
        let call = Call::from_vm(msg, &refs).unwrap();
        let bytes = encode(&ToHost::Calls(vec![call])).unwrap();
        let ToHost::Calls(calls) = decode::<ToHost>(&bytes).unwrap() else { panic!("not calls") };
        let [call] = calls.as_slice() else { panic!("one call") };
        assert!(call.inst == wire_tool && matches!(call.kind, CallKind::Grip));
        assert!(matches!(call.args.as_slice(), [Xfer::Inst(h), Xfer::Nil] if *h == wire_holder));
    }

    #[test]
    fn scripted_teleports_and_solver_motion_use_distinct_replication_paths() {
        use rbx_dom_weak::types::{CFrame, Vector3};
        let mut host = scene();
        let part = host.dom.insert(host.dom.root_ref(), InstanceBuilder::new("Part"));
        let mut publisher = Publisher::default();
        let mut mirror = copy(&mut host, &mut publisher);
        let key = ustr("CFrame");
        let mut updates = TerrainMirror::default();
        for (x, authored) in [(1., false), (2., true), (3., false)] {
            let cf = CFrame::new(Vector3::new(x, 0., 0.), CFrame::identity().orientation);
            host.set_prop_live(part, key, Variant::CFrame(cf));
            let written = if authored { HashSet::from([part]) } else { HashSet::new() };
            let changes = publisher.collect(&mut host, HashMap::new(), &written, |_| None);
            let bytes = encode(&changes).unwrap();
            let delta = apply(&mut mirror, decode(&bytes).unwrap(), &mut updates).unwrap();
            match delta.ops.as_slice() {
                [RepOp::Prop(id, name)] if authored => assert!(*id == part && name == "CFrame"),
                [RepOp::Moved(id)] if !authored => assert_eq!(*id, part),
                _ => panic!("wrong pose delivery for {x}"),
            }
            assert_eq!(mirror.prop(part, "CFrame"), Some(Variant::CFrame(cf)));
        }
    }

    /// A Sound's events reach the guest in order, ahead of the property
    /// writes of the same publication, also for a Sound made in it.
    #[test]
    fn sound_events_cross_the_wire_before_their_property_writes() {
        let mut host = scene();
        let root = host.dom.root_ref();
        let old = host.dom.insert(root, InstanceBuilder::new("Sound"));
        let mut publisher = Publisher::default();
        let mut mirror = copy(&mut host, &mut publisher);
        let new = host.dom.insert(root, InstanceBuilder::new("Sound"));
        host.mark_tree(new);
        host.set_prop_live(old, ustr("Playing"), Variant::Bool(true));
        let mut changes = publisher.changes(&mut host);
        insert_events(&mut changes, vec![(old, "Played"), (new, "Played"), (old, "Paused")]);
        let delta = apply(&mut mirror, decode(&encode(&changes).unwrap()).unwrap(), &mut TerrainMirror::default()).unwrap();
        assert_eq!(
            delta.ops,
            [
                RepOp::Parent(new),
                RepOp::Event(old, "Played"),
                RepOp::Event(new, "Played"),
                RepOp::Event(old, "Paused"),
                RepOp::Prop(old, "Playing".into()),
            ]
        );
        let bad = vec![Change::Event(old, "Destroying".into())];
        assert!(apply(&mut mirror, bad, &mut TerrainMirror::default()).is_err());
    }

    /// A server script's `Player.Character` write carries `CharacterWrite`
    /// ahead of the `Character` property update so the guest fires
    /// `CharacterRemoving`/`CharacterAdded` when the property arrives.
    #[test]
    fn character_write_event_crosses_the_wire_before_character_property_write() {
        let mut host = scene();
        let root = host.dom.root_ref();
        let player = host.dom.insert(root, InstanceBuilder::new("Player"));
        let old_char = host.dom.insert(root, InstanceBuilder::new("Model"));
        host.set_prop_live(player, ustr("Character"), Variant::Ref(old_char));
        let mut publisher = Publisher::default();
        let mut mirror = copy(&mut host, &mut publisher);
        let new_char = host.dom.insert(root, InstanceBuilder::new("Model"));
        host.mark_tree(new_char);
        host.set_prop_live(player, ustr("Character"), Variant::Ref(new_char));
        let mut changes = publisher.changes(&mut host);
        insert_events(&mut changes, vec![(player, "CharacterWrite")]);
        let delta = apply(&mut mirror, decode(&encode(&changes).unwrap()).unwrap(), &mut TerrainMirror::default()).unwrap();
        assert_eq!(
            delta.ops,
            [
                RepOp::Parent(new_char),
                RepOp::Event(player, "CharacterWrite"),
                RepOp::Prop(player, "Character".into()),
            ]
        );
        assert_eq!(mirror.prop(player, "Character"), Some(Variant::Ref(new_char)));
    }

    #[test]
    fn moving_a_child_out_before_deletion_preserves_its_identity() {
        let mut d = scene();
        let root = d.dom.root_ref();
        let a = d.dom.insert(root, InstanceBuilder::new("Folder"));
        let b = d.dom.insert(a, InstanceBuilder::new("Folder"));
        let c = d.dom.insert(a, InstanceBuilder::new("Folder"));
        let mut publisher = Publisher::default();
        let mut mirror = copy(&mut d, &mut publisher);
        d.dom.transfer_within(b, root);
        d.dom.destroy(a);
        d.mark_tree(a);
        d.mark_tree(b);
        let changes = publisher.changes(&mut d);
        assert_eq!(changes.len(), 2);
        apply(&mut mirror, changes, &mut TerrainMirror::default()).unwrap();
        assert_eq!(mirror.dom.get_by_ref(b).unwrap().parent(), root);
        assert!(!mirror.exists(a) && !mirror.exists(c));
        assert_eq!(publisher.parents.len(), 2);
        assert!(!publisher.children.contains_key(&a));
        assert!(publisher.changes(&mut d).is_empty());
    }

    #[test]
    fn streaming_split_departure_keeps_only_the_parked_subtree_across_journal_reset() {
        for reset in [false, true] {
            let mut d = scene();
            let root = d.dom.root_ref();
            let model = d.dom.insert(root, InstanceBuilder::new("Model"));
            let part = d.dom.insert(model, InstanceBuilder::new("Part"));
            let child = d.dom.insert(part, InstanceBuilder::new("Attachment"));
            let mut publisher = Publisher::default();
            let mut mirror = copy(&mut d, &mut publisher);
            d.dom.transfer_within(part, Ref::none());
            d.dom.destroy(model);
            if reset {
                d.mark_all();
            } else {
                d.mark_tree(model);
                d.mark_tree(part);
            }
            let changes = publisher.collect(&mut d, HashMap::new(), &HashSet::new(), |r| {
                (r == part || r == child).then_some(42)
            });
            let delta = apply(
                &mut mirror,
                decode(&encode(&changes).unwrap()).unwrap(),
                &mut TerrainMirror::default(),
            )
            .unwrap();
            assert_eq!(delta.park_roots, [part]);
            assert_eq!(delta.parked, [(part, 42), (child, 42)]);
            assert!(delta
                .ops
                .iter()
                .any(|op| matches!(op, RepOp::Destroy(id) if *id == model)));
            assert!(!publisher.published(part) && !publisher.published(child));
            assert!(!mirror.exists(part));
            d.dom.transfer_within(part, root);
            d.mark_tree(part);
            apply(
                &mut mirror,
                publisher.changes(&mut d),
                &mut TerrainMirror::default(),
            )
            .unwrap();
            assert_eq!(mirror.dom.get_by_ref(child).unwrap().parent(), part);
        }
    }

    #[test]
    fn journal_reset_removes_deleted_properties_and_subtrees() {
        let mut d = scene();
        let root = d.dom.root_ref();
        let a = d
            .dom
            .insert(root, InstanceBuilder::new("Part").with_property("Transparency", 0.4f32));
        let b = d.dom.insert(a, InstanceBuilder::new("Folder"));
        let mut publisher = Publisher::default();
        let mut mirror = copy(&mut d, &mut publisher);
        d.dom
            .get_by_ref_mut(a)
            .unwrap()
            .properties
            .remove(&ustr("Transparency"));
        d.dom.destroy(b);
        d.mark_all();
        let delta = apply(&mut mirror, publisher.changes(&mut d), &mut TerrainMirror::default()).unwrap();
        assert_eq!(delta.cleared, vec![(a, "Transparency".into())]);
        assert!(mirror
            .dom
            .get_by_ref(a)
            .unwrap()
            .properties
            .get(&ustr("Transparency"))
            .is_none());
        assert!(!mirror.exists(b));
    }

    #[test]
    fn streamed_terrain_sends_only_changed_chunks_and_recovers_on_refresh() {
        let mut d = scene();
        let ws = d.dom.insert(d.dom.root_ref(), InstanceBuilder::new("Workspace"));
        let id = d.dom.insert(ws, InstanceBuilder::new("Terrain"));
        let rock = rustudio_core::terrain::material_index("Rock").unwrap();
        let shared = terrain_store::Shared::new();
        assert!(shared.write((-128..128).map(|x| ([x * 32, 0, 0], (rock, 255, 0)))));
        let publish = |d: &mut Document, grid: &terrain_store::Shared| {
            d.set_prop_live(id, ustr("SmoothGrid"), Variant::BinaryString(grid.stand_in().into()));
        };
        let same = |mirror: &Document, grid: &terrain_store::Shared| {
            let guest = Voxels::from_dom(&mirror.dom).unwrap().unwrap();
            assert_eq!(guest.encode(), grid.read(Voxels::encode));
        };
        publish(&mut d, &shared);
        let mut publisher = Publisher::default();
        let mut mirror = copy(&mut d, &mut publisher);
        assert!(!terrain_store::has_stand_in(&mirror.dom));
        same(&mirror, &shared);
        let mut terrain = TerrainMirror::default();
        assert!(shared.write([([-32, 0, 0], (rock, 123, 0))]));
        assert!(shared.write([([-32, 0, 0], (rock, 142, 0))]));
        publish(&mut d, &shared);
        let changes = publisher.changes(&mut d);
        assert!(matches!(changes.as_slice(), [Change::Terrain(r, keys, _)] if *r == id && keys == &[[-1,0,0]]));
        let frame = encode(&changes).unwrap();
        // (Sizes before compression: what the delta saves, not zstd.)
        let whole = rmp_serde::to_vec(&[Change::Set(
            id,
            "SmoothGrid".into(),
            Some(Variant::BinaryString(shared.read(Voxels::encode).into())),
        )])
        .unwrap();
        let frame_plain = rmp_serde::to_vec(&changes).unwrap();
        eprintln!(
            "one edit in 256 chunks, whole {} bytes, delta {} bytes",
            whole.len(),
            frame_plain.len()
        );
        assert!(frame_plain.len() * 100 < whole.len());
        let delta = apply(&mut mirror, decode(&frame).unwrap(), &mut terrain).unwrap();
        assert!(matches!(delta.ops.as_slice(), [RepOp::Prop(r,k)] if *r == id && k == "SmoothGrid"));
        same(&mirror, &shared);
        let local = terrain.0.as_ref().unwrap().1.id();
        assert_ne!(local, shared.id());
        // Stream one chunk out and one in. The other chunks stay in place.
        assert!(shared.write([([-32, 0, 0], (0, 0, 0)), ([8192, 0, 0], (rock, 255, 0))]));
        publish(&mut d, &shared);
        let frame = encode(&publisher.changes(&mut d)).unwrap();
        apply(&mut mirror, decode(&frame).unwrap(), &mut terrain).unwrap();
        assert_eq!(terrain.0.as_ref().unwrap().1.id(), local);
        same(&mirror, &shared);
        // A removal-only patch has a valid empty grid.
        assert!(shared.write([([8192, 0, 0], (0, 0, 0))]));
        publish(&mut d, &shared);
        apply(&mut mirror, publisher.changes(&mut d), &mut terrain).unwrap();
        same(&mirror, &shared);
        d.mark_all();
        apply(&mut mirror, publisher.changes(&mut d), &mut terrain).unwrap();
        assert!(terrain.0.is_none());
        same(&mirror, &shared);
        let replacement = terrain_store::Shared::new();
        assert!(replacement.write([([128, 1, 0], (rock, 255, 0))]));
        publish(&mut d, &replacement);
        let changes = publisher.changes(&mut d);
        assert!(matches!(changes.as_slice(), [Change::Set(_, k, _)] if k == "SmoothGrid"));
        apply(&mut mirror, changes, &mut terrain).unwrap();
        same(&mirror, &replacement);
    }

    #[test]
    fn server_script_source_never_leaves_host_and_binary_values_survive() {
        let mut d = scene();
        let root = d.dom.root_ref();
        let server = d.dom.insert(
            root,
            InstanceBuilder::new("Script").with_property("Source", "host-only"),
        );
        let client = d.dom.insert(
            root,
            InstanceBuilder::new("LocalScript").with_property("Source", "print(1)"),
        );
        let bytes = Variant::BinaryString(vec![0, 128, 255].into());
        let p = d.dom.insert(
            root,
            InstanceBuilder::new("Part").with_property("MaterialData", bytes.clone()),
        );
        let mut publisher = Publisher::default();
        let mirror = copy(&mut d, &mut publisher);
        assert!(!mirror
            .dom
            .get_by_ref(server)
            .unwrap()
            .properties
            .contains_key(&ustr("Source")));
        assert_eq!(mirror.prop(client, "Source"), Some(Variant::String("print(1)".into())));
        assert_eq!(mirror.prop(p, "MaterialData"), Some(bytes));
    }

    #[test]
    fn changed_keys_are_coalesced_and_only_changed_subtrees_are_sent() {
        let mut d = scene();
        let root = d.dom.root_ref();
        let a = d.dom.insert(root, InstanceBuilder::new("Folder"));
        for _ in 0..1000 {
            d.dom.insert(root, InstanceBuilder::new("Part"));
        }
        let mut publisher = Publisher::default();
        let mut mirror = copy(&mut d, &mut publisher);
        let b = d.dom.insert(a, InstanceBuilder::new("Folder"));
        d.mark_tree(b);
        for v in [0.3f32, 0.6] {
            d.set_prop_live(a, ustr("Test"), Variant::Float32(v));
        }
        let changes = publisher.changes(&mut d);
        assert_eq!(changes.len(), 2);
        apply(&mut mirror, changes, &mut TerrainMirror::default()).unwrap();
        assert_eq!(mirror.prop(a, "Test"), Some(Variant::Float32(0.6)));
        assert!(mirror.exists(b));
        d.dom.destroy(b);
        d.mark_tree(b);
        assert!(matches!(&publisher.changes(&mut d)[..], [Change::Remove(r)] if *r == b));
    }
    #[test]
    fn only_changed_attribute_keys_reach_the_vm_even_after_a_resync() {
        use rbx_dom_weak::types::Attributes;
        let mut d = scene();
        let mut attrs = Attributes::new();
        for n in 0..512 {
            attrs.insert(format!("fixed{n}"), Variant::Float64(n as f64));
        }
        let key = ustr("Attributes");
        let r = d.dom.insert(
            d.dom.root_ref(),
            InstanceBuilder::new("Folder").with_property("Attributes", Variant::Attributes(attrs.clone())),
        );
        let mut publisher = Publisher::default();
        let mut mirror = copy(&mut d, &mut publisher);
        attrs.insert("Step".into(), Variant::Float64(42.));
        d.set_prop_live(r, key, Variant::Attributes(attrs.clone()));
        let changes = publisher.collect(
            &mut d,
            HashMap::from([(r, HashSet::from(["Step".into()]))]),
            &HashSet::new(),
            |_| None,
        );
        assert!(encode(&changes).unwrap().len() < 128);
        let delta = apply(&mut mirror, changes, &mut TerrainMirror::default()).unwrap();
        assert!(matches!(delta.ops.as_slice(), [RepOp::Attr(id, name)] if *id==r && name=="Step"));
        attrs.remove("Step");
        attrs.insert("fixed2".into(), Variant::Float64(7.));
        d.set_prop_live(r, key, Variant::Attributes(attrs));
        d.mark_all();
        let delta = apply(&mut mirror, publisher.changes(&mut d), &mut TerrainMirror::default()).unwrap();
        assert_eq!(delta.ops.len(), 2);
        assert!(delta
            .ops
            .iter()
            .all(|op| matches!(op, RepOp::Attr(_, name) if name=="Step" || name=="fixed2")));
    }

    #[test]
    fn seeded_welcome_doc_clone_reachable_allows_parked_orphan_to_reenter() {
        use rbx_dom_weak::types::UniqueId;

        let mut host = scene();
        let root = host.dom.root_ref();
        let live_uid = UniqueId::now().unwrap();
        let orphan_uid = UniqueId::now().unwrap();
        let ws = host.dom.insert(
            root,
            InstanceBuilder::new("Workspace")
                .with_name("Workspace")
                .with_property("UniqueId", live_uid),
        );
        let live = host.dom.insert(ws, InstanceBuilder::new("Part").with_name("Live"));
        let parked = host.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Parked")
                .with_property("UniqueId", orphan_uid),
        );
        let parked_child = host.dom.insert(parked, InstanceBuilder::new("Decal").with_name("Face"));
        // Detach `parked` to `Ref::none()` (as streaming park / hidden does)
        // before seeding and cloning the local welcome document.
        host.dom.transfer_within(parked, Ref::none());

        host.dom.share_properties();
        let mut publisher = Publisher::default();
        publisher.seed(&mut host);
        assert_eq!(publisher.published_count(), 3);
        assert_eq!(host.dom.len(), 5);

        let welcome_dom = if publisher.published_count() == host.dom.len() {
            host.dom.clone()
        } else {
            host.dom.clone_reachable()
        };
        let mut mirror = Document::from_play_dom(welcome_dom, host.title.clone());
        assert_eq!(mirror.dom.len(), 3);
        assert!(mirror.exists(live));
        assert!(mirror.dom.get_by_ref(parked).is_none());
        assert!(mirror.dom.get_by_ref(parked_child).is_none());
        assert_eq!(mirror.dom.get_unique_id(ws), Some(live_uid));
        assert!(mirror.dom.get_unique_id(parked).is_none());

        // Later unparking re-attaches the same `Ref` under Workspace:
        // Publisher emits `Change::Create { id: parked, .. }` and `wire::apply`
        // must accept it cleanly instead of failing with "Invalid Play creation".
        host.dom.transfer_within(parked, ws);
        host.mark_tree(parked);
        let changes = publisher.changes(&mut host);
        assert!(
            changes.iter().any(|c| matches!(c, Change::Create { id, parent, .. } if *id == parked && *parent == ws)),
            "expected Create for unparked instance (changes.len() = {})",
            changes.len()
        );
        let delta = apply(&mut mirror, changes, &mut TerrainMirror::default())
            .expect("unparking a previously detached instance must apply cleanly");
        assert!(delta.ops.contains(&RepOp::Parent(parked)));
        assert_eq!(mirror.dom.get_by_ref(parked).map(|i| i.parent()), Some(ws));
        assert_eq!(mirror.dom.get_by_ref(parked_child).map(|i| i.parent()), Some(parked));
    }
}
