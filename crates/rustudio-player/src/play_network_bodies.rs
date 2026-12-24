//! Classic Play delegates complete loose assemblies and articulated mechanisms
//! to the owning guest. The host retains colliders and resolves ownership. Only
//! the guest integrates a grant, including forces and actuators driven locally.

use super::*;
use rustudio_engine::runtime::domains::world::part::{with_graph, Graph};
use rustudio_physics::physics::client::MeshProof;
use rustudio_physics::solver::{self, SolverKind};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
struct Sample {
    pose: Xform,
    linear: Vec3,
    angular: Vec3,
}

impl Sample {
    fn read(physics: &Physics, part: Ref) -> Option<Self> {
        // A displayed frame reaching the end of an interpolation span must
        // never look like a server correction and revoke the new owner's
        // first sample. Compare the same solver state on both peers.
        let (pose, linear, angular) = physics.remote_root_state(part)?;
        Some(Self {
            pose,
            linear,
            angular,
        })
    }

    fn matches(self, other: Self) -> bool {
        self.pose.pos.abs_diff_eq(other.pose.pos, 0.0002)
            && self.pose.rot.abs_diff_eq(other.pose.rot, 0.0002)
            && self.linear == other.linear
            && self.angular == other.angular
    }

    fn valid(self) -> bool {
        let rot = self.pose.rot;
        self.linear.is_finite()
            && self.angular.is_finite()
            && self.pose.pos.is_finite()
            && rot.is_finite()
            && (rot.determinant() - 1.).abs() < 0.01
            && (rot.transpose() * rot).abs_diff_eq(Mat3::IDENTITY, 0.01)
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum JointKind {
    Hinge {
        actuator: u32,
        limits: bool,
        lower: f32,
        upper: f32,
        restitution: f32,
        ang_vel: f32,
        ang_speed: f32,
        ang_resp: f32,
        target: f32,
        motor_max_torque: f32,
        motor_max_acc: f32,
        servo_max_torque: f32,
    },
    BallSocket {
        limits: bool,
        twist_limits: bool,
        upper: f32,
        twist_lower: f32,
        twist_upper: f32,
        restitution: f32,
        max_friction: f32,
    },
    Prismatic {
        actuator: u32,
        limits: bool,
        lower: f32,
        upper: f32,
        restitution: f32,
        velocity: f32,
        speed: f32,
        lin_resp: f32,
        target: f32,
        motor_max_force: f32,
        motor_max_acc: f32,
        servo_max_force: f32,
    },
    Cylindrical {
        actuator: u32,
        limits: bool,
        lower: f32,
        upper: f32,
        restitution: f32,
        velocity: f32,
        speed: f32,
        lin_resp: f32,
        target: f32,
        motor_max_force: f32,
        motor_max_acc: f32,
        servo_max_force: f32,
        ang_actuator: u32,
        ang_limits: bool,
        ang_lower: f32,
        ang_upper: f32,
        ang_restitution: f32,
        ang_vel: f32,
        ang_speed: f32,
        ang_resp: f32,
        ang_target: f32,
        ang_motor_max_torque: f32,
        ang_motor_max_acc: f32,
        ang_servo_max_torque: f32,
        inclination: f32,
    },
    Rope {
        length: f32,
        restitution: f32,
        winch: bool,
        winch_force: f32,
        winch_resp: f32,
        winch_speed: f32,
        winch_target: f32,
    },
    Rod {
        length: f32,
        limits: bool,
        limit0: f32,
        limit1: f32,
    },
    Spring {
        stiffness: f32,
        damping: f32,
        free_length: f32,
        max_force: f32,
        limits: bool,
        min_length: f32,
        max_length: f32,
    },
}

/// Verified mechanical constraint belonging to a delegated mechanism.
/// Host compares full settings (so server edits bump the epoch and reject stale
/// samples); guest validates topology and class so local actuator writes work.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct JointSpec {
    joint: Ref,
    att0: Ref,
    part0: Ref,
    frame0: Xform,
    att1: Ref,
    part1: Ref,
    frame1: Xform,
    kind: JointKind,
}

impl JointSpec {
    fn read(d: &Document, joint: Ref) -> Option<Self> {
        let ws = d.workspace()?;
        if !d.is_ancestor(ws, joint) || !rustudio_core::body::joint_enabled(d, joint) {
            return None;
        }
        let endpoint = |name| match d.prop(joint, name)? {
            Variant::Ref(r) if d.class_of(r)? == "Attachment" => {
                let part = d.dom.get_by_ref(r)?.parent();
                if !d.is_ancestor(ws, part)
                    || !rustudio_core::doc::is_a(d.class_of(part)?.as_str(), "BasePart")
                {
                    return None;
                }
                Some((r, part, doc::xform_of(d, r)?))
            }
            _ => None,
        };
        let (att0, part0, frame0) = endpoint("Attachment0")?;
        let (att1, part1, frame1) = endpoint("Attachment1")?;
        if part0 == part1 {
            return None;
        }
        let num = |name: &str, default: f32| -> Option<f32> {
            let v = doc::f32_of(d.prop(joint, name)).unwrap_or(default);
            (!v.is_nan()).then_some(v)
        };
        let on = |name: &str| matches!(d.prop(joint, name), Some(Variant::Bool(true)));
        let en = |name: &str| doc::enum_u32(d.prop(joint, name)).unwrap_or(0);
        let studio = solver::kind() == SolverKind::Studio;
        let inf = f32::INFINITY;
        let kind = match d.class_of(joint)?.as_str() {
            "RopeConstraint" => {
                let winch = on("WinchEnabled");
                if winch && !studio {
                    return None;
                }
                JointKind::Rope {
                    length: num("Length", 5.0)?,
                    restitution: num("Restitution", 0.0)?,
                    winch,
                    winch_force: num("WinchForce", 1000.0)?,
                    winch_resp: num("WinchResponsiveness", 45.0)?,
                    winch_speed: num("WinchSpeed", 2.0)?,
                    winch_target: num("WinchTarget", 5.0)?,
                }
            }
            "HingeConstraint" if studio => JointKind::Hinge {
                actuator: en("ActuatorType"),
                limits: on("LimitsEnabled"),
                lower: num("LowerAngle", -45.0)?,
                upper: num("UpperAngle", 45.0)?,
                restitution: num("Restitution", 0.0)?,
                ang_vel: num("AngularVelocity", 0.0)?,
                ang_speed: num("AngularSpeed", 0.0)?,
                ang_resp: num("AngularResponsiveness", 45.0)?,
                target: num("TargetAngle", 0.0)?,
                motor_max_torque: num("MotorMaxTorque", 0.0)?,
                motor_max_acc: num("MotorMaxAcceleration", inf)?,
                servo_max_torque: num("ServoMaxTorque", 0.0)?,
            },
            "BallSocketConstraint" if studio => JointKind::BallSocket {
                limits: on("LimitsEnabled"),
                twist_limits: on("TwistLimitsEnabled"),
                upper: num("UpperAngle", 45.0)?,
                twist_lower: num("TwistLowerAngle", -45.0)?,
                twist_upper: num("TwistUpperAngle", 45.0)?,
                restitution: num("Restitution", 0.0)?,
                max_friction: num("MaxFrictionTorque", 0.0)?,
            },
            "PrismaticConstraint" if studio => JointKind::Prismatic {
                actuator: en("ActuatorType"),
                limits: on("LimitsEnabled"),
                lower: num("LowerLimit", 0.0)?,
                upper: num("UpperLimit", 5.0)?,
                restitution: num("Restitution", 0.0)?,
                velocity: num("Velocity", 0.0)?,
                speed: num("Speed", 0.0)?,
                lin_resp: num("LinearResponsiveness", 45.0)?,
                target: num("TargetPosition", 0.0)?,
                motor_max_force: num("MotorMaxForce", 0.0)?,
                motor_max_acc: num("MotorMaxAcceleration", inf)?,
                servo_max_force: num("ServoMaxForce", 0.0)?,
            },
            "CylindricalConstraint" if studio => JointKind::Cylindrical {
                actuator: en("ActuatorType"),
                limits: on("LimitsEnabled"),
                lower: num("LowerLimit", 0.0)?,
                upper: num("UpperLimit", 5.0)?,
                restitution: num("Restitution", 0.0)?,
                velocity: num("Velocity", 0.0)?,
                speed: num("Speed", 0.0)?,
                lin_resp: num("LinearResponsiveness", 45.0)?,
                target: num("TargetPosition", 0.0)?,
                motor_max_force: num("MotorMaxForce", 0.0)?,
                motor_max_acc: num("MotorMaxAcceleration", inf)?,
                servo_max_force: num("ServoMaxForce", 0.0)?,
                ang_actuator: en("AngularActuatorType"),
                ang_limits: on("AngularLimitsEnabled"),
                ang_lower: num("LowerAngle", -45.0)?,
                ang_upper: num("UpperAngle", 45.0)?,
                ang_restitution: num("AngularRestitution", 0.0)?,
                ang_vel: num("AngularVelocity", 0.0)?,
                ang_speed: num("AngularSpeed", 0.0)?,
                ang_resp: num("AngularResponsiveness", 45.0)?,
                ang_target: num("TargetAngle", 0.0)?,
                ang_motor_max_torque: num("MotorMaxTorque", 0.0)?,
                ang_motor_max_acc: num("MotorMaxAngularAcceleration", inf)?,
                ang_servo_max_torque: num("ServoMaxTorque", 0.0)?,
                inclination: num("InclinationAngle", 0.0)?,
            },
            "RodConstraint" if studio => JointKind::Rod {
                length: num("Length", 5.0)?,
                limits: on("LimitsEnabled"),
                limit0: num("LimitAngle0", 90.0)?,
                limit1: num("LimitAngle1", 90.0)?,
            },
            "SpringConstraint" if studio => JointKind::Spring {
                stiffness: num("Stiffness", 0.0)?,
                damping: num("Damping", 0.0)?,
                free_length: num("FreeLength", 1.0)?,
                max_force: num("MaxForce", inf)?,
                limits: on("LimitsEnabled"),
                min_length: num("MinLength", 0.0)?,
                max_length: num("MaxLength", 5.0)?,
            },
            _ => return None,
        };
        Some(Self {
            joint,
            att0,
            part0,
            frame0,
            att1,
            part1,
            frame1,
            kind,
        })
    }

    fn remap(&self, to_local: impl Fn(&Ref) -> Ref) -> Self {
        Self {
            joint: to_local(&self.joint),
            att0: to_local(&self.att0),
            part0: to_local(&self.part0),
            att1: to_local(&self.att1),
            part1: to_local(&self.part1),
            ..self.clone()
        }
    }

    fn matches_guest(&self, d: &Document) -> bool {
        let Some(local) = Self::read(d, self.joint) else {
            return false;
        };
        local.att0 == self.att0
            && local.part0 == self.part0
            && local.att1 == self.att1
            && local.part1 == self.part1
            && std::mem::discriminant(&local.kind) == std::mem::discriminant(&self.kind)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct BodyGrant {
    id: Ref,
    members: Vec<Ref>,
    linear: Vec3,
    angular: Vec3,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Grant {
    id: Ref,
    members: Vec<Ref>,
    motion: Option<(u64, Vec3, Vec3)>,
    #[serde(default)]
    extra_bodies: Vec<BodyGrant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    joints: Vec<JointSpec>,
}

#[derive(Clone, Serialize, Deserialize)]
struct BodySample {
    id: Ref,
    sample: Sample,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct State {
    id: Ref,
    epoch: u64,
    sample: Option<Sample>,
    #[serde(default)]
    extra_samples: Vec<BodySample>,
    // A readiness notice carries no pose and cannot resume an old grant.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ready: bool,
}

struct HeldBody {
    part: Ref,
    id: Ref,
    members: Vec<(Ref, Ref)>,
    meshes: Vec<(Ref, MeshProof)>,
    last: Sample,
    accepted: std::time::Instant,
    /// Studs the body may still travel. It refills with time, so many samples
    /// in one packet cannot each take a full step.
    credit: f32,
}

impl HeldBody {
    /// The travel left after moving to `next`, or None when a client cannot
    /// have moved the body that far.
    fn reachable(&self, next: &Sample) -> Option<f32> {
        use super::strict::{MAX_BODY_SPEED, MAX_BODY_STEP};
        let time = self.accepted.elapsed().as_secs_f32().min(1.0);
        let speed = self.last.linear.length().clamp(500.0, MAX_BODY_SPEED);
        let credit = (self.credit + speed * time).min(MAX_BODY_STEP + speed);
        let step = (next.pose.pos - self.last.pose.pos).length();
        (next.linear.length() <= MAX_BODY_SPEED && step <= credit).then_some(credit - step)
    }

    fn all_parts(&self) -> impl Iterator<Item = (Ref, Ref)> + '_ {
        std::iter::once((self.part, self.id)).chain(self.members.iter().copied())
    }
}

struct Held {
    primary: HeldBody,
    extra_bodies: Vec<HeldBody>,
    joints: Vec<JointSpec>,
    epoch: u64,
    // Keep the rejected generation for one readiness notice. The host
    // integrates and publishes its pose normally while the guest waits.
    declined: bool,
    seen: bool,
}

impl Held {
    fn all_bodies(&self) -> impl Iterator<Item = &HeldBody> + '_ {
        std::iter::once(&self.primary).chain(self.extra_bodies.iter())
    }

    fn extra_server_parts(&self) -> impl Iterator<Item = Ref> + '_ {
        self.primary
            .members
            .iter()
            .map(|(r, _)| *r)
            .chain(self.extra_bodies.iter().flat_map(|b| b.all_parts().map(|(r, _)| r)))
    }
}

pub(super) struct Host {
    player: Ref,
    epoch: u64,
    held: HashMap<Ref, Held>,
    members: HashSet<Ref>,
    /// A dedicated server: how far a body moved is checked.
    pub(super) strict: bool,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            player: Ref::none(),
            epoch: 0,
            held: HashMap::new(),
            members: HashSet::new(),
            strict: false,
        }
    }
}

impl Host {
    pub(super) fn holds(&self, part: Ref) -> bool {
        self.held.get(&part).is_some_and(|h| !h.declined) || self.members.contains(&part)
    }

    pub(super) fn release(&mut self, s: &mut PlaySession) {
        self.members.clear();
        for (_, old) in self.held.drain() {
            for b in old.all_bodies() {
                s.physics.release_remote(b.part, self.player);
            }
        }
    }

    pub(super) fn publish(
        &mut self,
        s: &mut PlaySession,
        changes: &mut Vec<wire::Change>,
    ) -> Vec<Grant> {
        if s.authority.server || s.player.is_none() {
            return Vec::new();
        }
        let initial = self.player.is_none();
        self.player = s.player;
        let mut grants = Vec::new();
        let Some(owners) = s
            .server
            .as_ref()
            .and_then(|x| x.world.as_ref())
            .map(|w| &w.network_owners)
        else {
            return grants;
        };
        let Some(doc) = s.other_doc.as_ref() else {
            return grants;
        };
        let mut start = Vec::new();
        if !s.map.gameplay_paused() && !owners.is_empty() {
            'assigned: for part in owners.assigned_to(s.player) {
                let Some(&id) = s.map.s2c.get(&part) else {
                    continue;
                };
                let (joints, allowed, mech_bodies) =
                    if let Some(mech) = owners.delegated_mechanism(part) {
                        let mut joints = Vec::with_capacity(mech.joints.len());
                        let mut allowed = Vec::with_capacity(mech.joints.len() * 3);
                        for &j in &mech.joints {
                            let Some(&wire) = s.map.s2c.get(&j) else {
                                continue 'assigned;
                            };
                            let Some(spec) = JointSpec::read(doc, wire) else {
                                continue 'assigned;
                            };
                            if ![spec.att0, spec.part0, spec.att1, spec.part1]
                                .iter()
                                .all(|r| s.map.c2s.contains_key(r))
                            {
                                continue 'assigned;
                            }
                            allowed.push(spec.att0);
                            allowed.push(spec.att1);
                            allowed.push(spec.joint);
                            joints.push(spec);
                        }
                        (joints, allowed, Some(mech.bodies.as_slice()))
                    } else {
                        (Vec::new(), Vec::new(), None)
                    };
                let Some((parts, meshes)) =
                    s.physics.remote_group(part, doc, &s.map.s2c, &allowed)
                else {
                    continue;
                };
                let Some(sample) = Sample::read(&s.physics, part) else {
                    continue;
                };
                let primary_members = parts
                    .iter()
                    .filter(|&&r| r != part)
                    .map(|&r| (r, s.map.s2c[&r]))
                    .collect::<Vec<_>>();
                let mut extra_bodies = Vec::new();
                if let Some(bodies) = mech_bodies {
                    for &other in bodies {
                        if parts.contains(&other) {
                            continue;
                        }
                        let Some(&other_wire) = s.map.s2c.get(&other) else {
                            continue 'assigned;
                        };
                        let Some((other_parts, other_meshes)) =
                            s.physics.remote_group(other, doc, &s.map.s2c, &allowed)
                        else {
                            continue 'assigned;
                        };
                        let Some(other_sample) = Sample::read(&s.physics, other) else {
                            continue 'assigned;
                        };
                        let other_members = other_parts
                            .iter()
                            .filter(|&&r| r != other)
                            .map(|&r| (r, s.map.s2c[&r]))
                            .collect::<Vec<_>>();
                        extra_bodies.push(HeldBody {
                            part: other,
                            id: other_wire,
                            members: other_members,
                            meshes: other_meshes,
                            last: other_sample,
                            accepted: std::time::Instant::now(),
                            credit: super::strict::MAX_BODY_STEP,
                        });
                    }
                    // Verify every joint endpoint is either directly anchored or
                    // one of the validated dynamic bodies in this grant.
                    let in_grant = |wire: Ref| {
                        wire == id
                            || primary_members.iter().any(|(_, w)| *w == wire)
                            || extra_bodies
                                .iter()
                                .any(|b| b.id == wire || b.members.iter().any(|(_, w)| *w == wire))
                    };
                    for spec in &joints {
                        for ep in [spec.part0, spec.part1] {
                            let anchored =
                                matches!(doc.prop(ep, "Anchored"), Some(Variant::Bool(true)));
                            if !anchored && !in_grant(ep) {
                                continue 'assigned;
                            }
                        }
                    }
                }
                let primary = HeldBody {
                    part,
                    id,
                    members: primary_members,
                    meshes,
                    last: sample,
                    accepted: std::time::Instant::now(),
                    credit: super::strict::MAX_BODY_STEP,
                };
                if let Some(old) = self.held.get_mut(&part) {
                    let body_unchanged = |old_b: &HeldBody, new_b: &HeldBody, declined: bool| {
                        let motion_ok = if declined {
                            let root = s.physics.ownership_geometry(old_b.part).map(|g| g.0);
                            old_b.members.iter().all(|(r, _)| {
                                s.physics.ownership_geometry(*r).map(|g| g.0) == root
                            })
                        } else {
                            old_b.last.matches(new_b.last)
                                && s.physics.remote_held(old_b.part, s.player)
                        };
                        motion_ok
                            && old_b.part == new_b.part
                            && old_b.id == new_b.id
                            && old_b.meshes == new_b.meshes
                            && old_b.members.len() == new_b.members.len()
                            && old_b
                                .members
                                .iter()
                                .all(|(r, wire)| s.map.s2c.get(r) == Some(wire))
                    };
                    if body_unchanged(&old.primary, &primary, old.declined)
                        && old.joints == joints
                        && old.extra_bodies.len() == extra_bodies.len()
                        && old
                            .extra_bodies
                            .iter()
                            .zip(extra_bodies.iter())
                            .all(|(o, n)| body_unchanged(o, n, old.declined))
                    {
                        old.seen = true;
                        continue;
                    }
                }
                // A server teleport, impulse, joint edit or replica replacement
                // starts a fresh epoch. In-flight samples can no longer overwrite it.
                start.push((primary, extra_bodies, joints));
            }
        }
        self.held.retain(|_, old| {
            if std::mem::take(&mut old.seen) {
                return true;
            }
            for b in old.all_bodies() {
                s.physics.release_remote(b.part, self.player);
            }
            for r in old.extra_server_parts() {
                self.members.remove(&r);
            }
            for b in old.all_bodies() {
                for (_, wire) in b.all_parts() {
                    if let Some(pose) = doc::xform_of(doc, wire) {
                        changes.push(wire::Change::Moved(wire, pose.to_cframe()));
                    }
                }
            }
            grants.push(Grant {
                id: old.primary.id,
                members: old.primary.members.iter().map(|(_, wire)| *wire).collect(),
                motion: None,
                extra_bodies: old
                    .extra_bodies
                    .iter()
                    .map(|b| BodyGrant {
                        id: b.id,
                        members: b.members.iter().map(|(_, wire)| *wire).collect(),
                        linear: Vec3::ZERO,
                        angular: Vec3::ZERO,
                    })
                    .collect(),
                joints: Vec::new(),
            });
            false
        });
        // Do not feed the owner's delayed poses back through client sync.
        if !self.held.is_empty() {
            changes.retain(|c| {
                let id = match c {
                    wire::Change::Moved(id, _) => id,
                    wire::Change::Set(id, key, _) if key == "CFrame" => id,
                    _ => return true,
                };
                !s.map.c2s.get(id).is_some_and(|part| self.holds(*part))
            });
        }
        for (primary, extra_bodies, joints) in start {
            if !s.physics.hold_remote(primary.part, s.player) {
                continue;
            }
            let mut held_extra = 0usize;
            for eb in &extra_bodies {
                if s.physics.hold_remote(eb.part, s.player) {
                    held_extra += 1;
                } else {
                    break;
                }
            }
            if held_extra != extra_bodies.len() {
                s.physics.release_remote(primary.part, s.player);
                for eb in &extra_bodies[..held_extra] {
                    s.physics.release_remote(eb.part, s.player);
                }
                continue;
            }
            self.epoch += 1;
            let epoch = self.epoch;
            // A welcome snapshot contains only Create records. Subsequent
            // grants seed all members at the same simulation instant.
            if !initial {
                for b in std::iter::once(&primary).chain(extra_bodies.iter()) {
                    for (r, wire) in b.all_parts() {
                        if let Some((pose, _, _)) = s.physics.remote_root_state(r) {
                            changes.push(wire::Change::Moved(wire, pose.to_cframe()));
                        }
                    }
                }
            }
            let held = Held {
                primary,
                extra_bodies,
                joints,
                epoch,
                declined: false,
                seen: false,
            };
            self.members.extend(held.extra_server_parts());
            grants.push(Grant {
                id: held.primary.id,
                members: held.primary.members.iter().map(|(_, wire)| *wire).collect(),
                motion: Some((epoch, held.primary.last.linear, held.primary.last.angular)),
                extra_bodies: held
                    .extra_bodies
                    .iter()
                    .map(|b| BodyGrant {
                        id: b.id,
                        members: b.members.iter().map(|(_, wire)| *wire).collect(),
                        linear: b.last.linear,
                        angular: b.last.angular,
                    })
                    .collect(),
                joints: held.joints.clone(),
            });
            self.held.insert(held.primary.part, held);
        }
        grants
    }

    pub(super) fn receive(
        &mut self,
        s: &mut PlaySession,
        states: Vec<State>,
    ) -> Result<(), String> {
        if s.authority.server || self.player != s.player {
            return Ok(());
        }
        let Some(server) = s.server.as_ref().and_then(|x| x.world.as_ref()) else {
            return Ok(());
        };
        for state in states {
            let Some(&part) = s.map.c2s.get(&state.id) else {
                continue;
            };
            let Some(held) = self.held.get_mut(&part) else {
                continue;
            };
            if held.epoch != state.epoch
                || held.primary.id != state.id
                || server.network_owners.owner(part) != s.player
            {
                continue;
            }
            if held.declined {
                if state.ready && state.sample.is_none() {
                    // Publish will recheck the current replica and owner,
                    // take a fresh host sample and allocate a new epoch.
                    self.held.remove(&part);
                }
                continue;
            }
            if state.ready
                || !held
                    .all_bodies()
                    .all(|b| s.physics.remote_held(b.part, s.player))
            {
                continue;
            }
            let Some(sample) = state.sample else {
                // Local destruction, failed assembly construction or disabled
                // client physics. Return integration to the server immediately.
                held.declined = true;
                for r in held.extra_server_parts() {
                    self.members.remove(&r);
                }
                for b in held.all_bodies() {
                    s.physics.release_remote(b.part, self.player);
                }
                continue;
            };
            if state.extra_samples.len() != held.extra_bodies.len() {
                continue;
            }
            if !sample.valid() || !state.extra_samples.iter().all(|es| es.sample.valid()) {
                return Err("invalid guest body state".into());
            }
            if !state
                .extra_samples
                .iter()
                .zip(held.extra_bodies.iter())
                .all(|(es, eb)| es.id == eb.id)
            {
                continue;
            }
            // A refused sample ends the grant: the server keeps its own state
            // and the next publication starts again from it.
            let primary = held.primary.reachable(&sample);
            let extra: Vec<Option<f32>> = state
                .extra_samples
                .iter()
                .zip(&held.extra_bodies)
                .map(|(es, eb)| eb.reachable(&es.sample))
                .collect();
            if self.strict && (primary.is_none() || extra.iter().any(Option::is_none)) {
                for r in held.extra_server_parts() {
                    self.members.remove(&r);
                }
                for b in held.all_bodies() {
                    s.physics.release_remote(b.part, self.player);
                }
                self.held.remove(&part);
                continue;
            }
            s.physics
                .apply_remote_pose(part, &sample.pose.orthonormalized());
            s.physics.set_velocity(part, sample.linear);
            s.physics.set_spin(part, sample.angular, false);
            held.primary.last = sample;
            held.primary.accepted = std::time::Instant::now();
            held.primary.credit = primary.unwrap_or(0.0);
            for ((es, eb), left) in state.extra_samples.iter().zip(held.extra_bodies.iter_mut()).zip(extra) {
                eb.credit = left.unwrap_or(0.0);
                s.physics
                    .apply_remote_pose(eb.part, &es.sample.pose.orthonormalized());
                s.physics.set_velocity(eb.part, es.sample.linear);
                s.physics.set_spin(eb.part, es.sample.angular, false);
                eb.last = es.sample;
                eb.accepted = std::time::Instant::now();
            }
        }
        Ok(())
    }
}

struct ActiveBody {
    root: Ref,
    wire: Ref,
    members: Vec<Ref>,
    meshes: Vec<(Ref, MeshProof)>,
    last: Option<Sample>,
}

impl ActiveBody {
    fn parts(&self) -> impl Iterator<Item = Ref> + '_ {
        std::iter::once(self.root).chain(self.members.iter().copied())
    }

    fn buildable(&self, doc: &Document, graph: &Graph, ws: Ref) -> bool {
        if !doc.exists(self.root) || graph.grounded(doc, self.root) {
            return false;
        }
        let root = graph.root(doc, self.root);
        self.parts()
            .all(|p| doc.is_ancestor(ws, p) && graph.root(doc, p) == root)
            && graph.assembly(self.root).len() == self.members.len() + 1
            && self
                .meshes
                .iter()
                .all(|(r, m)| MeshProof::read(doc, *r).as_ref() == Some(m))
    }

    fn matches_live(&self, p: &Physics, doc: &Document) -> bool {
        doc.exists(self.root)
            && p.same_remote_group(self.root, &self.members)
            && self
                .meshes
                .iter()
                .all(|(r, m)| m.matches_guest(p, doc, *r))
    }
}

struct Active {
    primary: ActiveBody,
    extra_bodies: Vec<ActiveBody>,
    joints: Vec<JointSpec>,
    epoch: u64,
}

impl Active {
    fn all_bodies(&self) -> impl Iterator<Item = &ActiveBody> + '_ {
        std::iter::once(&self.primary).chain(self.extra_bodies.iter())
    }

    fn all_parts(&self) -> impl Iterator<Item = Ref> + '_ {
        self.all_bodies().flat_map(|b| b.parts())
    }

    fn attached(&self, doc: &Document, graph: &Graph) -> bool {
        if self.joints.is_empty() {
            return true;
        }
        let Some(mech) = graph.delegated_mechanism(doc, self.primary.root) else {
            return false;
        };
        if mech.bodies.len() != 1 + self.extra_bodies.len() || mech.joints.len() != self.joints.len()
        {
            return false;
        }
        let mut seen = Vec::with_capacity(mech.bodies.len());
        for b in self.all_bodies() {
            let root = graph.root(doc, b.root);
            if !mech.bodies.contains(&root) || seen.contains(&root) {
                return false;
            }
            seen.push(root);
        }
        self.joints
            .iter()
            .all(|spec| mech.joints.contains(&spec.joint) && spec.matches_guest(doc))
    }

    fn buildable(&self, doc: &Document, graph: &Graph) -> bool {
        let Some(ws) = doc.workspace() else {
            return false;
        };
        self.all_bodies().all(|b| b.buildable(doc, graph, ws)) && self.attached(doc, graph)
    }
}

#[derive(Default)]
pub(super) struct Guest {
    pending: Vec<Grant>,
    active: HashMap<Ref, Active>,
    waiting: HashMap<Ref, Active>,
    cursor: u64,
}

impl Guest {
    /// Whether delegated bodies are pending or active, so the guest needs its
    /// mirror's collider world.
    pub(super) fn needs_world(&self) -> bool {
        !self.pending.is_empty() || !self.active.is_empty()
    }

    pub(super) fn deliver_with_mirror(
        &mut self,
        s: &mut PlaySession,
        mirror: &Document,
        grants: Vec<Grant>,
    ) {
        if s.authority.server || grants.is_empty() {
            return;
        }
        // An earlier non-owner can have changed its local pose while the
        // mirror still matches the host. Such a no-op update is absent
        // from the normal replication delta. Restore the whole group before
        // any callbacks run so a same-frame CFrame write carries the other
        // members from their correct relative offsets. Newly streamed parts
        // are initialized from the mirror by the following replication pass.
        if let Some(cd) = s.other_doc.as_mut() {
            for grant in &grants {
                let ids = std::iter::once(grant.id)
                    .chain(grant.members.iter().copied())
                    .chain(
                        grant
                            .extra_bodies
                            .iter()
                            .flat_map(|b| std::iter::once(b.id).chain(b.members.iter().copied())),
                    );
                for id in ids {
                    if let Some(&r) = s.map.s2c.get(&id) {
                        if let Some(pose) = doc::xform_of(mirror, id) {
                            cd.set_prop_live(r, ustr("CFrame"), Variant::CFrame(pose.to_cframe()));
                        }
                    }
                }
            }
        }
        self.pending.extend(grants);
    }

    pub(super) fn prepare(&mut self, s: &mut PlaySession, mirror: &mut Document) {
        for grant in self.pending.drain(..) {
            self.waiting.remove(&grant.id);
            if let Some(old) = self.active.remove(&grant.id) {
                for part in old.all_parts() {
                    s.client_sim.delegate(part, None);
                }
            }
            if let Some((epoch, v, w)) = grant.motion {
                let local = |id: &Ref| s.map.s2c.get(id).copied().unwrap_or_else(Ref::none);
                // The mirror is authoritative. Local edits cannot select
                // a different size or inertia for a shared mesh collider.
                let build_body = |wire: Ref, members: &[Ref]| -> ActiveBody {
                    let mut root = local(&wire);
                    let mut meshes = Vec::new();
                    for wire_part in std::iter::once(wire).chain(members.iter().copied()) {
                        if mirror.class_of(wire_part).as_deref() == Some("MeshPart") {
                            if let Some(proof) = MeshProof::read(mirror, wire_part) {
                                meshes.push((local(&wire_part), proof));
                            } else {
                                root = Ref::none();
                            }
                        }
                    }
                    ActiveBody {
                        root,
                        wire,
                        members: members.iter().map(local).collect(),
                        meshes,
                        last: None,
                    }
                };
                let primary = build_body(grant.id, &grant.members);
                let extra_bodies = grant
                    .extra_bodies
                    .iter()
                    .map(|eb| build_body(eb.id, &eb.members))
                    .collect::<Vec<_>>();
                let active = Active {
                    primary,
                    extra_bodies,
                    joints: grant.joints.iter().map(|j| j.remap(local)).collect(),
                    epoch,
                };
                if active.all_parts().all(|part| part.is_some()) {
                    for part in active.primary.parts() {
                        s.client_sim.delegate(part, Some((v, w)));
                    }
                    for (ab, eb) in active.extra_bodies.iter().zip(grant.extra_bodies.iter()) {
                        for part in ab.parts() {
                            s.client_sim.delegate(part, Some((eb.linear, eb.angular)));
                        }
                    }
                }
                self.active.insert(grant.id, active);
            }
        }
        if !self.active.is_empty() {
            s.physics.sync_guest_colliders(mirror);
        }
    }

    fn check_waiting(&mut self, doc: &Document, states: &mut Vec<State>) {
        if self.waiting.is_empty() {
            return;
        }
        let marks = doc.marks_since(self.cursor);
        self.cursor = doc.journal_end();
        if marks.is_some_and(|marks| {
            !marks.iter().any(|m| match m {
                doc::Mark::Tree(_) => true,
                doc::Mark::Prop(r, key) if *key == "CFrame" => {
                    doc.class_of(*r).as_deref() == Some("Attachment")
                }
                doc::Mark::Prop(r, key)
                    if matches!(
                        key.as_str(),
                        "Name"
                            | "Size"
                            | "CanCollide"
                            | "Massless"
                            | "MeshId"
                            | "CollisionFidelity"
                            | "PhysicalConfigData"
                            | "Material"
                            | "CustomPhysicalProperties"
                            | "MeshSize"
                            | "InitialSize"
                            | "UnscaledVolume"
                            | "UnscaledCofm"
                            | "UnscaledVolInertiaDiags"
                            | "UnscaledVolInertiaOffDiags"
                    ) =>
                {
                    doc.class_of(*r).as_deref() == Some("MeshPart")
                }
                doc::Mark::Prop(_, key) => matches!(
                    key.as_str(),
                    "Anchored"
                        | "Part0"
                        | "Part1"
                        | "Attachment0"
                        | "Attachment1"
                        | "Enabled"
                        | "State"
                        | "IsKinematic"
                        | "WinchEnabled"
                        | "LimitsEnabled"
                        | "ActuatorType"
                        | "Length"
                        | "Restitution"
                        | "Parent"
                ),
            })
        }) {
            return;
        }
        // Only an observed invalid -> valid transition requests a retry.
        // Missing client physics or unsupported assemblies never poll.
        with_graph(doc, |graph| {
            self.waiting.retain(|&id, a| {
                if !a.buildable(doc, graph) {
                    return true;
                }
                states.push(State {
                    id,
                    epoch: a.epoch,
                    sample: None,
                    extra_samples: Vec::new(),
                    ready: true,
                });
                false
            })
        });
    }

    pub(super) fn send(&mut self, s: &mut PlaySession, link: &GuestLink) -> Result<(), String> {
        if self.active.is_empty() && self.waiting.is_empty() {
            return Ok(());
        }
        let Some(doc) = s.other_doc.as_ref() else {
            return Ok(());
        };
        let mut states = Vec::new();
        let mut wake_host = false;
        self.check_waiting(doc, &mut states);
        let writes = s
            .client
            .as_mut()
            .and_then(|c| c.world.as_mut())
            .and_then(|w| w.guest_writes.as_mut());
        if let Some(writes) = writes {
            writes.poses.retain(|r, _| !s.client_sim.delegated(*r));
        }
        self.active.retain(|&id, active| {
            let samples = s
                .client_sim
                .physics()
                .filter(|p| {
                    active.all_bodies().all(|b| b.matches_live(p, doc))
                        && (active.joints.is_empty()
                            || with_graph(doc, |g| active.attached(doc, g)))
                })
                .and_then(|p| {
                    let primary = Sample::read(p, active.primary.root)?;
                    let mut extra = Vec::with_capacity(active.extra_bodies.len());
                    for eb in &active.extra_bodies {
                        extra.push(Sample::read(p, eb.root)?);
                    }
                    Some((primary, extra))
                });
            match samples {
                Some((primary, extra)) => {
                    let changed = Some(primary) != active.primary.last
                        || active
                            .extra_bodies
                            .iter()
                            .zip(extra.iter())
                            .any(|(eb, &s)| Some(s) != eb.last);
                    if changed {
                        let impulse_edge = match active.primary.last {
                            None => primary.linear.length_squared() > 0.25,
                            Some(prev) => (primary.linear - prev.linear).length_squared() > 0.25,
                        };
                        wake_host |= impulse_edge;
                        active.primary.last = Some(primary);
                        let mut extra_samples = Vec::with_capacity(extra.len());
                        for (eb, s) in active.extra_bodies.iter_mut().zip(extra) {
                            eb.last = Some(s);
                            extra_samples.push(BodySample {
                                id: eb.wire,
                                sample: s,
                            });
                        }
                        states.push(State {
                            id,
                            epoch: active.epoch,
                            sample: Some(primary),
                            extra_samples,
                            ready: false,
                        });
                    }
                    true
                }
                None => {
                    states.push(State {
                        id,
                        epoch: active.epoch,
                        sample: None,
                        extra_samples: Vec::new(),
                        ready: false,
                    });
                    for part in active.all_parts().filter(|part| part.is_some()) {
                        s.client_sim.delegate(part, None);
                    }
                    if active.all_parts().all(|p| doc.exists(p))
                        && !with_graph(doc, |graph| active.buildable(doc, graph))
                    {
                        self.cursor = doc.journal_end();
                        let primary = ActiveBody {
                            root: active.primary.root,
                            wire: active.primary.wire,
                            members: std::mem::take(&mut active.primary.members),
                            meshes: std::mem::take(&mut active.primary.meshes),
                            last: None,
                        };
                        let extra_bodies = std::mem::take(&mut active.extra_bodies)
                            .into_iter()
                            .map(|mut eb| {
                                eb.last = None;
                                eb
                            })
                            .collect();
                        self.waiting.insert(
                            id,
                            Active {
                                primary,
                                extra_bodies,
                                joints: std::mem::take(&mut active.joints),
                                epoch: active.epoch,
                            },
                        );
                    }
                    false
                }
            }
        });
        for chunk in states.chunks(1024) {
            link.send_with_host_wake(ToHost::Simulated(chunk.to_vec()), false, wake_host)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_samples_in_one_packet_share_one_travel_budget() {
        let at = |x: f32| Sample {
            pose: Xform { pos: Vec3::new(x, 0.0, 0.0), rot: glam::Mat3::IDENTITY },
            linear: Vec3::ZERO,
            angular: Vec3::ZERO,
        };
        let mut body = HeldBody {
            part: Ref::new(),
            id: Ref::new(),
            members: Vec::new(),
            meshes: Vec::new(),
            last: at(0.0),
            accepted: std::time::Instant::now(),
            credit: super::super::strict::MAX_BODY_STEP,
        };
        let mut x = 0.0;
        for _ in 0..1000 {
            let Some(left) = body.reachable(&at(x + 90.0)) else { break };
            x += 90.0;
            body.last = at(x);
            body.credit = left;
        }
        assert!(x <= 700.0, "moved {x} in no time");
    }

    #[test]
    fn network_ownership_fixed_rope_needs_both_attachments_and_a_fixed_support() {
        check_fixed_joint("RopeConstraint");
    }

    #[test]
    fn network_ownership_fixed_hinge_handles_actuators_limits_and_mapped_frames() {
        check_fixed_joint("HingeConstraint");
    }

    fn check_fixed_joint(class: &str) {
        let hinge = class == "HingeConstraint";
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        game.start_play_joined();
        assert_eq!(
            game.run_luau(
                Side::Server,
                &format!(
                    r#"
            workspace.Gravity = 0
            local bob = Instance.new("Part")
            bob.Name = "Bob"
            bob.Position = Vector3.new(1,20,0)
            bob.Parent = workspace
            local top = Instance.new("Part")
            top.Name, top.Anchored = "Top", true
            top.Position, top.Parent = Vector3.new(1,40,0), workspace
            local joint = Instance.new("{class}")
            joint.Name = "Tether"
            joint.Attachment0 = Instance.new("Attachment", top)
            joint.Attachment1 = Instance.new("Attachment", bob)
            if joint:IsA("HingeConstraint") then
                joint.Attachment0.CFrame = CFrame.new(0, -20, 0)
            else
                joint.Length = 22
            end
            joint.Parent = top
            bob:SetNetworkOwner(game.Players:GetPlayers()[1])
        "#
                )
            ),
            None
        );
        let ctx = egui::Context::default();
        for _ in 0..4 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        game.server_front();
        let part = game
            .doc
            .find_named(game.doc.workspace().unwrap(), "Bob")
            .unwrap();
        let s = game.play.as_mut().unwrap();
        let id = s.map.s2c[&part];
        let mut host = Host::default();
        let mut changes = Vec::new();
        let grants = host.publish(s, &mut changes);
        if solver::kind() != SolverKind::Studio {
            assert!(!host.holds(part));
            assert!(!grants.iter().any(|g| g.id == id));
            return;
        }
        let decoded: Vec<Grant> = decode(&encode(&grants).unwrap()).unwrap();
        let original = decoded.iter().find(|g| g.id == id).unwrap();
        assert_eq!(original.joints.len(), 1);
        let r = original.joints[0].clone();
        assert_eq!(matches!(r.kind, JointKind::Hinge { .. }), hinge);
        assert!(grants
            .iter()
            .any(|g| g.id == id && g.joints == original.joints));
        assert!(host.publish(s, &mut changes).is_empty());
        let epoch = original.motion.unwrap().0;
        assert_eq!(r.part1, id);
        for missing in [r.att0, r.att1, r.part0, r.joint] {
            let server = s.map.c2s.remove(&missing).unwrap();
            s.map.s2c.remove(&server);
            assert!(host
                .publish(s, &mut changes)
                .iter()
                .any(|g| g.id == id && g.motion.is_none()));
            assert!(!s.physics.remote_held(part, s.player));
            s.map.c2s.insert(missing, server);
            s.map.s2c.insert(server, missing);
            assert!(host
                .publish(s, &mut changes)
                .iter()
                .any(|g| g.id == id && g.motion.is_some()));
        }
        let mut stale = Sample::read(&s.physics, part).unwrap();
        stale.linear = Vec3::X * 50.;
        host.receive(
            s,
            vec![State {
                id,
                epoch,
                sample: Some(stale),
                extra_samples: Vec::new(),
                ready: false,
            }],
        )
        .unwrap();
        assert_ne!(Sample::read(&s.physics, part).unwrap().linear, stale.linear);
        if hinge {
            // Motor and Servo actuators stay delegated with a fresh epoch on host edit.
            for mode in [1, 2] {
                let prev = host.held[&part].epoch;
                let actuator = |v| Variant::Enum(rbx_dom_weak::types::Enum::from_u32(v));
                s.other_doc.as_mut().unwrap().set_prop_live(
                    r.joint,
                    ustr("ActuatorType"),
                    actuator(mode),
                );
                let update = host.publish(s, &mut changes);
                assert!(host.holds(part), "ActuatorType {mode} should stay delegated");
                assert!(update
                    .iter()
                    .any(|g| g.id == id && g.motion.is_some_and(|m| m.0 > prev)));
                s.other_doc.as_mut().unwrap().set_prop_live(
                    r.joint,
                    ustr("ActuatorType"),
                    actuator(0),
                );
                host.publish(s, &mut changes);
                assert!(host.holds(part));
            }
            for end in [r.att0, r.att1] {
                let doc = s.other_doc.as_mut().unwrap();
                let mut frame = doc::xform_of(doc, end).unwrap();
                frame.rot = Mat3::from_rotation_z(0.5);
                doc.set_prop_live(end, ustr("CFrame"), Variant::CFrame(frame.to_cframe()));
                let prev = host.held[&part].epoch;
                let update = host.publish(s, &mut changes);
                assert!(update.iter().any(|g| g.id == id && g.motion.is_none()));
                assert!(update
                    .iter()
                    .any(|g| g.id == id && g.motion.is_some_and(|m| m.0 != prev)));
                assert!(host.publish(s, &mut changes).is_empty());
            }
        }
        // Toggling LimitsEnabled (hinge) or WinchEnabled (rope) bumps the epoch while staying delegated.
        let toggle_key = if hinge { "LimitsEnabled" } else { "WinchEnabled" };
        let prev = host.held[&part].epoch;
        s.other_doc
            .as_mut()
            .unwrap()
            .set_prop_live(r.joint, ustr(toggle_key), Variant::Bool(true));
        let update = host.publish(s, &mut changes);
        assert!(host.holds(part), "{toggle_key} should stay delegated");
        assert!(update
            .iter()
            .any(|g| g.id == id && g.motion.is_some_and(|m| m.0 > prev)));
        s.other_doc
            .as_mut()
            .unwrap()
            .set_prop_live(r.joint, ustr(toggle_key), Variant::Bool(false));
        host.publish(s, &mut changes);
        assert!(host.holds(part));

        // Disabling the joint or unanchoring the fixed support (not in the grant) revokes the grant.
        for (target, key, invalid) in [(r.part0, "Anchored", false), (r.joint, "Enabled", false)] {
            s.other_doc
                .as_mut()
                .unwrap()
                .set_prop_live(target, ustr(key), Variant::Bool(invalid));
            host.publish(s, &mut changes);
            assert!(!host.holds(part), "{key}");
            s.other_doc
                .as_mut()
                .unwrap()
                .set_prop_live(target, ustr(key), Variant::Bool(!invalid));
            host.publish(s, &mut changes);
            assert!(host.holds(part), "{key}");
        }
    }

    #[test]
    fn network_ownership_multi_body_articulated_chain_delegates_and_recovers() {
        if solver::kind() != SolverKind::Studio {
            return;
        }
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        game.start_play_joined();
        assert_eq!(
            game.run_luau(
                Side::Server,
                r#"
            workspace.Gravity = 0
            local top = Instance.new("Part")
            top.Name, top.Anchored, top.CanCollide = "Top", true, false
            top.Position, top.Parent = Vector3.new(0, 24, 0), workspace
            local arm = Instance.new("Part")
            arm.Name, arm.CanCollide = "Arm", false
            arm.Position, arm.Parent = Vector3.new(0, 22, 0), workspace
            local tip = Instance.new("Part")
            tip.Name, tip.CanCollide = "Tip", false
            tip.Position, tip.Parent = Vector3.new(0, 20, 0), workspace

            local h = Instance.new("HingeConstraint")
            h.Attachment0 = Instance.new("Attachment", top)
            h.Attachment1 = Instance.new("Attachment", arm)
            h.Attachment0.CFrame = CFrame.new(0, -2, 0)
            h.ActuatorType = Enum.ActuatorType.Motor
            h.AngularVelocity = 2
            h.MotorMaxTorque = 100
            h.Parent = top

            local bs = Instance.new("BallSocketConstraint")
            bs.Attachment0 = Instance.new("Attachment", arm)
            bs.Attachment1 = Instance.new("Attachment", tip)
            bs.Attachment0.CFrame = CFrame.new(0, -1, 0)
            bs.Attachment1.CFrame = CFrame.new(0, 1, 0)
            bs.LimitsEnabled = true
            bs.Parent = arm

            arm:SetNetworkOwner(game.Players:GetPlayers()[1])
        "#
            ),
            None
        );
        let ctx = egui::Context::default();
        for _ in 0..4 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        game.server_front();
        let ws = game.doc.workspace().unwrap();
        let arm = game.doc.find_named(ws, "Arm").unwrap();
        let tip = game.doc.find_named(ws, "Tip").unwrap();
        let s = game.play.as_mut().unwrap();
        let arm_id = s.map.s2c[&arm];
        let tip_id = s.map.s2c[&tip];

        let mut host = Host::default();
        let mut changes = Vec::new();
        let grants = host.publish(s, &mut changes);
        let decoded: Vec<Grant> = decode(&encode(&grants).unwrap()).unwrap();
        let grant = decoded.iter().find(|g| g.id == arm_id).expect("multi-body grant");
        assert_eq!(grant.extra_bodies.len(), 1);
        assert_eq!(grant.extra_bodies[0].id, tip_id);
        assert_eq!(grant.joints.len(), 2);
        assert!(host.holds(arm) && host.holds(tip));
        assert!(s.physics.remote_held(arm, s.player) && s.physics.remote_held(tip, s.player));
        let epoch = grant.motion.unwrap().0;

        // Guest sends samples for BOTH bodies in the mechanism.
        let mut arm_sample = Sample::read(&s.physics, arm).unwrap();
        let mut tip_sample = Sample::read(&s.physics, tip).unwrap();
        arm_sample.linear = Vec3::X * 1.5;
        tip_sample.linear = Vec3::X * 3.0;
        host.receive(
            s,
            vec![State {
                id: arm_id,
                epoch,
                sample: Some(arm_sample),
                extra_samples: vec![BodySample {
                    id: tip_id,
                    sample: tip_sample,
                }],
                ready: false,
            }],
        )
        .unwrap();
        assert_eq!(Sample::read(&s.physics, arm).unwrap().linear, Vec3::X * 1.5);
        assert_eq!(Sample::read(&s.physics, tip).unwrap().linear, Vec3::X * 3.0);

        // Server teleporting the secondary body bumps the epoch.
        let mut moved = tip_sample.pose;
        moved.pos.z += 2.0;
        s.physics.set_loose_root_pose(tip, &moved);
        let update = host.publish(s, &mut changes);
        let new_epoch = update
            .iter()
            .find(|g| g.id == arm_id && g.motion.is_some())
            .unwrap()
            .motion
            .unwrap()
            .0;
        assert!(new_epoch > epoch);

        // Guest decline releases BOTH bodies; readiness notice re-grants BOTH.
        host.receive(
            s,
            vec![State {
                id: arm_id,
                epoch: new_epoch,
                sample: None,
                extra_samples: Vec::new(),
                ready: false,
            }],
        )
        .unwrap();
        assert!(!host.holds(arm) && !host.holds(tip));
        assert!(!s.physics.remote_held(arm, s.player) && !s.physics.remote_held(tip, s.player));

        host.receive(
            s,
            vec![State {
                id: arm_id,
                epoch: new_epoch,
                sample: None,
                extra_samples: Vec::new(),
                ready: true,
            }],
        )
        .unwrap();
        let regranted = host.publish(s, &mut changes);
        assert!(regranted.iter().any(|g| g.id == arm_id && g.motion.is_some()));
        assert!(host.holds(arm) && host.holds(tip));
    }

    #[test]
    fn network_ownership_waits_for_both_mesh_size_and_authored_mass() {
        use rbx_dom_weak::types::Vector3;
        use rbx_dom_weak::InstanceBuilder;
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let mut part = InstanceBuilder::new("MeshPart")
            .with_property("Size", Vector3::new(1., 2., 3.))
            .with_property("InitialSize", Vector3::new(1., 1., 1.));
        let config = rustudio_physics::physics_mesh::build_box_physical_config(Vec3::ONE);
        for (key, value) in config.dom_properties() {
            part = part.with_property(key, value);
        }
        let root = doc.dom.insert(ws, part);
        let id = Ref::new();
        let mut guest = Guest::default();
        guest.waiting.insert(
            id,
            Active {
                primary: ActiveBody {
                    root,
                    wire: id,
                    members: Vec::new(),
                    meshes: vec![(root, MeshProof::read(&doc, root).unwrap())],
                    last: None,
                },
                extra_bodies: Vec::new(),
                joints: Vec::new(),
                epoch: 4,
            },
        );
        let mut states = Vec::new();
        let size = |a, b| Variant::Vector3(Vector3::new(a, b, 3.));
        doc.set_prop_live(root, ustr("Size"), size(2., 1.));
        guest.check_waiting(&doc, &mut states);
        doc.set_prop_live(root, ustr("UnscaledVolume"), Variant::Float32(2.));
        doc.set_prop_live(root, ustr("Size"), size(1., 2.));
        guest.check_waiting(&doc, &mut states);
        assert!(states.is_empty());
        doc.set_prop_live(root, ustr("UnscaledVolume"), Variant::Float32(1.));
        guest.check_waiting(&doc, &mut states);
        guest.check_waiting(&doc, &mut states);
        assert!(
            matches!(&states[..], [State { id: wire, epoch: 4, sample: None, ready: true, .. }] if *wire == id)
        );
    }

    #[test]
    fn network_ownership_waits_for_exact_local_membership_before_retrying_once() {
        use rbx_dom_weak::InstanceBuilder;
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let root = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let member = doc.dom.insert(
            ws,
            InstanceBuilder::new("Part").with_property("Anchored", true),
        );
        let other = doc.dom.insert(ws, InstanceBuilder::new("Part"));
        let weld = doc.dom.insert(
            root,
            InstanceBuilder::new("WeldConstraint")
                .with_property("Part0", root)
                .with_property("Part1", member),
        );
        let id = Ref::new();
        let mut guest = Guest::default();
        guest.waiting.insert(
            id,
            Active {
                primary: ActiveBody {
                    root,
                    wire: id,
                    members: vec![member],
                    meshes: Vec::new(),
                    last: None,
                },
                extra_bodies: Vec::new(),
                joints: Vec::new(),
                epoch: 9,
            },
        );
        let mut states = Vec::new();
        guest.check_waiting(&doc, &mut states);
        assert!(states.is_empty());
        // Mere pose changes and an equally large but different group
        // cannot request a grant.
        doc.mark_prop(root, ustr("CFrame"));
        guest.check_waiting(&doc, &mut states);
        doc.set_prop_live(member, ustr("Anchored"), Variant::Bool(false));
        doc.set_prop_live(weld, ustr("Part1"), Variant::Ref(other));
        guest.check_waiting(&doc, &mut states);
        assert!(states.is_empty());
        doc.set_prop_live(weld, ustr("Part1"), Variant::Ref(member));
        guest.check_waiting(&doc, &mut states);
        doc.mark_prop(root, ustr("Anchored"));
        guest.check_waiting(&doc, &mut states);
        assert!(guest.waiting.is_empty());
        let decoded: Vec<State> = decode(&encode(&states).unwrap()).unwrap();
        assert!(
            matches!(&decoded[..], [State { id: wire, epoch: 9, sample: None, ready: true, .. }] if *wire == id)
        );
    }

    #[test]
    fn network_ownership_declined_grant_requires_current_generation_and_fresh_host_state() {
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        game.start_play_joined();
        assert_eq!(
            game.run_luau(
                Side::Server,
                r#"
            workspace.Gravity = 0
            local a = Instance.new("Part")
            a.Name = "Paused"
            a.Position = Vector3.new(1,20,0)
            a.Parent = workspace
            a:SetNetworkOwner(game.Players:GetPlayers()[1])
        "#
            ),
            None
        );
        let ctx = egui::Context::default();
        for _ in 0..4 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        game.server_front();
        let part = game
            .doc
            .find_named(game.doc.workspace().unwrap(), "Paused")
            .unwrap();
        let s = game.play.as_mut().unwrap();
        let id = s.map.s2c[&part];
        let mut host = Host::default();
        let mut changes = Vec::new();
        let grants = host.publish(s, &mut changes);
        let old = grants
            .iter()
            .find(|g| g.id == id)
            .unwrap()
            .motion
            .unwrap()
            .0;
        let before = Sample::read(&s.physics, part).unwrap();
        let decline = State {
            id,
            epoch: old,
            sample: None,
            extra_samples: Vec::new(),
            ready: false,
        };
        host.receive(s, decode(&encode(&vec![decline]).unwrap()).unwrap())
            .unwrap();
        assert!(!s.physics.remote_held(part, s.player) && !host.holds(part));
        s.physics.set_velocity(part, Vec3::X * 5.);
        host.receive(
            s,
            vec![
                State {
                    id,
                    epoch: old,
                    sample: Some(before),
                    extra_samples: Vec::new(),
                    ready: false,
                },
                State {
                    id,
                    epoch: old + 1,
                    sample: None,
                    extra_samples: Vec::new(),
                    ready: true,
                },
            ],
        )
        .unwrap();
        for _ in 0..10 {
            assert!(host.publish(s, &mut changes).iter().all(|g| g.id != id));
        }
        let ready = State {
            id,
            epoch: old,
            sample: None,
            extra_samples: Vec::new(),
            ready: true,
        };
        host.receive(s, vec![ready.clone()]).unwrap();
        let grants = host.publish(s, &mut changes);
        let (epoch, linear, _) = grants.iter().find(|g| g.id == id).unwrap().motion.unwrap();
        assert!(epoch > old && host.holds(part));
        assert_eq!(linear, Vec3::X * 5.);
        host.receive(
            s,
            vec![
                ready,
                State {
                    id,
                    epoch: old,
                    sample: Some(before),
                    extra_samples: Vec::new(),
                    ready: false,
                },
            ],
        )
        .unwrap();
        assert_eq!(Sample::read(&s.physics, part).unwrap().linear, linear);
        assert!(s.physics.remote_held(part, s.player));
    }

    #[test]
    fn network_ownership_regrant_restores_all_weld_members_before_callbacks() {
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        game.start_play_joined();
        assert_eq!(
            game.run_luau(
                Side::Server,
                r#"
            workspace.Gravity = 0
            local a, b = Instance.new("Part"), Instance.new("Part")
            a.Name, b.Name = "Drive", "Member"
            a.CanCollide, b.CanCollide = false, false
            a.CFrame, b.CFrame = CFrame.new(2,20,0), CFrame.new(3,20,0)
            a.Parent, b.Parent = workspace, workspace
            local w = Instance.new("WeldConstraint")
            w.Part0, w.Part1, w.Parent = a, b, a
        "#
            ),
            None
        );
        let ctx = egui::Context::default();
        for _ in 0..4 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        game.server_front();
        let part = |name| {
            game.doc
                .find_named(game.doc.workspace().unwrap(), name)
                .unwrap()
        };
        let (a, b) = (part("Drive"), part("Member"));
        let s = game.play.as_mut().unwrap();
        let client_a = s.map.s2c[&a];
        let local = s.other_doc.as_mut().unwrap();
        // An earlier rejected command moved one member locally while the
        // other was anchored. On re-grant the mirror has no pose delta.
        let stale = Xform {
            pos: Vec3::new(-50., 20., 60.),
            rot: Mat3::IDENTITY,
        };
        local.set_prop_live(client_a, ustr("CFrame"), Variant::CFrame(stale.to_cframe()));
        Guest::default().deliver_with_mirror(
            s,
            &game.doc,
            vec![Grant {
                id: b,
                members: vec![a],
                motion: Some((12, Vec3::ZERO, Vec3::ZERO)),
                extra_bodies: Vec::new(),
                joints: Vec::new(),
            }],
        );
        game.shown_front();
        assert_eq!(
            game.run_luau(
                Side::Client,
                r#"
            workspace.Drive.CFrame = CFrame.new(0,20,0)
            assert((workspace.Member.Position - Vector3.new(1,20,0)).Magnitude < 0.01)
        "#
            ),
            None
        );
    }

    #[test]
    fn network_ownership_interpolation_preserves_the_first_guest_sample() {
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        game.start_play_joined();
        assert_eq!(
            game.run_luau(
                Side::Server,
                r#"
            workspace.Gravity = 0
            local box = Instance.new("Part")
            box.Name = "Handoff"
            box.CanCollide = false
            box.Position = Vector3.new(12, 20, 0)
            box.Parent = workspace
            box:SetNetworkOwner(game.Players:GetPlayers()[1])
        "#
            ),
            None
        );
        let ctx = egui::Context::default();
        for _ in 0..4 {
            game.play_tick(&ctx, 1.0 / 60.0, &mut (), true, false);
        }
        game.server_front();
        let part = game
            .doc
            .find_named(game.doc.workspace().unwrap(), "Handoff")
            .unwrap();
        let s = game.play.as_mut().unwrap();
        let id = s.map.s2c[&part];
        let mut host = Host::default();
        let mut changes = Vec::new();
        let mut sample = Sample::read(&s.physics, part).unwrap();
        // A frame that ends midway through an adaptive step can display
        // an earlier position. The next publication catches up without
        // the server changing the solver pose or the transfer generation.
        let displayed = sample.pose;
        sample.pose.pos.x += 0.01;
        s.physics.set_loose_root_pose(part, &sample.pose);
        let grants = host.publish(s, &mut changes);
        assert!(
            changes.is_empty(),
            "welcome must contain only Create records"
        );
        let (epoch, _, _) = grants.iter().find(|g| g.id == id).unwrap().motion.unwrap();
        s.other_doc.as_mut().unwrap().set_prop_live(
            id,
            ustr("CFrame"),
            Variant::CFrame(sample.pose.to_cframe()),
        );
        assert!(
            host.publish(s, &mut changes).is_empty(),
            "interpolation revoked ownership"
        );
        sample.pose.pos = Vec3::new(0., 20., 1.);
        sample.linear = Vec3::X;
        host.receive(
            s,
            vec![State {
                id,
                epoch,
                sample: Some(sample),
                extra_samples: Vec::new(),
                ready: false,
            }],
        )
        .unwrap();
        assert!(sample.matches(Sample::read(&s.physics, part).unwrap()));
        // A real server teleport must still invalidate the old sample.
        s.physics.set_loose_root_pose(part, &displayed);
        assert!(!host.publish(s, &mut changes).is_empty());
        host.receive(
            s,
            vec![State {
                id,
                epoch,
                sample: Some(sample),
                extra_samples: Vec::new(),
                ready: false,
            }],
        )
        .unwrap();
        assert_eq!(Sample::read(&s.physics, part).unwrap().pose, displayed);
    }
}
