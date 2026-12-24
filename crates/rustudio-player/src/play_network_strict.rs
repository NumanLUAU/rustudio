//! What a dedicated server accepts from a client, which it assumes is modified.
//!
//! Character: the client still owns its character's physics (as on Roblox), so
//! normal movement works, but every value it reports is capped by the server's
//! own. WalkSpeed, JumpPower, JumpHeight and MaxSlopeAngle may go lower, never
//! higher; Health only to 0; gravity, anchoring, collision group, HipHeight and
//! client movers/velocities are the server's. A sprint script therefore has to
//! raise WalkSpeed on the server (through a RemoteEvent). Poses are checked
//! against a distance budget and a refused one snaps the client back.
use super::*;
use rustudio_engine::runtime::{remote_xfer, PeerCharGrant, PeerCharMode};
use std::time::Instant as Clock;

/// Slack on every movement check, in studs. It is paid back from the budget,
/// so it cannot be collected once per packet.
const SLACK: f32 = 6.0;
/// Seconds of movement that may arrive at once after a network stall.
const BURST_S: f32 = 1.5;
/// Fastest fall or downward launch accepted.
const MAX_FALL: f32 = 600.0;
/// How long a server-given velocity keeps widening the budget.
const BOOST_S: f64 = 3.0;
/// Reach added to distance checks for latency.
const REACH_SLACK: f32 = 8.0;
const TOUCH_SLACK: f32 = 10.0;
/// Limits on a client's writes to loose parts it owns.
pub(super) const MAX_BODY_STEP: f32 = 100.0;
pub(super) const MAX_BODY_SPEED: f32 = 2000.0;
const MAX_BODY_SPIN: f32 = 500.0;
/// How far from the root a character's part may be posed, before the part's own
/// size is added.
const LIMB_REACH: f32 = 8.0;
/// Fastest a touching part may be carrying a character.
const MAX_CARRIED: f32 = 250.0;
/// Studs a second of part teleports (`ToHost::Bodies`) one client may make.
const BODY_TRAVEL: f32 = 500.0;
/// Memory one remote call from a client may hold once decoded.
const MAX_CALL_BYTES: usize = 8 << 20;
/// Largest decoded frame from a client, and what it may send over time.
pub(super) const MAX_CLIENT_FRAME: usize = 4 << 20;
const CLIENT_BYTES_PER_S: f64 = (8 << 20) as f64;
const CLIENT_BYTES_BURST: f64 = (32 << 20) as f64;
/// Longest chat message (Roblox's limit).
pub(super) const MAX_CHAT_CHARS: usize = 200;

pub(super) struct Bucket {
    tokens: f64,
    at: f64,
    rate: f64,
    burst: f64,
}

impl Bucket {
    pub fn new(rate: f64, burst: f64) -> Self {
        Self { tokens: burst, at: 0.0, rate, burst }
    }

    pub fn take(&mut self, now: f64) -> bool {
        self.tokens = (self.tokens + (now - self.at).max(0.0) * self.rate).min(self.burst);
        self.at = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }

    /// Takes `n` tokens at once, or none.
    pub fn take_n(&mut self, now: f64, n: f64) -> bool {
        self.tokens = (self.tokens + (now - self.at).max(0.0) * self.rate).min(self.burst);
        self.at = now;
        if self.tokens < n {
            return false;
        }
        self.tokens -= n;
        true
    }
}

/// Speeds in studs per second.
#[derive(Clone, Copy)]
pub(super) struct Speeds {
    pub flat: f32,
    pub up: f32,
    pub down: f32,
}

/// The distance budget of one character between two server placements.
#[derive(Default)]
pub(super) struct MoveCheck {
    epoch: u64,
    pos: Vec3,
    at: f64,
    credit: [f32; 3],
}

impl MoveCheck {
    pub fn reset(&mut self, epoch: u64, pos: Vec3, now: f64, speeds: Speeds) {
        let start = [speeds.flat, speeds.up, speeds.down].map(|s| s * 0.5);
        *self = Self { epoch, pos, at: now, credit: start };
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn pos(&self) -> Vec3 {
        self.pos
    }

    /// Takes `next` if it is reachable from the last accepted position.
    pub fn accept(&mut self, next: Vec3, now: f64, speeds: Speeds) -> bool {
        let dt = (now - self.at).max(0.0) as f32;
        self.at = self.at.max(now);
        let limits = [speeds.flat, speeds.up, speeds.down];
        for (credit, limit) in self.credit.iter_mut().zip(limits) {
            *credit = (*credit + limit * dt).min(limit * BURST_S);
        }
        let d = next - self.pos;
        let moved = [d.x.hypot(d.z), d.y.max(0.0), (-d.y).max(0.0)];
        if !next.is_finite() || moved.iter().zip(self.credit).any(|(m, c)| *m > c + SLACK) {
            return false;
        }
        for (credit, m) in self.credit.iter_mut().zip(moved) {
            *credit = (*credit - m).max(-SLACK);
        }
        self.pos = next;
        true
    }
}

pub(super) struct Strict {
    started: Clock,
    pub remotes: Bucket,
    actions: Bucket,
    chat: Bucket,
    drags: Bucket,
    bytes: Bucket,
    travel: Bucket,
    motion: MoveCheck,
    /// Server-given speed and when it was given.
    boost: (f32, f64),
    /// Messages refused or cut back.
    pub refused: u64,
    pub corrections: u64,
}

impl Default for Strict {
    fn default() -> Self {
        Self {
            started: Clock::now(),
            remotes: Bucket::new(500.0, 1000.0),
            actions: Bucket::new(30.0, 90.0),
            chat: Bucket::new(1.0, 7.0),
            drags: Bucket::new(120.0, 240.0),
            bytes: Bucket::new(CLIENT_BYTES_PER_S, CLIENT_BYTES_BURST),
            travel: Bucket::new(BODY_TRAVEL as f64, 2.0 * MAX_BODY_STEP as f64),
            motion: MoveCheck::default(),
            boost: (0.0, 0.0),
            refused: 0,
            corrections: 0,
        }
    }
}

fn number(doc: &Document, r: Ref, name: &str, default: f32) -> f32 {
    rustudio_render::scene::f32_of(doc.prop(r, name)).filter(|v| v.is_finite()).unwrap_or(default)
}

/// Distance from `at` to the box of a part; None for anything without one.
fn distance_to_part(doc: &Document, part: Ref, at: Vec3) -> Option<f32> {
    let x = rustudio_render::scene::xform_of(doc, part)?;
    let Some(Variant::Vector3(size)) = doc.prop(part, "Size") else { return None };
    let half = Vec3::new(size.x, size.y, size.z).abs() * 0.5;
    let local = x.rot.transpose() * (at - x.pos);
    Some((local - local.clamp(-half, half)).length())
}

/// Distance to a part, or to the nearest part of a model or attachment parent.
fn distance_to(doc: &Document, r: Ref, at: Vec3) -> Option<f32> {
    let one = |r: Ref| {
        doc.class_of(r)
            .is_some_and(|c| doc::is_a(&c, "BasePart"))
            .then(|| distance_to_part(doc, r, at))
            .flatten()
    };
    if let Some(d) = one(r) {
        return Some(d);
    }
    if doc.class_of(r).is_some_and(|c| c == "Attachment") {
        return distance_to(doc, doc.dom.get_by_ref(r)?.parent(), at);
    }
    doc.dom.descendants_of(r).filter_map(|i| one(i.referent())).min_by(f32::total_cmp)
}

fn character_pos(s: &PlaySession, doc: &Document) -> Option<Vec3> {
    let c = s.character.as_ref().filter(|c| !c.dead)?;
    rustudio_render::scene::xform_of(doc, c.rig.root).map(|x| x.pos)
}

/// The character's model and its player's Backpack.
fn owns_tool(s: &PlaySession, doc: &Document, tool: Ref, held_only: bool) -> bool {
    let Some(parent) = doc.dom.get_by_ref(tool).map(|i| i.parent()) else { return false };
    let held = s.character.as_ref().is_some_and(|c| c.model == parent);
    held || (!held_only && doc.find_child(s.player, "Backpack") == Some(parent))
}

impl Strict {
    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// Counts a decoded frame. False: the client is sending far too much.
    pub fn spend_bytes(&mut self, n: usize) -> bool {
        let now = self.now();
        self.bytes.take_n(now, n as f64)
    }

    /// A velocity the server's own simulation or scripts gave the character.
    pub fn boost(&mut self, velocity: Vec3) {
        let now = self.now();
        let speed = velocity.length();
        if speed.is_finite() && speed > self.boost_now(now) {
            self.boost = (speed, now);
        }
    }

    fn boost_now(&self, now: f64) -> f32 {
        let left = 1.0 - (now - self.boost.1) / BOOST_S;
        self.boost.0 * left.clamp(0.0, 1.0) as f32
    }

    fn speeds(&mut self, s: &mut PlaySession, doc: &Document) -> Speeds {
        let Some((humanoid, model)) = s.character.as_ref().map(|c| (c.humanoid, c.model)) else {
            return Speeds { flat: 0.0, up: 0.0, down: MAX_FALL };
        };
        let walk = number(doc, humanoid, "WalkSpeed", mech::WALK_SPEED).abs();
        let jump = if matches!(doc.prop(humanoid, "UseJumpPower"), Some(Variant::Bool(true))) {
            number(doc, humanoid, "JumpPower", mech::JUMP_POWER)
        } else {
            (2.0 * s.physics.gravity * number(doc, humanoid, "JumpHeight", mech::JUMP_HEIGHT)).max(0.0).sqrt()
        };
        // Conveyors, moving platforms and anything else touching the character.
        let mut carried = 0.0f32;
        let server = s.server.as_ref().and_then(|c| c.world.as_ref());
        for (_, other) in s.physics.humanoid_touching_at_positions(model, &[]) {
            // A part this client simulates moves as fast as the client says.
            if s.physics.remote_held(other, s.player)
                || server.is_some_and(|w| w.network_owners.owner(other) == s.player)
            {
                continue;
            }
            let motion = s.physics.part_motion(other).map_or(0.0, |(v, _)| v.length());
            let belt = match doc.prop(other, "AssemblyLinearVelocity").or_else(|| doc.prop(other, "Velocity")) {
                Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z).length(),
                _ => 0.0,
            };
            carried = carried.max(motion).max(belt);
        }
        if carried.is_finite() {
            self.boost(Vec3::X * carried.min(MAX_CARRIED));
        }
        let boost = self.boost_now(self.now());
        Speeds {
            flat: walk * 1.25 + 12.0 + boost,
            up: (jump.abs() * 1.2).max(walk) + 20.0 + boost,
            down: MAX_FALL + boost,
        }
    }

    /// Cuts a `CharacterControl` down to what the server allows.
    fn control(&mut self, s: &PlaySession, doc: &Document, ctrl: &mut wire::CharacterControl) {
        let streaming = replicate::streaming_enabled(doc);
        let state = &mut ctrl.state;
        state.workspace_gravity = None;
        state.root_anchored = None;
        state.collision_group = None;
        state.in_workspace = true;
        state.movers.clear();
        state.gameplay_paused &= streaming;
        if let Some((_, throttle, steer)) = &mut state.vehicle_input {
            *throttle = throttle.clamp(-1.0, 1.0);
            *steer = steer.clamp(-1.0, 1.0);
        }
        let server = s.character.as_ref().map(|c| c.humanoid);
        if let (Some(h), Some(humanoid)) = (&mut state.humanoid, server) {
            let cap = |sent: Option<f32>, name: &str, default: f32| {
                let top = number(doc, humanoid, name, default).abs();
                sent.filter(|v| v.is_finite()).map(|v| v.clamp(-top, top))
            };
            h.walk_speed = cap(h.walk_speed, "WalkSpeed", mech::WALK_SPEED);
            h.jump_power = cap(h.jump_power, "JumpPower", mech::JUMP_POWER);
            h.jump_height = cap(h.jump_height, "JumpHeight", mech::JUMP_HEIGHT);
            h.max_slope_angle = cap(h.max_slope_angle, "MaxSlopeAngle", 89.0);
            h.use_jump_power = None;
            h.hip_height = None;
            h.health = h.health.filter(|v| *v <= 0.0).map(|_| 0.0);
            h.states_off.retain(|n| n.len() <= 32);
            h.states_off.truncate(32);
        } else {
            state.humanoid = None;
        }
        let imp = &mut ctrl.impulse;
        imp.root_pose = None;
        imp.linear_velocity = None;
        imp.linear_velocity_base = None;
        imp.angular_velocity = None;
        imp.forced_state = imp.forced_state.take().filter(|n| n.len() <= 32);
        // Seat:Sit from a client only reaches a seat next to it.
        let at = character_pos(s, doc);
        imp.sit_on = imp.sit_on.filter(|seat| {
            let near = s.map.c2s.get(seat).zip(at).and_then(|(&r, at)| distance_to_part(doc, r, at));
            near.is_some_and(|d| d <= REACH_SLACK)
        });
    }

    /// Whether the client may be where `pose` says. A refusal puts it back
    /// where the server last had it, under a new epoch.
    fn pose(
        &mut self,
        s: &mut PlaySession,
        doc: &Document,
        pose: &mut wire::CharacterPose,
    ) -> bool {
        let now = self.now();
        let speeds = self.speeds(s, doc);
        let Some((model, root, state, seat)) =
            s.character.as_ref().map(|c| (c.model, c.rig.root, c.state, c.seat))
        else {
            return false;
        };
        let seat_at = seat.and_then(|r| rustudio_render::scene::xform_of(doc, r)).map(|x| x.pos);
        let Some(owner) = s
            .client
            .as_mut()
            .and_then(|c| c.world.as_mut())
            .and_then(|w| w.play_peer.as_deref_mut())
            .map(|p| &mut p.char_owner)
        else {
            return false;
        };
        if owner.mode != PeerCharMode::ClientOwned || owner.character != Some(model) || pose.epoch != owner.epoch {
            return false;
        }
        let Some(placed) = owner.last_applied_root else { return false };
        // Every server teleport, respawn or anchor starts a new epoch.
        if self.motion.epoch() != owner.epoch {
            self.motion.reset(owner.epoch, placed.pos, now, speeds);
        }
        let from = self.motion.pos();
        let next = pose.root_pose.pos;
        let ok = match seat_at {
            // The seat's weld places a seated character.
            Some(seat) => {
                let near = (next - seat).length() <= 20.0;
                if near {
                    self.motion.reset(owner.epoch, next, now, speeds);
                }
                near
            }
            None => self.motion.accept(next, now, speeds),
        };
        if !ok {
            self.corrections += 1;
            owner.epoch = owner.epoch.wrapping_add(1).max(1);
            owner.latest_pose = None;
            owner.pending_sub_positions.clear();
            owner.pending_grant = Some(PeerCharGrant {
                model,
                root,
                epoch: owner.epoch,
                mode: PeerCharMode::ClientOwned,
                pose: placed,
                lin_vel: Vec3::ZERO,
                ang_vel: Vec3::ZERO,
                state,
                snap_pose: true,
            });
            self.motion.reset(owner.epoch, placed.pos, now, speeds);
            return false;
        }
        // Swept touch points must lie along the accepted move.
        let reach = (next - from).length() + REACH_SLACK;
        pose.sub_positions.retain(|p| (Vec3::from_array(*p) - next).length() <= reach);
        // Limbs and held tools stay within the rig's reach of the root.
        let scale = match doc.prop(root, "Size") {
            Some(Variant::Vector3(v)) => (v.y / 2.0).max(1.0),
            _ => 1.0,
        };
        for (id, x) in &mut pose.limb_poses {
            let size = match s.map.c2s.get(id).and_then(|&r| doc.prop(r, "Size")) {
                Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z).length(),
                _ => 0.0,
            };
            x.pos = next + (x.pos - next).clamp_length_max(LIMB_REACH * scale + size);
        }
        true
    }

    /// Whether a reported touch is between parts that are near each other.
    fn touch(&self, doc: &Document, char_part: Ref, other: Ref) -> bool {
        if doc.class_of(other).is_some_and(|c| c == "Terrain") {
            return true;
        }
        let Some(at) = rustudio_render::scene::xform_of(doc, char_part) else { return false };
        distance_to_part(doc, other, at.pos).is_some_and(|d| d <= TOUCH_SLACK)
    }

    /// What is left of a packet after the server's checks.
    pub fn screen(&mut self, s: &mut PlaySession, doc: &Document, packet: ToHost) -> Option<ToHost> {
        Some(match packet {
            // A client's description of its own world must not move the server's.
            ToHost::ClientLinkSync(_) => return None,
            ToHost::CharacterControl(mut ctrl) => {
                self.control(s, doc, &mut ctrl);
                ToHost::CharacterControl(ctrl)
            }
            ToHost::CharacterPose(mut pose) => {
                // The state fires the server's Died, so a claimed Dead kills the
                // character. Otherwise a client could fire Died and stay alive.
                pose.died |= pose.state == State::Dead || pose.state_changes.iter().any(|&(_, to)| to == State::Dead);
                // Malformed poses go on to the decoder's rejection.
                let finite = pose.root_pose.pos.is_finite();
                if finite && !self.pose(s, doc, &mut pose) {
                    return None;
                }
                ToHost::CharacterPose(pose)
            }
            ToHost::ClientTouch(mut edges) => {
                edges.truncate(128);
                edges.retain(|e| {
                    let pair = (s.map.c2s.get(&e.char_part), s.map.c2s.get(&e.other_part));
                    !e.began || matches!(pair, (Some(&a), Some(&b)) if self.touch(doc, a, b))
                });
                ToHost::ClientTouch(edges)
            }
            ToHost::TouchInterest(mut ids) => {
                ids.truncate(512);
                ToHost::TouchInterest(ids)
            }
            ToHost::Tracks(animator, tracks) => {
                if !self.tracks(s, doc, animator, &tracks) {
                    return None;
                }
                ToHost::Tracks(animator, tracks)
            }
            ToHost::Bodies(mut commands) => {
                commands.truncate(128);
                let before = commands.len();
                let now = self.now();
                commands.retain(|(id, motion)| match motion {
                    wire::Motion::Pose(x) => s
                        .map
                        .c2s
                        .get(id)
                        .and_then(|&part| rustudio_render::scene::xform_of(doc, part))
                        .is_some_and(|at| {
                            let step = (x.pos - at.pos).length();
                            !x.pos.is_finite()
                                || step <= MAX_BODY_STEP && self.travel.take_n(now, step as f64)
                        }),
                    wire::Motion::Linear(v) => !v.is_finite() || v.length() <= MAX_BODY_SPEED,
                    wire::Motion::Angular(v, _) => !v.is_finite() || v.length() <= MAX_BODY_SPIN,
                });
                self.refused += (before - commands.len()) as u64;
                ToHost::Bodies(commands)
            }
            ToHost::Calls(mut calls) => {
                let before = calls.len();
                calls.retain_mut(|c| {
                    if c.args.iter().map(remote_xfer::memory_bytes).sum::<usize>() > MAX_CALL_BYTES {
                        return false;
                    }
                    c.args.iter_mut().for_each(remote_xfer::scrub_untrusted);
                    self.call(s, doc, c)
                });
                self.refused += (before - calls.len()) as u64;
                ToHost::Calls(calls)
            }
            ToHost::Action(mut actions) => {
                coalesce_drags(&mut actions);
                actions.truncate(64);
                let before = actions.len();
                actions.retain(|a| self.action(s, doc, a));
                self.refused += (before - actions.len()) as u64;
                ToHost::Action(actions)
            }
            other => other,
        })
    }

    fn tracks(&self, s: &PlaySession, doc: &Document, animator: Ref, tracks: &[ClientTrackSnap]) -> bool {
        let own = s.map.c2s.get(&animator).is_some_and(|&a| {
            s.character.as_ref().is_some_and(|c| doc.is_ancestor(c.model, a))
        });
        own && tracks.iter().all(|t| {
            let id = t.id.to_ascii_lowercase();
            !id.contains("..")
                && (id.starts_with("rbxassetid://")
                    || id.starts_with("rbxasset://")
                    || id.starts_with("http://www.roblox.com/asset")
                    || id.starts_with("https://www.roblox.com/asset")
                    || id.starts_with("active://")
                    || id.bytes().all(|b| b.is_ascii_digit()))
        })
    }

    /// Whether this call may reach the server's scripts at all.
    fn call(&mut self, s: &PlaySession, doc: &Document, call: &Call) -> bool {
        // Answers are already limited to the server's own invokes.
        if matches!(call.kind, CallKind::Reply(..)) {
            return true;
        }
        if !self.remotes.take(self.now()) {
            return false;
        }
        match call.kind {
            // Purchase, social and teleport results are the client's word
            // that something happened; a server cannot take it.
            CallKind::Event => !rustudio_engine::runtime::domains::web_social::is_engine_msg(&call.args),
            CallKind::Grip => {
                let model = s.character.as_ref().map(|c| c.model);
                let tool = s.map.c2s.get(&call.inst);
                let holder = match call.args.first() {
                    Some(rustudio_engine::runtime::Xfer::Inst(r)) => s.map.c2s.get(r).copied(),
                    _ => None,
                };
                model.is_some() && holder == model && tool.is_some_and(|&t| owns_tool(s, doc, t, true))
            }
            _ => true,
        }
    }

    fn action(&mut self, s: &PlaySession, doc: &Document, action: &wire::GuestAction) -> bool {
        use wire::GuestAction;
        let now = self.now();
        match action {
            // Ends and leaves must always get through. A drag is the sender's own.
            GuestAction::DragEnd => true,
            GuestAction::DragContinue { .. } => self.drags.take(now),
            GuestAction::Chat(text) => text.chars().count() <= MAX_CHAT_CHARS && self.chat.take(now),
            _ if !self.actions.take(now) => false,
            GuestAction::ClickDetector { det, event } => {
                if event == "MouseHoverLeave" {
                    return true;
                }
                let Some(&det) = s.map.c2s.get(det) else { return false };
                let Some(parent) = doc.dom.get_by_ref(det).map(|i| i.parent()) else { return false };
                let reach = number(doc, det, "MaxActivationDistance", 32.0);
                doc.workspace().is_some_and(|w| doc.is_ancestor(w, det))
                    && character_pos(s, doc)
                        .and_then(|at| distance_to(doc, parent, at))
                        .is_some_and(|d| d <= reach + REACH_SLACK)
            }
            // (the drag itself checks reach, which needs a character)
            GuestAction::DragStart { .. } => character_pos(s, doc).is_some(),
            GuestAction::EquipTool { tool: Some(tool), .. } => {
                s.map.c2s.get(tool).is_some_and(|&t| owns_tool(s, doc, t, false))
            }
            GuestAction::ToolActivate { tool, .. } => {
                s.map.c2s.get(tool).is_some_and(|&t| owns_tool(s, doc, t, true))
            }
            _ => true,
        }
    }
}

/// Of a run of cursor moves only the last matters.
fn coalesce_drags(actions: &mut Vec<wire::GuestAction>) {
    use wire::GuestAction::DragContinue;
    actions.dedup_by(|next, kept| {
        let run = matches!((&*next, &*kept), (DragContinue { .. }, DragContinue { .. }));
        if run {
            std::mem::swap(next, kept);
        }
        run
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_values_lose_unknown_enum_items() {
        use rustudio_engine::ltypes::LEnumItem;
        use rustudio_engine::runtime::Xfer;
        let item = |enum_type: &str, value| {
            Xfer::EnumItem(Box::new(LEnumItem { enum_type: enum_type.into(), name: "forged".into(), value }))
        };
        let mut sent = Xfer::Array(vec![item("Material", 256), item("NoSuchEnum_1234", 1)].into_boxed_slice());
        remote_xfer::scrub_untrusted(&mut sent);
        let Xfer::Array(items) = sent else { unreachable!() };
        assert!(matches!(&items[0], Xfer::EnumItem(e) if e.name == "Plastic"));
        assert!(matches!(items[1], Xfer::Nil));
    }

    #[test]
    fn drag_moves_coalesce_and_keep_their_order() {
        use wire::GuestAction::{DragContinue, DragEnd};
        let drag = |x: f32| DragContinue { origin: [x, 0.0, 0.0], dir: [0.0; 3], view: Xform { pos: Vec3::ZERO, rot: glam::Mat3::IDENTITY }, mode: false };
        let mut actions = vec![drag(1.0), drag(2.0), drag(3.0), DragEnd, drag(4.0)];
        coalesce_drags(&mut actions);
        assert!(matches!(actions[..], [DragContinue { origin: [x, ..], .. }, DragEnd, DragContinue { .. }] if x == 3.0));
    }

    const WALK: Speeds = Speeds { flat: 32.0, up: 80.0, down: MAX_FALL };

    #[test]
    fn walking_and_late_bursts_pass_and_speed_hacks_do_not() {
        let mut m = MoveCheck::default();
        m.reset(1, Vec3::ZERO, 0.0, WALK);
        let mut x = 0.0;
        for i in 1..600 {
            x += 16.0 / 60.0;
            assert!(m.accept(Vec3::X * x, i as f64 / 60.0, WALK), "walking, step {i}");
        }
        // A one second stall, then all of it at once.
        x += 16.0;
        assert!(m.accept(Vec3::X * x, 11.0, WALK));
        // Four times the walk speed runs out of budget within seconds.
        let refused = (1..600).any(|i| !m.accept(Vec3::X * (x + i as f32 * 64.0 / 60.0), 11.0 + i as f64 / 60.0, WALK));
        assert!(refused);
    }

    #[test]
    fn a_teleport_is_refused_and_slack_cannot_be_farmed() {
        let mut m = MoveCheck::default();
        m.reset(1, Vec3::ZERO, 0.0, WALK);
        assert!(!m.accept(Vec3::X * 200.0, 0.1, WALK));
        assert_eq!(m.pos(), Vec3::ZERO);
        let mut x = 0.0;
        let passed = (0..1000).take_while(|_| {
            x += 5.0;
            m.accept(Vec3::X * x, 0.1, WALK)
        });
        assert!(passed.count() < 10, "no time passes, so only the start budget is spent");
        // Falling fast is not a cheat.
        m.reset(2, Vec3::ZERO, 1.0, WALK);
        assert!(m.accept(Vec3::Y * -150.0, 1.5, WALK));
    }

    #[test]
    fn buckets_refill_with_time_only() {
        let mut b = Bucket::new(1.0, 3.0);
        assert!((0..3).all(|_| b.take(0.0)));
        assert!(!b.take(0.0));
        assert!(b.take(1.0));
        assert!(!b.take(1.0));
    }
}
