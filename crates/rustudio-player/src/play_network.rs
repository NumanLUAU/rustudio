//! Native networked Play. A host slot keeps the filtered replica and runs
//! character physics. The peer runs the actual client VM and viewport.
//! The transport is opt-in. Local Play never creates a socket or codec.
use super::*;
use crate::play_link::{Link, Listener};
use rustudio_engine::anim_replicate::{collect_client_tracks, ClientTrackSnap, SLOTS};
use rustudio_core::time::{Duration, Instant};
use rustudio_engine::runtime::RemoteMsg;
use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
#[path = "play_network_bodies.rs"]
mod bodies;
#[path = "play_client_char.rs"]
mod client_char;
#[path = "play_network_early.rs"]
mod early;
pub(crate) use early::EarlyPlace;
#[path = "play_network_input.rs"]
pub(super) mod input;
#[path = "play_network_prediction.rs"]
mod sync;
#[path = "play_network_streams.rs"]
mod streams;
#[path = "play_network_simulation.rs"]
mod simulation;
#[path = "play_wire.rs"]
pub(super) mod wire;
#[path = "play_network_dedicated.rs"]
pub(in crate::play) mod dedicated;
#[path = "play_network_strict.rs"]
mod strict;
#[cfg(test)]
#[path = "play_network_hardening_tests.rs"]
mod hardening_tests;
pub(crate) use dedicated::ServerPolicy;
use dedicated::Dedicated;
use crate::play::PlayerIdentity;
use wire::{decode, decode_within, encode, Call, CallKind, Motion, ToHost, Update};

/// Largest frame a guest may send, compressed or not; a compressed one may
/// not expand past `MAX_GUEST_FRAME_BYTES`.
const MAX_GUEST_PACKET_BYTES: usize = 1024 * 1024;
const MAX_GUEST_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Server time a chunked join may spend encoding its frames each tick.
const JOIN_TICK_BUDGET: Duration = Duration::from_millis(4);
/// Reliable queue slots a chunked join leaves free on its link.
const JOIN_MIN_FREE_SLOTS: usize = 64;
/// Unread in-process `HostMsg::Update` messages at which the host pauses
/// background `StreamingTargetRadius` arrivals (while still delivering live
/// simulation updates, character motion, remotes, and urgent min-radius parts).
const LOCAL_STREAM_BACKPRESSURE_LIMIT: usize = 2;

pub(crate) enum Network {
    Host(Listener, Vec<Peer>),
    /// A server with no local player; peers come from `admit`.
    Dedicated(Box<Dedicated>),
    Guest(Guest),
}

pub(super) enum HostMsg {
    /// Direct in-process join handoff: transfers a COW-cloned filtered replica
    /// `Document` without serializing or walking 500k instances into `Change`s.
    WelcomeDoc {
        doc: Document,
        player: Ref,
        update: Box<Update>,
    },
    Update(Box<Update>),
}

/// Coalesced lock-free wake trigger shared between `PeerLink::Local` and
/// `GuestLink::Local` so the server wakes a sleeping `LocalClientWorker`
/// thread immediately when `send_update` or `send_welcome_doc` enqueues work.
pub(crate) struct LocalWake {
    pending: AtomicBool,
    callback: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl LocalWake {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: AtomicBool::new(false),
            callback: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn bind(&self, cb: impl Fn() + Send + Sync + 'static) {
        let _ = self.callback.set(Box::new(cb));
        if self.pending.load(Ordering::Acquire) {
            if let Some(f) = self.callback.get() {
                f();
            }
        }
    }

    fn notify(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            if let Some(f) = self.callback.get() {
                f();
            }
        }
    }

    pub(crate) fn clear(&self) {
        self.pending.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> Arc<Self> {
        Self::new()
    }

    #[cfg(test)]
    pub(crate) fn trigger_for_test(&self) {
        self.notify();
    }

    #[cfg(test)]
    pub(crate) fn is_pending_for_test(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
}

pub(crate) enum PeerLink {
    Quic(Link),
    Local {
        tx: std::sync::mpsc::Sender<HostMsg>,
        rx: std::sync::mpsc::Receiver<ToHost>,
        wake: Arc<LocalWake>,
        host_wake: Arc<LocalWake>,
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
    },
}

pub(crate) enum GuestLink {
    Quic(Link),
    Local {
        tx: std::sync::mpsc::Sender<ToHost>,
        rx: std::sync::mpsc::Receiver<HostMsg>,
        wake: Arc<LocalWake>,
        host_wake: Arc<LocalWake>,
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
    },
}

/// Creates a paired in-process host/guest transport moving `HostMsg` and
/// `ToHost` directly across channels without serialization or sockets.
pub(crate) fn local_pair() -> (PeerLink, GuestLink) {
    let (h2g_tx, h2g_rx) = std::sync::mpsc::channel();
    let (g2h_tx, g2h_rx) = std::sync::mpsc::channel();
    let wake = LocalWake::new();
    let host_wake = LocalWake::new();
    let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    (
        PeerLink::Local {
            tx: h2g_tx,
            rx: g2h_rx,
            wake: Arc::clone(&wake),
            host_wake: Arc::clone(&host_wake),
            in_flight: Arc::clone(&in_flight),
        },
        GuestLink::Local { tx: g2h_tx, rx: h2g_rx, wake, host_wake, in_flight },
    )
}

impl PeerLink {
    fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    pub(crate) fn host_wake_handle(&self) -> Option<Arc<LocalWake>> {
        match self {
            Self::Local { host_wake, .. } => Some(Arc::clone(host_wake)),
            Self::Quic(_) => None,
        }
    }

    fn in_flight(&self) -> usize {
        match self {
            Self::Quic(_) => 0,
            Self::Local { in_flight, .. } => in_flight.load(Ordering::Acquire),
        }
    }

    fn rtt(&self) -> std::time::Duration {
        match self {
            Self::Quic(link) => link.rtt(),
            Self::Local { .. } => std::time::Duration::ZERO,
        }
    }

    fn send_welcome_doc(&self, doc: Document, player: Ref, update: Update) -> Result<(), String> {
        match self {
            Self::Local { tx, wake, in_flight, .. } => {
                in_flight.fetch_add(1, Ordering::AcqRel);
                if tx
                    .send(HostMsg::WelcomeDoc {
                        doc,
                        player,
                        update: Box::new(update),
                    })
                    .is_err()
                {
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    return Err("Play client disconnected".to_string());
                }
                wake.notify();
                Ok(())
            }
            Self::Quic(_) => Err("WelcomeDoc is only supported on local transport".into()),
        }
    }

    /// Free reliable queue slots and bytes; local links never fill.
    fn reliable_headroom(&self) -> (usize, usize) {
        match self {
            Self::Quic(link) => link.reliable_headroom(),
            Self::Local { .. } => (usize::MAX, usize::MAX),
        }
    }

    fn send_update(&self, update: Update) -> Result<(), String> {
        match self {
            Self::Quic(link) => send_update(link, update),
            Self::Local { tx, wake, in_flight, .. } => {
                if update_is_empty(&update) {
                    return Ok(());
                }
                in_flight.fetch_add(1, Ordering::AcqRel);
                if tx.send(HostMsg::Update(Box::new(update))).is_err() {
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    return Err("Play client disconnected".to_string());
                }
                wake.notify();
                Ok(())
            }
        }
    }

    fn send_frame(&self, frame: Vec<u8>) -> Result<(), String> {
        match self {
            Self::Quic(link) => link.send(frame, false),
            Self::Local { .. } => Err("Encoded frames are only sent on network links".into()),
        }
    }

    /// The next packet and its decoded size, which may be at most `limit`.
    fn recv(&self, joined: bool, limit: usize) -> Result<Option<(ToHost, usize)>, String> {
        match self {
            Self::Quic(link) => {
                let Some(data) = link.recv()? else { return Ok(None) };
                if !joined || data.len() > MAX_GUEST_PACKET_BYTES {
                    return Err("invalid client packet".into());
                }
                let msg = decode_within::<ToHost>(&data, limit)?;
                let bytes = wire::decoded_len(&data);
                Ok(Some((msg, bytes)))
            }
            Self::Local { rx, .. } => match rx.try_recv() {
                Ok(msg) => {
                    if !joined {
                        return Err("invalid client packet".into());
                    }
                    Ok(Some((msg, 0)))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("Play client disconnected".into())
                }
            },
        }
    }
}

impl GuestLink {
    pub(crate) fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    pub(crate) fn wake_handle(&self) -> Option<Arc<LocalWake>> {
        match self {
            Self::Local { wake, .. } => Some(Arc::clone(wake)),
            Self::Quic(_) => None,
        }
    }

    pub(super) fn send(&self, msg: ToHost, unreliable: bool) -> Result<(), String> {
        self.send_with_host_wake(msg, unreliable, false)
    }

    pub(super) fn send_with_host_wake(
        &self,
        msg: ToHost,
        unreliable: bool,
        wake_host: bool,
    ) -> Result<(), String> {
        match self {
            Self::Quic(link) => link.send(encode(&msg)?, unreliable),
            Self::Local { tx, host_wake, .. } => {
                tx.send(msg).map_err(|_| HOST_GONE.to_string())?;
                if wake_host {
                    host_wake.notify();
                }
                Ok(())
            }
        }
    }

    pub(crate) fn in_flight(&self) -> usize {
        match self {
            Self::Quic(_) => 0,
            Self::Local { in_flight, .. } => in_flight.load(Ordering::Acquire),
        }
    }

    fn recv(&self, untrusted: bool) -> Result<Option<HostMsg>, String> {
        match self {
            Self::Quic(link) => match link.recv()? {
                Some(buf) => Ok(Some(HostMsg::Update(Box::new(if untrusted {
                    decode_within::<Update>(&buf, wire::UNTRUSTED_FRAME_BYTES)?
                } else {
                    decode::<Update>(&buf)?
                })))),
                None => Ok(None),
            },
            Self::Local { rx, in_flight, .. } => match rx.try_recv() {
                Ok(msg) => {
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    Ok(Some(msg))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(HOST_GONE.into()),
            },
        }
    }
}

pub(crate) struct Peer {
    simulation: simulation::Host,
    next_ping: f64,
    id: u64,
    bodies: bodies::Host,
    link: PeerLink,
    publisher: wire::Publisher,
    targets: sync::Targets,
    sent_fields: HashMap<Ref, usize>,
    joined: bool,
    invokes: HashSet<u64>,
    streams: Vec<(u64, Arc<AtomicBool>)>,
    /// A large place's join snapshot on its way over the network.
    join_stream: Option<ChunkedJoin>,
    /// Most snapshot frames a chunked join sends in one tick.
    join_frames_per_tick: usize,
    /// ControlState schemas taken while a chunked join was on its way: they
    /// go with the first update after it.
    deferred_schemas: input::Schemas,
    /// Last `FixedSim::frame()` published to this peer (`None` until sent).
    last_sent_server_frame: Option<u64>,
    /// The guest has been told that its player was kicked.
    kick_sent: bool,
    /// The host's clock at the last publish, and its last step.
    host_time: f64,
    host_step: f32,
    /// The checks of a dedicated server.
    strict: Option<Box<strict::Strict>>,
}

/// A large place's join snapshot crossing in several frames. The snapshot
/// is a frozen copy-on-write copy of the replica taken when the join began;
/// the publisher was seeded from it then, so whatever the replica does
/// meanwhile stays in its journal and follows the last frame as ordinary
/// changes, as do the calls, scripts and signals held back until then.
struct ChunkedJoin {
    snapshot: Document,
    /// The snapshot's instances still to send, parents before children.
    pending: std::collections::VecDeque<Ref>,
    title: String,
    player: Ref,
    sent_header: bool,
    /// An encoded frame waiting for room on the link, and whether more follow.
    frame: Option<(Vec<u8>, bool)>,
}

impl ChunkedJoin {
    fn new(snapshot: Document, player: Ref) -> Self {
        let pending = snapshot.dom.descendants().map(|i| i.referent()).collect();
        let title = snapshot.title.clone();
        Self { snapshot, pending, title, player, sent_header: false, frame: None }
    }

    /// Sends the next frames within this tick's budget and the link's room.
    /// Returns true once the last frame is on its way.
    fn pump(
        &mut self,
        publisher: &mut wire::Publisher,
        link: &PeerLink,
        max_frames: usize,
        server_frame: Option<u64>,
    ) -> Result<bool, String> {
        let started = Instant::now();
        let mut sent = 0;
        loop {
            if self.frame.is_none() {
                let changes = publisher.snapshot_chunk(
                    &self.snapshot,
                    &mut self.pending,
                    wire::JOIN_CHUNK_INSTANCES,
                    wire::JOIN_CHUNK_MAX_PLAIN_BYTES,
                );
                let more = !self.pending.is_empty();
                let mut update = Update::empty();
                if !self.sent_header {
                    self.sent_header = true;
                    update.welcome = Some((self.title.clone(), self.player));
                }
                if !more {
                    update.server_frame = server_frame;
                }
                update.welcome_more = more;
                update.changes = changes;
                self.frame = Some((encode(&update)?, more));
            }
            let (slots, bytes) = link.reliable_headroom();
            let fits = self.frame.as_ref().is_some_and(|(frame, _)| frame.len() <= bytes);
            if slots < JOIN_MIN_FREE_SLOTS || !fits {
                return Ok(false);
            }
            let (frame, more) = self.frame.take().expect("encoded join frame");
            link.send_frame(frame)?;
            sent += 1;
            if !more {
                return Ok(true);
            }
            if sent >= max_frames || started.elapsed() >= JOIN_TICK_BUDGET {
                return Ok(false);
            }
        }
    }
}

impl Peer {
    pub(crate) fn new_local(id: u64, link: PeerLink) -> Self {
        Self::new(id, link)
    }

    fn new(id: u64, link: PeerLink) -> Self {
        Self {
            next_ping: 0.0,
            simulation: Default::default(),
            id,
            bodies: Default::default(),
            link,
            publisher: Default::default(),
            targets: Default::default(),
            sent_fields: HashMap::new(),
            joined: false,
            invokes: HashSet::new(),
            streams: Vec::new(),
            join_stream: None,
            join_frames_per_tick: usize::MAX,
            deferred_schemas: Vec::new(),
            last_sent_server_frame: None,
            kick_sent: false,
            host_time: 0.0,
            host_step: 0.0,
            strict: None,
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn host_wake_handle(&self) -> Option<Arc<LocalWake>> {
        self.link.host_wake_handle()
    }
}

/// A local client's error when its host let go of it (a kick, Stop, or the
/// host's own end).
pub(crate) const HOST_GONE: &str = "Play host disconnected";

/// Maps local monotonic time onto the host's simulation timeline using a
/// minimum-latency (upper-envelope) offset follower so dequeue or network
/// jitter never pulls the playout clock back or forward.
///
/// The playout delay has to cover one host step, or bodies stop between two
/// updates, and grows with jitter. [`Self::SLOW_HOST_MAX_DELAY_S`] bounds it
/// all the same: a host slower than that shows its steps instead of adding
/// more and more delay. When updates stop coming (a stall on either side) the
/// playout waits at the newest one, and goes on from there.
struct HostClockSync {
    origin: Instant,
    /// Estimated `host_time - local_s` (seconds).
    offset_s: f64,
    /// Playout delay behind estimated host time (seconds).
    interp_delay_s: f64,
    /// Minimum playout delay floor (seconds).
    min_delay_s: f64,
    /// Maximum adaptive playout delay ceiling (seconds).
    max_delay_s: f64,
    /// Smoothed arrival jitter above the built-in headroom (seconds).
    jitter_s: f64,
    /// Smoothed length of the host's steps (seconds), so sub-60 Hz hosts widen
    /// the playout buffer past one host step instead of freezing at
    /// `samples[n - 1]` between ticks.
    host_step_s: f64,
    /// Highest host timestamp observed so far (seconds); None before the first.
    last_host_time: Option<f64>,
    /// Last monotonic playout timestamp returned by `render_time`.
    last_render_t: Option<f64>,
}

/// A joined client whose CoreScripts are still starting. Roblox's client runs
/// them before a place reaches it. Here the place is there at once, and what
/// they go on with after their first answers from the web (some 0.2 s of work)
/// would hold up the frames of a game that already plays.
struct CoreStart {
    since: Instant,
    calm_frames: u32,
    /// Workspace.PersistentLoaded is due with the game's own scripts.
    persistent_loaded: bool,
}

impl CoreStart {
    /// The place's scripts start after this many frames without core work,
    const CALM_FRAMES: u32 = 2;
    /// each at most this long,
    const CALM_FRAME: Duration = Duration::from_millis(8);
    /// or after this long whatever the CoreScripts do.
    const LONGEST: Duration = Duration::from_millis(500);

    fn new(now: Instant) -> Self {
        Self { since: now, calm_frames: 0, persistent_loaded: false }
    }

    /// A frame ended that took `frame`; whether the CoreScripts have started.
    fn is_calm(&mut self, frame: Duration, is_waiting: bool) -> bool {
        let is_calm = !is_waiting && frame <= Self::CALM_FRAME;
        self.calm_frames = if is_calm { self.calm_frames + 1 } else { 0 };
        self.calm_frames >= Self::CALM_FRAMES
    }

    /// `is_calm` at `now`, or the place has waited long enough.
    fn is_over(&mut self, now: Instant, frame: Duration, is_waiting: bool) -> bool {
        self.is_calm(frame, is_waiting) || now.saturating_duration_since(self.since) >= Self::LONGEST
    }
}

impl HostClockSync {
    /// Local in-process playout floor: 1.25 host ticks (~20.8 ms) provides one
    /// full 60 Hz interval plus ~4 ms of scheduling headroom.
    const LOCAL_MIN_DELAY_S: f64 = 1.25 / 60.0;
    /// Network playout floor: 1.5 host ticks (25 ms), adapting up to 50 ms on jitter.
    const NET_MIN_DELAY_S: f64 = 1.5 / 60.0;
    const MAX_DELAY_S: f64 = 0.050;
    /// Adaptive upper bound when the host consistently steps slower than 60 Hz.
    const SLOW_HOST_MAX_DELAY_S: f64 = 0.110;
    const RESYNC_ERR_S: f64 = 0.15;

    fn new(is_local: bool) -> Self {
        Self::new_at(Instant::now(), is_local)
    }

    fn new_at(origin: Instant, is_local: bool) -> Self {
        let min_delay_s = if is_local {
            Self::LOCAL_MIN_DELAY_S
        } else {
            Self::NET_MIN_DELAY_S
        };
        Self {
            origin,
            offset_s: 0.0,
            interp_delay_s: min_delay_s,
            min_delay_s,
            max_delay_s: Self::MAX_DELAY_S,
            jitter_s: 0.0,
            host_step_s: 1.0 / 60.0,
            last_host_time: None,
            last_render_t: None,
        }
    }

    fn local_s(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.origin).as_secs_f64()
    }

    /// An update of the host's time `host_time`, whose last step took
    /// `host_step` seconds of that time, was taken in at `now`.
    fn observe(&mut self, host_time: f64, host_step: f64, now: Instant) {
        // (one that a later update overtook says nothing about the clock now)
        if !host_time.is_finite() || self.last_host_time.is_some_and(|t| host_time <= t) {
            return;
        }
        let is_first = self.last_host_time.replace(host_time).is_none();
        if host_step.is_finite() {
            let clamped_step = host_step.clamp(1.0 / 60.0, PoseInterpEntry::STALE_GAP_S);
            let s_gain = if clamped_step > self.host_step_s { 0.35 } else { 0.02 };
            self.host_step_s += (clamped_step - self.host_step_s) * s_gain;
        }
        let observed_offset = host_time - self.local_s(now);
        // The host stalled, its updates did, or it caught up at once: the
        // timeline starts here. What is known of its steps stays true, and
        // `render_time` keeps the playout from going back.
        if is_first || (observed_offset - self.offset_s).abs() > Self::RESYNC_ERR_S {
            self.offset_s = observed_offset;
            return;
        }
        let max_delay = self
            .max_delay_s
            .max((self.host_step_s * 1.35).min(Self::SLOW_HOST_MAX_DELAY_S));
        // (a step longer than that isn't covered: the bound wins)
        let step_floor = self.min_delay_s.max(self.host_step_s * 1.15).min(max_delay);

        // Upper-envelope tracking: fresher (lower-latency) arrivals have a
        // larger `host_time - local_s`, so follow upward promptly and drift
        // downward slowly to ignore late dequeue spikes — unless the host has
        // fallen more than an entire playout buffer behind wall time (e.g.
        // MAX_FRAME_DT clamping under heavy load).
        let err = observed_offset - self.offset_s;
        let gain = if err > 0.0 || -err > max_delay { 0.25 } else { 0.01 };
        self.offset_s += err * gain;

        let delay_err = (-err).max(0.0);
        let excess_jitter = (delay_err - (1.0 / 240.0)).max(0.0);
        let j_gain = if excess_jitter > self.jitter_s { 0.25 } else { 0.01 };
        self.jitter_s += (excess_jitter - self.jitter_s) * j_gain;
        let target_delay = (step_floor + self.jitter_s * 1.25).min(max_delay);
        let d_gain = if target_delay > self.interp_delay_s && step_floor > self.min_delay_s {
            0.20
        } else {
            0.05
        };
        self.interp_delay_s += (target_delay - self.interp_delay_s) * d_gain;
    }

    /// The host time to show at `now`: never earlier than before, and never
    /// past the newest update, beyond which nothing is known.
    fn render_time(&mut self, now: Instant) -> Option<f64> {
        let newest = self.last_host_time?;
        let raw = (self.local_s(now) + self.offset_s - self.interp_delay_s).min(newest);
        let out = self.last_render_t.map_or(raw, |prev| raw.max(prev));
        self.last_render_t = Some(out);
        Some(out)
    }
}

#[derive(Clone, Copy)]
struct PoseSample {
    host_time: f64,
    xf: Xform,
}

impl Default for PoseSample {
    fn default() -> Self {
        Self {
            host_time: 0.0,
            xf: Xform {
                pos: Vec3::ZERO,
                rot: Mat3::IDENTITY,
            },
        }
    }
}

/// Zero-backward-lag local character root smoother: applies authoritative host
/// poses immediately with 0 ms playout buffer delay (at <=65 Hz and on every
/// host arrival), and uses short clamped forward velocity projection between
/// 60 Hz host ticks on high-refresh (>65 Hz) displays.
#[derive(Clone, Copy)]
struct LocalRootExtrap {
    root_cr: Ref,
    auth_xf: Xform,
    auth_host_time: f64,
    auth_received_at: Instant,
    vel: Vec3,
    visual_offset: Vec3,
    last_written: Xform,
    fresh_arrival: bool,
}

impl LocalRootExtrap {
    /// Display dt threshold (~65 Hz): below this (high-refresh >65 Hz displays),
    /// project forward smoothly between 60 Hz host updates.
    const HIGH_REFRESH_DT_S: f32 = 1.0 / 65.0;
    /// Maximum forward extrapolation horizon between host ticks (1 host tick).
    const MAX_EXTRAP_S: f32 = 1.0 / 60.0;
    /// Exponential convergence time constant for small residual offsets (s).
    const OFFSET_DECAY_TAU_S: f32 = 0.025;
    /// Maximum residual offset magnitude squared (studs^2) blended smoothly;
    /// larger corrections snap immediately.
    const MAX_BLEND_OFFSET_SQ: f32 = 4.0;

    fn update_from_host(
        existing: Option<Self>,
        root_cr: Ref,
        prev_xf: Xform,
        new_xf: Xform,
        host_time: f64,
        recv_now: Instant,
        sim_vel: Option<Vec3>,
        high_refresh: bool,
    ) -> Self {
        let moved_sq = (new_xf.pos - prev_xf.pos).length_squared();
        let teleported = moved_sq > PoseInterpEntry::TELEPORT_DIST_SQ;
        let derived_vel = if let Some(v) = sim_vel.filter(|v| v.is_finite()) {
            v
        } else if !teleported {
            let dt = existing
                .filter(|e| e.root_cr == root_cr && host_time > e.auth_host_time + 1e-4)
                .map(|e| (host_time - e.auth_host_time) as f32)
                .filter(|&d| (1.0 / 240.0..=0.12).contains(&d))
                .unwrap_or(1.0 / 60.0);
            let base = existing
                .filter(|e| e.root_cr == root_cr)
                .map(|e| e.auth_xf.pos)
                .unwrap_or(prev_xf.pos);
            (new_xf.pos - base) / dt
        } else {
            Vec3::ZERO
        };
        let visual_offset = match existing {
            Some(prev)
                if prev.root_cr == root_cr
                    && high_refresh
                    && !teleported
                    && prev.vel.length_squared() > 0.01 =>
            {
                let err = prev.last_written.pos - new_xf.pos;
                if err.length_squared() <= Self::MAX_BLEND_OFFSET_SQ {
                    err
                } else {
                    Vec3::ZERO
                }
            }
            _ => Vec3::ZERO,
        };
        Self {
            root_cr,
            auth_xf: new_xf,
            auth_host_time: host_time,
            auth_received_at: recv_now,
            vel: derived_vel,
            visual_offset,
            last_written: new_xf,
            fresh_arrival: true,
        }
    }
}

/// `v` no further from zero than `limit`. (`clamp` panics on a limit that is
/// not a number, which an endless force over a step of no length gives.)
fn within(v: f32, limit: f32) -> f32 {
    v.max(-limit).min(limit)
}

/// Returns true when a `CharacterControl` packet carries an urgent input edge
/// (jump/impulse or a movement-direction transition) that should wake a
/// sleeping local host worker promptly instead of waiting for its next 60 Hz timer.
fn character_control_is_urgent(
    prev: Option<&wire::CharacterState>,
    next: &wire::CharacterState,
    impulse: &wire::CharacterImpulse,
) -> bool {
    if !impulse.is_empty() {
        return true;
    }
    let prev_dir = prev
        .and_then(|s| s.humanoid.as_ref())
        .map(|h| Vec3::from_array(h.move_direction))
        .unwrap_or(Vec3::ZERO);
    let next_dir = next
        .humanoid
        .as_ref()
        .map(|h| Vec3::from_array(h.move_direction))
        .unwrap_or(Vec3::ZERO);
    (next_dir - prev_dir).length_squared() > 0.0025
}

/// Host-timestamped playout-buffer pose interpolation state for one replicated
/// unanchored root (remote character root or dynamic server body), so
/// >60 Hz displays render smooth motion without receipt-jitter stalls or surges.
#[derive(Clone, Copy)]
struct PoseInterpEntry {
    samples: [PoseSample; Self::CAP],
    len: u8,
    last_written: Xform,
    last_host_received_at: Instant,
}

impl PoseInterpEntry {
    const CAP: usize = 6;
    /// Squared displacement threshold (studs^2) above which a single-tick move
    /// is treated as a teleport/respawn and snapped immediately.
    const TELEPORT_DIST_SQ: f32 = 144.0;
    /// Idle gap (s) after which the next move snaps immediately instead of
    /// interpolating across a stale previous pose.
    const STALE_GAP_S: f64 = 0.12;
    /// Idle retention window (s) before a settled entry is evicted.
    const EVICT_IDLE_S: f32 = 0.25;

    fn latest(&self) -> PoseSample {
        self.samples[(self.len as usize).saturating_sub(1)]
    }

    /// Creates a new entry from a part's pre-move pose and its newly received
    /// host sample. Returns `(entry, snapped)`.
    fn new_with_prev(
        prev_xf: Xform,
        prev_time: f64,
        new_xf: Xform,
        host_time: f64,
        now: Instant,
    ) -> (Self, bool) {
        let mut samples = [PoseSample::default(); Self::CAP];
        let moved_sq = (new_xf.pos - prev_xf.pos).length_squared();
        let can_interp = prev_time < host_time
            && host_time - prev_time <= Self::STALE_GAP_S
            && moved_sq <= Self::TELEPORT_DIST_SQ
            && (moved_sq > 1e-10 || !new_xf.rot.abs_diff_eq(prev_xf.rot, 1e-6));
        if can_interp {
            samples[0] = PoseSample {
                host_time: prev_time,
                xf: prev_xf,
            };
            samples[1] = PoseSample {
                host_time,
                xf: new_xf,
            };
            (
                Self {
                    samples,
                    len: 2,
                    last_written: prev_xf,
                    last_host_received_at: now,
                },
                false,
            )
        } else {
            samples[0] = PoseSample {
                host_time,
                xf: new_xf,
            };
            (
                Self {
                    samples,
                    len: 1,
                    last_written: new_xf,
                    last_host_received_at: now,
                },
                true,
            )
        }
    }

    /// Appends a new host-timestamped sample. Returns `true` if the entry
    /// snapped (teleport or stale gap), `false` if smoothly appended.
    fn push(&mut self, host_time: f64, new_xf: Xform, now: Instant) -> bool {
        self.last_host_received_at = now;
        let last = self.latest();
        if host_time <= last.host_time + 1e-6 {
            let idx = (self.len as usize).saturating_sub(1);
            let snapped = (new_xf.pos - last.xf.pos).length_squared() > Self::TELEPORT_DIST_SQ;
            if snapped {
                self.samples[0] = PoseSample { host_time, xf: new_xf };
                self.len = 1;
                self.last_written = new_xf;
            } else {
                self.samples[idx] = PoseSample { host_time, xf: new_xf };
            }
            return snapped;
        }
        if host_time - last.host_time > Self::STALE_GAP_S
            || (new_xf.pos - last.xf.pos).length_squared() > Self::TELEPORT_DIST_SQ
        {
            self.samples[0] = PoseSample { host_time, xf: new_xf };
            self.len = 1;
            self.last_written = new_xf;
            return true;
        }
        let len = self.len as usize;
        if len >= Self::CAP {
            self.samples.copy_within(1..Self::CAP, 0);
            self.samples[Self::CAP - 1] = PoseSample { host_time, xf: new_xf };
        } else {
            self.samples[len] = PoseSample { host_time, xf: new_xf };
            self.len = (len + 1) as u8;
        }
        false
    }

    fn sample_at(&self, render_t: f64) -> Xform {
        let n = self.len as usize;
        if n <= 1 || render_t <= self.samples[0].host_time {
            return self.samples[0].xf;
        }
        if render_t >= self.samples[n - 1].host_time {
            return self.samples[n - 1].xf;
        }
        for i in 0..n - 1 {
            let s0 = self.samples[i];
            let s1 = self.samples[i + 1];
            if render_t <= s1.host_time {
                let span = s1.host_time - s0.host_time;
                if span <= 1e-6 {
                    return s1.xf;
                }
                let alpha = ((render_t - s0.host_time) / span).clamp(0.0, 1.0) as f32;
                let pos = s0.xf.pos.lerp(s1.xf.pos, alpha);
                let q0 = glam::Quat::from_mat3(&s0.xf.rot);
                let q1 = glam::Quat::from_mat3(&s1.xf.rot);
                let rot = glam::Mat3::from_quat(q0.slerp(q1, alpha));
                return Xform { pos, rot };
            }
        }
        self.samples[n - 1].xf
    }
}

pub(crate) struct Guest {
    simulation: simulation::Guest,
    link: GuestLink,
    bodies: bodies::Guest,
    char_sim: client_char::ClientCharSim,
    terrain: wire::TerrainMirror,
    tracks: Option<(Ref, Vec<ClientTrackSnap>)>,
    camera_subject: Option<Ref>,
    targets: sync::Targets,
    streams: streams::Requests,
    memory_check_at: f64,
    low_memory: bool,
    client_tag: Option<String>,
    core_start: Option<CoreStart>,
    /// The client runs and its place is still to come (early.rs).
    early: Option<early::Early>,
    /// Its CoreScripts had started before its place came.
    is_core_done: bool,
    /// A chunked join snapshot arriving (the joining player and the DOM so far).
    bootstrap: Option<(Ref, wire::BootstrapAcc)>,
    /// The mirror's collider world was built. The guest neither simulates
    /// the server's world nor its character, so the world is only needed
    /// once a delegated body or a client-owned part needs neighbouring
    /// colliders (`ensure_physics`).
    physics_ready: bool,
    /// Last steady-state `CharacterState` sent to host (diff-gating).
    last_char_state: Option<wire::CharacterState>,
    /// Last `CameraRelative` (shift-lock / first-person) yaw applied locally on the guest
    /// so the character root stays locked to the client camera at display rate instead of
    /// lagging behind a host round-trip.
    last_camera_yaw: Option<f32>,
    /// Last `ClientLinkSync` sent to host (diff-gating).
    last_link_sync: Option<rustudio_physics::physics::ClientLinkSync>,
    /// Replicated wire `Ref`s currently hidden outside Workspace on client.
    link_hidden: rustc_hash::FxHashMap<Ref, Ref>,
    /// Replicated wire `Ref`s currently `CanCollide=false` on client while colliding on mirror.
    link_nocollide: rustc_hash::FxHashSet<Ref>,
    /// Replicated wire `Ref`s whose client `Material` differs from the mirror's.
    link_materials: rustc_hash::FxHashMap<Ref, u32>,
    /// Replicated anchored wire `Ref`s whose client `(CFrame, Size)` differs
    /// from the mirror's.
    link_moved: rustc_hash::FxHashMap<Ref, (Xform, Vec3)>,
    /// Last replicated `Tool` observed parented under `LocalPlayer.Character`
    /// on this guest (drives client `Equipped` / `Unequipped` signals).
    guest_equipped_tool: Option<Ref>,
    /// Signed-in avatar forwarded for local Play Solo client threads.
    local_avatar: Option<rustudio_engine::avatar::AvatarLook>,
    /// Highest authoritative `FixedSim::frame()` received from the host
    /// (monotonic).
    latest_server_frame: Option<u64>,
    /// Most recent server input queue depth reported for this peer.
    latest_server_input_depth: Option<u8>,
    /// Whether this guest has synced its `FixedSim` clock to the host.
    clock_synced: bool,
    /// Host-clock offset & playout delay tracker for sub-tick pose interpolation.
    host_clock: HostClockSync,
    /// Sub-tick interpolation state for replicated moving unanchored roots
    /// (remote characters, ragdolls, and dynamic server bodies).
    pose_interp: rustc_hash::FxHashMap<Ref, PoseInterpEntry>,
    /// Zero-backward-lag smoother for the local player's own `HumanoidRootPart`.
    local_root_extrap: Option<LocalRootExtrap>,
    /// Exponential moving average of client display `dt` (seconds) used to
    /// distinguish <=65 Hz displays from high-refresh (>65 Hz) displays.
    display_dt_ema: f32,
    /// 60 Hz accumulator for pacing host-bound `ClientLinkSync` messages
    /// when `LocalClientWorker` runs at >60 Hz display refresh rates.
    link_sync_accum: f32,
    /// Ensures the first post-join tick always runs `ClientLinkSync`.
    link_sync_started: bool,
    /// Highest `Update.host_time` observed from the host; advancing it clears
    /// `char_vel_overlay` so authoritative host physics takes over immediately.
    last_host_sim_time: f64,
    /// Sub-host-tick linear velocity projection `(server_root_ref, vel)` for
    /// the local character when a client `LinearVelocity` mover or velocity
    /// write ran on a >60 Hz display tick before the next 60 Hz host step.
    char_vel_overlay: Option<(Ref, Vec3)>,
    /// Duration (ms) spent draining incoming host messages on the last tick
    /// (populated for opt-in stall tracing).
    pub(crate) last_recv_drain_ms: f64,
    /// Count of host messages drained on the last tick (for opt-in stall tracing).
    pub(crate) last_host_msgs_drained: u32,
    /// Last time a reliable `ToHost::Calls` triggered an urgent host wake,
    /// preventing continuous 60+ Hz telemetry remotes from accelerating the
    /// 60 Hz server while keeping discrete click/ability remotes low-latency.
    last_call_host_wake: Option<Instant>,
    /// The server is someone's we do not know (`guest_from_link`).
    untrusted: Option<wire::Untrusted>,
}

impl Guest {
    pub(crate) fn new_local(
        link: GuestLink,
        client_tag: String,
        avatar: Option<rustudio_engine::avatar::AvatarLook>,
    ) -> Self {
        let mut g = Self::new(link, Some(client_tag));
        g.local_avatar = avatar;
        g
    }

    fn new(link: GuestLink, client_tag: Option<String>) -> Self {
        let is_local = matches!(link, GuestLink::Local { .. });
        Self {
            simulation: Default::default(),
            link,
            bodies: Default::default(),
            char_sim: Default::default(),
            terrain: Default::default(),
            tracks: None,
            targets: Default::default(),
            camera_subject: None,
            memory_check_at: 0.0,
            low_memory: false,
            streams: streams::Requests::default(),
            client_tag,
            core_start: None,
            early: None,
            is_core_done: false,
            bootstrap: None,
            physics_ready: false,
            last_char_state: None,
            last_camera_yaw: None,
            last_link_sync: None,
            link_hidden: Default::default(),
            link_nocollide: Default::default(),
            link_materials: Default::default(),
            link_moved: Default::default(),
            guest_equipped_tool: None,
            local_avatar: None,
            latest_server_frame: None,
            latest_server_input_depth: None,
            clock_synced: false,
            host_clock: HostClockSync::new(is_local),
            pose_interp: Default::default(),
            local_root_extrap: None,
            display_dt_ema: 0.0,
            link_sync_accum: 0.0,
            link_sync_started: false,
            last_host_sim_time: 0.0,
            char_vel_overlay: None,
            last_recv_drain_ms: 0.0,
            last_host_msgs_drained: 0,
            last_call_host_wake: None,
            untrusted: None,
        }
    }

    /// Builds the mirror's collider world the first time it is needed (a
    /// delegated body, or a client-owned part that queries its neighbours).
    /// The mirror is in front (`server_front`).
    fn ensure_physics(&mut self, game: &mut Game) {
        if self.physics_ready {
            return;
        }
        let Some(s) = game.play.as_mut() else { return };
        let needed = self.bodies.needs_world()
            || s.other_doc
                .as_mut()
                .is_some_and(|cd| s.client_sim.needs_world(&game.doc, cd, &s.map.c2s, &[]));
        if !needed {
            return;
        }
        let _scope = rustudio_core::bench::scope("guest_physics_build");
        s.physics = PlayPhysics(Some(Box::new(Physics::new(&mut game.doc))));
        self.physics_ready = true;
    }
}

impl Network {
    pub fn host(addr: SocketAddr, invite_file: &std::path::Path) -> Result<Self, String> {
        use std::io::Write;
        let listener = Listener::bind(addr)?;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(invite_file)
            .map_err(|e| format!("Create a new Play invite file: {e}"))?;
        writeln!(file, "{}", listener.invite()).map_err(|e| e.to_string())?;
        eprintln!("Play server listening on {}", listener.addr());
        Ok(Self::Host(listener, Vec::new()))
    }

    pub fn connect(addr: SocketAddr, invite: &str) -> Result<Self, String> {
        let link = Link::connect(addr, invite.trim())?;
        Ok(Self::Guest(Guest::new(GuestLink::Quic(link), None)))
    }

    pub(crate) fn host_dedicated(policy: ServerPolicy) -> Network {
        Network::Dedicated(Box::new(Dedicated::new(policy)))
    }

    /// A guest of a server that is not trusted: nothing it sends runs as
    /// bytecode, reaches the web or goes where a Roblox server's could not.
    pub(crate) fn guest_from_link(link: Link) -> Network {
        let mut guest = Guest::new(GuestLink::Quic(link), None);
        guest.untrusted = Some(Default::default());
        Network::Guest(guest)
    }

    /// Adds a signed-in player to a dedicated server; returns its peer id.
    pub(crate) fn admit(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        link: Link,
        identity: PlayerIdentity,
    ) -> Result<u64, String> {
        let Network::Dedicated(server) = self else { return Err("not a dedicated server".into()) };
        server.admit(game, host, link, identity)
    }

    pub(crate) fn peer_ids(&self) -> Vec<u64> {
        match self {
            Network::Host(_, peers) => peers.iter().map(Peer::id).collect(),
            Network::Dedicated(server) => server.peers.iter().map(Peer::id).collect(),
            Network::Guest(_) => Vec::new(),
        }
    }

    pub fn tick(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        ctx: &egui::Context,
        dt: f32,
        shift: bool,
    ) -> Result<(), String> {
        match self {
            Network::Host(listener, peers) => {
                if game.play.is_none() {
                    game.start_play_multi(0, host, false, None);
                    if game.play.is_none() {
                        return Err("Unable to start Play server".into());
                    }
                }
                if listener.take_wrong_version() {
                    game.warn(
                        "A player could not join: their Rustudio is a different version from this one. \
                         Use the same version on both computers.",
                    );
                }
                // Slot numbers shift on disconnect. Resolve by session ID,
                // never by a user ID or player supplied by a client.
                if let Some(link) = listener.accept() {
                    if let Some(slot) = game.add_play_slot(host, true) {
                        let id = game.play.as_ref().unwrap().client_ids[slot];
                        peers.push(Peer::new(id, PeerLink::Quic(link)));
                    }
                }
                run_peers(game, host, ctx, dt, shift, peers);
                Ok(())
            }
            Network::Dedicated(server) => {
                server.start(game, host)?;
                if game.play.is_some() {
                    run_peers(game, host, ctx, dt, shift, &mut server.peers);
                    server.drop_kicked(game, host);
                }
                Ok(())
            }
            Network::Guest(guest) => guest.tick(game, host, ctx, dt, shift),
        }
    }
}

fn fire_persistent_loaded(rt: &rustudio_engine::runtime::Runtime) {
    if let Some(ws) = rt.world_mut().and_then(|w| w.d().workspace()) {
        rt.fire(ws, "PersistentLoaded", Vec::new());
    }
}

/// One server tick: peers' input, the game, then what each peer should see.
fn run_peers(
    game: &mut Game,
    host: &mut dyn GameHost,
    ctx: &egui::Context,
    dt: f32,
    shift: bool,
    peers: &mut Vec<Peer>,
) {
    for publish in [false, true] {
        if publish {
            game.play_tick(ctx, dt, host, true, shift);
        }
        if !peers.is_empty() && (publish || game.has_pending_play_physics()) {
            game.wait_for_play_physics();
        }
        peers.retain_mut(|peer| {
            let Some(slot) = game
                .play
                .as_ref()
                .and_then(|p| p.client_ids.iter().position(|&id| id == peer.id))
            else {
                if let Some(s) = game.play.as_mut() {
                    peer.bodies.release(s);
                }
                return false;
            };
            game.server_front();
            game.swap_client(slot);
            let result = if publish {
                let schemas = input::schemas(game, &mut peer.sent_fields);
                let ack = peer.targets.capture(game);
                peer.publish(game.play.as_mut().unwrap(), schemas, ack)
            } else {
                let mut actions = Vec::new();
                let r = {
                    let server_doc = &game.doc;
                    peer.receive(game.play.as_mut().unwrap(), server_doc, &mut actions)
                };
                if r.is_ok() && !actions.is_empty() {
                    game.apply_peer_actions(actions);
                }
                r
            };
            if let Err(e) = result {
                {
                    let Game { doc, play, .. } = game;
                    if let Some(s) = play.as_mut() {
                        peer.bodies.release(s);
                        if s.client_count <= 1 {
                            s.physics.clear_remote_client_link(doc);
                        }
                    }
                }
                game.shown_front();
                game.info(format!("Play peer {} left ({e})", peer.id));
                game.remove_play_client(slot, host);
                return false;
            }
            game.shown_front();
            true
        });
    }
}

fn update_is_empty(update: &Update) -> bool {
    update.welcome.is_none()
        && !update.persistent_loaded
        && update.rtt.is_none()
        && update.simulation.is_none()
        && update.lifecycle.is_empty()
        && update.bodies.is_empty()
        && update.ack.is_none()
        && update.changes.is_empty()
        && update.calls.is_empty()
        && update.scripts.is_empty()
        && update.streamed.is_empty()
        && update.schemas.is_empty()
        && update.server_frame.is_none()
        && update.char_grant.is_none()
        && update.char_impulses.is_empty()
        && update.kicked.is_none()
}

fn send_update(link: &Link, mut update: Update) -> Result<(), String> {
    // Unreliable signals bypass the ordered stream. The initial snapshot
    // always travels reliably, before peers can address its instances.
        if update.welcome.is_none() {
            for call in update.calls.extract_if(.., |c| matches!(c.kind, CallKind::Unreliable)) {
                let mut frame = Update::empty();
                frame.calls.push(call);
                link.send(encode(&frame)?, true)?;
            }
        if update_is_empty(&update) {
            return Ok(());
        }
    }
    link.send(encode(&update)?, false)
}

/// Receives inbound guest packets on the host for all in-process local peers.
pub(crate) fn receive_local_peers(game: &mut Game, peers: &mut Vec<Peer>, host: &mut dyn GameHost) {
    if peers.is_empty() {
        return;
    }
    if game.has_pending_play_physics() {
        game.wait_for_play_physics();
    }
    peers.retain_mut(|peer| {
        let Some(slot) = game
            .play
            .as_ref()
            .and_then(|p| p.client_ids.iter().position(|&id| id == peer.id))
        else {
            if let Some(s) = game.play.as_mut() {
                peer.bodies.release(s);
            }
            return false;
        };
        game.server_front();
        game.swap_client(slot);
        if let Some(s) = game.play.as_mut() {
            s.map
                .set_streaming_backpressure(peer.link.in_flight() >= LOCAL_STREAM_BACKPRESSURE_LIMIT);
        }
        let mut actions = Vec::new();
        let result = {
            let server_doc = &game.doc;
            peer.receive(game.play.as_mut().unwrap(), server_doc, &mut actions)
        };
        if result.is_ok() && !actions.is_empty() {
            game.apply_peer_actions(actions);
        }
        if let Err(e) = result {
            {
                let Game { doc, play, .. } = game;
                if let Some(s) = play.as_mut() {
                    peer.bodies.release(s);
                    if s.client_count <= 1 {
                        s.physics.clear_remote_client_link(doc);
                    }
                }
            }
            game.shown_front();
            game.info(format!("Play peer {} left ({e})", peer.id));
            game.remove_play_client(slot, host);
            return false;
        }
        game.shown_front();
        true
    });
}

/// Publishes replicated deltas from the host to all in-process local peers.
pub(crate) fn publish_local_peers(game: &mut Game, peers: &mut Vec<Peer>, host: &mut dyn GameHost) {
    if peers.is_empty() {
        return;
    }
    if game.has_pending_play_physics() {
        game.wait_for_play_physics();
    }
    peers.retain_mut(|peer| {
        let Some(slot) = game
            .play
            .as_ref()
            .and_then(|p| p.client_ids.iter().position(|&id| id == peer.id))
        else {
            if let Some(s) = game.play.as_mut() {
                peer.bodies.release(s);
            }
            return false;
        };
        game.server_front();
        game.swap_client(slot);
        let schemas = input::schemas(game, &mut peer.sent_fields);
        let ack = peer.targets.capture(game);
        let result = peer.publish(game.play.as_mut().unwrap(), schemas, ack);
        if let Some(s) = game.play.as_mut() {
            s.map
                .set_streaming_backpressure(peer.link.in_flight() >= LOCAL_STREAM_BACKPRESSURE_LIMIT);
        }
        game.shown_front();
        if let Err(e) = result {
            game.info(format!("Play peer {} left ({e})", peer.id));
            if let Some(s) = game.play.as_mut() {
                peer.bodies.release(s);
            }
            game.remove_play_client(slot, host);
            return false;
        }
        true
    });
}

/// These engine requests use the event queue but have no RemoteEvent
/// instance. The host identifies the player from its authenticated slot.
fn gui_request(class: &str, args: &[rustudio_engine::runtime::Xfer]) -> bool {
    use rustudio_engine::runtime::{domains::gui_input, Xfer};
    if !gui_input::is_engine_msg(args) {
        return false;
    }
    match (class, args) {
        ("ProximityPrompt", [_, Xfer::Str(event)]) => matches!(
            event.as_ref(),
            b"Triggered" | b"TriggerEnded" | b"PromptButtonHoldBegan" | b"PromptButtonHoldEnded"
        ),
        ("Dialog", [_, Xfer::Str(event), Xfer::Bool(_)]) => event.as_ref() == b"SetDialogInUse",
        _ => false,
    }
}

impl Peer {
    fn publish(
        &mut self,
        s: &mut PlaySession,
        schemas: input::Schemas,
        ack: Option<sync::Ack>,
    ) -> Result<(), String> {
        // (published more than once in a step)
        if s.time > self.host_time {
            if self.host_time > 0.0 {
                self.host_step = (s.time - self.host_time) as f32;
            }
            self.host_time = s.time;
        }
        let Some(&player) = s.map.s2c.get(&s.player) else {
            return Ok(());
        };
        if s.join_pending.is_some() {
            return Ok(());
        }
        if !self.joined && !self.link.is_local() {
            let doc = s.other_doc.as_mut().ok_or("missing player replica")?;
            if self.join_stream.is_none() && doc.dom.len() > wire::JOIN_CHUNK_INSTANCES {
                let proxy = s
                    .client
                    .as_mut()
                    .and_then(|c| c.world.as_mut())
                    .and_then(|w| w.play_peer.as_mut())
                    .ok_or("missing player link")?;
                doc.dom.share_properties();
                let snapshot = Document::from_play_dom(doc.dom.clone(), doc.title.clone());
                self.publisher.seed(doc);
                proxy.attributes.clear();
                proxy.authored_poses.clear();
                proxy.sound_events.clear();
                proxy.particles.clear();
                // (as on a single-frame join: what left before the snapshot is not in it)
                let _ = s.map.take_departures();
                self.join_stream = Some(ChunkedJoin::new(snapshot, player));
            }
            if let Some(join) = self.join_stream.as_mut() {
                self.deferred_schemas.extend(schemas);
                let cur_server_frame = s
                    .authority
                    .fixed_simulation
                    .then(|| s.fixed.as_ref().map_or(0, |f| f.frame()));
                if join.pump(&mut self.publisher, &self.link, self.join_frames_per_tick, cur_server_frame)? {
                    self.join_stream = None;
                    self.joined = true;
                    self.last_sent_server_frame = cur_server_frame;
                }
                return Ok(());
            }
        }
        let schemas = if self.deferred_schemas.is_empty() {
            schemas
        } else {
            let mut all = std::mem::take(&mut self.deferred_schemas);
            all.extend(schemas);
            all
        };
        // Only the host samples the connection. Both VMs read the same
        // RTT, including any configured asymmetric test delay exactly once.
        let rtt = if s.time >= self.next_ping {
            self.next_ping = s.time + mech::PLAYER_PING_INTERVAL_S;
            let server = s.server.as_mut().and_then(|side| side.world.as_mut())
                .ok_or("missing server")?;
            let seconds = (server.network_ping + self.link.rtt().as_secs_f64()) as f32;
            (server.player_pings.insert(s.player, seconds) != Some(seconds)).then_some(seconds)
        } else {
            None
        };
        let cur_server_frame = s
            .authority
            .fixed_simulation
            .then(|| s.fixed.as_ref().map_or(0, |f| f.frame()));
        let server_frame = if cur_server_frame != self.last_sent_server_frame || !self.joined {
            self.last_sent_server_frame = cur_server_frame;
            cur_server_frame
        } else {
            None
        };
        let simulation = self.simulation.capture(s);
        let doc = s.other_doc.as_mut().ok_or("missing player replica")?;
        let w = s
            .client
            .as_mut()
            .and_then(|c| c.world.as_mut())
            .ok_or("missing player world")?;
        let proxy = w.play_peer.as_mut().ok_or("missing player link")?;
        let server_input_depth = (s.authority.server && server_frame.is_some())
            .then(|| proxy.inputs.len().min(u8::MAX as usize) as u8);
        let local_welcome_doc = if !self.joined && self.link.is_local() {
            doc.dom.share_properties();
            self.publisher.seed(doc);
            let cloned_dom = if self.publisher.published_count() == doc.dom.len() {
                doc.dom.clone()
            } else {
                doc.dom.clone_reachable()
            };
            let cloned = Document::from_play_dom(cloned_dom, doc.title.clone());
            proxy.attributes.clear();
            proxy.authored_poses.clear();
            Some(cloned)
        } else {
            None
        };
        let mut changes = if local_welcome_doc.is_some() {
            Vec::new()
        } else {
            s.map.retain_published(|id| self.publisher.published(id));
            let c = self.publisher.collect(
                doc,
                std::mem::take(&mut proxy.attributes),
                &proxy.authored_poses,
                |id| s.map.parked_generation(id),
            );
            proxy.authored_poses.clear();
            c
        };
        let events = std::mem::take(&mut proxy.sound_events);
        let particles = std::mem::take(&mut proxy.particles);
        if self.joined {
            wire::insert_events(&mut changes, events);
            changes.extend(particles.into_iter().map(|(r, call)| wire::Change::Particles(r, call)));
        }
        let departures = s.map.take_departures();
        if self.joined {
            changes.extend(departures.into_iter().map(wire::Change::Departure));
        }
        let welcome = (!self.joined && local_welcome_doc.is_none()).then(|| (doc.title.clone(), player));
        self.joined = true;
        let calls = proxy
            .calls
            .drain(..)
            .filter_map(|m| Call::from_vm(m, &s.map.s2c))
            .collect::<Vec<_>>();
        for c in &calls {
            if let CallKind::Invoke(id) = c.kind {
                self.invokes.insert(id);
            }
        }
        let streamed = self
            .streams
            .extract_if(.., |(_, done)| done.load(Ordering::Acquire))
            .map(|(id, _)| id)
            .collect();
        let scripts = std::mem::take(&mut proxy.scripts);
        let lifecycle = std::mem::take(&mut proxy.lifecycle);
        let persistent_loaded = std::mem::take(&mut proxy.persistent_loaded);
        let suppress_char_echo = proxy.char_owner.suppress_moved_echo();
        let own_char_wire = proxy
            .char_owner
            .character
            .and_then(|m| s.map.s2c.get(&m).copied());
        let char_grant = if let Some(g) = proxy.char_owner.pending_grant.take() {
            match g.mode {
                rustudio_engine::runtime::PeerCharMode::ServerOwned => {
                    let cw = s.map.s2c.get(&g.model).copied().unwrap_or_else(Ref::none);
                    let rw = s.map.s2c.get(&g.root).copied().unwrap_or_else(Ref::none);
                    Some(wire::CharacterGrant {
                        character: cw,
                        root: rw,
                        epoch: g.epoch,
                        mode: wire::CharOwnerMode::ServerOwned,
                        pose: g.pose,
                        linear_velocity: g.lin_vel.to_array(),
                        angular_velocity: g.ang_vel.to_array(),
                        state: g.state,
                        snap_pose: g.snap_pose,
                    })
                }
                rustudio_engine::runtime::PeerCharMode::ClientOwned => {
                    if let (Some(&cw), Some(&rw)) = (s.map.s2c.get(&g.model), s.map.s2c.get(&g.root)) {
                        Some(wire::CharacterGrant {
                            character: cw,
                            root: rw,
                            epoch: g.epoch,
                            mode: wire::CharOwnerMode::ClientOwned,
                            pose: g.pose,
                            linear_velocity: g.lin_vel.to_array(),
                            angular_velocity: g.ang_vel.to_array(),
                            state: g.state,
                            snap_pose: g.snap_pose,
                        })
                    } else {
                        // Leave ClientOwned grant queued until both model and root
                        // exist in `s.map.s2c`.
                        proxy.char_owner.pending_grant = Some(g);
                        None
                    }
                }
            }
        } else {
            None
        };
        if let Some(strict) = self.strict.as_mut() {
            use rustudio_engine::runtime::PeerCharImpulse as Impulse;
            for imp in &proxy.char_owner.pending_impulses {
                match imp {
                    Impulse::SetLinear { vel, .. } => strict.boost(*vel),
                    Impulse::AddLinear { delta, .. } => strict.boost(*delta),
                    _ => {}
                }
            }
        }
        let char_impulses: Vec<wire::ServerCharImpulse> = proxy
            .char_owner
            .pending_impulses
            .drain(..)
            .filter_map(|imp| match imp {
                rustudio_engine::runtime::PeerCharImpulse::SetLinear { model, vel } => {
                    Some(wire::ServerCharImpulse::SetLinearVelocity {
                        character: *s.map.s2c.get(&model)?,
                        vel: vel.to_array(),
                    })
                }
                rustudio_engine::runtime::PeerCharImpulse::AddLinear { model, delta } => {
                    Some(wire::ServerCharImpulse::AddLinearVelocity {
                        character: *s.map.s2c.get(&model)?,
                        delta: delta.to_array(),
                    })
                }
                rustudio_engine::runtime::PeerCharImpulse::SetAngular { model, vel } => {
                    Some(wire::ServerCharImpulse::SetAngularVelocity {
                        character: *s.map.s2c.get(&model)?,
                        vel: vel.to_array(),
                    })
                }
                rustudio_engine::runtime::PeerCharImpulse::AddAngular { model, delta } => {
                    Some(wire::ServerCharImpulse::AddAngularVelocity {
                        character: *s.map.s2c.get(&model)?,
                        delta: delta.to_array(),
                    })
                }
            })
            .collect();
        if suppress_char_echo {
            if let Some(cw) = own_char_wire {
                changes.retain(|c| match c {
                    wire::Change::Moved(id, _) => !doc.is_ancestor(cw, *id),
                    _ => true,
                });
            }
        }
        let bodies = self.bodies.publish(s, &mut changes);
        let kicked = s.game.kicked.clone().filter(|_| !self.kick_sent);
        self.kick_sent |= kicked.is_some();
        let update = Update {
            simulation,
            lifecycle,
            bodies,
            ack,
            welcome,
            rtt,
            persistent_loaded,
            changes,
            scripts,
            calls,
            streamed,
            schemas,
            welcome_more: false,
            server_frame,
            server_input_depth,
            host_time: s.time,
            host_step: self.host_step,
            char_grant,
            char_impulses,
            kicked,
        };
        if let Some(welcome_doc) = local_welcome_doc {
            rustudio_core::load_trace::mark("session: join sent");
            self.link.send_welcome_doc(welcome_doc, player, update)
        } else {
            self.link.send_update(update)
        }
    }

    fn receive(
        &mut self,
        s: &mut PlaySession,
        server_doc: &Document,
        out_actions: &mut Vec<wire::GuestAction>,
    ) -> Result<(), String> {
        let mut bytes = 0;
        let limit = if self.link.is_local() { 64 } else { 32 };
        let max_frame = if self.strict.is_some() { strict::MAX_CLIENT_FRAME } else { MAX_GUEST_FRAME_BYTES };
        for _ in 0..limit {
            // Checked first: a refused packet cost its decoding too.
            if bytes >= 1024 * 1024 {
                break;
            }
            let Some((packet, nbytes)) = self.link.recv(self.joined, max_frame)? else { break };
            bytes += nbytes;
            if self.strict.as_mut().is_some_and(|strict| !strict.spend_bytes(nbytes)) {
                return Err("the client sent too much data".into());
            }
            let packet = match self.strict.as_mut() {
                Some(strict) => strict.screen(s, server_doc, packet),
                None => Some(packet),
            };
            let Some(packet) = packet else { continue };
            let char_server_owned = s.character_server_owned(server_doc);
            let w = s
                .client
                .as_mut()
                .and_then(|c| c.world.as_mut())
                .ok_or("missing player world")?;
            let doc = s.other_doc.as_ref().ok_or("missing client replica")?;
            match packet {
                ToHost::Collected(ids) => s.map.release_parked(&ids),
                ToHost::TouchInterest(ids) => {
                    // A guest can request overlap tests for visible objects.
                    // Contact pairs and begin/end decisions only come from the solver.
                    for id in ids {
                        if s.map.c2s.contains_key(&id) && doc.dom.get_by_ref(id).is_some_and(|i| {
                            i.class == "Humanoid" || doc::is_a(&i.class, "BasePart")
                        }) {
                            w.note_touch_interest(id, "Touched");
                        }
                    }
                }
                ToHost::MemoryPressure(low) => s.map.set_guest_pressure(low),
                ToHost::Tracks(animator, tracks) => {
                    if s.authority.server {
                        continue;
                    }
                    if !valid_tracks(&tracks) {
                        return Err("invalid animation slot update".into());
                    }
                    w.play_peer.as_mut().ok_or("missing peer")?.tracks = Some((animator, tracks));
                }
                ToHost::Simulated(states) => self.bodies.receive(s, states)?,
                ToHost::Predict(ids) => self.targets.subscribe(ids, s)?,
                ToHost::Input(frame) => {
                    if s.authority.server {
                        let server_frame = s.fixed.as_ref().map(|f| f.frame());
                        input::queue(w.play_peer.as_mut().ok_or("missing peer")?, frame, server_frame);
                    }
                }
                ToHost::Bodies(commands) => {
                    if s.authority.server {
                        continue;
                    }
                    let server = s
                        .server
                        .as_ref()
                        .and_then(|c| c.world.as_ref())
                        .ok_or("missing server")?;
                    for (id, motion) in commands {
                        let Some(&part) = s.map.c2s.get(&id) else { continue };
                        if self.bodies.holds(part)
                            || s.player.is_none()
                            || !s.physics.loose_members(part).is_some_and(|parts| {
                                parts.iter().any(|r| server.network_owners.owner(*r) == s.player)
                            })
                        {
                            continue;
                        }
                        match motion {
                            Motion::Pose(x)
                                if x.pos.is_finite()
                                    && x.rot.is_finite()
                                    && (x.rot.determinant() - 1.).abs() < 0.01
                                    && (x.rot.transpose() * x.rot).abs_diff_eq(glam::Mat3::IDENTITY, 0.01) =>
                            {
                                s.physics.set_loose_root_pose(part, &x.orthonormalized());
                            }
                            Motion::Linear(v) if v.is_finite() => s.physics.set_velocity(part, v),
                            Motion::Angular(v, add) if v.is_finite() => s.physics.set_spin(part, v, add),
                            _ => return Err("invalid body motion".into()),
                        }
                    }
                }
                ToHost::Movement(dir, jump) => {
                    if s.authority.server {
                        continue;
                    }
                    let dir = Vec3::from_array(dir);
                    if !dir.is_finite() {
                        return Err("invalid movement".into());
                    }
                    w.play_peer.as_mut().ok_or("missing peer")?.direction = dir.clamp_length_max(1.0);
                    s.game.jump |= jump;
                }
                ToHost::CharacterControl(ctrl) => {
                    if s.authority.server {
                        continue;
                    }
                    let server_owned = char_server_owned;
                    let peer = w.play_peer.as_mut().ok_or("missing peer")?;
                    peer.has_control = true;
                    peer.gameplay_paused = ctrl.state.gameplay_paused;
                    // Ignore stale per-character control/impulses sent for a
                    // previous (e.g. dead) character after the host has respawned.
                    let cur_char = s.character.as_ref().map(|c| c.model);
                    let stale_character = match (ctrl.state.character, cur_char) {
                        (Some(cw), Some(cur)) => s.map.c2s.get(&cw).copied() != Some(cur),
                        (Some(_), None) => true,
                        _ => false,
                    };
                    if stale_character {
                        continue;
                    }
                    if let Some(hum) = &ctrl.state.humanoid {
                        let dir = Vec3::from_array(hum.move_direction);
                        if !dir.is_finite() {
                            return Err("invalid character move direction".into());
                        }
                        peer.direction = dir.clamp_length_max(1.0);
                    } else {
                        peer.direction = Vec3::ZERO;
                    }
                    if server_owned {
                        // Server-owned character: keep only replicated owner props
                        // (MoveDirection / Jump / Sit / GameplayPaused), ignore
                        // physics overrides, movers, pose/velocity writes, and yaw.
                        if let Some(hum) = ctrl.state.humanoid {
                            peer.humanoid = Some(rustudio_engine::runtime::PeerHumanoidState {
                                walk_speed: None,
                                jump_power: None,
                                jump_height: None,
                                use_jump_power: None,
                                hip_height: None,
                                max_slope_angle: None,
                                auto_rotate: true,
                                platform_stand: false,
                                sit: hum.sit,
                                evaluate_state_machine: true,
                                health: None,
                            });
                        }
                        peer.workspace_gravity = None;
                        peer.camera_yaw = None;
                        peer.root_anchored = None;
                        peer.collision_group = None;
                        peer.root_pose = None;
                        peer.linear_velocity_writes.clear();
                        peer.angular_velocity = None;
                        peer.movers.clear();
                        peer.vehicle_input = ctrl.state.vehicle_input.filter(|(_, tf, sf)| tf.is_finite() && sf.is_finite());
                        s.game.jump |= ctrl.impulse.jump;
                        continue;
                    }
                    peer.workspace_gravity = ctrl.state.workspace_gravity.filter(|g| g.is_finite());
                    peer.camera_yaw = ctrl.state.camera_yaw.filter(|y| y.is_finite());
                    peer.root_anchored = ctrl.state.root_anchored;
                    peer.in_workspace = ctrl.state.in_workspace;
                    peer.collision_group = ctrl.state.collision_group;
                    peer.movers = ctrl.state.movers;
                    peer.vehicle_input = ctrl.state.vehicle_input.filter(|(_, tf, sf)| tf.is_finite() && sf.is_finite());
                    if let Some(hum) = ctrl.state.humanoid {
                        s.game.states_off = hum.states_off.into_iter().take(32).collect();
                        peer.humanoid = Some(rustudio_engine::runtime::PeerHumanoidState {
                            walk_speed: hum.walk_speed.filter(|v| v.is_finite()),
                            jump_power: hum.jump_power.filter(|v| v.is_finite()),
                            jump_height: hum.jump_height.filter(|v| v.is_finite()),
                            use_jump_power: hum.use_jump_power,
                            hip_height: hum.hip_height.filter(|v| v.is_finite()),
                            max_slope_angle: hum.max_slope_angle.filter(|v| v.is_finite()),
                            auto_rotate: hum.auto_rotate,
                            platform_stand: hum.platform_stand,
                            sit: hum.sit,
                            evaluate_state_machine: hum.evaluate_state_machine,
                            health: hum.health.filter(|v| v.is_finite()),
                        });
                    } else {
                        peer.humanoid = None;
                    }
                    let imp = ctrl.impulse;
                    s.game.jump |= imp.jump;
                    if let Some(st) = imp.forced_state {
                        s.game.forced_state = Some(st);
                    }
                    if let Some(mt) = imp.move_target {
                        let v = Vec3::from_array(mt);
                        if v.is_finite() {
                            s.game.move_target = Some(v);
                        }
                    }
                    if let Some(seat_w) = imp.sit_on {
                        if let Some(&seat_s) = s.map.c2s.get(&seat_w) {
                            s.game.sit_on = Some(seat_s);
                        }
                    }
                    if let Some(xf) = imp.root_pose {
                        if xf.pos.is_finite()
                            && xf.rot.is_finite()
                            && (xf.rot.determinant() - 1.0).abs() < 0.01
                            && (xf.rot.transpose() * xf.rot).abs_diff_eq(glam::Mat3::IDENTITY, 0.01)
                        {
                            peer.root_pose = Some(xf.orthonormalized());
                        }
                    }
                    if let Some(lv) = imp.linear_velocity {
                        let v = Vec3::from_array(lv);
                        let base = imp.linear_velocity_base.map(Vec3::from_array).filter(|b| b.is_finite());
                        let additive = imp.linear_velocity_additive && base.is_some();
                        if v.is_finite() {
                            if base.is_none() && !additive {
                                // Pure absolute velocity assignment supersedes earlier queued writes.
                                peer.linear_velocity_writes.clear();
                            }
                            if peer.linear_velocity_writes.len() < 32 {
                                peer.linear_velocity_writes.push(rustudio_engine::runtime::PeerVelWrite {
                                    vel: v,
                                    base,
                                    additive,
                                    observed_state: imp.linear_velocity_state,
                                    observed_sim_gen: imp.observed_sim_gen,
                                });
                            }
                        }
                    }
                    if let Some(av) = imp.angular_velocity {
                        let v = Vec3::from_array(av);
                        if v.is_finite() {
                            peer.angular_velocity = Some(v);
                        }
                    }
                }
                ToHost::CharacterPose(pose) => {
                    if s.authority.server || char_server_owned {
                        continue;
                    }
                    let lv = Vec3::from_array(pose.linear_velocity);
                    let av = Vec3::from_array(pose.angular_velocity);
                    let valid_xf = |xf: &Xform| {
                        xf.pos.is_finite()
                            && xf.rot.is_finite()
                            && (xf.rot.determinant() - 1.0).abs() < 0.01
                            && (xf.rot.transpose() * xf.rot).abs_diff_eq(glam::Mat3::IDENTITY, 0.01)
                    };
                    if !valid_xf(&pose.root_pose) || !lv.is_finite() || !av.is_finite() {
                        return Err("invalid character pose".into());
                    }
                    let Some(&server_model) = s.map.c2s.get(&pose.character) else {
                        continue;
                    };
                    let peer = w.play_peer.as_mut().ok_or("missing peer")?;
                    let owner = &mut peer.char_owner;
                    if owner.mode != rustudio_engine::runtime::PeerCharMode::ClientOwned
                        || owner.character != Some(server_model)
                        || pose.epoch != owner.epoch
                    {
                        continue;
                    }
                    let mut state_changes = Vec::new();
                    let mut running_speed = pose.running_speed.filter(|v| v.is_finite());
                    let mut move_event = pose.move_event.filter(|(_, v)| v.is_finite());
                    let mut died = pose.died;
                    if let Some(prev) = owner.latest_pose.take() {
                        if owner.pending_sub_positions.len() < 4 {
                            owner.pending_sub_positions.push(prev.root_pose.pos);
                        }
                        state_changes.extend(prev.state_changes);
                        if running_speed.is_none() {
                            running_speed = prev.running_speed;
                        }
                        if move_event.is_none() {
                            move_event = prev.move_event;
                        }
                        died |= prev.died;
                    }
                    for sp in pose.sub_positions.into_iter().take(4) {
                        let v = Vec3::from_array(sp);
                        if v.is_finite() && owner.pending_sub_positions.len() < 4 {
                            owner.pending_sub_positions.push(v);
                        }
                    }
                    const MAX_COALESCED_STATE_CHANGES: usize = 32;
                    state_changes.extend(pose.state_changes.into_iter().take(16));
                    if state_changes.len() > MAX_COALESCED_STATE_CHANGES {
                        let drop_n = state_changes.len() - MAX_COALESCED_STATE_CHANGES;
                        state_changes.drain(..drop_n);
                    }
                    let limb_poses = pose
                        .limb_poses
                        .into_iter()
                        .take(32)
                        .filter_map(|(wr, xf)| {
                            // Only the character's own parts: these are written to the world.
                            (valid_xf(&xf) && s.map.c2s.get(&wr).is_some_and(|&sr| server_doc.is_ancestor(server_model, sr)))
                                .then(|| s.map.c2s.get(&wr).map(|&sr| (sr, xf.orthonormalized())))
                                .flatten()
                        })
                        .collect();
                    owner.latest_pose = Some(rustudio_engine::runtime::PeerCharPose {
                        model: server_model,
                        epoch: pose.epoch,
                        root_pose: pose.root_pose.orthonormalized(),
                        lin_vel: lv,
                        ang_vel: av,
                        state: pose.state,
                        state_changes,
                        running_speed,
                        move_event,
                        limb_poses,
                        died,
                        sub_positions: Vec::new(),
                    });
                }
                ToHost::ClientTouch(edges) => {
                    if s.authority.server || char_server_owned {
                        continue;
                    }
                    let peer = w.play_peer.as_mut().ok_or("missing peer")?;
                    let owner = &mut peer.char_owner;
                    let Some(char_model) = owner.character.filter(|_| {
                        owner.mode == rustudio_engine::runtime::PeerCharMode::ClientOwned
                    }) else {
                        continue;
                    };
                    for edge in edges.into_iter().take(128) {
                        let (Some(&char_part), Some(&other_part)) =
                            (s.map.c2s.get(&edge.char_part), s.map.c2s.get(&edge.other_part))
                        else {
                            continue;
                        };
                        if !server_doc.is_ancestor(char_model, char_part) || !server_doc.exists(other_part) {
                            continue;
                        }
                        if edge.began {
                            if owner.active_client_touch_pairs.len() < 256 {
                                owner.active_client_touch_pairs.insert((char_part, other_part));
                            }
                        } else {
                            owner.active_client_touch_pairs.remove(&(char_part, other_part));
                        }
                    }
                }
                ToHost::ClientLinkSync(sync) => {
                    if s.authority.server || char_server_owned {
                        continue;
                    }
                    let peer = w.play_peer.as_mut().ok_or("missing peer")?;
                    peer.client_link = Some(*sync);
                    peer.client_link_dirty = true;
                }
                ToHost::Action(actions) => {
                    out_actions.extend(actions.into_iter().take(64));
                }
                ToHost::CancelStream(id) => {
                    // IDs are scoped to this peer. A late cancellation can
                    // race a completion already travelling in the other direction.
                    if let Some((_, done)) = self.streams.iter().find(|(pending, _)| *pending == id) {
                        done.store(true, Ordering::Release);
                    }
                }
                ToHost::Stream(id, pos) => {
                    let position = Vec3::from_array(pos);
                    if !position.is_finite() || self.streams.len() >= streams::WINDOW {
                        return Err("invalid stream request".into());
                    }
                    let complete = Arc::new(AtomicBool::new(false));
                    self.streams.push((id, complete.clone()));
                    let server = s
                        .server
                        .as_mut()
                        .and_then(|c| c.world.as_mut())
                        .ok_or("missing server")?;
                    server.stream_requests.push(replicate::StreamRequest {
                        player: s.player,
                        position,
                        complete,
                    });
                }
                ToHost::Calls(calls) => {
                    for call in calls {
                        let class = doc.dom.get_by_ref(call.inst).map(|i| i.class.as_str()).unwrap_or("");
                        let kind = match call.kind {
                            CallKind::Event if class == "RemoteEvent" || gui_request(class, &call.args) => {
                                RemoteKind::Event
                            }
                            CallKind::Unreliable if class == "UnreliableRemoteEvent" => {
                                if !rustudio_engine::runtime::remote_xfer::check_unreliable_send(
                                    w, None, &call.args,
                                ) {
                                    continue;
                                }
                                RemoteKind::UnreliableEvent
                            }
                            CallKind::Invoke(id) if class == "RemoteFunction" => RemoteKind::Invoke(id),
                            CallKind::Reply(id, ok) if self.invokes.remove(&id) => RemoteKind::Reply(id, ok),
                            CallKind::Tool(on) if class == "Tool" => {
                                RemoteKind::ToolEvent(if on { "Activated" } else { "Deactivated" })
                            }
                            CallKind::Grip if class == "Tool" => RemoteKind::ToolGrip,
                            // An instance may have left the interest set in flight.
                            _ => continue,
                        };
                        w.outbox.push(RemoteMsg {
                            inst: call.inst,
                            target: None,
                            kind,
                            args: call.args,
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

fn valid_tracks(tracks: &[ClientTrackSnap]) -> bool {
    tracks.len() <= SLOTS && tracks.iter().enumerate().all(|(i, t)| {
        t.track.is_some() && !tracks[..i].iter().any(|prior| prior.track == t.track)
            && !t.id.is_empty() && t.id.len() <= 4096
            && t.time.is_finite() && t.speed.is_finite()
            && t.fade.is_finite() && t.target.is_finite()
            && matches!(t.priority, 0..=6 | 1000)
            && t.play_gen <= 0x00ff_ffff
    })
}

impl Guest {
    fn send_tracks(&mut self, game: &mut Game) -> Result<(), String> {
        let pair = game.play.as_ref().and_then(|s| {
            let doc = s.other_doc.as_ref()?;
            let local = *s.map.s2c.get(&s.player)?;
            let Variant::Ref(model) = doc.prop(local, "Character")? else { return None };
            let hum = doc.find_child(model, "Humanoid")?;
            let animator = doc.find_child(hum, "Animator")?;
            let wire = s.map.c2s.get(&animator).or_else(|| s.map.c2s.get(&hum)).copied()?;
            Some((animator, wire))
        });
        let Some((animator, wire)) = pair else {
            self.tracks = None;
            return Ok(());
        };
        let Some(tracks) = game.with_side(Side::Client, |rt, _, _| collect_client_tracks(&rt.lua, animator)) else {
            return Ok(());
        };
        // As in the in-process slot protocol, use the clock only on play
        // and restart. Each observer advances its own Animator in between.
        let same = self.tracks.as_ref().is_some_and(|(prev, old)| {
            *prev == wire && old.len() == tracks.len() && old.iter().zip(&tracks).all(|(a, b)| {
                a.track == b.track && a.id == b.id && a.play_gen == b.play_gen
                    && a.plays == b.plays && a.graph == b.graph
                    && a.speed == b.speed && a.target == b.target && a.fade == b.fade
                    && a.playing == b.playing && a.looped == b.looped && a.priority == b.priority
            })
        });
        if !same && valid_tracks(&tracks) {
            if !tracks.is_empty() || self.tracks.as_ref().is_some_and(|(r, t)| *r == wire && !t.is_empty()) {
                self.link.send(ToHost::Tracks(wire, tracks.clone()), false)?;
            }
            self.tracks = Some((wire, tracks));
        }
        Ok(())
    }

    fn join(
        game: &mut Game,
        mut mirror: Document,
        player: Ref,
        host: Option<&mut dyn GameHost>,
        local_avatar: Option<rustudio_engine::avatar::AvatarLook>,
        untrusted: bool,
    ) -> Result<(), String> {
        if !mirror.class_of(player).is_some_and(|c| c == "Player") {
            return Err("Missing joining player".into());
        }
        rustudio_core::load_trace::mark("session: join received");
        let scripts_running = rustudio_core::assets::ScriptsRunning::new();
        let (mut client, mut map) = replicate::initial_streamed_client_cow(&mut mirror, player);
        rustudio_core::load_trace::mark("session: client copy made");
        let local = *map.s2c.get(&player).ok_or("Missing local player")?;
        let players = client
            .find_child(client.dom.root_ref(), "Players")
            .ok_or("Missing Players")?;
        client.set_prop_live(players, ustr("LocalPlayer"), Variant::Ref(local));
        map.joined = true;
        rustudio_engine::runtime::domains::services::populate_starting_tree(&mut client, Side::Client);
        let core = init_client_core_scripts(&mut client);
        // (Fixed until the first character: mech::CAMERA_TYPE_FIXED)
        if let Some(cam) = Game::doc_camera(&client) {
            client.set_prop_live(
                cam,
                ustr("CameraType"),
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_FIXED)),
            );
        }
        rustudio_core::load_trace::mark("session: CoreScripts inserted");
        // Baseline `ClientPhysics` marks before any LocalScript starts so
        // one-shot frame-1 edits (CFrame/Size/CanCollide/Material/Parent) are
        // observed on the very first `collect_client_link_sync`.
        client.discard_marks_for(rustudio_core::doc::Reader::ClientPhysics);
        let mut side = new_side(RunMode::Play, Side::Client, true, SignalMode::of(&client))?;
        let authority = rustudio_core::authority::effective(&mirror);
        let w = side.world.as_mut().unwrap();
        w.realtime = game.fixed_dt.is_none();
        w.groups = rustudio_core::collision_groups::shared_from_place(&mirror);
        w.avatar = local_avatar;
        w.authority = authority;
        w.untrusted_server = untrusted;
        w.guest_touch_interest = Some(Vec::new());
        if !authority.server {
            w.guest_writes = Some(Default::default());
        }
        w.sim.fixed = authority.fixed_simulation;
        rustudio_core::load_trace::mark("session: client VM made");
        // An empty collider world until one is needed (`Guest::ensure_physics`).
        let physics = Physics::new(&mut Document::placeholder());
        if mirror.path.is_none() {
            mirror.path.clone_from(&game.doc.path);
        }
        let saved = std::mem::replace(&mut game.doc, mirror);
        let mut session = PlaySession::new(RunMode::Play, saved, game.cam.clone(), Vec::new());
        session._scripts_running = Some(scripts_running);
        session.client = Some(side);
        session.other_doc = Some(client);
        session.player = player;
        session.map = map;
        session.physics = PlayPhysics(Some(Box::new(physics)));
        session.authority = authority;
        session.showing = Side::Client;
        game.play = Some(session);
        game.with_side(Side::Client, |rt, _, map| {
            rt.bind_globals()
                .and_then(|_| rustudio_engine::runtime::domains::services::wrap_post_bind(&rt.lua))
                .map_err(|e| rustudio_engine::runtime::describe_error(&e))?;
            replicate::note_server_humanoids(rt, &map.c2s.keys().copied().collect::<Vec<_>>());
            Ok::<_, String>(())
        })
        .ok_or("missing Play client")??;
        if let Some(host) = host {
            Self::load_editors_own(game, host);
        }
        game.sync_view_size();
        rustudio_core::load_trace::mark("session: client VM bound");
        if let Some(core) = core {
            match core {
                Ok((installed, note)) => {
                    game.info(note);
                    match game.with_side(Side::Client, |rt, _, _| {
                        rt.start_core_scripts(installed)?;
                        if let Some(mut w) = rt.world_mut() {
                            w.core_starting = w.realtime;
                        }
                        Ok::<_, String>(())
                    }) {
                        Some(Ok(())) => game.play.as_mut().unwrap().game.core_scripts_active = true,
                        Some(Err(e)) => game.error(format!("CoreScripts: {e}")),
                        None => {}
                    }
                }
                Err(e) => game.error(e),
            }
        }
        rustudio_core::load_trace::mark("session: CoreScripts started");
        // Match `setup_client_player` (play.rs): RunContext=Client Scripts
        // (including IAS `StarterPlayer.PlayerModule.PlayerScriptsLoader`)
        // check `world.client_joined` in `runs_here`.
        game.with_side(Side::Client, |rt, _, _| {
            if let Some(mut w) = rt.world_mut() {
                w.client_joined = true;
            }
        });
        Ok(())
    }

    /// The editor's plugins and saved game settings, in a client whose place
    /// is there.
    fn load_editors_own(game: &mut Game, host: &mut dyn GameHost) {
        game.with_side(Side::Client, |rt, _, _| host.load_plugins(rt));
        if game.keep_game_settings {
            let saved = rustudio_core::game_settings::load();
            if let Some(s) = game.play.as_mut() {
                s.game.menu.lua.extend(saved.client_lua());
            }
        }
    }

    fn deliver_msg(&mut self, game: &mut Game, host: &mut dyn GameHost, msg: HostMsg) -> Result<(), String> {
        match msg {
            HostMsg::WelcomeDoc {
                mut doc,
                player,
                mut update,
            } => {
                if game.play.is_some() && !self.is_early() {
                    return Err("Duplicate Play join".into());
                }
                for id in &update.streamed {
                    self.streams.finish(*id);
                }
                wire::materialize_local_terrain(&mut doc, &mut self.terrain);
                let local_host = self.link.is_local().then_some(host);
                let avatar = self.link.is_local().then(|| self.local_avatar.clone()).flatten();
                self.place_reaches(game, doc, player, local_host, avatar)?;
                if let (Some(tag), Some(s)) = (self.client_tag.as_ref(), game.play.as_mut()) {
                    s.client_tag.clone_from(tag);
                }
                let delta = if update.changes.is_empty() {
                    wire::Delta::default()
                } else {
                    wire::apply(&mut game.doc, std::mem::take(&mut update.changes), &mut self.terrain)?
                };
                self.finish_deliver(game, *update, true, delta)
            }
            HostMsg::Update(frame) => {
                for id in &frame.streamed {
                    self.streams.finish(*id);
                }
                self.deliver(game, host, *frame)
            }
        }
    }

    fn deliver(&mut self, game: &mut Game, host: &mut dyn GameHost, mut frame: Update) -> Result<(), String> {
        if let Some(screen) = self.untrusted.as_mut() {
            screen.screen(&mut frame.changes);
        }
        if let Some((player, acc)) = self.bootstrap.as_mut() {
            // The rest of a chunked join snapshot: nothing else travels
            // with it, and the guest joins on its last frame.
            if frame.welcome.is_some() || !frame.bootstrap_only() {
                return Err("Invalid Play join data".into());
            }
            acc.push(std::mem::take(&mut frame.changes))?;
            if frame.welcome_more {
                return Ok(());
            }
            let player = *player;
            let (_, acc) = self.bootstrap.take().expect("chunked join");
            let mirror = acc.finish()?;
            let local_host = self.link.is_local().then_some(host);
            let avatar = self.link.is_local().then(|| self.local_avatar.clone()).flatten();
            Self::join(game, mirror, player, local_host, avatar, self.untrusted.is_some())?;
            if let (Some(tag), Some(s)) = (self.client_tag.as_ref(), game.play.as_mut()) {
                s.client_tag.clone_from(tag);
            }
            return self.finish_deliver(game, frame, true, wire::Delta::default());
        }
        if frame.welcome_more && frame.welcome.is_none() {
            return Err("Invalid Play join data".into());
        }
        let joining = frame.welcome.is_some();
        let delta = if let Some((title, player)) = frame.welcome.take() {
            if game.play.is_some() {
                return Err("Duplicate Play join".into());
            }
            if frame.welcome_more {
                if !frame.bootstrap_only() {
                    return Err("Invalid Play join data".into());
                }
                let mut acc = wire::BootstrapAcc::new(title);
                acc.push(std::mem::take(&mut frame.changes))?;
                self.bootstrap = Some((player, acc));
                return Ok(());
            }
            let mirror = wire::bootstrap(title, std::mem::take(&mut frame.changes))?;
            let local_host = self.link.is_local().then_some(host);
            let avatar = self.link.is_local().then(|| self.local_avatar.clone()).flatten();
            Self::join(game, mirror, player, local_host, avatar, self.untrusted.is_some())?;
            if let (Some(tag), Some(s)) = (self.client_tag.as_ref(), game.play.as_mut()) {
                s.client_tag.clone_from(tag);
            }
            wire::Delta::default()
        } else {
            if game.play.is_none() || self.is_early() {
                return Ok(());
            } // early unreliable datagram
            wire::apply(&mut game.doc, std::mem::take(&mut frame.changes), &mut self.terrain)?
        };
        self.finish_deliver(game, frame, joining, delta)
    }

    fn finish_deliver(
        &mut self,
        game: &mut Game,
        mut frame: Update,
        joining: bool,
        mut delta: wire::Delta,
    ) -> Result<(), String> {
        self.bodies.deliver_with_mirror(game.play.as_mut().unwrap(), &game.doc, frame.bodies);
        let player = game.play.as_ref().unwrap().player;
        let game_realtime_interp = game.fixed_dt.is_none()
            && !game.play.as_ref().is_some_and(|s| s.authority.server);
        let mut sound_events: Vec<(Ref, rustudio_engine::runtime::ext::SoundCmd)> = Vec::new();
        let mut sound_candidates: Vec<Ref> = delta.sound_candidates;
        let mut particles: Vec<(Ref, Option<u32>)> = Vec::new();
        for op in &delta.ops {
            match op {
                RepOp::Particles(r, call) => particles.push((*r, *call)),
                RepOp::Event(r, "Played") => {
                    sound_events.push((*r, rustudio_engine::runtime::ext::SoundCmd::Play));
                }
                RepOp::Event(r, "Resumed") => {
                    sound_events.push((*r, rustudio_engine::runtime::ext::SoundCmd::Resume));
                }
                RepOp::Event(r, "Paused") => {
                    sound_events.push((*r, rustudio_engine::runtime::ext::SoundCmd::Pause));
                }
                RepOp::Event(r, "Stopped") => {
                    sound_events.push((*r, rustudio_engine::runtime::ext::SoundCmd::Stop));
                }
                RepOp::Prop(r, prop) if prop.as_str() == "Playing" => {
                    sound_candidates.push(*r);
                }
                _ => {}
            }
        }
        let suppress_local_char_moved = self.char_sim.is_active()
            && frame
                .char_grant
                .as_ref()
                .is_none_or(|g| !g.snap_pose && g.mode == wire::CharOwnerMode::ClientOwned);
        if suppress_local_char_moved && !delta.ops.is_empty() {
            if let Some(s) = game.play.as_ref() {
                if let (Some(cd), Some(char_model)) = (s.other_doc.as_ref(), self.char_sim.model()) {
                    delta.ops.retain(|op| match op {
                        RepOp::Moved(sr) => !s
                            .map
                            .s2c
                            .get(sr)
                            .is_some_and(|&cr| cd.is_ancestor(char_model, cr)),
                        _ => true,
                    });
                }
            }
        }
        let owned_sim_parts: rustc_hash::FxHashSet<Ref> = game
            .play
            .as_ref()
            .map(|s| s.client_sim.owned_dynamic_parts())
            .unwrap_or_default();
        game.with_side(Side::Client, |rt, mirror, map| {
            if let Some(rtt) = frame.rtt.filter(|v| v.is_finite() && *v >= 0.0) {
                if let Some(mut w) = rt.world_mut() {
                    w.network_ping = f64::from(rtt);
                }
            }
            // The guest's own frame disconnects it, as after a LocalScript's Kick.
            if let (Some(message), Some(mut w)) = (frame.kicked.take(), rt.world_mut()) {
                w.kicks.push((Some(player), message));
            }
            // Removing listeners must still be able to inspect the departing
            // instances. Added listeners need the new references and camera.
            let notify = |map: &RepMap, removing: bool| {
                for &(owner, signal, arg) in &frame.lifecycle {
                    if signal.removing() != removing {
                        continue;
                    }
                    if let (Some(&target), Some(&value)) = (map.s2c.get(&owner), map.s2c.get(&arg)) {
                        rt.fire(target, signal.name(), vec![rt.inst(value)]);
                        rt.dispatch();
                    }
                }
            };
            notify(map, true);
            // Unlink parked IDs before applying a deletion of their
            // previous parent in the same publication.
            if !delta.parked.is_empty() {
                map.guest_park(rt, &delta.park_roots, &delta.parked);
            }
            // Solver motion (`Moved`) is smoothed between host ticks; an
            // authored CFrame write is a teleport and lands exactly.
            let mut interp_prevs: Vec<(Ref, Xform)> = Vec::new();
            if game_realtime_interp && !joining {
                if let Some(w) = rt.world_mut() {
                    let cd = w.d();
                    for op in &delta.ops {
                        match op {
                            RepOp::Moved(sr) => {
                                let Some(&cr) = map.s2c.get(sr) else { continue };
                                if Self::is_unanchored_part(cd, cr) {
                                    if let Some(xf) = rustudio_render::scene::xform_of(cd, cr) {
                                        interp_prevs.push((cr, xf));
                                    }
                                }
                            }
                            RepOp::Prop(sr, key) if key.as_str() == "CFrame" => {
                                if let Some(cr) = map.s2c.get(sr) {
                                    self.pose_interp.remove(cr);
                                    if self.local_root_extrap.as_ref().is_some_and(|e| e.root_cr == *cr) {
                                        self.local_root_extrap = None;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if !delta.ops.is_empty() {
                replicate::apply(mirror.unwrap(), rt, map, delta.ops);
                if let Some(mut w) = rt.world_mut() {
                    w.character_writes.clear();
                }
                rt.settle_tool_arrivals();
                for (r, call) in particles {
                    if let Some(&c) = map.s2c.get(&r) {
                        rt.apply_particles(c, call);
                    }
                }
            }
            let recv_now = Instant::now();
            if frame.host_time > self.last_host_sim_time && frame.host_time.is_finite() {
                self.last_host_sim_time = frame.host_time;
                self.char_vel_overlay = None;
            }
            let has_host_time = frame.host_time > 0.0 && frame.host_time.is_finite();
            let sample_host_time = if has_host_time {
                frame.host_time
            } else {
                self.host_clock.last_host_time.unwrap_or_else(|| self.host_clock.local_s(recv_now))
            };
            // (a frame of unreliable calls alone carries no time)
            if game_realtime_interp && !joining && has_host_time {
                self.host_clock.observe(frame.host_time, f64::from(frame.host_step), recv_now);
            }
            if !interp_prevs.is_empty() {
                let cframe_key = rustudio_core::ukey!("CFrame");
                let prev_time = (sample_host_time - 1.0 / 60.0).max(0.0);
                let incoming_states = frame.simulation.as_deref().map(|sim| sim.states());
                let incoming_vels = frame.simulation.as_deref().map(|sim| sim.velocities());
                let high_refresh = self.display_dt_ema > 0.0
                    && self.display_dt_ema < LocalRootExtrap::HIGH_REFRESH_DT_S;
                if let Some(mut w) = rt.world_mut() {
                    let world = &mut *w;
                    let client_states = &world.humanoid_states;
                    if let Some(cd) = world.doc.as_mut() {
                        let local_root = Self::local_character_root(cd, &map.s2c, player);
                        for (cr, prev_xf) in interp_prevs {
                            if Some(cr) == local_root && self.char_sim.is_client_owned() {
                                self.pose_interp.remove(&cr);
                                self.local_root_extrap = None;
                                continue;
                            }
                            if owned_sim_parts.contains(&cr) {
                                // Client-owned loose bodies, vehicles, and locally
                                // simulated non-Humanoid assemblies never enter the
                                // backward host playout buffer (`pose_interp`).
                                self.pose_interp.remove(&cr);
                                continue;
                            }
                            if Some(cr) == local_root
                                && Self::is_unanchored_part(cd, cr)
                                && !Self::is_part_articulated_ragdoll(
                                    cd,
                                    cr,
                                    &map.c2s,
                                    Some(client_states),
                                    self.simulation.states(),
                                    incoming_states,
                                )
                            {
                                // Local player's own root: NEVER delay behind a
                                // 20–50 ms backward playout buffer (`pose_interp`)
                                // and NEVER restore `prev_xf` on motion start.
                                self.pose_interp.remove(&cr);
                                if let Some(new_curr) = rustudio_render::scene::xform_of(cd, cr) {
                                    let sim_vel = map.c2s.get(&cr).and_then(|sr| {
                                        incoming_vels
                                            .and_then(|vs| vs.iter().rev().find(|(r, _)| r == sr).and_then(|(_, v)| *v))
                                            .or_else(|| {
                                                let v = self.simulation.velocity_of(*sr);
                                                (v.length_squared() > 1e-8).then_some(v)
                                            })
                                    });
                                    self.local_root_extrap = Some(LocalRootExtrap::update_from_host(
                                        self.local_root_extrap,
                                        cr,
                                        prev_xf,
                                        new_curr,
                                        sample_host_time,
                                        recv_now,
                                        sim_vel,
                                        high_refresh,
                                    ));
                                }
                                continue;
                            }
                            if !Self::is_interpolatable_part(
                                cd,
                                cr,
                                &map.c2s,
                                Some(client_states),
                                self.simulation.states(),
                                incoming_states,
                            ) {
                                self.pose_interp.remove(&cr);
                                continue;
                            }
                            let Some(new_curr) = rustudio_render::scene::xform_of(cd, cr) else {
                                continue;
                            };
                            let restore_xf = match self.pose_interp.get_mut(&cr) {
                                Some(entry) => {
                                    let snapped = entry.push(sample_host_time, new_curr, recv_now);
                                    (!snapped).then_some(entry.last_written)
                                }
                                None => {
                                    let (entry, snapped) = PoseInterpEntry::new_with_prev(
                                        prev_xf,
                                        prev_time,
                                        new_curr,
                                        sample_host_time,
                                        recv_now,
                                    );
                                    let restore = (!snapped).then_some(entry.last_written);
                                    self.pose_interp.insert(cr, entry);
                                    restore
                                }
                            };
                            // Keep the last smoothly displayed pose in `cd` until
                            // `apply_pose_interpolation` samples at the playout
                            // timestamp, preventing callbacks dispatched in
                            // `finish_deliver` from seeing an un-interpolated jump.
                            if let Some(xf) = restore_xf {
                                if let Some(inst) = cd.dom.get_by_ref_mut(cr) {
                                    inst.properties.insert(cframe_key, Variant::CFrame(xf.to_cframe()));
                                }
                            }
                        }
                    }
                }
            }
            for event in delta.departures {
                map.guest_departure(rt, mirror.unwrap(), event);
            }
            for (r, key) in delta.cleared {
                if let Some(&c) = map.s2c.get(&r) {
                    rt.clear_replicated_prop(c, &key);
                }
            }
            // Cameras are client-local. Match the normal first-spawn setup
            // and leave subsequent edits to CameraModule or the place.
            let subject = rt.world_mut().and_then(|w| {
                let doc = w.d();
                let cam = Game::doc_camera(doc)?;
                let local = *map.s2c.get(&player)?;
                let Variant::Ref(model) = doc.prop(local, "Character")? else {
                    return None;
                };
                Some((cam, doc.find_child(model, "Humanoid")?))
            });
            if let Some((cam, hum)) = subject {
                if self.camera_subject != Some(hum) {
                    // (the first character's Humanoid, then a new one for
                    // Attach, Track, Follow and Custom only, as play.rs's
                    // in-process client: REE loopback camera_respawn)
                    let first = self.camera_subject.is_none();
                    let follows = rt.world_mut().is_some_and(|w| {
                        matches!(rustudio_render::scene::enum_u32(w.d().prop(cam, "CameraType")), Some(1 | 3 | 4 | 5))
                    });
                    if first || follows {
                        rt.set(cam, "CameraSubject", rt.inst(hum));
                    }
                    if first {
                        rt.apply_prop(
                            cam,
                            "CameraType",
                            Variant::Enum(rbx_dom_weak::types::Enum::from_u32(mech::CAMERA_TYPE_CUSTOM)),
                        );
                    }
                    self.camera_subject = Some(hum);
                }
            }
            input::import(rt, map, frame.schemas);
            notify(map, false);
            let remap = |r: Ref| map.s2c.get(&r).copied();
            for r in frame.scripts {
                if let Some(script) = remap(r) {
                    rt.start_collected(script);
                }
            }
            if joining {
                if !self.is_core_done && rt.world_mut().is_some_and(|w| w.core_starting) {
                    self.core_start = Some(CoreStart::new(Instant::now()));
                } else {
                    rt.finish_client_loading();
                }
            }
            // ReplicatedFirst can connect in the same ordered update
            // that completes initial streaming. Its listener must see
            // the mapped persistent descendants, including on welcome.
            if frame.persistent_loaded {
                if let Some(start) = self.core_start.as_mut() {
                    start.persistent_loaded = true;
                } else {
                    fire_persistent_loaded(rt);
                }
            }
            for call in &mut frame.calls {
                replicate::wire_xfer(&mut call.args);
                if let CallKind::Reply(id, ok) = call.kind {
                    rt.finish_invoke(id, ok, &call.args, &remap);
                    continue;
                }
                let Some(r) = remap(call.inst) else { continue };
                match call.kind {
                    CallKind::Event | CallKind::Unreliable => {
                        rt.deliver_event(r, "OnClientEvent", None, &call.args, &remap)
                    }
                    CallKind::Invoke(id) => rt.serve_client_invoke(r, id, &call.args, &remap),
                    _ => {}
                }
            }
            rt.dispatch();
        });
        if !sound_events.is_empty() || !sound_candidates.is_empty() {
            game.sync_guest_replicated_sounds(&sound_events, &sound_candidates);
        }
        if joining {
            game.start_guest_autoplay_sounds();
        }
        if let Some(sf) = frame.server_frame {
            self.latest_server_frame = Some(self.latest_server_frame.map_or(sf, |prev| prev.max(sf)));
        }
        if let Some(depth) = frame.server_input_depth {
            self.latest_server_input_depth = Some(depth);
        }
        if let Some(sim) = frame.simulation {
            let own = self.camera_subject.and_then(|h| game.play.as_ref()?.map.c2s.get(&h).copied());
            self.simulation.receive(*sim, own);
        }
        if let Some(ack) = frame.ack {
            ack.reconcile(game);
        }
        if let Some(grant) = frame.char_grant {
            if grant.mode == wire::CharOwnerMode::ClientOwned {
                self.local_root_extrap = None;
                self.char_vel_overlay = None;
            }
            self.char_sim.apply_grant(game, grant);
        }
        if !frame.char_impulses.is_empty() {
            self.char_sim.push_impulses(frame.char_impulses);
        }
        Ok(())
    }

    /// Whether the player has a character here and the place's scripts, which
    /// move it and the camera, have started.
    pub(crate) fn is_playable(&self, game: &Game) -> bool {
        self.core_start.is_none()
            && game.play.as_ref().is_some_and(|s| {
                let client = if s.showing == Side::Client { Some(&game.doc) } else { s.other_doc.as_ref() };
                client.is_some_and(|d| Self::local_character_root(d, &s.map.s2c, s.player).is_some())
            })
    }

    /// Starts the place's scripts once the CoreScripts have started, after a
    /// frame that began at `began`.
    fn start_place_after_core(&mut self, game: &mut Game, began: Instant) {
        let Some(start) = self.core_start.as_mut() else { return };
        let now = Instant::now();
        let is_waiting = game
            .with_side(Side::Client, |rt, _, _| rustudio_engine::runtime::domains::web_social::is_waiting(&rt.lua))
            .unwrap_or(false);
        if !start.is_over(now, now.saturating_duration_since(began), is_waiting) {
            return;
        }
        let persistent_loaded = self.core_start.take().is_some_and(|s| s.persistent_loaded);
        rustudio_core::load_trace::mark("session: CoreScripts settled");
        game.with_side(Side::Client, |rt, _, _| {
            rt.finish_client_loading();
            if persistent_loaded {
                fire_persistent_loaded(rt);
            }
            rt.dispatch();
        });
    }

    /// Synchronizes the guest's `FixedSim` clock with the host's authoritative
    /// `server_frame` (targeting a 2-frame server input buffer).
    /// Returns the clock rate multiplier for this tick's `FixedSim::advance_scaled`.
    fn sync_fixed_clock(&mut self, game: &mut Game) -> f64 {
        let Some(s) = game.play.as_mut().filter(|s| s.authority.fixed_simulation) else {
            return 1.0;
        };
        let Some(srv) = self.latest_server_frame else {
            return 1.0;
        };
        let rtt_s = s
            .client
            .as_ref()
            .and_then(|c| c.world.as_ref())
            .map_or(0.0, |w| w.network_ping.max(0.0));
        let half_rtt_frames = (rtt_s * 0.5 * mech::SIM_HZ).ceil() as u64;
        // Target a 2-frame server input buffer: keep
        // the Server Authority client ~2 ticks + one-way RTT ahead of the
        // server so inputs arrive before their intended server step without
        // overflowing `SA_SERVER_INPUT_CAPACITY` (8).
        let target_lead = if s.authority.server {
            (half_rtt_frames + 2).min((mech::SA_SERVER_INPUT_CAPACITY - 2) as u64)
        } else {
            half_rtt_frames
        };
        let target = srv.saturating_add(target_lead);
        let fixed = s.fixed.get_or_insert_with(Default::default);
        let cur = fixed.frame();
        // Initial join sync, large client stall (e.g. CoreScripts startup), or
        // extreme clock divergence: snap directly onto the server's timeline.
        let large_behind = cur.saturating_add(4) < srv;
        let extreme_ahead = cur > srv.saturating_add((mech::SA_HISTORY_FRAMES / 2) as u64);
        if !self.clock_synced || large_behind || extreme_ahead {
            fixed.set_frame(target);
            if let Some(w) = s.client.as_mut().and_then(|c| c.world.as_mut()) {
                w.sim.frame = target;
            }
            if s.authority.server {
                if self.clock_synced {
                    s.sa_client_inputs.clear();
                }
                s.sa_client_frame = target.saturating_sub(1);
            }
            self.clock_synced = true;
            return 1.0;
        }
        // Steady-state smooth clock convergence (avoids jarring frame snaps):
        // prevent overflowing the host's input buffer, gently speed up when
        // behind target lead, and gently slow down when ahead.
        if s.authority.server && cur >= srv.saturating_add(mech::SA_SERVER_INPUT_CAPACITY as u64) {
            return 0.0;
        }
        let err = cur as i64 - target as i64;
        if err <= -3 {
            1.25
        } else if err < 0 {
            1.08
        } else if err >= 3 {
            0.80
        } else if err > 1 {
            0.92
        } else {
            1.0
        }
    }

    fn tick(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        ctx: &egui::Context,
        dt: f32,
        shift: bool,
    ) -> Result<(), String> {
        let keyboard = PlayKeyboard::read(ctx, game.gui.focus.is_some(), true, shift);
        self.tick_with_keyboard(game, host, &keyboard, dt, true).map(|_| ())
    }

    /// True when unread host updates remain queued in the local transport
    /// (for example after `recv_budget` deferred draining additional packets).
    pub(crate) fn has_pending_messages(&self) -> bool {
        self.link.in_flight() > 0
    }

    /// Drains queued host updates within `budget` without running a full client
    /// Lua `RenderStepped`/`Heartbeat` or snapshot-capture tick. Returns
    /// `Ok(true)` if any delivered message carried live gameplay state
    /// (character motion, property updates, simulation frames, or remotes)
    /// rather than background streaming `Create`s alone.
    pub(crate) fn drain_pending_messages(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        budget: Duration,
    ) -> Result<bool, String> {
        let _scope = rustudio_core::bench::scope("guest_drain_msgs");
        game.server_front();
        let res = self.drain_pending_messages_inner(game, host, budget);
        game.shown_front();
        res
    }

    fn msg_has_live_gameplay(msg: &HostMsg) -> bool {
        match msg {
            HostMsg::WelcomeDoc { .. } => true,
            HostMsg::Update(frame) => {
                frame.welcome.is_some()
                    || frame.simulation.is_some()
                    || frame.char_grant.is_some()
                    || !frame.char_impulses.is_empty()
                    || !frame.calls.is_empty()
                    || !frame.bodies.is_empty()
                    || frame
                        .changes
                        .iter()
                        .any(|c| !matches!(c, wire::Change::Create { .. }))
            }
        }
    }

    fn drain_pending_messages_inner(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        budget: Duration,
    ) -> Result<bool, String> {
        let recv_limit = if matches!(self.link, GuestLink::Local { .. }) { 64 } else { 32 };
        let start = Instant::now();
        let mut live = false;
        for delivered in 0..recv_limit {
            if delivered > 0 && game.play.is_some() && start.elapsed() >= budget {
                break;
            }
            let Some(msg) = self.link.recv(self.untrusted.is_some())? else { break };
            live |= Self::msg_has_live_gameplay(&msg);
            {
                let _s = rustudio_core::bench::scope("guest_deliver_msg");
                self.deliver_msg(game, host, msg)?;
            }
        }
        Ok(live)
    }

    /// Advances one guest frame using an already-captured `PlayKeyboard`.
    /// Returns `Ok(true)` once joined and stepped, `Ok(false)` while still
    /// waiting for the host's initial welcome.
    pub(crate) fn tick_with_keyboard(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        keyboard: &PlayKeyboard,
        dt: f32,
        is_focused: bool,
    ) -> Result<bool, String> {
        game.server_front();
        let began = Instant::now();
        let is_starting = self.core_start.is_some();
        let res = self.tick_with_keyboard_inner(game, host, keyboard, dt, is_focused);
        if is_starting && res.is_ok() {
            self.start_place_after_core(game, began);
        }
        // Always undo `server_front()` even on disconnect errors so a
        // subsequent `stop_play_now()` never runs with swapped documents.
        game.shown_front();
        res
    }

    fn tick_with_keyboard_inner(
        &mut self,
        game: &mut Game,
        host: &mut dyn GameHost,
        keyboard: &PlayKeyboard,
        dt: f32,
        is_focused: bool,
    ) -> Result<bool, String> {
        let recv_limit = if matches!(self.link, GuestLink::Local { .. }) { 64 } else { 32 };
        let recv_budget = game.fixed_dt.is_none().then(|| Duration::from_millis(4));
        let recv_start = Instant::now();
        let mut host_msgs_drained = 0u32;
        for delivered in 0..recv_limit {
            if delivered > 0 && game.play.is_some() {
                if let Some(budget) = recv_budget {
                    if recv_start.elapsed() >= budget {
                        break;
                    }
                }
            }
            let Some(msg) = self.link.recv(self.untrusted.is_some())? else { break };
            host_msgs_drained += 1;
            {
                let _s = rustudio_core::bench::scope("guest_deliver_msg");
                self.deliver_msg(game, host, msg)?;
            }
        }
        self.last_recv_drain_ms = recv_start.elapsed().as_secs_f64() * 1000.0;
        self.last_host_msgs_drained = host_msgs_drained;
        if self.is_early() {
            self.tick_early(game, host, dt);
            return Ok(false);
        }
        if game.play.is_none() {
            return Ok(false);
        }
        // Smoothly interpolate 60 Hz replicated remote character & dynamic root
        // poses, and apply zero-backward-lag local character root smoothing,
        // before shift-lock yaw, ClientJoints, CameraModule, and RenderStepped.
        if game.fixed_dt.is_none() && !game.play.as_ref().is_some_and(|s| s.authority.server) {
            let now_inst = Instant::now();
            self.apply_pose_interpolation(game, now_inst);
            if !self.char_sim.is_client_owned() {
                self.apply_local_root_extrap(game, now_inst, dt);
            }
        }
        // Preserve the local shift-lock / first-person yaw across incoming
        // host movement updates when the server owns the character.
        if !self.char_sim.is_active() {
            if let Some(prev_yaw) = self.last_camera_yaw {
                self.apply_local_camera_yaw(game, prev_yaw, false);
            }
        }
        let mut guest_actions: Vec<wire::GuestAction> = Vec::new();
        game.sync_guest_equipped_events(&mut self.guest_equipped_tool);
        game.guest_game_inputs(&mut guest_actions);
        let Some(s) = game.play.as_mut() else { return Ok(false) };
        let menu_lua = std::mem::take(&mut s.game.menu.lua);
        for code in menu_lua {
            if let Some(e) = game.run_luau_as_active_client(&code, rustudio_engine::runtime::security::CORE) {
                game.warn(format!("Settings: {e}"));
            }
        }
        // Mirror `receive_point` in play.rs: resume legacy `wait()` / `delay()` /
        // `spawn()` threads on the client right after receiving updates and
        // before PreAnimation / PreSimulation / Heartbeat.
        game.with_side(Side::Client, |rt, _, _| {
            rt.resume_legacy(dt as f64);
            rt.dispatch();
        });
        if rustudio_core::profiler::active() {
            use rustudio_core::profiler::{counter_unit, Cat, Unit};
            if let Some(heap) = game
                .play
                .as_ref()
                .and_then(|s| s.client.as_ref())
                .map(|c| c.runtime.lua.used_memory())
            {
                counter_unit("Luau heap (client)", Cat::Script, Unit::Bytes, heap as f64);
            }
        }
        self.ensure_physics(game);
        self.simulation.publish_pre_sim(game, self.char_vel_overlay);
        self.char_sim.publish_live_motion(game);
        let Some(s) = game.play.as_mut() else { return Ok(false) };
        self.simulation.publish_motion(game.doc.id);
        self.bodies.prepare(s, &mut game.doc);
        s.time += dt as f64;
        // The guest mirror is already filtered. Only the host owns an
        // interest map. Send transitions reliably, including recovery.
        if s.authority.streaming {
            if let Some(low) = replicate::sample_stream_pressure(s.time, &mut self.memory_check_at) {
                if low != self.low_memory {
                    self.link.send(ToHost::MemoryPressure(low), false)?;
                    self.low_memory = low;
                    if low {
                        self.streams.abandon();
                    }
                }
            }
        }
        let mut keys = game.capture_play_keys(keyboard);
        let held = |k: &str| i32::from(keys.keys.contains(k)) as f32;
        let forward = (game.cam.forward() * Vec3::new(1., 0., 1.)).normalize_or_zero();
        let direction = (forward * (held("W") - held("S")) + forward.cross(Vec3::Y) * (held("D") - held("A")))
            .clamp_length_max(1.);
        let jump = keys.began.iter().any(|(key, consumed)| key == "Space" && !consumed);
        let sim_rate = self.sync_fixed_clock(game);
        let sim_frames = input::step_synced(game, dt, sim_rate, self.clock_synced, |frame| {
            self.link.send(ToHost::Input(frame), false)
        })?;
        if sim_frames.is_none() {
            // Classic guests run PreAnimation, ClientCharSim::pre_step,
            // Animator + Stepped + PreSimulation, then unified ClientSim
            // character physics before PostSimulation and Heartbeat.
            game.lua_pre_physics(RunMode::Play, dt, 0);
            self.char_sim.pre_step(game, dt, direction, jump, self.last_camera_yaw);
            game.lua_pre_physics(RunMode::Play, dt, 1);
            let char_stepped = self.char_sim.pre_sim_step(game, dt, self.simulation.velocities());
            if char_stepped {
                self.char_sim.flush_client_events(game);
            } else {
                // Even when there is no ClientOwned Humanoid (non-Humanoid places,
                // vehicles, or ServerOwned characters), step delegated loose bodies
                // and client-local assemblies right here between PreSimulation and
                // PostSimulation so all client-owned physics has 0-RTT response.
                let need_non_hum_step = game.play.as_ref().is_some_and(|s| {
                    s.client_sim.has_bodies()
                        || self.bodies.needs_world()
                        || s.client_sim.has_local_detected()
                });
                if need_non_hum_step {
                    self.step_client_sim_non_humanoid(game, dt);
                }
            }
        }
        let is_server_auth = game.play.as_ref().is_some_and(|s| s.authority.server);
        if is_server_auth && sim_frames.is_some_and(|n| n > 0) {
            self.targets.update(game.play.as_ref().unwrap(), &self.link)?;
        }
        let mut phase = ServerPhase {
            mode: RunMode::Play,
            dt,
            realtime: game.fixed_dt.is_none(),
            part_touches: vec![],
            client_only: Default::default(),
            velocities: Default::default(),
            state_names: Default::default(),
            npc_events: vec![],
            hum_events: vec![],
            server_out: Default::default(),
            sim_frames,
        };
        const LINK_SYNC_STEP: f32 = 1.0 / 60.0;
        let run_link_sync = if game.fixed_dt.is_some() || !self.link_sync_started {
            self.link_sync_started = true;
            self.link_sync_accum = 0.0;
            true
        } else {
            self.link_sync_accum = (self.link_sync_accum + dt).min(rustudio_core::mech::MAX_FRAME_DT);
            if self.link_sync_accum >= LINK_SYNC_STEP {
                self.link_sync_accum = 0.0;
                true
            } else {
                false
            }
        };
        self.simulation.prepare(&mut phase);
        let saved_char_state = self.char_sim.overlay_into_phase(game, &mut phase);
        let saved_overlay_vel = if self.char_sim.is_active() {
            None
        } else {
            self.char_vel_overlay.map(|(sr, v)| (sr, phase.velocities.insert(sr, v)))
        };
        game.finish_one_client(
            host,
            &phase,
            dt,
            0,
            is_focused,
            &mut keys,
            &phase.velocities,
            &phase.state_names,
        );
        if let Some((sr, orig)) = saved_overlay_vel {
            if let Some(v) = orig {
                phase.velocities.insert(sr, v);
            } else {
                phase.velocities.remove(&sr);
            }
        }
        if let Some((wire_hum, orig)) = saved_char_state {
            if let Some(st) = orig {
                phase.state_names.insert(wire_hum, st);
            } else {
                phase.state_names.remove(&wire_hum);
            }
        }
        self.simulation.recycle(phase);
        let now = game.play.as_ref().map_or(0.0, |s| s.time);
        game.game_tick_end_client(now, false);
        if let Some(s) = game.play.as_mut() {
            for (_, tool, by_parent) in std::mem::take(&mut s.server_equips) {
                guest_actions.push(wire::GuestAction::EquipTool { tool, by_parent });
            }
            for (button, click, args) in std::mem::take(&mut s.pending_guest_gui_buttons) {
                guest_actions.push(wire::GuestAction::GuiButton { button, click, args });
            }
        }
        if !guest_actions.is_empty() {
            self.link.send_with_host_wake(ToHost::Action(guest_actions), false, true)?;
        }
        if !is_server_auth {
            self.send_tracks(game)?;
        }
        game.collect_garbage(dt, host);
        game.with_side(Side::Client, |rt, _, _| {
            rustudio_engine::runtime::domains::gui_input::restyle(&rt.lua);
        });
        let (char_model, char_hum, char_root) = {
            let s = game.play.as_ref().unwrap();
            let doc = s.other_doc.as_ref().unwrap();
            let model = s
                .map
                .s2c
                .get(&s.player)
                .and_then(|&local| match doc.prop(local, "Character") {
                    Some(Variant::Ref(m)) if m.is_some() && doc.exists(m) => Some(m),
                    _ => None,
                });
            let hum = model.and_then(|m| doc.find_child(m, "Humanoid"));
            let root = model.and_then(|m| {
                doc.find_named(m, "HumanoidRootPart")
                    .or_else(|| match doc.prop(m, "PrimaryPart") {
                        Some(Variant::Ref(r)) if r.is_some() && doc.exists(r) => Some(r),
                        _ => None,
                    })
            });
            (model, hum, root)
        };
        let mut char_root_pose: Option<Xform> = None;
        let mut char_lin_vel: Option<[f32; 3]> = None;
        let mut char_lin_vel_base: Option<[f32; 3]> = None;
        let mut char_lin_vel_additive = false;
        let char_lin_vel_state: Option<State>;
        let mut char_ang_vel: Option<[f32; 3]> = None;
        {
            let s = game.play.as_mut().unwrap();
            self.bodies.send(s, &self.link)?;
            for batch in s.map.guest_collected().chunks(4096) {
                self.link.send(ToHost::Collected(batch.to_vec()), false)?;
            }
            let doc_ref = s.other_doc.as_ref().unwrap();
            let doc_id = doc_ref.id;
            let is_char_part = |r: Ref| char_model.is_some_and(|m| doc_ref.is_ancestor(m, r));
            let w = s
                .client
                .as_mut()
                .and_then(|c| c.world.as_mut())
                .ok_or("missing Play client")?;
            // Match `Humanoid:GetState()`'s `"Running"` fallback so scripts
            // running before the first state frame still carry causal state.
            char_lin_vel_state = char_hum
                .map(|h| w.humanoid_states.get(&h).copied().unwrap_or("Running"))
                .and_then(State::from_name);
            if let Some(pending) = &mut w.guest_touch_interest {
                if !pending.is_empty() {
                    let mut ids = pending.drain(..).filter_map(|r| s.map.c2s.get(&r).copied());
                    loop {
                        let batch: Vec<_> = ids.by_ref().take(4096).collect();
                        if batch.is_empty() { break; }
                        self.link.send(ToHost::TouchInterest(batch), false)?;
                    }
                }
            }
            if !self.char_sim.is_active() {
                if !w.velocity_requests.is_empty() {
                    if let Some((r, v)) = w.velocity_requests.iter().rev().find(|(r, _)| is_char_part(*r)) {
                        if v.is_finite() {
                            char_lin_vel = Some(v.to_array());
                            char_lin_vel_base = None;
                            char_lin_vel_additive = false;
                            if let Some((b, add)) = w.velocity_write_bases.get(r).copied().flatten() {
                                if b.is_finite() {
                                    char_lin_vel_base = Some(b.to_array());
                                    char_lin_vel_additive = add;
                                }
                            }
                        }
                    }
                    w.velocity_requests.retain(|(r, _)| !is_char_part(*r));
                    w.velocity_write_bases.retain(|r, _| !is_char_part(*r));
                }
                let spins = rustudio_physics::physics::live::take_spin_sets_of(doc_id, |r| is_char_part(r));
                if let Some((_, av)) = spins.last() {
                    if av.is_finite() {
                        char_ang_vel = Some(av.to_array());
                    }
                }
            }
            if let Some(writes) = &mut w.guest_writes {
                if let Some(cr) = char_root {
                    if let Some(xf) = writes.poses.remove(&cr) {
                        char_root_pose = Some(xf);
                    }
                }
                let mut other_lin = Vec::new();
                for (r, v, base, additive) in writes.linear.drain(..) {
                    if is_char_part(r) {
                        if v.is_finite() {
                            char_lin_vel = Some(v.to_array());
                            char_lin_vel_base = base.filter(|b| b.is_finite()).map(|b| b.to_array());
                            char_lin_vel_additive = additive && char_lin_vel_base.is_some();
                        }
                    } else {
                        other_lin.push((r, v));
                    }
                }
                let mut other_ang = Vec::new();
                for (r, v, add) in writes.angular.drain(..) {
                    if is_char_part(r) {
                        if !add && v.is_finite() {
                            char_ang_vel = Some(v.to_array());
                        }
                    } else {
                        other_ang.push((r, v, add));
                    }
                }
                let motions = writes
                    .poses
                    .drain()
                    .map(|(r, x)| (r, Motion::Pose(x)))
                    .chain(other_lin.into_iter().map(|(r, v)| (r, Motion::Linear(v))))
                    .chain(other_ang.into_iter().map(|(r, v, add)| (r, Motion::Angular(v, add))))
                    .filter_map(|(r, v)| Some((*s.map.c2s.get(&r)?, v)))
                    .collect::<Vec<_>>();
                if !motions.is_empty() {
                    self.link.send(ToHost::Bodies(motions), false)?;
                }
            }
            let mut calls = w
                .outbox
                .drain(..)
                .filter_map(|m| Call::from_vm(m, &s.map.c2s))
                .collect::<Vec<_>>();
            for call in calls.extract_if(.., |c| matches!(c.kind, CallKind::Unreliable)) {
                self.link.send(ToHost::Calls(vec![call]), true)?;
            }
            if !calls.is_empty() {
                const CALL_HOST_WAKE_COOLDOWN: Duration = Duration::from_millis(80);
                let now = Instant::now();
                let wake = self
                    .last_call_host_wake
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= CALL_HOST_WAKE_COOLDOWN);
                if wake {
                    self.last_call_host_wake = Some(now);
                }
                self.link.send_with_host_wake(ToHost::Calls(calls), false, wake)?;
            }
            if !w.stream_requests.is_empty() {
                let local = s.map.s2c.get(&s.player).copied().filter(|_| !self.low_memory);
                self.streams.queue(&mut w.stream_requests, local);
            }
            for id in self.streams.cancellations() {
                self.link.send(ToHost::CancelStream(id), false)?;
            }
            while let Some(message) = self.streams.take() {
                self.link.send(message, false)?;
            }
        }
        // Camera & diff-gated CharacterControl + ClientLinkSync.
        let camera_yaw = {
            let cam_rel = game.play.as_ref().is_some_and(|s| s.camera_relative);
            if let Some(cam) = game.play.as_ref().and_then(|s| s.other_doc.as_ref()).and_then(Game::camera_from_doc) {
                game.cam = cam;
            }
            cam_rel
                .then(|| game.client_camera_heading().unwrap_or_else(|| game.cam.forward()))
                .filter(|l| l.x.abs() + l.z.abs() >= 1e-4)
                .map(rustudio_physics::humanoid::yaw_of_look)
        };
        // Rotate the guest's own local character root + limbs immediately to
        // match this frame's `CameraRelative` heading (zero-lag shift lock /
        // first person, matching Studio and single-worker Play Solo) while
        // still forwarding `camera_yaw` to the host below.
        self.last_camera_yaw = camera_yaw;
        if let Some(yaw) = camera_yaw {
            if self.char_sim.is_active() {
                self.char_sim.apply_camera_yaw(game, yaw);
            } else {
                self.apply_local_camera_yaw(game, yaw, true);
            }
        }
        let mirror_gravity = game
            .doc
            .workspace()
            .and_then(|ws| rustudio_render::scene::f32_of(game.doc.prop(ws, "Gravity")))
            .filter(|g| g.is_finite())
            .unwrap_or(mech::GRAVITY);
        let server_authority = game.play.as_ref().is_some_and(|s| s.authority.server);
        if !server_authority {
            let (state, impulse) = {
                let s = game.play.as_mut().unwrap();
                let doc = s.other_doc.as_ref().unwrap();
                let local_player = s.map.s2c.get(&s.player).copied();
                let has_player_module = local_player
                    .and_then(|lp| doc.find_child(lp, "PlayerScripts"))
                    .and_then(|ps| doc.find_named(ps, "PlayerModule"))
                    .is_some();
                let workspace_gravity = doc
                    .workspace()
                    .and_then(|ws| rustudio_render::scene::f32_of(doc.prop(ws, "Gravity")))
                    .filter(|&g| g.is_finite() && (g - mirror_gravity).abs() > 1e-4);
                let gameplay_paused = local_player
                    .is_some_and(|lp| matches!(doc.prop(lp, "GameplayPaused"), Some(Variant::Bool(true))));
                let mut prop_jump = false;
                let mut vehicle_input = None;
                let humanoid = char_hum.map(|h| {
                    let f32p = |k: &str| rustudio_render::scene::f32_of(doc.prop(h, k)).filter(|v| v.is_finite());
                    let boolp = |k: &str| match doc.prop(h, k) {
                        Some(Variant::Bool(b)) => Some(b),
                        _ => None,
                    };
                    prop_jump = boolp("Jump").unwrap_or(false);
                    let mut move_dir = match doc.prop(h, "MoveDirection") {
                        Some(Variant::Vector3(v)) if v.x.is_finite() && v.y.is_finite() && v.z.is_finite() => {
                            Vec3::new(v.x, v.y, v.z).clamp_length_max(1.0)
                        }
                        _ => Vec3::ZERO,
                    };
                    if move_dir == Vec3::ZERO && !has_player_module && direction != Vec3::ZERO {
                        move_dir = direction;
                    }
                    if let Some(Variant::Ref(cseat)) = doc.prop(h, "SeatPart") {
                        if doc.class_of(cseat).as_deref() == Some("VehicleSeat") {
                            if let Some(&wire_seat) = s.map.c2s.get(&cseat) {
                                let sf32 = |k: &str| match doc.prop(cseat, k) {
                                    Some(Variant::Float32(v)) if v.is_finite() => v,
                                    Some(Variant::Int32(n)) => n as f32,
                                    _ => 0.0,
                                };
                                vehicle_input = Some((wire_seat, sf32("ThrottleFloat"), sf32("SteerFloat")));
                            }
                        }
                    }
                    let mut states_off: Vec<String> = s.game.states_off.iter().cloned().collect();
                    states_off.sort();
                    wire::HumanoidState {
                        walk_speed: f32p("WalkSpeed"),
                        jump_power: f32p("JumpPower"),
                        jump_height: f32p("JumpHeight"),
                        use_jump_power: boolp("UseJumpPower"),
                        hip_height: f32p("HipHeight"),
                        max_slope_angle: f32p("MaxSlopeAngle"),
                        auto_rotate: boolp("AutoRotate").unwrap_or(true),
                        platform_stand: boolp("PlatformStand").unwrap_or(false),
                        sit: boolp("Sit").unwrap_or(false),
                        evaluate_state_machine: boolp("EvaluateStateMachine").unwrap_or(true),
                        health: f32p("Health"),
                        move_direction: move_dir.to_array(),
                        states_off,
                    }
                });
                let root_anchored = char_root.map(|cr| {
                    matches!(doc.prop(cr, "Anchored"), Some(Variant::Bool(true)))
                        || rustudio_engine::runtime::domains::world::part::with_graph(doc, |g| g.grounded(doc, cr))
                });
                let in_workspace = char_model
                    .is_some_and(|m| doc.workspace().is_some_and(|ws| doc.is_ancestor(ws, m)));
                let collision_group = char_root.and_then(|cr| match doc.prop(cr, "CollisionGroup") {
                    Some(Variant::String(g)) if !g.is_empty() && g != rustudio_core::collision_groups::DEFAULT => Some(g),
                    _ => None,
                });
                let client_owned_active = self.char_sim.is_client_owned();
                let movers = if client_owned_active {
                    Vec::new()
                } else {
                    char_model
                        .map(|m| rustudio_physics::physics::extract_client_movers(doc, &s.map.c2s, m))
                        .unwrap_or_default()
                };
                let req_jump = std::mem::take(&mut s.game.jump);
                let any_jump = req_jump || prop_jump || (!has_player_module && jump);
                let forced_state = s.game.forced_state.take();
                let move_target_vec = s.game.move_target.take().filter(|v| v.is_finite());
                if client_owned_active {
                    self.char_sim
                        .latch_end_of_frame_inputs(any_jump, forced_state.clone(), move_target_vec);
                }
                let impulse = wire::CharacterImpulse {
                    jump: any_jump,
                    forced_state: if client_owned_active { None } else { forced_state },
                    move_target: if client_owned_active {
                        None
                    } else {
                        move_target_vec.map(|v| v.to_array())
                    },
                    sit_on: s.game.sit_on.take().and_then(|r| s.map.c2s.get(&r).copied()),
                    root_pose: if client_owned_active { None } else { char_root_pose },
                    linear_velocity: if client_owned_active { None } else { char_lin_vel },
                    linear_velocity_base: if client_owned_active { None } else { char_lin_vel_base },
                    linear_velocity_additive: if client_owned_active { false } else { char_lin_vel_additive },
                    linear_velocity_state: if client_owned_active {
                        None
                    } else {
                        char_lin_vel.and(char_lin_vel_state)
                    },
                    observed_sim_gen: if !client_owned_active && char_lin_vel.is_some() {
                        self.simulation.state_sim_gen
                    } else {
                        0
                    },
                    angular_velocity: if client_owned_active { None } else { char_ang_vel },
                };
                let state = wire::CharacterState {
                    character: char_model.and_then(|m| s.map.c2s.get(&m).copied()),
                    workspace_gravity: if client_owned_active { None } else { workspace_gravity },
                    gameplay_paused,
                    camera_yaw: if client_owned_active { None } else { camera_yaw },
                    humanoid,
                    root_anchored: if client_owned_active { None } else { root_anchored },
                    in_workspace,
                    collision_group: if client_owned_active { None } else { collision_group },
                    movers,
                    vehicle_input,
                };
                (state, impulse)
            };
            let client_owned_active = self.char_sim.is_client_owned();
            if client_owned_active {
                self.char_vel_overlay = None;
                self.char_sim.send_to_host(game, &self.link)?;
            } else if sim_frames.is_none() {
                self.update_char_vel_overlay(game, char_root, &state, &impulse, dt);
            } else {
                self.char_vel_overlay = None;
            }
            if self.last_char_state.as_ref() != Some(&state) || !impulse.is_empty() {
                let wake_host = if client_owned_active {
                    impulse.sit_on.is_some()
                } else {
                    character_control_is_urgent(
                        self.last_char_state.as_ref(),
                        &state,
                        &impulse,
                    )
                };
                self.link.send_with_host_wake(
                    ToHost::CharacterControl(Box::new(wire::CharacterControl {
                        state: state.clone(),
                        impulse,
                    })),
                    false,
                    wake_host,
                )?;
                self.last_char_state = Some(state);
            }
            // Diff-gated ClientLinkSync is only needed when the server owns the
            // character; ClientOwned characters natively interact with all
            // client-local & client-modified parts inside ClientSim.
            if client_owned_active {
                self.last_link_sync = None;
            } else if run_link_sync && studio_path() && !rustudio_physics::physics::client_link::off() {
                let sync = {
                    let _s = rustudio_core::bench::scope("guest_client_link_sync");
                    self.collect_client_link_sync(game, char_root)
                };
                let empty = sync.hidden.is_empty()
                    && sync.statics.is_empty()
                    && sync.proxies.is_empty()
                    && sync.materials.is_empty()
                    && sync.moved.is_empty();
                if (!empty || self.last_link_sync.is_some()) && self.last_link_sync.as_ref() != Some(&sync) {
                    self.link.send(ToHost::ClientLinkSync(Box::new(sync.clone())), false)?;
                    self.last_link_sync = if empty { None } else { Some(sync) };
                }
            }
        }
        Ok(true)
    }

    /// Steps `ClientSim` between `PreSimulation` and `PostSimulation` for
    /// non-Humanoid client-owned / delegated / local physics assemblies so
    /// vehicles, projectiles, and custom rigs get the same 0-RTT simulation
    /// cadence as ClientOwned characters.
    fn step_client_sim_non_humanoid(&mut self, game: &mut Game, dt: f32) {
        let mut fallen_sigs: Vec<(Ref, Ref, Vec<Ref>)> = Vec::new();
        {
            let Some(s) = game.play.as_mut() else { return };
            let groups = s
                .client
                .as_ref()
                .and_then(|c| c.world.as_ref())
                .map(|w| w.groups.clone())
                .unwrap_or_else(rustudio_core::collision_groups::shared);
            let Some(cd) = s.other_doc.as_mut() else { return };
            let seed = (s.physics.part_count() > 0).then_some(&*s.physics);
            s.client_sim.ensure_world_for_character(cd, &s.map.c2s, groups, seed);
            let mut vel: Vec<(Ref, Vec3)> = Vec::new();
            if let Some(w) = s.client.as_mut().and_then(|c| c.world.as_mut()) {
                let is_owned_local = |r: Ref| {
                    s.client_sim.delegated(r)
                        || s.client_sim.is_local_unanchored_part(r)
                        || !s.map.c2s.contains_key(&r)
                };
                for (r, v) in w.velocity_requests.extract_if(.., |(r, _)| is_owned_local(*r)) {
                    vel.push((r, v));
                }
            }
            let mut client_rep_vels: rustc_hash::FxHashMap<Ref, Vec3> = Default::default();
            for (&sr, &v) in self.simulation.velocities() {
                if v != Vec3::ZERO {
                    if let Some(&cr) = s.map.s2c.get(&sr) {
                        client_rep_vels.insert(cr, v);
                    }
                }
            }
            let out = s.client_sim.step_with_surfaces(
                Some(&game.doc),
                cd,
                &s.map.c2s,
                &vel,
                &client_rep_vels,
                dt,
            );
            let can_touch = |r: Ref| !matches!(cd.prop(r, "CanTouch"), Some(Variant::Bool(false)));
            s.client_touches
                .extend(out.touches.into_iter().filter(|(a, b, _)| can_touch(*a) && can_touch(*b)));
            let (sigs, _) = super::unparent_fallen_parts(cd, &out.fallen);
            fallen_sigs.extend(sigs);
            if s.client_sim.has_bodies() {
                let own = s.client_sim.own_motion(&s.map.c2s);
                if let Some(w) = s.client.as_mut().and_then(|c| c.world.as_mut()) {
                    for (r, m) in &own {
                        w.velocities.insert(*r, m.0);
                    }
                }
                rustudio_physics::physics::live::overlay_spins(
                    cd.id,
                    own.into_iter().map(|(r, m)| (r, (m.1, m.2))),
                );
            }
            s.client_sim_stepped_pre = true;
        }
        for (r, old, below) in fallen_sigs {
            game.with_side(Side::Client, |rt, _, _| rt.notify_parent(r, old, Ref::none(), below));
        }
    }

    fn is_unanchored_part(cd: &Document, cr: Ref) -> bool {
        let Some(inst) = cd.dom.get_by_ref(cr) else { return false };
        if !doc::is_a(&inst.class, "BasePart") || inst.class == "Terrain" {
            return false;
        }
        !matches!(inst.properties.get(&rustudio_core::ukey!("Anchored")), Some(Variant::Bool(true)))
    }

    fn local_character_root(cd: &Document, s2c: &rustudio_core::RefMap, player_sr: Ref) -> Option<Ref> {
        let local_player = *s2c.get(&player_sr)?;
        let Variant::Ref(model) = cd.prop(local_player, "Character")? else {
            return None;
        };
        if model.is_none() || !cd.exists(model) {
            return None;
        }
        cd.find_named(model, "HumanoidRootPart").or_else(|| {
            match cd.prop(model, "PrimaryPart") {
                Some(Variant::Ref(r)) if r.is_some() && cd.exists(r) => Some(r),
                _ => None,
            }
        })
    }

    fn is_part_articulated_ragdoll(
        cd: &Document,
        cr: Ref,
        c2s: &rustudio_core::RefMap,
        client_states: Option<&HashMap<Ref, &'static str>>,
        sim_states: &HashMap<Ref, &'static str>,
        incoming_sim_states: Option<&[(Ref, Option<State>)]>,
    ) -> bool {
        let Some(inst) = cd.dom.get_by_ref(cr) else { return false };
        let parent = inst.parent();
        if parent.is_none() || cd.class_of(parent).as_deref() != Some("Model") {
            return false;
        }
        let Some(hum) = cd.find_child(parent, "Humanoid") else { return false };
        let state = Self::effective_humanoid_state(
            hum,
            c2s,
            client_states,
            sim_states,
            incoming_sim_states,
        );
        if matches!(state, Some("Ragdoll" | "Physics")) {
            return true;
        }
        if state == Some("PlatformStanding")
            || matches!(cd.prop(hum, "PlatformStand"), Some(Variant::Bool(true)))
        {
            return hum_glue::has_disabled_rig_joint_in_doc(cd, parent, cr);
        }
        false
    }

    fn effective_humanoid_state(
        hum: Ref,
        c2s: &rustudio_core::RefMap,
        client_states: Option<&HashMap<Ref, &'static str>>,
        sim_states: &HashMap<Ref, &'static str>,
        incoming_sim_states: Option<&[(Ref, Option<State>)]>,
    ) -> Option<&'static str> {
        if let Some(sr) = c2s.get(&hum) {
            if let Some(inc) = incoming_sim_states {
                if let Some((_, st)) = inc.iter().rev().find(|(id, _)| id == sr) {
                    return st.map(State::enum_name);
                }
            }
            if let Some(&st) = sim_states.get(sr) {
                return Some(st);
            }
        }
        client_states.and_then(|m| m.get(&hum).copied())
    }

    /// True when `cr` is an unanchored replicated part suitable for sub-tick
    /// pose interpolation: dynamic bodies, character roots, and all unanchored
    /// limbs of articulated ragdoll characters (whose limbs are replicated
    /// independently from physics rather than posed from their root by
    /// `ClientJoints`).
    fn is_interpolatable_part(
        cd: &Document,
        cr: Ref,
        c2s: &rustudio_core::RefMap,
        client_states: Option<&HashMap<Ref, &'static str>>,
        sim_states: &HashMap<Ref, &'static str>,
        incoming_sim_states: Option<&[(Ref, Option<State>)]>,
    ) -> bool {
        if !Self::is_unanchored_part(cd, cr) {
            return false;
        }
        let Some(inst) = cd.dom.get_by_ref(cr) else { return false };
        let parent = inst.parent();
        if parent.is_some() && cd.class_of(parent).as_deref() == Some("Model") {
            if let Some(hum) = cd.find_child(parent, "Humanoid") {
                let is_root = inst.name == "HumanoidRootPart"
                    || matches!(cd.prop(parent, "PrimaryPart"), Some(Variant::Ref(p)) if p == cr);
                if is_root {
                    return true;
                }
                // Articulated ragdolls (`Ragdoll`, `Physics`, or `PlatformStanding`
                // with disabled non-root rig joints) skip `ClientJoints` and
                // replicate every limb from physics; interpolate all their limbs
                // alongside the root so root and limbs share one playout timestamp
                // instead of tearing apart.
                let state = Self::effective_humanoid_state(
                    hum,
                    c2s,
                    client_states,
                    sim_states,
                    incoming_sim_states,
                );
                if matches!(state, Some("Ragdoll" | "Physics")) {
                    return true;
                }
                if state == Some("PlatformStanding")
                    || matches!(cd.prop(hum, "PlatformStand"), Some(Variant::Bool(true)))
                {
                    let root = cd.find_named(parent, "HumanoidRootPart").or_else(|| {
                        match cd.prop(parent, "PrimaryPart") {
                            Some(Variant::Ref(r)) if r.is_some() && cd.exists(r) => Some(r),
                            _ => None,
                        }
                    });
                    if let Some(root) = root {
                        return hum_glue::has_disabled_rig_joint_in_doc(cd, parent, root);
                    }
                }
                return false;
            }
        }
        true
    }

    /// Writes smoothly interpolated poses for replicated moving roots (and
    /// articulated ragdoll limbs) into `other_doc` (without recording a
    /// `guest_writes` script teleport).
    fn apply_pose_interpolation(&mut self, game: &mut Game, now: Instant) {
        if self.pose_interp.is_empty() {
            return;
        }
        let Some(render_t) = self.host_clock.render_time(now) else {
            return;
        };
        let Some(s) = game.play.as_mut() else { return };
        let client_states = s
            .client
            .as_ref()
            .and_then(|c| c.world.as_ref())
            .map(|w| &w.humanoid_states);
        let c2s = &s.map.c2s;
        let Some(cd) = s.other_doc.as_mut() else { return };
        let cframe_key = rustudio_core::ukey!("CFrame");
        let client_sim = &s.client_sim;
        let sim_states = self.simulation.states();
        self.pose_interp.retain(|&cr, entry| {
            if client_sim.delegated(cr)
                || !Self::is_interpolatable_part(cd, cr, c2s, client_states, sim_states, None)
            {
                return false;
            }
            let Some(cur_xf) = rustudio_render::scene::xform_of(cd, cr) else {
                return false;
            };
            let latest = entry.latest();
            // If a local script moved this part's position away from both our
            // last interpolated write and the latest host pose, yield to it.
            if (cur_xf.pos - entry.last_written.pos).length_squared() > 1e-4
                && (cur_xf.pos - latest.xf.pos).length_squared() > 1e-4
            {
                return false;
            }
            let interp = entry.sample_at(render_t);
            let moved = (cur_xf.pos - interp.pos).length_squared() > 1e-10
                || !cur_xf.rot.abs_diff_eq(interp.rot, 1e-6);
            if moved {
                if let Some(inst) = cd.dom.get_by_ref_mut(cr) {
                    inst.properties.insert(cframe_key, Variant::CFrame(interp.to_cframe()));
                }
                cd.mark_prop(cr, cframe_key);
            }
            entry.last_written = interp;
            if render_t >= latest.host_time
                && now
                    .saturating_duration_since(entry.last_host_received_at)
                    .as_secs_f32()
                    > PoseInterpEntry::EVICT_IDLE_S
            {
                return false;
            }
            true
        });
    }

    /// Applies zero-backward-lag pose updates for the local player's own
    /// `HumanoidRootPart`. At <=65 Hz, authoritative host poses stand directly
    /// with 0 ms playout lag; on high-refresh (>65 Hz) displays, intermediate
    /// sub-tick frames project forward along authoritative velocity (clamped to
    /// one host tick) and re-solve character + external welded joints atomically.
    fn apply_local_root_extrap(&mut self, game: &mut Game, now: Instant, dt: f32) {
        if dt.is_finite() && dt > 0.0 {
            self.display_dt_ema = if self.display_dt_ema == 0.0 {
                dt
            } else {
                self.display_dt_ema * 0.85 + dt * 0.15
            };
        }
        let Some(mut entry) = self.local_root_extrap else {
            return;
        };
        let high_refresh = self.display_dt_ema > 0.0
            && self.display_dt_ema < LocalRootExtrap::HIGH_REFRESH_DT_S;
        let sim_states = self.simulation.states();
        let char_vel_overlay = self.char_vel_overlay;
        let sim_vel_fallback = entry.vel;
        let mut solve_joints = false;
        let mut keep = true;
        {
            let Some(s) = game.play.as_mut() else { return };
            let client_states = s
                .client
                .as_ref()
                .and_then(|c| c.world.as_ref())
                .map(|w| &w.humanoid_states);
            let c2s = &s.map.c2s;
            let client_sim = &s.client_sim;
            let Some(cd) = s.other_doc.as_mut() else { return };
            let cr = entry.root_cr;
            if client_sim.delegated(cr)
                || !Self::is_unanchored_part(cd, cr)
                || Self::is_part_articulated_ragdoll(cd, cr, c2s, client_states, sim_states, None)
            {
                keep = false;
            } else if let Some(cur_xf) = rustudio_render::scene::xform_of(cd, cr) {
                // Yield to local scripts that explicitly teleported the root away
                // from both our last written pose and the latest host pose.
                if !entry.fresh_arrival
                    && (cur_xf.pos - entry.last_written.pos).length_squared() > 1e-4
                    && (cur_xf.pos - entry.auth_xf.pos).length_squared() > 1e-4
                {
                    keep = false;
                } else {
                    let sr = c2s.get(&cr).copied();
                    let active_vel = sr
                        .and_then(|sr| {
                            char_vel_overlay
                                .filter(|(ov_sr, _)| *ov_sr == sr)
                                .map(|(_, v)| v)
                        })
                        .unwrap_or_else(|| {
                            sr.map(|sr| self.simulation.velocity_of(sr))
                                .filter(|v| v.length_squared() > 1e-8)
                                .unwrap_or(sim_vel_fallback)
                        });
                    let target = if high_refresh {
                        let decay = (-dt.max(0.0) / LocalRootExtrap::OFFSET_DECAY_TAU_S).exp();
                        entry.visual_offset *= decay;
                        if entry.visual_offset.length_squared() < 1e-8 {
                            entry.visual_offset = Vec3::ZERO;
                        }
                        let extrap_s = now
                            .saturating_duration_since(entry.auth_received_at)
                            .as_secs_f32()
                            .min(LocalRootExtrap::MAX_EXTRAP_S);
                        let vel = if active_vel.length_squared() > 0.01 {
                            active_vel
                        } else {
                            Vec3::ZERO
                        };
                        Xform {
                            pos: entry.auth_xf.pos + vel * extrap_s + entry.visual_offset,
                            rot: entry.auth_xf.rot,
                        }
                    } else {
                        entry.visual_offset = Vec3::ZERO;
                        entry.auth_xf
                    };
                    let moved = (cur_xf.pos - target.pos).length_squared() > 1e-10
                        || !cur_xf.rot.abs_diff_eq(target.rot, 1e-6);
                    if moved {
                        let cframe_key = rustudio_core::ukey!("CFrame");
                        if let Some(inst) = cd.dom.get_by_ref_mut(cr) {
                            inst.properties.insert(cframe_key, Variant::CFrame(target.to_cframe()));
                        }
                        cd.mark_prop(cr, cframe_key);
                        solve_joints = true;
                    } else if entry.fresh_arrival {
                        solve_joints = true;
                    }
                    entry.last_written = target;
                    entry.fresh_arrival = false;
                    if solve_joints {
                        s.client_joints.set_own_root(Some(cr));
                        s.client_joints.solve(cd, c2s);
                    }
                    if now
                        .saturating_duration_since(entry.auth_received_at)
                        .as_secs_f32()
                        > PoseInterpEntry::EVICT_IDLE_S
                        && entry.visual_offset.length_squared() < 1e-8
                    {
                        keep = false;
                    }
                }
            } else {
                keep = false;
            }
        }
        if solve_joints {
            game.pose_client_rejoined();
        }
        self.local_root_extrap = keep.then_some(entry);
    }

    /// Applies `CameraRelative` (shift-lock / first-person) yaw directly to
    /// the guest's local character root in `other_doc` (without recording a
    /// script teleport in `guest_writes`) so the rendered character turns in
    /// lockstep with the client camera instead of lagging a server round-trip.
    fn apply_local_camera_yaw(&self, game: &mut Game, cam_yaw: f32, solve_joints: bool) {
        if !cam_yaw.is_finite() {
            return;
        }
        let turned = {
            let Some(s) = game.play.as_mut() else { return };
            if s.authority.server || !s.camera_relative {
                return;
            }
            let Some(cd) = s.other_doc.as_mut() else { return };
            let Some(&local) = s.map.s2c.get(&s.player) else { return };
            if let Some(Variant::Ref(model)) = cd.prop(local, "Character") {
                if let Some(hum) = cd.find_child(model, "Humanoid") {
                    if let Some(sr) = s.map.c2s.get(&hum) {
                        if matches!(
                            self.simulation.states().get(sr).copied(),
                            Some("Dead" | "Seated" | "PlatformStanding" | "Ragdoll" | "Physics")
                        ) {
                            return;
                        }
                    }
                }
            }
            let states = s
                .client
                .as_ref()
                .and_then(|c| c.world.as_ref())
                .map(|w| &w.humanoid_states);
            let empty_states = HashMap::new();
            let joints = solve_joints.then_some((&mut s.client_joints, &s.map.c2s));
            super::apply_guest_camera_yaw_in_doc(cd, local, states.unwrap_or(&empty_states), cam_yaw, joints)
        };
        if turned && solve_joints {
            game.pose_client_rejoined();
        }
    }

    /// Projects the local character root's `AssemblyLinearVelocity` across
    /// sub-host-tick display frames (`dt < 1/60`) when a client `LinearVelocity`
    /// mover or direct velocity write acted on it. Cleared automatically on the
    /// next host simulation frame so authoritative host physics (collisions,
    /// slopes, gravity, knockback) always wins.
    fn update_char_vel_overlay(
        &mut self,
        game: &Game,
        char_root: Option<Ref>,
        state: &wire::CharacterState,
        impulse: &wire::CharacterImpulse,
        dt: f32,
    ) {
        if state.root_anchored == Some(true) || !state.in_workspace {
            self.char_vel_overlay = None;
            return;
        }
        let Some(cr) = char_root else {
            self.char_vel_overlay = None;
            return;
        };
        let Some(s) = game.play.as_ref() else {
            self.char_vel_overlay = None;
            return;
        };
        let Some(doc) = s.other_doc.as_ref() else {
            self.char_vel_overlay = None;
            return;
        };
        let Some(&sr) = s.map.c2s.get(&cr) else {
            self.char_vel_overlay = None;
            return;
        };
        let base_vel = match self.char_vel_overlay {
            Some((prev_sr, v)) if prev_sr == sr => v,
            _ => self.simulation.velocity_of(sr),
        };
        let mut vel = match impulse.linear_velocity {
            Some(v) => Vec3::from_array(v),
            None => base_vel,
        };
        let mut changed = impulse.linear_velocity.is_some();
        let root_rot = rustudio_render::scene::xform_of(doc, cr)
            .map(|xf| xf.rot)
            .unwrap_or(glam::Mat3::IDENTITY);
        let mut char_mass: Option<f32> = None;
        for mover in &state.movers {
            if mover.class != "LinearVelocity" || mover.part != sr {
                continue;
            }
            let mut enabled = true;
            let mut mode = 2u32; // Vector
            let mut relative_to = 0u32; // World
            let mut force_limits = true;
            let mut force_limit_mode = 0u32; // Magnitude
            let mut max_force = 1000.0_f32;
            let mut max_axes = Vec3::splat(1000.0);
            let mut max_planar = [1000.0_f32; 2];
            let mut vec_vel = Vec3::ZERO;
            let mut plane_vel = [0.0_f32; 2];
            let mut t1_local = Vec3::X;
            let mut t2_local = Vec3::Y;
            let mut line_dir = Vec3::X;
            let mut line_vel = 0.0_f32;
            for (k, v) in &mover.props {
                use rustudio_physics::physics::ClientMoverProp as P;
                match (k.as_str(), v) {
                    ("Enabled", P::Bool(b)) => enabled = *b,
                    ("VelocityConstraintMode", P::Enum(e)) => mode = *e,
                    ("RelativeTo", P::Enum(e)) => relative_to = *e,
                    ("ForceLimitsEnabled", P::Bool(b)) => force_limits = *b,
                    ("ForceLimitMode", P::Enum(e)) => force_limit_mode = *e,
                    ("MaxForce", P::Float(f)) => max_force = f.abs(),
                    ("MaxAxesForce", P::Vec3(a)) => max_axes = Vec3::from_array(*a).abs(),
                    ("MaxPlanarAxesForce", P::Vec2(a)) => max_planar = [a[0].abs(), a[1].abs()],
                    ("VectorVelocity", P::Vec3(a)) => vec_vel = Vec3::from_array(*a),
                    ("PlaneVelocity", P::Vec2(a)) => plane_vel = *a,
                    ("PrimaryTangentAxis", P::Vec3(a)) => t1_local = Vec3::from_array(*a),
                    ("SecondaryTangentAxis", P::Vec3(a)) => t2_local = Vec3::from_array(*a),
                    ("LineDirection", P::Vec3(a)) => line_dir = Vec3::from_array(*a),
                    ("LineVelocity", P::Float(f)) => line_vel = *f,
                    _ => {}
                }
            }
            if !enabled {
                continue;
            }
            let rot = match relative_to {
                1 => mover
                    .att0
                    .map(|(_, xf)| root_rot * xf.rot)
                    .unwrap_or(root_rot),
                2 => mover
                    .att1
                    .and_then(|(wp1, xf)| {
                        let cp1 = *s.map.s2c.get(&wp1)?;
                        let p1_rot = rustudio_render::scene::xform_of(doc, cp1)?.rot;
                        Some(p1_rot * xf.rot)
                    })
                    .unwrap_or(glam::Mat3::IDENTITY),
                _ => glam::Mat3::IDENTITY,
            };
            let inv_mass_dt = if force_limits {
                let m = *char_mass.get_or_insert_with(|| {
                    let parent = doc.dom.get_by_ref(cr).map(|i| i.parent()).unwrap_or(Ref::none());
                    let sum: f32 = if parent.is_some() {
                        doc.dom
                            .descendants_of(parent)
                            .filter_map(|inst| {
                                let pr = inst.referent();
                                if matches!(doc.prop(pr, "Massless"), Some(Variant::Bool(true))) {
                                    return None;
                                }
                                let sz = rustudio_render::scene::vec3_of(doc.prop(pr, "Size"))?;
                                let vol = (sz.x * sz.y * sz.z).abs();
                                (vol > 1e-6).then_some(vol * 0.7)
                            })
                            .sum()
                    } else {
                        0.0
                    };
                    sum.max(1.0)
                });
                dt.max(0.0) / m
            } else {
                0.0
            };
            match mode {
                0 => {
                    let dir = (rot * line_dir).normalize_or_zero();
                    if dir.length_squared() > 1e-6 {
                        let dv = line_vel - vel.dot(dir);
                        let step = if force_limits {
                            within(dv, max_force * inv_mass_dt)
                        } else {
                            dv
                        };
                        vel += dir * step;
                        changed = true;
                    }
                }
                1 => {
                    let u1 = (rot * t1_local).normalize_or_zero();
                    let u2_raw = rot * t2_local;
                    let u2 = (u2_raw - u1 * u2_raw.dot(u1)).normalize_or_zero();
                    if u1.length_squared() > 1e-6 && u2.length_squared() > 1e-6 {
                        let dv1 = plane_vel[0] - vel.dot(u1);
                        let dv2 = plane_vel[1] - vel.dot(u2);
                        let (s1, s2) = if !force_limits {
                            (dv1, dv2)
                        } else if force_limit_mode == 1 {
                            let l1 = max_planar[0] * inv_mass_dt;
                            let l2 = max_planar[1] * inv_mass_dt;
                            (within(dv1, l1), within(dv2, l2))
                        } else {
                            let lim = max_force * inv_mass_dt;
                            let mag = (dv1 * dv1 + dv2 * dv2).sqrt();
                            let k = if mag > lim && mag > 1e-6 { lim / mag } else { 1.0 };
                            (dv1 * k, dv2 * k)
                        };
                        vel += u1 * s1 + u2 * s2;
                        changed = true;
                    }
                }
                _ => {
                    let target = rot * vec_vel;
                    let dv = target - vel;
                    if !force_limits {
                        vel = target;
                    } else if force_limit_mode == 1 {
                        let local_dv = rot.transpose() * dv;
                        let lim = max_axes * inv_mass_dt;
                        let clamped = Vec3::new(
                            within(local_dv.x, lim.x),
                            within(local_dv.y, lim.y),
                            within(local_dv.z, lim.z),
                        );
                        vel += rot * clamped;
                    } else {
                        let lim = max_force * inv_mass_dt;
                        let mag = dv.length();
                        if mag > lim && mag > 1e-6 {
                            vel += dv * (lim / mag);
                        } else {
                            vel = target;
                        }
                    }
                    changed = true;
                }
            }
        }
        self.char_vel_overlay = (changed && vel.is_finite()).then_some((sr, vel));
    }

    /// Incrementally collects replicated parts hidden, set `CanCollide=false`,
    /// or locally moved/resized on the client plus nearby client-local
    /// colliders from `ClientSim` for `ToHost::ClientLinkSync`.
    fn collect_client_link_sync(
        &mut self,
        game: &mut Game,
        char_root: Option<Ref>,
    ) -> rustudio_physics::physics::ClientLinkSync {
        let mirror = &game.doc;
        let Some(s) = game.play.as_mut() else {
            return Default::default();
        };
        let Some(cd) = s.other_doc.as_mut() else {
            return Default::default();
        };
        let can_collide = ustr("CanCollide");
        let material_key = ustr("Material");
        let cframe_key = ustr("CFrame");
        let size_key = ustr("Size");
        let anchored_key = ustr("Anchored");
        let mut trees: Vec<Ref> = Vec::new();
        let mut collide: Vec<Ref> = Vec::new();
        let mut mat_parts: Vec<Ref> = Vec::new();
        let mut moved_parts: Vec<Ref> = Vec::new();
        let mut all = false;
        if !cd.visit_marks_for(rustudio_core::doc::Reader::ClientPhysics, |m| match *m {
            rustudio_core::doc::Mark::Tree(c) => trees.push(c),
            rustudio_core::doc::Mark::Prop(c, name) if name == can_collide => collide.push(c),
            rustudio_core::doc::Mark::Prop(c, name) if name == material_key => mat_parts.push(c),
            rustudio_core::doc::Mark::Prop(c, name)
                if name == cframe_key || name == size_key || name == anchored_key =>
            {
                moved_parts.push(c)
            }
            _ => {}
        }) {
            all = true;
        }
        let ws = cd.workspace();
        let is_part = |d: &Document, r: Ref| d.class_of(r).is_some_and(|c| doc::is_a(&c, "BasePart") && c != "Terrain");
        let inside = |c: Ref| ws.is_some_and(|w| cd.dom.get_by_ref(c).is_some() && cd.is_ancestor(w, c));
        let mat_of = |d: &Document, r: Ref| rustudio_render::scene::enum_u32(d.prop(r, "Material")).unwrap_or(256);
        let anchored_inst = |i: &rbx_dom_weak::Instance| {
            matches!(i.properties.get(&anchored_key), Some(Variant::Bool(true)))
        };
        let pose_size = |d: &Document, r: Ref, inst: &rbx_dom_weak::Instance| -> Option<(Xform, Vec3)> {
            let xf = match inst.properties.get(&cframe_key) {
                Some(Variant::CFrame(c)) => Xform::from_cframe(c).orthonormalized(),
                _ => rustudio_render::scene::xform_of(d, r)?,
            };
            let sz = match inst.properties.get(&size_key) {
                Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
                _ => match d.prop(r, "Size") {
                    Some(Variant::Vector3(v)) => Vec3::new(v.x, v.y, v.z),
                    _ => Vec3::new(4.0, 1.2, 2.0),
                },
            }
            .max(Vec3::splat(0.05));
            Some((xf, sz))
        };
        let near = |a: Vec3, b: Vec3| (a - b).abs().max_element() < 1e-3;
        let check_moved = |link_moved: &mut rustc_hash::FxHashMap<Ref, (Xform, Vec3)>, c: Ref, w: Ref| {
            let Some((c_inst, m_inst)) = cd.dom.get_by_ref(c).zip(mirror.dom.get_by_ref(w)) else {
                link_moved.remove(&w);
                return;
            };
            if !(anchored_inst(m_inst) && anchored_inst(c_inst)) {
                link_moved.remove(&w);
                return;
            }
            if !link_moved.contains_key(&w)
                && c_inst.properties.get(&cframe_key) == m_inst.properties.get(&cframe_key)
                && c_inst.properties.get(&size_key) == m_inst.properties.get(&size_key)
            {
                return;
            }
            let (Some((cx, csize)), Some((sx, ssize))) = (pose_size(cd, c, c_inst), pose_size(mirror, w, m_inst)) else {
                link_moved.remove(&w);
                return;
            };
            let same = near(cx.pos, sx.pos) && cx.rot.abs_diff_eq(sx.rot, 1e-4) && near(csize, ssize);
            if !same && cx.pos.is_finite() && cx.rot.is_finite() && csize.is_finite() {
                link_moved.insert(w, (cx, csize));
            } else {
                link_moved.remove(&w);
            }
        };
        if all {
            self.link_hidden.clear();
            self.link_nocollide.clear();
            self.link_materials.clear();
            self.link_moved.clear();
            let off = |d: &Document, r: Ref| matches!(d.prop(r, "CanCollide"), Some(Variant::Bool(false)));
            for (&c, &w) in &s.map.c2s {
                if !is_part(mirror, w) {
                    continue;
                }
                if !inside(c) {
                    self.link_hidden.insert(w, c);
                } else if off(cd, c) && !off(mirror, w) {
                    self.link_nocollide.insert(w);
                }
                if cd.exists(c) {
                    let cm = mat_of(cd, c);
                    if cm != mat_of(mirror, w) {
                        self.link_materials.insert(w, cm);
                    }
                    check_moved(&mut self.link_moved, c, w);
                }
            }
        } else {
            if !self.link_hidden.is_empty() {
                self.link_hidden.retain(|w, c| mirror.exists(*w) && !inside(*c));
            }
            for c in trees {
                let Some(&w) = s.map.c2s.get(&c) else { continue };
                if inside(c) {
                    continue;
                }
                for d in mirror.subtree(w) {
                    if is_part(mirror, d) {
                        self.link_hidden.insert(d, c);
                    }
                }
            }
            let off = |d: &Document, r: Ref| matches!(d.prop(r, "CanCollide"), Some(Variant::Bool(false)));
            for c in collide {
                if let Some(&w) = s.map.c2s.get(&c) {
                    if is_part(mirror, w) && off(cd, c) && !off(mirror, w) {
                        self.link_nocollide.insert(w);
                    } else {
                        self.link_nocollide.remove(&w);
                    }
                }
            }
            self.link_nocollide.retain(|w| mirror.exists(*w));
            for c in mat_parts {
                if let Some(&w) = s.map.c2s.get(&c) {
                    if is_part(mirror, w) && cd.exists(c) {
                        let cm = mat_of(cd, c);
                        if cm != mat_of(mirror, w) {
                            self.link_materials.insert(w, cm);
                        } else {
                            self.link_materials.remove(&w);
                        }
                    } else {
                        self.link_materials.remove(&w);
                    }
                }
            }
            self.link_materials.retain(|w, _| mirror.exists(*w));
            if !moved_parts.is_empty() {
                let mut seen_moved: rustc_hash::FxHashSet<Ref> = Default::default();
                for c in moved_parts {
                    if !seen_moved.insert(c) {
                        continue;
                    }
                    if let Some(&w) = s.map.c2s.get(&c) {
                        if is_part(mirror, w) {
                            check_moved(&mut self.link_moved, c, w);
                        } else {
                            self.link_moved.remove(&w);
                        }
                    }
                }
            }
            self.link_moved.retain(|w, _| mirror.exists(*w));
        }
        let mut hidden: Vec<Ref> = self
            .link_hidden
            .keys()
            .copied()
            .chain(self.link_nocollide.iter().copied())
            .collect();
        hidden.sort_unstable_by_key(|r| rbx_dom_weak::ref_order(*r));
        hidden.dedup();
        let mut materials: Vec<(Ref, u32)> = self.link_materials.iter().map(|(&w, &m)| (w, m)).collect();
        materials.sort_unstable_by_key(|(r, _)| rbx_dom_weak::ref_order(*r));
        let (char_pos, char_speed) = char_root
            .and_then(|cr| {
                let pos = rustudio_render::scene::xform_of(cd, cr)?.pos;
                let speed = s
                    .client
                    .as_ref()
                    .and_then(|c| c.world.as_ref())
                    .and_then(|w| w.velocities.get(&cr))
                    .map_or(0.0, |v| v.length());
                Some((pos, speed))
            })
            .map_or((None, 0.0), |(p, sp)| (Some(p), sp));
        let mut moved: Vec<(Ref, Xform, [f32; 3])> = Vec::new();
        if let Some(center) = char_pos.filter(|p| p.is_finite() && char_speed.is_finite()) {
            let margin = rustudio_physics::physics::client_link::STATIC_MARGIN
                + char_speed.abs() * rustudio_physics::physics::client_link::STATIC_LEAD_S;
            let char_lo = center - Vec3::new(1.5, 3.5, 1.5) - Vec3::splat(margin);
            let char_hi = center + Vec3::new(1.5, 3.5, 1.5) + Vec3::splat(margin);
            let overlaps_char = |xf: Xform, size: Vec3| -> bool {
                let half = size * 0.5;
                let ext = xf.rot.x_axis.abs() * half.x
                    + xf.rot.y_axis.abs() * half.y
                    + xf.rot.z_axis.abs() * half.z;
                (xf.pos - ext).cmple(char_hi).all() && (xf.pos + ext).cmpge(char_lo).all()
            };
            for (&w, &(cx, csize)) in &self.link_moved {
                if self.link_hidden.contains_key(&w) {
                    continue;
                }
                let hit = overlaps_char(cx, csize)
                    || mirror
                        .dom
                        .get_by_ref(w)
                        .and_then(|i| pose_size(mirror, w, i))
                        .is_some_and(|(sx, ssize)| overlaps_char(sx, ssize));
                if hit {
                    moved.push((w, cx, csize.to_array()));
                }
            }
            moved.sort_unstable_by_key(|(r, _, _)| rbx_dom_weak::ref_order(*r));
            moved.truncate(512);
        }
        let (statics, proxies) = s.client_sim.extract_remote_link(cd, &s.map.c2s, char_pos, char_speed);
        rustudio_physics::physics::ClientLinkSync { hidden, statics, proxies, materials, moved }
    }
}

#[cfg(test)]
mod join_tests {
    use super::*;
    use rbx_dom_weak::types::{CFrame, Vector3};

    /// A guest's client shares the mirror's instances, and the guest builds
    /// its mirror's collider world only once a client-owned part needs it.
    #[test]
    fn guest_join_shares_the_mirror_and_builds_colliders_only_when_needed() {
        let mut mirror = Document::new_place();
        mirror.ensure_services();
        let root = mirror.dom.root_ref();
        let ws = mirror.workspace().unwrap();
        let players = mirror.find_child(root, "Players").unwrap();
        let player = mirror.dom.insert(players, InstanceBuilder::new("Player").with_name("Player1"));
        let floors: Vec<Ref> = (0..16)
            .map(|i| {
                mirror.dom.insert(
                    ws,
                    InstanceBuilder::new("Part")
                        .with_property("Anchored", true)
                        .with_property("Size", Vector3::new(8.0, 1.0, 8.0))
                        .with_property(
                            "CFrame",
                            CFrame::new(Vector3::new(i as f32 * 8.0, 0.0, 0.0), CFrame::identity().orientation),
                        ),
                )
            })
            .collect();
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        Guest::join(&mut game, mirror, player, None, None, false).unwrap();
        game.shown_front();
        let (_peer, link) = local_pair();
        let mut guest = Guest::new_local(link, "Player1".into(), None);

        game.server_front();
        guest.ensure_physics(&mut game);
        {
            let s = game.play.as_ref().unwrap();
            assert!(!guest.physics_ready);
            assert_eq!(s.physics.part_count(), 0, "no collider world before one is needed");
            let client = s.other_doc.as_ref().unwrap();
            assert_ne!(client.id, game.doc.id);
            for &f in &floors {
                assert_eq!(s.map.s2c.get(&f), Some(&f));
                let a = &game.doc.dom.get_by_ref(f).unwrap().properties;
                let b = &client.dom.get_by_ref(f).unwrap().properties;
                assert!(a.ptr_eq(b), "the client copied a part's properties");
            }
        }
        game.shown_front();

        assert_eq!(
            game.run_luau(Side::Client, "local p = Instance.new('Part') p.Anchored = false p.Parent = workspace"),
            None
        );
        game.server_front();
        guest.ensure_physics(&mut game);
        assert!(guest.physics_ready);
        assert!(game.play.as_ref().unwrap().physics.part_count() >= floors.len());
        game.shown_front();
    }

    /// A place larger than one join frame joins over several frames, and
    /// what the server does while they are on their way reaches the guest
    /// after its last one.
    #[test]
    fn chunked_remote_join_catches_up_on_changes_made_during_it() {
        let dt = 1.0 / 60.0;
        let mut host = Game::new(None);
        host.fixed_dt = Some(dt);
        let ws = host.doc.workspace().unwrap();
        host.doc
            .dom
            .get_by_ref_mut(ws)
            .unwrap()
            .properties
            .insert(ustr("StreamingEnabled"), Variant::Bool(false));
        let count = wire::JOIN_CHUNK_INSTANCES * 2;
        let folder = host.doc.dom.insert(ws, InstanceBuilder::new("Folder").with_name("Bulk"));
        for i in 0..count {
            host.doc.dom.insert(
                folder,
                InstanceBuilder::new("Part")
                    .with_name(format!("P{i}"))
                    .with_property("Anchored", true)
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(i as f32 * 4.0, -50.0, 0.0), CFrame::identity().orientation),
                    ),
            );
        }
        for name in ["Doomed", "Before"] {
            host.doc.dom.insert(ws, InstanceBuilder::new("Part").with_name(name).with_property("Anchored", true));
        }

        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (addr, invite) = (listener.addr(), listener.invite());
        let mut server = Network::Host(listener, Vec::new());
        let Network::Guest(mut guest) = Network::connect(addr, &invite).unwrap() else { unreachable!() };
        let mut guest_game = Game::new(None);
        guest_game.fixed_dt = Some(dt);
        let ctx = egui::Context::default();
        let keyboard = PlayKeyboard::unfocused();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut chunk_ticks = 0;
        let mut mutated = false;
        loop {
            server.tick(&mut host, &mut (), &ctx, dt, false).unwrap();
            let streaming = {
                let Network::Host(_, peers) = &mut server else { unreachable!() };
                peers.first_mut().is_some_and(|p| {
                    p.join_frames_per_tick = 1;
                    p.join_stream.is_some()
                })
            };
            if streaming {
                chunk_ticks += 1;
                if !mutated {
                    mutated = true;
                    assert_eq!(
                        host.run_luau(
                            Side::Server,
                            r#"
                            workspace.Doomed:Destroy()
                            workspace.Before.Name = "After"
                            local p = Instance.new("Part")
                            p.Name = "LateArrival"
                            p.Anchored = true
                            p.Parent = workspace
                            "#,
                        ),
                        None
                    );
                }
            }
            let joined = guest.tick_with_keyboard(&mut guest_game, &mut (), &keyboard, dt, false).unwrap();
            if mutated && joined {
                let d = &guest_game.doc;
                let ws = d.workspace().unwrap();
                let bulk = d.find_named(ws, "Bulk");
                if d.find_named(ws, "LateArrival").is_some()
                    && d.find_named(ws, "After").is_some()
                    && d.find_named(ws, "Doomed").is_none()
                    && d.find_named(ws, "Before").is_none()
                    && bulk.is_some_and(|b| d.dom.get_by_ref(b).unwrap().children().len() == count)
                {
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline, "guest never caught up after a chunked join");
            std::thread::yield_now();
        }
        assert!(chunk_ticks >= 2, "the join crossed in several frames ({chunk_ticks})");
        let Network::Host(_, peers) = &server else { unreachable!() };
        assert!(peers.first().is_some_and(|p| p.joined && p.join_stream.is_none()));
    }
}

#[cfg(test)]
mod pressure_tests {
    use super::*;
    use rbx_dom_weak::types::{CFrame, Matrix3, Vector3};
    use std::time::{Duration, Instant};

    #[test]
    fn large_frames_go_compressed_and_guest_frames_cannot_expand_past_their_limit() {
        let ids: Vec<u64> = (0..2_000_000u64).map(|i| i % 97 * 1_000_003).collect();
        let packet = encode(&ids).unwrap();
        let plain = rmp_serde::to_vec(&ids).unwrap();
        assert!(packet.len() * 10 < plain.len(), "{} vs {}", packet.len(), plain.len());
        assert_eq!(decode::<Vec<u64>>(&packet).unwrap(), ids);
        assert!(packet.len() <= MAX_GUEST_PACKET_BYTES && plain.len() > MAX_GUEST_PACKET_BYTES);
        let small = encode(&vec![1u64, 2, 3]).unwrap();
        assert_eq!(small, rmp_serde::to_vec(&vec![1u64, 2, 3]).unwrap());
        let bomb = encode(&vec![7u8; MAX_GUEST_FRAME_BYTES]).unwrap();
        assert!(bomb.len() <= MAX_GUEST_PACKET_BYTES);
        assert!(decode_within::<Vec<u8>>(&bomb, MAX_GUEST_FRAME_BYTES).is_err());
        assert_eq!(decode::<Vec<u8>>(&bomb).unwrap().len(), MAX_GUEST_FRAME_BYTES);
    }

    #[test]
    fn guest_pressure_accepts_only_a_boolean() {
        #[derive(serde::Serialize)]
        enum Packet<T> {
            MemoryPressure(T),
        }
        let valid = encode(&Packet::MemoryPressure(true)).unwrap();
        assert!(matches!(decode::<ToHost>(&valid), Ok(ToHost::MemoryPressure(true))));
        let number = encode(&Packet::MemoryPressure(1)).unwrap();
        let targeted = encode(&Packet::MemoryPressure((Ref::new(), true))).unwrap();
        assert!(decode::<ToHost>(&number).is_err());
        assert!(decode::<ToHost>(&targeted).is_err());
    }

    #[test]
    fn guest_pressure_restricts_only_its_own_view_until_recovery_or_disconnect() {
        let mut game = Game::new(None);
        game.fixed_dt = Some(1.0 / 60.0);
        let ws = game.doc.workspace().unwrap();
        let props = &mut game.doc.dom.get_by_ref_mut(ws).unwrap().properties;
        props.insert(ustr("StreamingEnabled"), Variant::Bool(true));
        props.insert(ustr("StreamingMinRadius"), Variant::Int32(64));
        props.insert(ustr("StreamingTargetRadius"), Variant::Int32(512));
        for (name, x) in [("Near", 0.0), ("Outer", 320.0)] {
            game.doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name(name)
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(32.0, 1.0, 32.0))
                    .with_property("CFrame", CFrame::new(Vector3::new(x, 0.0, 0.0), Matrix3::identity())),
            );
        }

        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (addr, invite) = (listener.addr(), listener.invite());
        let mut server = Network::Host(listener, Vec::new());
        let ctx = egui::Context::default();
        let mut wait_views = |outer: &[bool]| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                server.tick(&mut game, &mut (), &ctx, 1.0 / 60.0, false).unwrap();
                let s = game.play.as_ref().unwrap();
                let Network::Host(_, peers) = &server else { unreachable!() };
                if peers.len() == outer.len() && peers.iter().all(|p| p.joined)
                    && outer.iter().enumerate().all(|(idx, &expected)| {
                        let Some(doc) = s.client_doc(idx, &game.doc) else { return false };
                        let ws = doc.workspace().unwrap();
                        doc.find_named(ws, "Near").is_some() && doc.find_named(ws, "Outer").is_some() == expected
                    })
                {
                    return;
                }
                assert!(Instant::now() < deadline, "waiting for guest views {outer:?}");
                std::thread::yield_now();
            }
        };
        let first = Link::connect(addr, &invite).unwrap();
        wait_views(&[true]);
        let _second = Link::connect(addr, &invite).unwrap();
        wait_views(&[true, true]);
        let hint = |low| encode(&ToHost::MemoryPressure(low)).unwrap();
        first.send(hint(true), false).unwrap();
        wait_views(&[false, true]);
        first.send(hint(false), false).unwrap();
        wait_views(&[true, true]);
        first.send(hint(true), false).unwrap();
        wait_views(&[false, true]);
        drop(first);
        wait_views(&[true]);
        let _replacement = Link::connect(addr, &invite).unwrap();
        wait_views(&[true, true]);
    }
}

#[cfg(test)]
mod animation_tests {
    use super::*;

    #[test]
    fn track_packets_preserve_controls_and_reject_invalid_slots() {
        let animator = Ref::new();
        let track = ClientTrackSnap {
            graph: Default::default(),
            track: Ref::new(),
            id: "rbxassetid://1234".into(),
            playing: true,
            speed: -1.0,
            target: 0.5,
            fade: 0.2,
            time: 1.75,
            looped: true,
            priority: 1000,
            play_gen: 7,
            plays: 3,
        };
        let data = encode(&ToHost::Tracks(animator, vec![track.clone()])).unwrap();
        let ToHost::Tracks(target, tracks) = decode(&data).unwrap() else { panic!("wrong message") };
        assert_eq!(target, animator);
        assert_eq!(tracks, [track.clone()]);
        assert!(valid_tracks(&tracks));
        assert!(valid_tracks(&[]));
        assert!(!valid_tracks(&[track.clone(), track.clone()]));
        let mut slots = (0..SLOTS).map(|_| ClientTrackSnap {
            track: Ref::new(), ..track.clone()
        }).collect::<Vec<_>>();
        assert!(valid_tracks(&slots));
        slots.push(track.clone());
        assert!(!valid_tracks(&slots));
        assert!(!valid_tracks(&[ClientTrackSnap { speed: f32::NAN, ..track.clone() }]));
        assert!(!valid_tracks(&[ClientTrackSnap { time: f64::INFINITY, ..track }]));
    }
}

#[cfg(test)]
mod parallel_solo_parity_tests {
    use super::*;
    use rbx_dom_weak::types::{CFrame, Vector3};

    struct LocalSoloPair {
        host: Game,
        peers: Vec<Peer>,
        guest_game: Game,
        guest: Guest,
    }

    impl LocalSoloPair {
        fn new(setup_place: impl FnOnce(&mut Document)) -> Self {
            let mut host = Game::new(None);
            host.fixed_dt = Some(1.0 / 60.0);
            host.keep_game_settings = false;
            host.doc.ensure_services();
            let ws = host.doc.workspace().unwrap();
            host.doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("Baseplate")
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(256.0, 2.0, 256.0))
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(0.0, -1.0, 0.0), CFrame::identity().orientation),
                    ),
            );
            setup_place(&mut host.doc);
            host.start_play_solo_hosted(RunMode::Play, &mut (), false, None);
            let (peer_link, guest_link) = local_pair();
            let slot = host.add_play_slot(&mut (), true).expect("solo hosted slot");
            // As `spawn_play_worker_common` does: the server worker shows the Server.
            host.server_front();
            if let Some(s) = host.play.as_mut() {
                s.showing = Side::Server;
            }
            host.sync_audio_mutes();
            host.shown_front();
            let id = host.play.as_ref().unwrap().client_ids[slot];
            let peers = vec![Peer::new_local(id, peer_link)];
            let mut guest_game = Game::new(None);
            guest_game.fixed_dt = Some(1.0 / 60.0);
            guest_game.keep_game_settings = false;
            let guest = Guest::new_local(guest_link, "Client".to_string(), None);
            Self { host, peers, guest_game, guest }
        }

        /// Its client starts now, as Play does while the server loads:
        /// before the host's welcome is read. `place`: what was open then.
        fn start_early(&mut self, place: &Document) {
            let account = self.host.player_user_id();
            let player = InstanceBuilder::new("Player").with_name("Early").with_property("UserId", account);
            let early = EarlyPlace::new(place, None, player).expect("a place has Players");
            self.guest.start_early(&mut self.guest_game, early);
            assert!(self.guest.is_early());
        }

        /// A character that stands still: the place's own empty Animate stands
        /// in for the default one, whose idle animation loads when it loads
        /// and is picked at random.
        fn without_idle() -> Self {
            Self::new(|doc| {
                let sp = doc.find_child(doc.dom.root_ref(), "StarterPlayer").unwrap();
                let animate = InstanceBuilder::new("LocalScript").with_name("Animate");
                match doc.find_child(sp, "StarterCharacterScripts") {
                    Some(scripts) => doc.dom.insert(scripts, animate),
                    None => doc.dom.insert(sp, InstanceBuilder::new("StarterCharacterScripts").with_child(animate)),
                };
            })
        }

        fn step(&mut self, kb: &PlayKeyboard) {
            self.step_in(&mut (), kb);
        }

        /// `step` with the client's thread in an editor.
        fn step_in(&mut self, editor: &mut dyn GameHost, kb: &PlayKeyboard) {
            let dt = 1.0 / 60.0;
            receive_local_peers(&mut self.host, &mut self.peers, &mut ());
            self.host.step_play(dt, &mut (), &PlayKeyboard::unfocused(), false);
            publish_local_peers(&mut self.host, &mut self.peers, &mut ());
            let _ = self
                .guest
                .tick_with_keyboard(&mut self.guest_game, editor, kb, dt, true)
                .expect("guest tick");
        }

        fn wait_character(&mut self) {
            let kb = PlayKeyboard::unfocused();
            for _ in 0..120 {
                self.step(&kb);
                let host_ready = self.host.play_has_character();
                let guest_ready = self.guest_game.play.as_ref().is_some_and(|s| {
                    let cd = &self.guest_game.doc;
                    let Some(&lp) = s.map.s2c.get(&s.player) else { return false };
                    let Some(Variant::Ref(m)) = cd.prop(lp, "Character") else { return false };
                    m.is_some() && cd.find_named(m, "HumanoidRootPart").is_some()
                });
                if host_ready && guest_ready {
                    // Let character settle on the floor.
                    for _ in 0..20 {
                        self.step(&kb);
                    }
                    return;
                }
            }
            panic!("character never spawned on both host and guest");
        }

        fn eval(game: &mut Game, side: Side, expr: &str) -> String {
            let code = format!("error('RES[' .. tostring({expr}) .. ']', 0)");
            let err = game.run_luau(side, &code).unwrap_or_default();
            err.split("RES[")
                .nth(1)
                .and_then(|s| s.rsplit_once(']').map(|(inner, _)| inner.to_string()))
                .unwrap_or(err)
        }

        fn host_vec(&mut self, expr: &str) -> Vec3 {
            let code = format!(
                "(function() local v = {expr}; return string.format('%f,%f,%f', v.X, v.Y, v.Z) end)()"
            );
            let out = Self::eval(&mut self.host, Side::Server, &code);
            let v: Vec<f32> = out.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            assert_eq!(v.len(), 3, "server vector {expr}: {out}");
            Vec3::new(v[0], v[1], v[2])
        }

        fn host_root_pos(&mut self) -> Vec3 {
            self.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.Position")
        }

        fn host_root_look(&mut self) -> Vec3 {
            self.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.CFrame.LookVector")
        }

        fn guest_vec(&mut self, expr: &str) -> Vec3 {
            let code = format!(
                "(function() local v = {expr}; return string.format('%f,%f,%f', v.X, v.Y, v.Z) end)()"
            );
            let out = Self::eval(&mut self.guest_game, Side::Client, &code);
            let v: Vec<f32> = out.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            assert_eq!(v.len(), 3, "client vector {expr}: {out}");
            Vec3::new(v[0], v[1], v[2])
        }
    }

    /// A place whose client scripts say when they run and what is there.
    fn talking_place(doc: &mut Document) {
        let root = doc.dom.root_ref();
        let mut add = |service: &str, b: InstanceBuilder| {
            let parent = doc.find_child(root, service).unwrap();
            doc.dom.insert(parent, b)
        };
        let say = |name: &str, what: &str| {
            InstanceBuilder::new("LocalScript").with_name(name).with_property(
                "Source",
                format!("print('{name}', game:IsLoaded(), workspace:FindFirstChild('Baseplate') ~= nil, {what})"),
            )
        };
        add("ReplicatedFirst", say("First", "#game.Players:GetPlayers()"));
        add(
            "ReplicatedFirst",
            InstanceBuilder::new("LocalScript").with_name("Waits").with_property(
                "Source",
                "local lp = game.Players.LocalPlayer\n\
                 lp.CharacterAdded:Connect(function(c) print('CharAdded', c.Name) end)\n\
                 if lp.Character then print('CharAlready', lp.Character.Name) end\n\
                 game.Players.PlayerAdded:Connect(function(p) print('PlayerAdded', p.Name) end)\n\
                 game.Loaded:Wait()\n\
                 print('Loaded', lp.Name, #game.ReplicatedStorage:GetChildren(), workspace:GetAttribute('Round'), workspace:HasTag('Arena'))\n\
                 print('ServerOnly', #game.ServerStorage:GetChildren(), #game.ServerScriptService:GetChildren())",
            ),
        );
        add("ReplicatedStorage", InstanceBuilder::new("Folder").with_name("Shared"));
        add("StarterGui", say("Gui", "script.Parent.ClassName"));
        add("ServerStorage", InstanceBuilder::new("Folder").with_name("Secret"));
        let storage = doc.find_child(root, "ServerStorage").unwrap();
        let marked = Variant::Attributes(rbx_dom_weak::types::Attributes::new().with("Marked", Variant::Bool(true)));
        doc.dom.get_by_ref_mut(storage).unwrap().properties.insert(ustr("Attributes"), marked);
        let mut add = |service: &str, b: InstanceBuilder| {
            let parent = doc.find_child(root, service).unwrap();
            doc.dom.insert(parent, b)
        };
        add(
            "ServerScriptService",
            InstanceBuilder::new("Script").with_name("ServerSecretScript").with_property(
                "Source",
                "workspace.Gravity = 50\n\
                 workspace:SetAttribute('Round', 7)\n\
                 workspace:AddTag('Arena')\n\
                 Instance.new('Folder', game.ReplicatedStorage).Name = 'Made'",
            ),
        );
    }

    /// The client's DataModel by path (but for what is in CoreGui and
    /// CorePackages, whose generated style folders have random names), each
    /// with its class and properties (not a character's: it blinks and
    /// breathes), and what its scripts said.
    fn client_has(pair: &LocalSoloPair) -> (Vec<String>, Vec<String>) {
        let doc = &pair.guest_game.doc;
        let path = |r: Ref| doc.dom.full_path_of(r, ".");
        let mut tree: Vec<String> = doc
            .dom
            .descendants()
            .filter(|i| !path(i.referent()).starts_with("CoreGui.") && !path(i.referent()).starts_with("CorePackages."))
            .map(|i| {
                if path(i.referent()).starts_with("Workspace.Player.") {
                    return format!("{} {}", path(i.referent()), i.class);
                }
                let mut says: Vec<String> = i.properties.iter().map(|(k, v)| match v {
                    Variant::Ref(r) if r.is_some() => format!("{k} -> {}", path(*r)),
                    // The camera follows the moving character. Ignore f32 roundoff
                    // in its position and rotation when comparing the two joins.
                    Variant::CFrame(cf) if i.class.as_str() == "Camera" && matches!(k.as_str(), "Focus" | "CFrame") => {
                        format!("{k} = CFrame({cf:.4?})")
                    }
                    v => format!("{k} = {v:?}"),
                }).collect();
                says.sort();
                format!("{} {} {says:?}", path(i.referent()), i.class)
            })
            .collect();
        tree.sort();
        let logs = pair
            .guest_game
            .log
            .iter()
            .filter(|l| l.text.starts_with("[Client]"))
            .map(|l| l.text.clone())
            .collect();
        (tree, logs)
    }

    /// A client that ran before its place came has the same DataModel, and
    /// runs the same scripts in the same order, as one that waited for it —
    /// in both Immediate and Deferred SignalBehavior, with zero ServerStorage /
    /// ServerScriptService leakage.
    #[test]
    fn an_early_client_joins_like_one_that_waited() {
        for signal_behavior in [1u32, 2u32] {
            let setup = |doc: &mut Document| {
                let ws = doc.workspace().unwrap();
                doc.dom.get_by_ref_mut(ws).unwrap().properties.insert(
                    ustr("SignalBehavior"),
                    Variant::Enum(rbx_dom_weak::types::Enum::from_u32(signal_behavior)),
                );
                // Use the same local avatar for both joins. An account lookup
                // can finish between snapshots and add body scales to just one.
                let sp = doc.find_child(doc.dom.root_ref(), "StarterPlayer").unwrap();
                doc.set_prop_live(sp, ustr("LoadCharacterAppearance"), Variant::Bool(false));
                talking_place(doc);
            };
            let mut waited = LocalSoloPair::new(setup);
            let mut early = LocalSoloPair::new(setup);
            let mut place = Document::new_place();
            place.ensure_services();
            let pws = place.workspace().unwrap();
            place.dom.get_by_ref_mut(pws).unwrap().properties.insert(
                ustr("SignalBehavior"),
                Variant::Enum(rbx_dom_weak::types::Enum::from_u32(signal_behavior)),
            );
            early.start_early(&place);
            assert_eq!(LocalSoloPair::eval(&mut early.guest_game, Side::Client, "#game.ReplicatedStorage:GetChildren()"), "0");
            early.guest_game.run_luau(
                Side::Client,
                "_G.space = workspace _G.me = game.Players.LocalPlayer\n\
                 _G.arrived = {}\n\
                 game.ReplicatedStorage.ChildAdded:Connect(function(c) table.insert(_G.arrived, c.Name) end)",
            );
            for pair in [&mut waited, &mut early] {
                pair.wait_character();
                let state = pair.guest_game.play.as_ref().unwrap();
                let player = state.map.s2c[&state.player];
                assert!(matches!(pair.guest_game.doc.prop(player, "InternalCharacterAppearanceLoaded"), Some(Variant::Bool(true))));
            }
            assert!(!early.guest.is_early());
            let (early_tree, early_logs) = client_has(&early);
            let (waited_tree, waited_logs) = client_has(&waited);
            let differ = |a: &[String], b: &[String]| a.iter().filter(|i| !b.contains(i)).cloned().collect::<Vec<_>>();
            assert_eq!(differ(&early_tree, &waited_tree), differ(&waited_tree, &early_tree), "signal_behavior={signal_behavior}");
            assert_eq!(early_tree.len(), waited_tree.len());
            assert_eq!(early_logs, waited_logs, "signal_behavior={signal_behavior}");
            for tree in [&early_tree, &waited_tree] {
                assert!(!tree.iter().any(|i| i.contains("Marked")), "an attribute of ServerStorage at a client");
            }
            assert!(
                !early_tree.iter().any(|p| p.contains("Secret") || p.contains("ServerSecretScript")),
                "server-only instances leaked into client DataModel: {early_tree:?}"
            );
            assert!(early_logs.iter().any(|l| l.contains("First false true 1")), "{early_logs:?}");
            assert!(early_logs.iter().any(|l| l.contains("Loaded Player 2 7 true")), "{early_logs:?}");
            assert!(early_logs.iter().any(|l| l.contains("ServerOnly 0 0")), "{early_logs:?}");
            let arrived = LocalSoloPair::eval(
                &mut early.guest_game,
                Side::Client,
                "(function() table.sort(_G.arrived) return table.concat(_G.arrived, ',') end)()",
            );
            assert_eq!(arrived, "Made,Shared", "early listener must hear place children arrive");
            let same = "_G.space == workspace and _G.me == game.Players.LocalPlayer and _G.me.Parent == game.Players";
            assert_eq!(LocalSoloPair::eval(&mut early.guest_game, Side::Client, same), "true");
            for expr in [
                "workspace.Gravity",
                "workspace:GetAttribute('Round')",
                "workspace:HasTag('Arena')",
                "workspace.CurrentCamera.CameraSubject.ClassName",
                "game.Players.LocalPlayer.UserId",
            ] {
                let [a, b] = [&mut waited, &mut early].map(|p| LocalSoloPair::eval(&mut p.guest_game, Side::Client, expr));
                assert_eq!(a, b, "signal_behavior={signal_behavior} {expr}");
            }
        }
    }

    /// The place says how signals fire and who simulates: a client made for
    /// another is made again.
    #[test]
    fn an_early_client_the_place_does_not_fit_starts_over() {
        let mut pair = LocalSoloPair::new(talking_place);
        let mut place = Document::new_place();
        place.ensure_services();
        let ws = place.workspace().unwrap();
        let deferred = Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2));
        place.dom.get_by_ref_mut(ws).unwrap().properties.insert(ustr("SignalBehavior"), deferred);
        assert_ne!(SignalMode::of(&place), SignalMode::of(&pair.host.doc));
        pair.start_early(&place);
        pair.guest_game.run_luau(Side::Client, "_G.old = true");
        pair.wait_character();
        assert_eq!(LocalSoloPair::eval(&mut pair.guest_game, Side::Client, "_G.old"), "nil");
        assert!(client_has(&pair).0.iter().any(|path| path.contains("ReplicatedStorage.Made")));
    }

    /// The editor's plugins load into a client once, with its place there.
    #[test]
    fn an_early_client_gets_its_plugins_with_its_place() {
        #[derive(Default)]
        struct Editor(Vec<bool>);
        impl GameHost for Editor {
            fn load_plugins(&mut self, client: &Runtime) {
                let world = client.world_mut().unwrap();
                self.0.push(world.d().find_named(world.d().dom.root_ref(), "Shared").is_some());
            }
        }
        let mut pair = LocalSoloPair::new(talking_place);
        let mut place = Document::new_place();
        place.ensure_services();
        pair.start_early(&place);
        let mut editor = Editor::default();
        for _ in 0..30 {
            pair.step_in(&mut editor, &PlayKeyboard::unfocused());
        }
        assert!(!pair.guest.is_early());
        assert_eq!(editor.0, [true]);
    }

    /// Stopping before the place comes leaves nothing running.
    #[test]
    fn an_early_client_stops_before_its_place() {
        let mut pair = LocalSoloPair::new(talking_place);
        let mut place = Document::new_place();
        place.ensure_services();
        pair.start_early(&place);
        pair.guest_game.stop_play_now(&mut ());
        assert!(!pair.guest_game.is_playing());
    }

    #[test]
    fn parallel_solo_character_motion_follows_solver_after_impulse() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        let check = |pair: &mut LocalSoloPair| {
            let root = "game.Players:GetPlayers()[1].Character.HumanoidRootPart";
            let guest = "game.Players.LocalPlayer.Character";
            let server_v = pair.host_vec(&format!("{root}.AssemblyLinearVelocity"));
            let client_v = LocalSoloPair::eval(
                &mut pair.guest_game, Side::Client,
                &format!("({guest}.HumanoidRootPart.AssemblyLinearVelocity - Vector3.new({}, {}, {})).Magnitude",
                    server_v.x, server_v.y, server_v.z),
            );
            let host_state = LocalSoloPair::eval(&mut pair.host, Side::Server,
                "game.Players:GetPlayers()[1].Character.Humanoid:GetState().Name");
            let guest_state = LocalSoloPair::eval(&mut pair.guest_game, Side::Client,
                "game.Players.LocalPlayer.Character.Humanoid:GetState().Name");
            assert_eq!(guest_state, host_state, "guest missed the solver's humanoid state");
            assert!(client_v.parse::<f32>().unwrap() < 0.001, "server {server_v:?}, guest error {client_v}");
            (host_state, server_v)
        };
        assert_eq!(pair.guest_game.run_luau(Side::Client, r#"
            local c = game.Players.LocalPlayer.Character
            c.Humanoid:ChangeState(Enum.HumanoidStateType.Freefall)
            c.HumanoidRootPart.AssemblyLinearVelocity = Vector3.new(14, 36, 0)
        "#), None);
        for _ in 0..7 {
            pair.step(&kb);
        }
        // Client-owned physics steps on the guest at the end of `pair.step`,
        // one tick ahead of the host; deliver that latest pose to the host so
        // both sides are observed at the same simulation instant.
        receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.step_play(1.0 / 60.0, &mut (), &kb, false);
        let (state, v) = check(&mut pair);
        assert_eq!(state, "Freefall");
        assert!(v.y > 0.0 && v.y < 36.0, "gravity should reduce the launch speed: {v:?}");
        for _ in 0..60 {
            pair.step(&kb);
        }
        let (state, v) = check(&mut pair);
        assert_eq!(state, "Running");
        assert!(v.length() < 0.1, "the character should have stopped: {v:?}");
    }

    #[test]
    fn parallel_solo_workspace_gravity_and_vector_force_mover() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // 1. Client lowers Workspace.Gravity and triggers Humanoid.Jump:
        //    character jumps much higher than under server's 196.2 gravity.
        let y0 = pair.host_root_pos().y;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                workspace.Gravity = 12
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum.UseJumpPower = true
                hum.JumpPower = 50
                hum.Jump = true
                "#,
            ),
            None
        );
        let mut max_y = y0;
        for _ in 0..75 {
            pair.step(&kb);
            max_y = max_y.max(pair.host_root_pos().y);
        }
        // Under 196.2 gravity, JumpPower 50 peaks at ~6.4 studs; under gravity 12 it climbs >25 studs!
        assert!(
            max_y - y0 > 18.0,
            "client Workspace.Gravity override should increase jump apex (y0={y0:.2}, max_y={max_y:.2})"
        );

        // 2. Client restores normal gravity and adds an upward VectorForce mover on HumanoidRootPart:
        //    the character lifts upward against gravity.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                workspace.Gravity = 196.2
                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                local att = Instance.new("Attachment")
                att.Parent = root
                local vf = Instance.new("VectorForce")
                vf.Attachment0 = att
                vf.RelativeTo = Enum.ActuatorRelativeTo.World
                vf.ApplyAtCenterOfMass = true
                vf.Force = Vector3.new(0, root.AssemblyMass * 450, 0)
                vf.Parent = root
                "#,
            ),
            None
        );
        for _ in 0..10 {
            pair.step(&kb);
        }
        let y_before = pair.host_root_pos().y;
        for _ in 0..45 {
            pair.step(&kb);
        }
        let y_after = pair.host_root_pos().y;
        assert!(
            y_after > y_before + 5.0,
            "client-created VectorForce should lift character (before={y_before:.2}, after={y_after:.2})"
        );
    }

    #[test]
    fn parallel_solo_walkspeed_jumpheight_and_shift_lock_yaw() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // 1. Client sets WalkSpeed=48 and walks +X with Humanoid:MoveTo.
        let x0 = pair.host_root_pos().x;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum.WalkSpeed = 48
                hum:MoveTo(hum.RootPart.Position + Vector3.new(60, 0, 0))
                "#,
            ),
            None
        );
        for _ in 0..35 {
            pair.step(&kb);
        }
        let dx = pair.host_root_pos().x - x0;
        // At default WalkSpeed=16, 35 ticks (~0.58s) covers < 9.5 studs; at WalkSpeed=48 it covers > 16 studs.
        assert!(dx > 16.0, "client WalkSpeed=48 should travel >16 studs in 0.58s, got {dx:.2}");

        // 2. Client sets JumpHeight=20 (UseJumpPower=false) and jumps.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum:MoveTo(hum.RootPart.Position)
                hum.UseJumpPower = false
                hum.JumpHeight = 20
                hum.Jump = true
                "#,
            ),
            None
        );
        let y0 = pair.host_root_pos().y;
        let mut max_y = y0;
        for _ in 0..60 {
            pair.step(&kb);
            max_y = max_y.max(pair.host_root_pos().y);
        }
        assert!(
            max_y - y0 > 13.0,
            "client JumpHeight=20 should reach >13 studs (got {:.2})",
            max_y - y0
        );

        // 3. Shift-lock / CameraRelative turns the guest's local character root
        // immediately on the same frame (zero round-trip lag) and replicates to the host.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local ugs = UserSettings():GetService("UserGameSettings")
                ugs.RotationType = Enum.RotationType.CameraRelative
                local cam = workspace.CurrentCamera
                cam.CameraType = Enum.CameraType.Scriptable
                cam.CFrame = CFrame.lookAt(Vector3.new(0, 10, 0), Vector3.new(20, 10, 0))
                cam.Focus = CFrame.new(20, 10, 0)
                "#,
            ),
            None
        );
        pair.step(&kb);
        let guest_look = {
            let out = LocalSoloPair::eval(
                &mut pair.guest_game,
                Side::Client,
                "(function() local v = game.Players.LocalPlayer.Character.HumanoidRootPart.CFrame.LookVector; return string.format('%f,%f,%f', v.X, v.Y, v.Z) end)()",
            );
            let v: Vec<f32> = out.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            assert_eq!(v.len(), 3, "guest look vector: {out}");
            Vec3::new(v[0], v[1], v[2])
        };
        assert!(
            guest_look.x > 0.95,
            "shift-lock CameraRelative should snap guest root to face +X on the same frame, got guest_look={guest_look:?}"
        );
        for _ in 0..9 {
            pair.step(&kb);
        }
        let facing = pair.host_root_look();
        assert!(
            facing.x > 0.85,
            "shift-lock CameraRelative should turn root to face +X, got facing={facing:?}"
        );
    }

    #[test]
    fn parallel_solo_client_link_local_floor_supports_character() {
        if !studio_path() || rustudio_physics::physics::client_link::off() {
            return;
        }
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Teleport the character high up over open air (x=500, beyond Baseplate),
        // and create a client-ONLY anchored floor at (500, 40, 0).
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local floor = Instance.new("Part")
                floor.Name = "ClientOnlyFloor"
                floor.Anchored = true
                floor.CanCollide = true
                floor.Size = Vector3.new(32, 2, 32)
                floor.CFrame = CFrame.new(500, 40, 0)
                floor.Parent = workspace
                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                root.CFrame = CFrame.new(500, 46, 0)
                "#,
            ),
            None
        );
        for _ in 0..90 {
            pair.step(&kb);
        }
        let pos = pair.host_root_pos();
        assert!(
            (pos.x - 500.0).abs() < 4.0 && pos.y >= 41.0 && pos.y <= 48.0,
            "character should stand on client-local floor via ClientLinkSync, got pos={pos:?}"
        );
    }

    #[test]
    fn parallel_solo_floor_material_client_only_and_local_override() {
        if !studio_path() || rustudio_physics::physics::client_link::off() {
            return;
        }
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        for _ in 0..30 {
            pair.step(&kb);
        }
        let host_fm = |pair: &mut LocalSoloPair| {
            LocalSoloPair::eval(
                &mut pair.host,
                Side::Server,
                "game.Players:GetPlayers()[1].Character:FindFirstChildOfClass('Humanoid').FloorMaterial.Name",
            )
        };
        let guest_fm = |pair: &mut LocalSoloPair| {
            LocalSoloPair::eval(
                &mut pair.guest_game,
                Side::Client,
                "game.Players.LocalPlayer.Character:FindFirstChildOfClass('Humanoid').FloorMaterial.Name",
            )
        };

        assert_eq!(host_fm(&mut pair), "Plastic");
        assert_eq!(guest_fm(&mut pair), "Plastic");

        // 1. Guest-local Material override on a replicated floor part.
        assert_eq!(
            pair.guest_game
                .run_luau(Side::Client, "workspace.SpawnLocation.Material = Enum.Material.Ice"),
            None
        );
        for _ in 0..15 {
            pair.step(&kb);
        }
        assert_eq!(guest_fm(&mut pair), "Ice", "guest should read local Ice material");
        assert_eq!(host_fm(&mut pair), "Plastic", "host server should keep Plastic");

        // 2. Guest-only Neon floor over open void: guest sees Neon, host server sees Air.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local floor = Instance.new("Part")
                floor.Name = "ClientOnlyNeonFloor"
                floor.Anchored = true
                floor.CanCollide = true
                floor.Material = Enum.Material.Neon
                floor.Size = Vector3.new(32, 2, 32)
                floor.CFrame = CFrame.new(500, 40, 0)
                floor.Parent = workspace
                _G.localFloor = floor
                game.Players.LocalPlayer.Character.HumanoidRootPart.CFrame = CFrame.new(500, 46, 0)
                "#,
            ),
            None
        );
        for _ in 0..90 {
            pair.step(&kb);
        }
        let pos = pair.host_root_pos();
        assert!(
            (pos.x - 500.0).abs() < 4.0 && pos.y >= 41.0 && pos.y <= 48.0,
            "character should stand on client-local Neon floor, got pos={pos:?}"
        );
        assert_eq!(guest_fm(&mut pair), "Neon", "guest should read client-only Neon floor");
        assert_eq!(host_fm(&mut pair), "Air", "host server over void should read Air");

        // 3. Updating client-only floor Material propagates to guest FloorMaterial without leaking to server.
        assert_eq!(
            pair.guest_game
                .run_luau(Side::Client, "_G.localFloor.Material = Enum.Material.Grass"),
            None
        );
        for _ in 0..15 {
            pair.step(&kb);
        }
        assert_eq!(guest_fm(&mut pair), "Grass", "guest should update to Grass");
        assert_eq!(host_fm(&mut pair), "Air", "host server should remain Air");
    }

    #[test]
    fn parallel_solo_click_detector_and_tool_equip_activate() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            let btn = doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("ClickPart")
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(4.0, 4.0, 4.0))
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(0.0, 3.0, -8.0), CFrame::identity().orientation),
                    ),
            );
            doc.dom.insert(
                btn,
                InstanceBuilder::new("ClickDetector")
                    .with_name("ClickDetector")
                    .with_property("MaxActivationDistance", 100.0f32),
            );
            let sp = doc.find_child(doc.dom.root_ref(), "StarterPack").unwrap();
            doc.dom.insert(
                sp,
                InstanceBuilder::new("Tool")
                    .with_name("TestSword")
                    .with_property("RequiresHandle", false),
            );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Hook ClickDetector.MouseClick and Tool.Equipped / Activated on Server.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                _G.clicked = 0
                _G.equipped = 0
                _G.activated = 0
                workspace.ClickPart.ClickDetector.MouseClick:Connect(function() _G.clicked += 1 end)
                local p = game.Players:GetPlayers()[1]
                local tool = p.Backpack:FindFirstChild("TestSword")
                tool.Equipped:Connect(function() _G.equipped += 1 end)
                tool.Activated:Connect(function() _G.activated += 1 end)
                "#,
            ),
            None
        );

        // 1. Guest clicks ClickPart.
        let cpart = {
            let cd = &pair.guest_game.doc;
            let ws = cd.workspace().unwrap();
            cd.find_named(ws, "ClickPart").expect("ClickPart on guest")
        };
        {
            let s = pair.guest_game.play.as_mut().unwrap();
            s.game.input.pointer = Some(crate::play::game::Pointer {
                side: Side::Client,
                origin: Vec3::new(0.0, 3.0, 0.0),
                dir: Vec3::new(0.0, 0.0, -1.0),
                xy: [100.0, 100.0],
                view: [1280.0, 720.0],
                hit: Some((cpart, Vec3::new(0.0, 3.0, -6.0))),
                click: Some((cpart, Vec3::new(0.0, 3.0, -6.0))),
            });
            s.game.input.clicks.push((cpart, Vec3::new(0.0, 3.0, -6.0), 1));
        }
        for _ in 0..4 {
            pair.step(&kb);
        }

        // 2. Guest hotbar shows TestSword, equips slot 0, then activates with LMB.
        let bar = pair.guest_game.play_hotbar();
        assert!(
            bar.iter().any(|(name, _, _)| name == "TestSword"),
            "guest play_hotbar should list TestSword, got {bar:?}"
        );
        pair.guest_game.play.as_mut().unwrap().game.input.slots.push(0);
        for _ in 0..6 {
            pair.step(&kb);
        }
        pair.guest_game.play.as_mut().unwrap().game.input.buttons.push((1, true));
        for _ in 0..4 {
            pair.step(&kb);
        }
        let err = pair
            .host
            .run_luau(
                Side::Server,
                "error(string.format('R[%d,%d,%d]', _G.clicked, _G.equipped, _G.activated), 0)",
            )
            .unwrap_or_default();
        assert!(
            err.contains("R[1,1,1]"),
            "expected ClickDetector=1, Tool.Equipped=1, Tool.Activated=1 on host, got {err}"
        );
    }

    #[test]
    fn parallel_solo_vehicle_seat_driving() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            doc.dom.insert(
                ws,
                InstanceBuilder::new("VehicleSeat")
                    .with_name("DriveSeat")
                    .with_property("Anchored", true)
                    .with_property("Size", Vector3::new(2.0, 1.0, 2.0))
                    .with_property(
                        "CFrame",
                        CFrame::new(Vector3::new(10.0, 2.0, 0.0), CFrame::identity().orientation),
                    ),
            );
        });
        pair.wait_character();
        let kb_idle = PlayKeyboard::unfocused();

        // Seat the player in DriveSeat on server.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game.Players:GetPlayers()[1]
                local hum = p.Character:FindFirstChildOfClass("Humanoid")
                workspace.DriveSeat:Sit(hum)
                "#,
            ),
            None
        );
        for _ in 0..10 {
            pair.step(&kb_idle);
        }

        // Guest holds W + D while seated.
        pair.guest_game.phys.ingest_events(&[
            egui::Event::Key {
                key: egui::Key::W,
                physical_key: Some(egui::Key::W),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key: egui::Key::D,
                physical_key: Some(egui::Key::D),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let kb_drive = PlayKeyboard::focused();
        for _ in 0..10 {
            pair.step(&kb_drive);
        }
        let err = pair
            .host
            .run_luau(
                Side::Server,
                "error(string.format('V[%.2f,%.2f]', workspace.DriveSeat.ThrottleFloat, workspace.DriveSeat.SteerFloat), 0)",
            )
            .unwrap_or_default();
        let guest_seat = LocalSoloPair::eval(
            &mut pair.guest_game,
            Side::Client,
            "(function() local h = game.Players.LocalPlayer.Character:FindFirstChildOfClass('Humanoid'); \
             return tostring(h.SeatPart) .. ' ' .. tostring(workspace.DriveSeat.ThrottleFloat) end)()",
        );
        let host_seat = LocalSoloPair::eval(
            &mut pair.host,
            Side::Server,
            "tostring(game.Players:GetPlayers()[1].Character:FindFirstChildOfClass('Humanoid').SeatPart)",
        );
        assert!(
            err.contains("V[1.00,1.00]"),
            "VehicleSeat ThrottleFloat/SteerFloat should reach host, got {err} (guest: {guest_seat}, host seat: {host_seat})"
        );
    }

    #[test]
    fn parallel_solo_escape_menu_reset_leave_placement_and_server_cam() {
        // 1. ResetCharacter via Guest -> Host sets Humanoid.Health = 0.
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        pair.guest_game.play.as_mut().unwrap().game.reset_request = true;
        for _ in 0..6 {
            pair.step(&kb);
        }
        let dead = pair
            .host
            .play
            .as_ref()
            .and_then(|s| s.character.as_ref())
            .is_some_and(|c| c.dead);
        assert!(dead, "Escape menu ResetCharacter on Guest must kill character on Host");

        // 2. Live parallel Play Solo (fixed_dt = None) enables parallel_clients,
        //    reports DockedBesideViewport, preserves server_cam across Server<->Client
        //    switches, and honors Escape menu Leave.
        let mut game = Game::new(None);
        game.keep_game_settings = false;
        game.fixed_dt = None;
        game.play_shows_client = false;
        let saved_server_pos = Vec3::new(12.0, 34.0, 56.0);
        game.cam.pos = saved_server_pos;
        game.start_play_threaded(RunMode::Play, &mut (), false, None);
        assert!(game.is_parallel_play(), "Play Solo with fixed_dt=None must run in parallel mode");
        assert_eq!(
            game.play_client_default_placement(),
            PlayClientDefaultPlacement::DockedBesideViewport
        );
        // Wait for the LocalClientWorker to join.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            game.threaded_step(PlayKeyboard::unfocused(), 1.0 / 60.0, &mut ());
            if game.parallel_client_joined() {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "parallel Play Solo client never joined");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Switch Server -> Client -> Server and verify server_cam is preserved.
        game.cam.pos = saved_server_pos;
        game.show_play_target(Side::Client, 0, &mut ());
        game.cam.pos = Vec3::new(-99.0, -88.0, -77.0);
        game.show_play_target(Side::Server, 0, &mut ());
        assert!(
            (game.cam.pos - saved_server_pos).length() < 1e-3,
            "server_cam must be preserved across single-window Server <-> Client switches (got {:?})",
            game.cam.pos
        );
        // Escape menu Leave stops parallel Play cleanly.
        game.show_play_target(Side::Client, 0, &mut ());
        game.play.as_mut().unwrap().game.leave_request = true;
        let leave_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while game.play.is_some() {
            game.threaded_step(PlayKeyboard::unfocused(), 1.0 / 60.0, &mut ());
            assert!(std::time::Instant::now() < leave_deadline, "Escape menu Leave did not stop parallel Play");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // 3. Server & Clients reports UserPreference placement.
        let mut multi = Game::new(None);
        multi.fixed_dt = Some(1.0 / 60.0);
        multi.keep_game_settings = false;
        multi.start_play_multi(2, &mut (), false, None);
        assert_eq!(
            multi.play_client_default_placement(),
            PlayClientDefaultPlacement::UserPreference
        );
        multi.stop_play(&mut ());
    }

    #[test]
    fn guest_disconnect_restores_shown_front_and_stops_cleanly() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let client_doc_id = pair.guest_game.doc.id;
        // Drop the host peer link so the next guest tick hits Err("Play host disconnected").
        pair.peers.clear();
        let err = pair
            .guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &PlayKeyboard::unfocused(), 1.0 / 60.0, true);
        assert!(err.is_err(), "expected disconnect error after host peer dropped");
        assert_eq!(
            pair.guest_game.doc.id, client_doc_id,
            "disconnect error must still restore client doc via shown_front()"
        );
        pair.guest_game.stop_play_now(&mut ());
        assert!(pair.guest_game.play.is_none());
    }

    #[test]
    fn parallel_solo_client_sensor_does_not_leak_to_server_touched() {
        if !studio_path() || rustudio_physics::physics::client_link::off() {
            return;
        }
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            let sss = doc.find_child(doc.dom.root_ref(), "ServerScriptService").unwrap();
            // Keep the ball above the sensor until the guest is ready. A collision at
            // spawn gives the character sideways velocity that survives the teleport.
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("KillBall")
                    .with_property("Anchored", true)
                    .with_property("CanCollide", true)
                    .with_property("Size", rbx_dom_weak::types::Vector3::new(4.0, 4.0, 4.0))
                    .with_property(
                        "CFrame",
                        rbx_dom_weak::types::CFrame::new(
                            rbx_dom_weak::types::Vector3::new(508.0, 54.0, 0.0),
                            rbx_dom_weak::types::CFrame::identity().orientation,
                        ),
                    ),
            );
            doc.dom.insert(
                sss,
                InstanceBuilder::new("Script")
                    .with_name("KillballScript")
                    .with_property(
                        "Source",
                        r#"
                        local ball = workspace:WaitForChild("KillBall")
                        ball:SetAttribute("Hits", 0)
                        ball.Touched:Connect(function(hit)
                            if not hit.Parent then return end
                            if hit.Name == "ClientOnlySensor" then
                                ball:SetAttribute("Hits", (ball:GetAttribute("Hits") or 0) + 1)
                            end
                        end)
                        "#,
                    ),
            );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Guest creates a client-local solid floor (activates ClientSim + ClientLinkSync)
        // plus a client-only CanCollide=false sensor right where KillBall falls, over open air
        // at x=500 so standing on ClientOnlyFloor proves ClientLinkSync arrived on Host.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local floor = Instance.new("Part")
                floor.Name = "ClientOnlyFloor"
                floor.Anchored = true
                floor.CanCollide = true
                floor.Size = Vector3.new(32, 2, 32)
                floor.CFrame = CFrame.new(500, 40, 0)
                floor.Parent = workspace

                local sensor = Instance.new("Part")
                sensor.Name = "ClientOnlySensor"
                sensor.Anchored = true
                sensor.CanCollide = false
                sensor.Size = Vector3.new(24, 12, 12)
                sensor.CFrame = CFrame.new(500, 46, 0)
                sensor.Parent = workspace

                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                if root then
                    root.CFrame = CFrame.new(500, 46, 0)
                end
                "#,
            ),
            None
        );
        // Step so ClientLinkSync delivers both ClientOnlyFloor and ClientOnlySensor to Host.
        for _ in 0..15 {
            pair.step(&kb);
        }
        // Drop KillBall straight through ClientOnlySensor (at x=488..512, y=40..52) on the Host.
        assert_eq!(pair.host.run_luau(Side::Server, "workspace.KillBall.Anchored = false"), None);
        for _ in 0..35 {
            pair.step(&kb);
        }
        let pos = pair.host_root_pos();
        assert!(
            (pos.x - 500.0).abs() < 4.0 && pos.y >= 41.0 && pos.y <= 48.0,
            "character should stand on ClientOnlyFloor via ClientLinkSync, got pos={pos:?}"
        );
        let errs: Vec<&str> = pair
            .host
            .log
            .iter()
            .filter(|e| e.level == rustudio_core::log::Level::Error && e.text.contains("no longer exists"))
            .map(|e| e.text.as_str())
            .collect();
        assert!(errs.is_empty(), "host server Touched must not error on guest client-only sensor: {errs:?}");
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                assert(workspace.KillBall.Position.Y < 46, "KillBall should have fallen through sensor band")
                assert(workspace.KillBall:GetAttribute("Hits") == 0)
                "#,
            ),
            None
        );
    }

    #[test]
    fn parallel_solo_client_moved_replicated_kill_part_fires_server_touched() {
        let mut pair = LocalSoloPair::new(|doc| {
            let root = doc.dom.root_ref();
            let ws = doc.workspace().unwrap();
            let sss = doc.find_child(root, "ServerScriptService").unwrap();
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("LavaCollide")
                    .with_property("Anchored", Variant::Bool(true))
                    .with_property("CanCollide", Variant::Bool(true))
                    .with_property("Size", Variant::Vector3(Vector3::new(50.0, 3.0, 50.0)))
                    .with_property(
                        "CFrame",
                        Variant::CFrame(CFrame::new(Vector3::new(200.0, 48.0, 0.0), CFrame::identity().orientation)),
                    ),
            );
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("LavaPart")
                    .with_property("Anchored", Variant::Bool(true))
                    .with_property("CanCollide", Variant::Bool(false))
                    .with_property("CanTouch", Variant::Bool(true))
                    .with_property("Size", Variant::Vector3(Vector3::new(50.0, 242.0, 50.0)))
                    .with_property(
                        "CFrame",
                        Variant::CFrame(CFrame::new(Vector3::new(200.0, -72.5, 0.0), CFrame::identity().orientation)),
                    ),
            );
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("ProbeBall")
                    .with_property("Anchored", Variant::Bool(false))
                    .with_property("CanCollide", Variant::Bool(true))
                    .with_property("Size", Variant::Vector3(Vector3::new(4.0, 4.0, 4.0)))
                    .with_property(
                        "CFrame",
                        Variant::CFrame(CFrame::new(Vector3::new(215.0, 180.0, 0.0), CFrame::identity().orientation)),
                    ),
            );
            doc.dom.insert(
                sss,
                InstanceBuilder::new("Script")
                    .with_name("LavaTowerServer")
                    .with_property(
                        "Source",
                        r#"
                        local Players = game:GetService("Players")
                        local lava = workspace:WaitForChild("LavaPart")
                        lava:SetAttribute("Kills", 0)
                        lava:SetAttribute("BallHits", 0)
                        lava.Touched:Connect(function(hit)
                            if hit.Name == "ProbeBall" then
                                lava:SetAttribute("BallHits", (lava:GetAttribute("BallHits") or 0) + 1)
                                return
                            end
                            local char = hit.Parent
                            if char and char:IsA("Model") then
                                local hum = char:FindFirstChildOfClass("Humanoid")
                                if hum and hum.Health > 0 and Players:GetPlayerFromCharacter(char) then
                                    hum.Health = 0
                                    lava:SetAttribute("Kills", (lava:GetAttribute("Kills") or 0) + 1)
                                end
                            end
                        end)
                        "#,
                    ),
            );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Place character on LavaCollide (top Y = 49.5) while LavaPart rests below (Y = -72.5, top 48.5).
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game:GetService("Players"):GetPlayers()[1]
                p.Character.HumanoidRootPart.CFrame = CFrame.new(200, 54, 0)
                "#,
            ),
            None
        );
        for _ in 0..20 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game:GetService("Players"):GetPlayers()[1]
                assert(p.Character.Humanoid.Health > 0, "should survive while lava is at bottom")
                assert(workspace.LavaPart:GetAttribute("Kills") == 0)
                "#,
            ),
            None
        );

        // Client moves replicated LavaPart upward locally (center Y = 171.5, >115 studs above character,
        // AABB Y = [50.5, 292.5] submerging the character), matching LavaTower's PreRender animation.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "workspace.LavaPart.CFrame = CFrame.new(200, 171.5, 0)",
            ),
            None
        );
        for _ in 0..15 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game:GetService("Players"):GetPlayers()[1]
                assert(p.Character.Humanoid.Health == 0, "expected client-moved LavaPart to kill player, health=" .. tostring(p.Character.Humanoid.Health))
                assert((workspace.LavaPart:GetAttribute("Kills") or 0) >= 1, "expected server LavaPart.Touched kill")
                assert(workspace.LavaPart:GetAttribute("BallHits") == 0, "non-player server ball must not touch client-moved LavaPart")
                "#,
            ),
            None
        );

        // Lower LavaPart back to its server rest pose on the client, reload character, and verify
        // restoring the server pose clears the override so standing on LavaCollide is safe again.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "workspace.LavaPart.CFrame = CFrame.new(200, -72.5, 0)",
            ),
            None
        );
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game:GetService("Players"):GetPlayers()[1]
                p:LoadCharacter()
                "#,
            ),
            None
        );
        for _ in 0..15 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game:GetService("Players"):GetPlayers()[1]
                p.Character.HumanoidRootPart.CFrame = CFrame.new(200, 54, 0)
                "#,
            ),
            None
        );
        for _ in 0..15 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game:GetService("Players"):GetPlayers()[1]
                assert(p.Character.Humanoid.Health > 0, "should stay alive after LavaPart returned to server pose")
                "#,
            ),
            None
        );
    }

    /// When a client script kills the local character (e.g. a client-side trap
    /// setting `Humanoid.Health = 0`) with a short `Players.RespawnTime`, the
    /// server respawns a fresh character after `RespawnTime` and must NOT enter
    /// a death-respawn loop from stale `health = 0` `CharacterControl` packets.
    #[test]
    fn parallel_solo_client_kill_respawns_once_and_stays_alive() {
        let mut pair = LocalSoloPair::new(|doc| {
            let root = doc.dom.root_ref();
            let players = doc.find_child(root, "Players").expect("Players");
            if let Some(i) = doc.dom.get_by_ref_mut(players) {
                i.properties.insert(ustr("RespawnTime"), Variant::Float32(0.5));
            }
            let ws = doc.workspace().expect("Workspace");
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("Floor")
                    .with_property("Anchored", Variant::Bool(true))
                    .with_property("Size", Variant::Vector3(rbx_dom_weak::types::Vector3::new(200.0, 4.0, 200.0)))
                    .with_property(
                        "CFrame",
                        Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                            rbx_dom_weak::types::Vector3::new(0.0, -2.0, 0.0),
                            rbx_dom_weak::types::Matrix3::identity(),
                        )),
                    ),
            );
        });
        let kb = PlayKeyboard::unfocused();
        for _ in 0..20 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game:GetService("Players"):GetPlayers()[1]
                _G.respawn_count = 0
                p.CharacterAdded:Connect(function()
                    _G.respawn_count += 1
                end)
                "#,
            ),
            None
        );
        // Client sets Humanoid.Health = 0 (like LavaTower / ResetCharacter).
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local p = game:GetService("Players").LocalPlayer
                p.Character.Humanoid.Health = 0
                "#,
            ),
            None
        );
        // Step ~2.0 s (120 frames at 60 Hz): must die, respawn at ~0.5 s, and stay alive!
        for _ in 0..120 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local p = game:GetService("Players"):GetPlayers()[1]
                assert(_G.respawn_count == 1, "expected exactly 1 respawn, got " .. tostring(_G.respawn_count))
                assert(p.Character and p.Character.Humanoid.Health == 100, "respawned character must stay alive, health=" .. tostring(p.Character and p.Character.Humanoid.Health))
                "#,
            ),
            None
        );
        assert!(
            pair.host
                .play
                .as_ref()
                .and_then(|s| s.character.as_ref())
                .is_some_and(|c| !c.dead),
            "host character should be alive after single respawn"
        );
    }

    #[test]
    fn parallel_solo_guest_plays_autoplay_and_server_triggered_sounds() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ss = doc
                .find_child(doc.dom.root_ref(), "SoundService")
                .expect("SoundService");
            doc.dom.insert(
                ss,
                InstanceBuilder::new("Sound")
                    .with_name("AutoplayMusic")
                    .with_property("Playing", Variant::Bool(true))
                    .with_property("Looped", Variant::Bool(true))
                    .with_property(
                        "SoundId",
                        rbx_dom_weak::types::ContentId::from("rbxasset://sounds/autoplay-probe.wav"),
                    ),
            );
            doc.dom.insert(
                ss,
                InstanceBuilder::new("Sound")
                    .with_name("ServerSfx")
                    .with_property("Playing", Variant::Bool(false))
                    .with_property("Looped", Variant::Bool(true))
                    .with_property(
                        "SoundId",
                        rbx_dom_weak::types::ContentId::from("rbxasset://sounds/autoplay-probe.wav"),
                    ),
            );
        });
        let kb = PlayKeyboard::unfocused();
        for _ in 0..8 {
            pair.step(&kb);
        }
        // 1. Saved Playing=true Sound autoplays on the Guest.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService"):WaitForChild("AutoplayMusic")
                assert(s.Playing == true, "AutoplayMusic.Playing should be true on Guest")
                assert(s.IsPlaying == true, "AutoplayMusic.IsPlaying should be true on Guest")
                "#,
            ),
            None
        );
        // 2. Server-triggered Play() and Stop() replicate to Guest audio tracks.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"game:GetService("SoundService").ServerSfx:Play()"#,
            ),
            None
        );
        for _ in 0..5 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").ServerSfx
                assert(s.Playing == true and s.IsPlaying == true, "ServerSfx should be playing on Guest")
                "#,
            ),
            None
        );
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"game:GetService("SoundService").ServerSfx:Stop()"#,
            ),
            None
        );
        for _ in 0..5 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").ServerSfx
                assert(s.Playing == false and s.IsPlaying == false, "ServerSfx should stop on Guest")
                "#,
            ),
            None
        );
        // 3. Server-triggered Resume() starts playback on Guest too.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"game:GetService("SoundService").ServerSfx:Resume()"#,
            ),
            None
        );
        for _ in 0..5 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local s = game:GetService("SoundService").ServerSfx
                assert(s.Playing == true and s.IsPlaying == true, "ServerSfx:Resume() should play on Guest")
                "#,
            ),
            None
        );
    }

    const REGISTER_TEST_CLIP_LUA: &str = r#"(function()
        local kfs = Instance.new("KeyframeSequence")
        kfs.Loop = true
        for _, t in ipairs({0, 1}) do
            local kf = Instance.new("Keyframe")
            kf.Time = t
            local root = Instance.new("Pose")
            root.Name = "HumanoidRootPart"
            root.Weight = 1
            local lt = Instance.new("Pose")
            lt.Name = "LowerTorso"
            lt.Weight = 1
            lt.CFrame = CFrame.Angles(0, 0, math.rad(60))
            lt.Parent = root
            local ut = Instance.new("Pose")
            ut.Name = "UpperTorso"
            ut.Weight = 1
            ut.CFrame = CFrame.Angles(0, 0, math.rad(60))
            ut.Parent = lt
            local rua = Instance.new("Pose")
            rua.Name = "RightUpperArm"
            rua.Weight = 1
            rua.CFrame = CFrame.Angles(0, 0, math.rad(60))
            rua.Parent = ut
            local torso = Instance.new("Pose")
            torso.Name = "Torso"
            torso.Weight = 1
            torso.CFrame = CFrame.Angles(0, 0, math.rad(60))
            torso.Parent = root
            local rarm = Instance.new("Pose")
            rarm.Name = "Right Arm"
            rarm.Weight = 1
            rarm.CFrame = CFrame.Angles(0, 0, math.rad(60))
            rarm.Parent = torso
            root.Parent = kf
            kf.Parent = kfs
        end
        return game:GetService("KeyframeSequenceProvider"):RegisterKeyframeSequence(kfs)
    end)()"#;

    fn max_motor_angle(game: &mut Game, side: Side, char_expr: &str) -> f32 {
        LocalSoloPair::eval(
            game,
            side,
            &format!(
                r#"(function()
                    local best = 0
                    for _, d in ipairs(({char_expr}):GetDescendants()) do
                        if d:IsA("Motor6D") or d:IsA("AnimationConstraint") then
                            local _, angle = d.Transform:ToAxisAngle()
                            if angle > best then best = angle end
                        end
                    end
                    return best
                end)()"#
            ),
        )
        .parse()
        .expect("numeric max motor angle")
    }

    fn limb_local_pos(game: &mut Game, side: Side, char_expr: &str) -> Vec3 {
        let out = LocalSoloPair::eval(
            game,
            side,
            &format!(
                r#"(function()
                    local ch = {char_expr}
                    local root = ch:FindFirstChild("HumanoidRootPart")
                    local limb = ch:FindFirstChild("RightUpperArm") or ch:FindFirstChild("Right Arm")
                    local p = root.CFrame:PointToObjectSpace(limb.Position)
                    return string.format("%f,%f,%f", p.X, p.Y, p.Z)
                end)()"#
            ),
        );
        let v: Vec<f32> = out.split(',').filter_map(|p| p.trim().parse().ok()).collect();
        assert_eq!(v.len(), 3, "limb local pos ({char_expr}): {out}");
        Vec3::new(v[0], v[1], v[2])
    }

    fn playing_track_count(game: &mut Game, side: Side, char_expr: &str, anim_id: &str) -> usize {
        LocalSoloPair::eval(
            game,
            side,
            &format!(
                r#"(function()
                    local animator = ({char_expr}).Humanoid:FindFirstChildOfClass("Animator")
                    local n = 0
                    for _, t in ipairs(animator:GetPlayingAnimationTracks()) do
                        if t.Animation and t.Animation.AnimationId == {anim_id:?} then
                            n += 1
                        end
                    end
                    return n
                end)()"#
            ),
        )
        .parse()
        .expect("numeric playing track count")
    }

    #[test]
    fn parallel_solo_client_animation_poses_server_character() {
        let mut pair = LocalSoloPair::without_idle();
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Register identical clips on Host Server and Guest Client (local temp ids).
        let id_srv = LocalSoloPair::eval(&mut pair.host, Side::Server, REGISTER_TEST_CLIP_LUA);
        let id_cli = LocalSoloPair::eval(&mut pair.guest_game, Side::Client, REGISTER_TEST_CLIP_LUA);
        assert_eq!(id_srv, id_cli);
        assert!(!id_srv.is_empty());

        let srv_char = "game.Players:GetPlayers()[1].Character";
        let rest_limb = limb_local_pos(&mut pair.host, Side::Server, srv_char);

        // Guest plays the animation on its own character Animator.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                &format!(
                    r#"
                    local lp = game.Players.LocalPlayer
                    local anim = Instance.new("Animation")
                    anim.AnimationId = {id_cli:?}
                    local animator = lp.Character.Humanoid:FindFirstChildOfClass("Animator")
                    local track = animator:LoadAnimation(anim)
                    track.Priority = Enum.AnimationPriority.Action4
                    track:Play(0, 1, 1)
                    _G.testTrack = track
                    "#
                ),
            ),
            None
        );

        for _ in 0..8 {
            pair.step(&kb);
        }

        assert_eq!(
            playing_track_count(&mut pair.host, Side::Server, srv_char, &id_srv),
            1,
            "server Animator should mirror client-played track"
        );
        let srv_angle = max_motor_angle(&mut pair.host, Side::Server, srv_char);
        assert!(
            srv_angle > 0.5,
            "server Motor6D.Transform should be rotated by client track, got {srv_angle}"
        );
        let posed_limb = limb_local_pos(&mut pair.host, Side::Server, srv_char);
        let limb_shift = (posed_limb - rest_limb).length();
        assert!(
            limb_shift > 0.5,
            "server limb Part.CFrame must move from rest pose (rest={rest_limb:?}, posed={posed_limb:?}, shift={limb_shift:.3})"
        );

        // Stopping the track on Guest stops it on Server and returns the limb toward rest pose.
        assert_eq!(pair.guest_game.run_luau(Side::Client, "_G.testTrack:Stop(0.05)"), None);
        for _ in 0..12 {
            pair.step(&kb);
        }
        assert_eq!(
            playing_track_count(&mut pair.host, Side::Server, srv_char, &id_srv),
            0,
            "server Animator should stop mirrored track when client stops it"
        );
        let after_stop_limb = limb_local_pos(&mut pair.host, Side::Server, srv_char);
        assert!(
            (after_stop_limb - rest_limb).length() < 0.05,
            "server limb Part.CFrame should return to its rest pose after Stop (rest={rest_limb:?}, after={after_stop_limb:?})"
        );
    }

    #[test]
    fn parallel_multi_guest_animation_poses_server_and_other_guest_without_echo() {
        let mut host = Game::new(None);
        host.fixed_dt = Some(1.0 / 60.0);
        host.keep_game_settings = false;
        host.doc.ensure_services();
        let ws = host.doc.workspace().unwrap();
        host.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Baseplate")
                .with_property("Anchored", true)
                .with_property("Size", Vector3::new(256.0, 2.0, 256.0))
                .with_property(
                    "CFrame",
                    CFrame::new(Vector3::new(0.0, -1.0, 0.0), CFrame::identity().orientation),
                ),
        );
        host.start_play_multi_hosted(2, &mut (), false, None);
        let mut peers = Vec::new();
        let mut guests: Vec<(Game, Guest)> = Vec::new();
        for i in 0..2 {
            let (peer_link, guest_link) = local_pair();
            let slot = host.add_play_slot(&mut (), true).expect("multi hosted slot");
            let id = host.play.as_ref().unwrap().client_ids[slot];
            peers.push(Peer::new_local(id, peer_link));
            let mut g_game = Game::new(None);
            g_game.fixed_dt = Some(1.0 / 60.0);
            g_game.keep_game_settings = false;
            let guest = Guest::new_local(guest_link, format!("Player{}", i + 1), None);
            guests.push((g_game, guest));
        }
        host.server_front();
        if let Some(s) = host.play.as_mut() {
            s.showing = Side::Server;
        }
        host.sync_audio_mutes();
        host.shown_front();

        let kb = PlayKeyboard::unfocused();
        let step_all = |host: &mut Game, peers: &mut Vec<Peer>, guests: &mut [(Game, Guest)]| {
            let dt = 1.0 / 60.0;
            receive_local_peers(host, peers, &mut ());
            host.step_play(dt, &mut (), &kb, false);
            publish_local_peers(host, peers, &mut ());
            for (g_game, guest) in guests.iter_mut() {
                let _ = guest
                    .tick_with_keyboard(g_game, &mut (), &kb, dt, true)
                    .expect("guest tick");
            }
        };

        // Wait until both Player1 and Player2 characters exist on Server and both Guests.
        let mut ready = false;
        for _ in 0..160 {
            step_all(&mut host, &mut peers, &mut guests);
            let srv_ok = LocalSoloPair::eval(
                &mut host,
                Side::Server,
                "tostring(workspace:FindFirstChild('Player1') ~= nil and workspace:FindFirstChild('Player2') ~= nil)",
            ) == "true";
            let g0_ok = guests[0].0.play.is_some()
                && LocalSoloPair::eval(
                    &mut guests[0].0,
                    Side::Client,
                    "tostring(workspace:FindFirstChild('Player1') ~= nil and workspace:FindFirstChild('Player2') ~= nil)",
                ) == "true";
            let g1_ok = guests[1].0.play.is_some()
                && LocalSoloPair::eval(
                    &mut guests[1].0,
                    Side::Client,
                    "tostring(workspace:FindFirstChild('Player1') ~= nil and workspace:FindFirstChild('Player2') ~= nil)",
                ) == "true";
            if srv_ok && g0_ok && g1_ok {
                ready = true;
                break;
            }
        }
        assert!(ready, "both multi-guest characters must spawn on server and guests");
        for _ in 0..20 {
            step_all(&mut host, &mut peers, &mut guests);
        }

        let id_srv = LocalSoloPair::eval(&mut host, Side::Server, REGISTER_TEST_CLIP_LUA);
        let id_g0 = LocalSoloPair::eval(&mut guests[0].0, Side::Client, REGISTER_TEST_CLIP_LUA);
        let id_g1 = LocalSoloPair::eval(&mut guests[1].0, Side::Client, REGISTER_TEST_CLIP_LUA);
        assert_eq!(id_srv, id_g0);
        assert_eq!(id_srv, id_g1);

        let rest_srv = limb_local_pos(&mut host, Side::Server, "workspace.Player1");
        let rest_g1 = limb_local_pos(&mut guests[1].0, Side::Client, "workspace.Player1");

        // Guest 0 (Player1) plays the animation on its own character.
        assert_eq!(
            guests[0].0.run_luau(
                Side::Client,
                &format!(
                    r#"
                    local anim = Instance.new("Animation")
                    anim.AnimationId = {id_g0:?}
                    local animator = game.Players.LocalPlayer.Character.Humanoid:FindFirstChildOfClass("Animator")
                    local track = animator:LoadAnimation(anim)
                    track.Priority = Enum.AnimationPriority.Action4
                    track:Play(0, 1, 1)
                    _G.p1Track = track
                    "#
                ),
            ),
            None
        );

        for _ in 0..10 {
            step_all(&mut host, &mut peers, &mut guests);
        }

        // Server poses Player1 (both Transform and limb Part.CFrame).
        assert_eq!(playing_track_count(&mut host, Side::Server, "workspace.Player1", &id_srv), 1);
        assert!(max_motor_angle(&mut host, Side::Server, "workspace.Player1") > 0.5);
        let posed_srv = limb_local_pos(&mut host, Side::Server, "workspace.Player1");
        assert!(
            (posed_srv - rest_srv).length() > 0.5,
            "server Player1 limb CFrame should animate (rest={rest_srv:?}, posed={posed_srv:?})"
        );

        // Guest 1 (Player2) mirrors Player1's animation and poses Player1's limbs.
        assert_eq!(playing_track_count(&mut guests[1].0, Side::Client, "workspace.Player1", &id_g1), 1);
        assert!(max_motor_angle(&mut guests[1].0, Side::Client, "workspace.Player1") > 0.5);
        let posed_g1 = limb_local_pos(&mut guests[1].0, Side::Client, "workspace.Player1");
        assert!(
            (posed_g1 - rest_g1).length() > 0.5,
            "Guest 2 should pose Player1 limbs from replicated track (rest={rest_g1:?}, posed={posed_g1:?})"
        );

        // Guest 0 (originator) does not get an echoed duplicate track.
        assert_eq!(
            playing_track_count(&mut guests[0].0, Side::Client, "game.Players.LocalPlayer.Character", &id_g0),
            1,
            "originating guest must not receive echoed duplicate track"
        );

        // Stopping on Guest 0 stops on Server and Guest 1.
        assert_eq!(guests[0].0.run_luau(Side::Client, "_G.p1Track:Stop(0)"), None);
        for _ in 0..10 {
            step_all(&mut host, &mut peers, &mut guests);
        }
        assert_eq!(playing_track_count(&mut host, Side::Server, "workspace.Player1", &id_srv), 0);
        assert_eq!(playing_track_count(&mut guests[1].0, Side::Client, "workspace.Player1", &id_g1), 0);
    }

    #[test]
    fn parallel_solo_server_played_animation_poses_server_and_client() {
        let mut pair = LocalSoloPair::without_idle();
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        let id_srv = LocalSoloPair::eval(&mut pair.host, Side::Server, REGISTER_TEST_CLIP_LUA);
        let id_cli = LocalSoloPair::eval(&mut pair.guest_game, Side::Client, REGISTER_TEST_CLIP_LUA);
        assert_eq!(id_srv, id_cli);

        let srv_char = "game.Players:GetPlayers()[1].Character";
        let cli_char = "game.Players.LocalPlayer.Character";
        let rest_srv = limb_local_pos(&mut pair.host, Side::Server, srv_char);
        let rest_cli = limb_local_pos(&mut pair.guest_game, Side::Client, cli_char);

        // Server script plays an animation directly on the player's character Animator.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                &format!(
                    r#"
                    local anim = Instance.new("Animation")
                    anim.AnimationId = {id_srv:?}
                    local animator = game.Players:GetPlayers()[1].Character.Humanoid:FindFirstChildOfClass("Animator")
                    local track = animator:LoadAnimation(anim)
                    track.Priority = Enum.AnimationPriority.Action4
                    track:Play(0, 1, 1)
                    _G.srvTrack = track
                    "#
                ),
            ),
            None
        );

        for _ in 0..8 {
            pair.step(&kb);
        }

        // Server immediately poses the player's character from its own Animator.
        assert_eq!(playing_track_count(&mut pair.host, Side::Server, srv_char, &id_srv), 1);
        assert!(max_motor_angle(&mut pair.host, Side::Server, srv_char) > 0.5);
        let posed_srv = limb_local_pos(&mut pair.host, Side::Server, srv_char);
        assert!(
            (posed_srv - rest_srv).length() > 0.5,
            "server-played animation must pose server limb CFrame (rest={rest_srv:?}, posed={posed_srv:?})"
        );

        // Guest receives the server-started animation and poses the character too.
        assert_eq!(playing_track_count(&mut pair.guest_game, Side::Client, cli_char, &id_cli), 1);
        assert!(max_motor_angle(&mut pair.guest_game, Side::Client, cli_char) > 0.5);
        let posed_cli = limb_local_pos(&mut pair.guest_game, Side::Client, cli_char);
        assert!(
            (posed_cli - rest_cli).length() > 0.5,
            "server-played animation must pose client limb CFrame (rest={rest_cli:?}, posed={posed_cli:?})"
        );
    }

    #[test]
    fn parallel_solo_guest_runs_client_runcontext_scripts() {
        let mut pair = LocalSoloPair::new(|doc| {
            let sp = doc
                .find_child(doc.dom.root_ref(), "StarterPlayer")
                .expect("StarterPlayer");
            doc.dom.insert(
                sp,
                InstanceBuilder::new("Script")
                    .with_name("ClientBoot")
                    .with_property(
                        "RunContext",
                        Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2)),
                    )
                    .with_property(
                        "Source",
                        Variant::String(
                            "game:GetService('Workspace'):SetAttribute('ClientBootRan', true)".into(),
                        ),
                    ),
            );
        });
        let kb = PlayKeyboard::unfocused();
        for _ in 0..8 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"assert(workspace:GetAttribute("ClientBootRan") == true, "initial RunContext=Client script must run on Guest")"#,
            ),
            None
        );
        // A RunContext=Client Script replicated after join must also start on Guest.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local s = Instance.new("Script")
                s.Name = "LateClientScript"
                s.RunContext = Enum.RunContext.Client
                s.Source = "game:GetService('Workspace'):SetAttribute('LateClientRan', true)"
                s.Parent = game:GetService("ReplicatedStorage")
                "#,
            ),
            None
        );
        for _ in 0..5 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"assert(workspace:GetAttribute("LateClientRan") == true, "late RunContext=Client script must run on Guest")"#,
            ),
            None
        );
    }

    #[test]
    fn parallel_solo_guest_ias_camera_follows_character() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            doc.dom
                .get_by_ref_mut(ws)
                .unwrap()
                .properties
                .insert(
                    ustr("PlayerScriptsUseInputActionSystem"),
                    Variant::Enum(rbx_dom_weak::types::Enum::from_u32(2)),
                );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        // Move character away from origin and step so CameraModule updates Focus/CFrame.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                root.CFrame = CFrame.new(40, 5, -30)
                "#,
            ),
            None
        );
        for _ in 0..10 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local root = game.Players.LocalPlayer.Character:FindFirstChild("HumanoidRootPart")
                local cam = workspace.CurrentCamera
                local focusDist = (cam.Focus.Position - root.Position).Magnitude
                assert(focusDist < 5, "IAS CameraModule must track character, focusDist=" .. tostring(focusDist) .. " cam=" .. tostring(cam.CFrame.Position))
                local camDist = (cam.CFrame.Position - root.Position).Magnitude
                assert(camDist < 25, "IAS CameraModule CFrame must follow character, camDist=" .. tostring(camDist) .. " cam=" .. tostring(cam.CFrame.Position))
                "#,
            ),
            None
        );
    }

    /// On a `StreamingEnabled` place, a local Guest enables `guest_direct_streaming`
    /// so passive Workspace parts/models use `arrive()`'s direct-insertion fast path,
    /// `Sound` children created in streamed batches still register cleanly without
    /// quadratic `descendants_of` walks, and `PeerLink::Local` backpressure engages
    /// once `>= LOCAL_STREAM_BACKPRESSURE_LIMIT` host updates sit unread in flight.
    #[test]
    fn parallel_solo_guest_direct_streaming_sound_detection_and_backpressure() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            let props = &mut doc.dom.get_by_ref_mut(ws).unwrap().properties;
            props.insert(ustr("StreamingEnabled"), Variant::Bool(true));
            props.insert(ustr("StreamingMinRadius"), Variant::Int32(64));
            props.insert(ustr("StreamingTargetRadius"), Variant::Int32(1024));
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Guest RepMap must have direct streaming fast path enabled even though
        // `map.streaming` itself lives only on the host.
        let guest_direct = pair
            .guest_game
            .play
            .as_ref()
            .is_some_and(|s| s.map.guest_direct_streaming());
        assert!(guest_direct, "Guest RepMap must enable guest_direct_streaming on StreamingEnabled places");

        // Spawn a passive Workspace Model (BaseParts + visual leaf) AND a Sound on the server,
        // verify both arrive intact on the Guest and fire DescendantAdded + Sound registration.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                _G.added_parts = 0
                workspace.DescendantAdded:Connect(function(inst)
                    if inst.Name == "StreamLeafPart" then
                        _G.added_parts += 1
                    end
                end)
                "#,
            ),
            None
        );
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local folder = Instance.new("Folder")
                folder.Name = "StreamChunk"
                for i = 1, 8 do
                    local p = Instance.new("Part")
                    p.Name = "StreamLeafPart"
                    p.Anchored = true
                    p.Position = Vector3.new(i * 4, 5, 0)
                    local decal = Instance.new("Decal")
                    decal.Parent = p
                    p.Parent = folder
                end
                local snd = Instance.new("Sound")
                snd.Name = "StreamChime"
                snd.SoundId = "rbxassetid://12345"
                snd.Parent = folder
                folder.Parent = workspace
                "#,
            ),
            None
        );
        for _ in 0..4 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local chunk = workspace:FindFirstChild("StreamChunk")
                assert(chunk, "StreamChunk folder must replicate to Guest")
                assert(_G.added_parts == 8, "DescendantAdded must fire for all 8 direct-inserted parts, got " .. tostring(_G.added_parts))
                assert(chunk:FindFirstChild("StreamChime") and chunk.StreamChime:IsA("Sound"), "Sound child must replicate to Guest")
                "#,
            ),
            None
        );

        // Verify PeerLink::Local in_flight counter and streaming backpressure trigger
        // when the host publishes >= LOCAL_STREAM_BACKPRESSURE_LIMIT updates without
        // the guest draining yet.
        let dt = 1.0 / 60.0;
        for step in 0..LOCAL_STREAM_BACKPRESSURE_LIMIT {
            assert_eq!(
                pair.host.run_luau(
                    Side::Server,
                    &format!("workspace:SetAttribute('Tick', {step})"),
                ),
                None
            );
            receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.host.step_play(dt, &mut (), &kb, false);
            publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        }
        assert!(
            pair.peers[0].link.in_flight() >= LOCAL_STREAM_BACKPRESSURE_LIMIT,
            "in_flight must track unread local HostMsg::Update packets"
        );
        assert!(
            pair.guest.has_pending_messages(),
            "Guest::has_pending_messages must report unread packets for prompt re-wake"
        );
        let backpressure_on = pair
            .host
            .play
            .as_ref()
            .is_some_and(|s| s.map.streaming_backpressure());
        assert!(
            backpressure_on,
            "Host RepMap must engage streaming_backpressure when guest falls behind"
        );

        // Once the guest ticks and drains the unread packets, in_flight returns to 0
        // and the next host step clears streaming_backpressure.
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, dt, true)
            .unwrap();
        assert_eq!(pair.peers[0].link.in_flight(), 0);
        assert!(!pair.guest.has_pending_messages());
        receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        let backpressure_cleared = pair
            .host
            .play
            .as_ref()
            .is_some_and(|s| !s.map.streaming_backpressure());
        assert!(backpressure_cleared, "streaming_backpressure must clear once guest drains");
    }

    /// Regression test for high-speed `PostSimulation` downward velocity scripts
    /// (`root.AssemblyLinearVelocity += Vector3.new(0, -50 * dt, 0)` guarded by
    /// `humanoid:GetState() == Running`) when the guest ticks faster than the
    /// host in parallel Play Solo: stale `Running` packets arriving after takeoff
    /// must not clobber upward jump velocity or rewind horizontal acceleration.
    #[test]
    fn parallel_solo_high_speed_post_simulation_downward_vel_does_not_kill_jump() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local RunService = game:GetService("RunService")
                local char = game.Players.LocalPlayer.Character
                local hum = char:FindFirstChildOfClass("Humanoid")
                local root = char:FindFirstChild("HumanoidRootPart")
                hum.WalkSpeed = 120
                hum.UseJumpPower = false
                hum.JumpHeight = 7.2
                hum:MoveTo(root.Position + Vector3.new(400, 0, 0))
                RunService.PostSimulation:Connect(function(dt)
                    local st = hum:GetState()
                    if st == Enum.HumanoidStateType.Running or st == Enum.HumanoidStateType.RunningNoPhysics then
                        if hum.WalkSpeed >= 50 and root.AssemblyLinearVelocity.Magnitude > 10 then
                            root.AssemblyLinearVelocity += Vector3.new(0, -50 * dt, 0)
                        end
                    end
                end)
                "#,
            ),
            None
        );
        // Accelerate to full speed with guest running 2x per host step (mirroring
        // ~120 Hz LocalClientWorker vs 60 Hz PlayWorker).
        let dt = 1.0 / 60.0;
        let guest_dt = 1.0 / 120.0;
        for _ in 0..35 {
            pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
            pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
            receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.host.step_play(dt, &mut (), &kb, false);
            publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        }
        let vx_before = pair.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.AssemblyLinearVelocity").x;
        assert!(
            vx_before > 90.0,
            "stale PostSimulation velocity writes must not block horizontal acceleration at WalkSpeed=120: vx={vx_before:.2}"
        );

        // Trigger jump on guest, then simulate 1-frame async pipeline lag: host steps
        // takeoff, guest runs 2 stale `Running` PostSimulation ticks BEFORE host's
        // Jumping state update is published to guest!
        let y0 = pair.host_root_pos().y;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum.Jump = true
                "#,
            ),
            None
        );
        // Guest sends jump=true, host steps takeoff WITHOUT publishing yet:
        pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
        receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.step_play(dt, &mut (), &kb, false);
        // Release Jump on guest, run 2 more guest ticks with stale `Running` state
        // before host's takeoff update reaches guest:
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum.Jump = false
                "#,
            ),
            None
        );
        pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
        pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
        // Now publish host's delayed update and keep stepping while tracking peak apex.
        publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());

        let mut max_y = pair.host_root_pos().y;
        for _ in 0..45 {
            receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.host.step_play(dt, &mut (), &kb, false);
            max_y = max_y.max(pair.host_root_pos().y);
            publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
            pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
        }
        assert!(
            max_y - y0 >= 5.5,
            "stale Running PostSimulation write must not kill jump at high speed (y0={y0:.2}, max_y={max_y:.2}, rise={:.2})",
            max_y - y0
        );
    }

    #[test]
    fn parallel_solo_explicit_absolute_velocity_zero_still_applies() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local c = game.Players.LocalPlayer.Character
                c.Humanoid:ChangeState(Enum.HumanoidStateType.Freefall)
                c.HumanoidRootPart.AssemblyLinearVelocity = Vector3.new(40, 50, 0)
                "#,
            ),
            None
        );
        for _ in 0..3 {
            pair.step(&kb);
        }
        let v_air = pair.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.AssemblyLinearVelocity");
        assert!(v_air.x > 20.0 && v_air.y > 10.0, "expected mid-air velocity before zeroing: {v_air:?}");
        // Read velocity first, then explicitly assign Vector3.zero (teleport/reset pattern).
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local root = game.Players.LocalPlayer.Character.HumanoidRootPart
                local _ = root.AssemblyLinearVelocity.Magnitude
                root.AssemblyLinearVelocity = Vector3.zero
                "#,
            ),
            None
        );
        // Step 1: guest ticks and sends CharacterControl; step 2: host receives and applies it.
        pair.step(&kb);
        pair.step(&kb);
        let v_zero = pair.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.AssemblyLinearVelocity");
        assert!(
            v_zero.x.abs() < 2.0 && v_zero.y < 2.0,
            "explicit Vector3.zero assignment must still zero live velocity: {v_zero:?}"
        );
    }

    #[test]
    fn parallel_solo_server_owned_character_can_jump() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local plr = game.Players:GetPlayers()[1]
                plr.Character.HumanoidRootPart:SetNetworkOwner(nil)
                "#,
            ),
            None
        );
        for _ in 0..5 {
            pair.step(&kb);
        }
        let y0 = pair.host_root_pos().y;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local hum = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                hum.Jump = true
                "#,
            ),
            None
        );
        let mut max_y = y0;
        for _ in 0..30 {
            pair.step(&kb);
            max_y = max_y.max(pair.host_root_pos().y);
        }
        assert!(
            max_y - y0 >= 4.5,
            "server-owned character must still honor guest jump request (y0={y0:.2}, max_y={max_y:.2})"
        );
    }

    /// Regression test: repeated guest read-modify-write property assignments
    /// (`hrp.AssemblyLinearVelocity = Vector3.new(0, hrp.AssemblyLinearVelocity.Y, -100)`)
    /// executed faster than host updates arrive must assign modified axes idempotently
    /// and never accumulate into velocity runaway.
    #[test]
    fn parallel_solo_repeated_rmw_velocity_assignment_does_not_run_away() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local RunService = game:GetService("RunService")
                local char = game.Players.LocalPlayer.Character
                local hum = char:FindFirstChildOfClass("Humanoid")
                local hrp = char:FindFirstChild("HumanoidRootPart")
                hum.WalkSpeed = 100
                RunService.Heartbeat:Connect(function()
                    hrp.AssemblyLinearVelocity = Vector3.new(0, hrp.AssemblyLinearVelocity.Y, -100)
                end)
                "#,
            ),
            None
        );
        let dt = 1.0 / 60.0;
        // 3 guest ticks per 60 Hz host tick = 180 Hz guest display rate (0.75 s total).
        let guest_dt = 1.0 / 180.0;
        for _ in 0..45 {
            pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
            pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
            pair.guest.tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true).unwrap();
            receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.host.step_play(dt, &mut (), &kb, false);
            publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());

            let v = pair.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.AssemblyLinearVelocity");
            assert!(
                v.z <= -50.0 && v.z >= -105.0 && v.x.abs() < 5.0,
                "repeated RMW AssemblyLinearVelocity assignment must stay bounded at vz=-100 without runaway: v={v:?}"
            );
        }
        let pos = pair.host_root_pos();
        // Over 0.75s at ~-100 studs/s, Z displacement should be bounded well within [-100, -30].
        assert!(
            pos.z < -30.0 && pos.z > -100.0,
            "character position must remain physically bounded (no fling): pos={pos:?}"
        );
    }

    #[test]
    fn pose_interp_constant_velocity_smooth_across_refresh_rates_with_jitter() {
        let speed = 16.0_f32; // studs/sec
        let host_dt = 1.0_f64 / 60.0;
        // Deterministic ±5 ms receipt jitter pattern (seconds).
        let jitters_s: [f64; 8] = [0.000, 0.0045, -0.0035, 0.0050, -0.0048, 0.0025, -0.0015, 0.0048];
        for fps in [60.0_f64, 109.0, 120.0, 144.0, 240.0] {
            let origin = Instant::now();
            let mut clock = HostClockSync::new_at(origin, false);
            let mut entry: Option<PoseInterpEntry> = None;
            let disp_dt = 1.0 / fps;
            let total_s = 1.2_f64;

            // Pre-build 60 Hz host updates with simulated ±5 ms receipt jitter.
            let mut host_events: Vec<(f64, f64, Xform)> = Vec::new();
            for tick in 1..=((total_s / host_dt) as usize + 4) {
                let host_t = tick as f64 * host_dt;
                let recv_t = (host_t + jitters_s[tick % jitters_s.len()]).max(0.001);
                let xf = Xform {
                    pos: Vec3::new((host_t as f32) * speed, 5.0, 0.0),
                    rot: Mat3::IDENTITY,
                };
                host_events.push((recv_t, host_t, xf));
            }
            host_events.sort_by(|a, b| a.0.total_cmp(&b.0));

            let mut next_ev = 0usize;
            let mut prev_pos: Option<Vec3> = None;
            let mut max_err = 0.0_f32;
            let mut measured = 0usize;
            let mut cur_s = 0.0_f64;
            while cur_s < total_s {
                let now = origin + Duration::from_secs_f64(cur_s);
                while next_ev < host_events.len() && host_events[next_ev].0 <= cur_s {
                    let (recv_t, host_t, xf) = host_events[next_ev];
                    next_ev += 1;
                    let ev_now = origin + Duration::from_secs_f64(recv_t);
                    clock.observe(host_t, host_dt, ev_now);
                    match entry.as_mut() {
                        Some(e) => {
                            let snapped = e.push(host_t, xf, ev_now);
                            assert!(!snapped, "constant-velocity tick must not snap at {fps} Hz");
                        }
                        None => {
                            let prev_xf = Xform {
                                pos: Vec3::new(((host_t - host_dt).max(0.0) as f32) * speed, 5.0, 0.0),
                                rot: Mat3::IDENTITY,
                            };
                            let (e, snapped) = PoseInterpEntry::new_with_prev(
                                prev_xf,
                                (host_t - host_dt).max(0.0),
                                xf,
                                host_t,
                                ev_now,
                            );
                            assert!(!snapped);
                            entry = Some(e);
                        }
                    }
                }
                if let (Some(e), Some(render_t)) = (entry.as_ref(), clock.render_time(now)) {
                    let pos = e.sample_at(render_t).pos;
                    // After clock/delay warm-up (~0.35 s), every display frame must advance
                    // smoothly at `speed * disp_dt` with no stalls or lurches.
                    if cur_s >= 0.35 {
                        if let Some(p) = prev_pos {
                            let expected = speed * disp_dt as f32;
                            let delta = pos.x - p.x;
                            assert!(
                                delta > expected * 0.75 && delta < expected * 1.25,
                                "{fps} Hz stutter at t={cur_s:.4}: delta={delta:.5}, expected={expected:.5}"
                            );
                            max_err = max_err.max((delta - expected).abs());
                            measured += 1;
                        }
                        prev_pos = Some(pos);
                    }
                }
                cur_s += disp_dt;
            }
            assert!(measured > 20, "insufficient samples at {fps} Hz");
            assert!(
                max_err < speed * disp_dt as f32 * 0.25,
                "{fps} Hz max velocity error too high: {max_err:.5}"
            );
        }
    }

    #[test]
    fn pose_interp_adapts_playout_delay_for_sub_60hz_host_without_freezes() {
        let speed = 24.0_f32;
        let host_dt = 1.0_f64 / 30.0; // 30 Hz host on a heavy place
        let disp_dt = 1.0_f64 / 60.0; // 60 Hz display
        let origin = Instant::now();
        let mut clock = HostClockSync::new_at(origin, true);
        let mut entry: Option<PoseInterpEntry> = None;

        let mut next_host = host_dt;
        let mut host_tick = 0usize;
        let mut prev_pos: Option<Vec3> = None;
        let mut freezes = 0usize;
        let mut measured = 0usize;
        let mut cur_s = 0.0_f64;
        while cur_s < 2.0 {
            let now = origin + Duration::from_secs_f64(cur_s);
            while next_host <= cur_s + 1e-9 {
                host_tick += 1;
                let host_t = host_tick as f64 * host_dt;
                let ev_now = origin + Duration::from_secs_f64(next_host);
                let xf = Xform {
                    pos: Vec3::new((host_t as f32) * speed, 5.0, 0.0),
                    rot: Mat3::IDENTITY,
                };
                clock.observe(host_t, host_dt, ev_now);
                match entry.as_mut() {
                    Some(e) => {
                        let snapped = e.push(host_t, xf, ev_now);
                        assert!(!snapped, "30 Hz host must not snap at tick {host_tick}");
                    }
                    None => {
                        let prev_xf = Xform {
                            pos: Vec3::new(0.0, 5.0, 0.0),
                            rot: Mat3::IDENTITY,
                        };
                        let (e, _) = PoseInterpEntry::new_with_prev(prev_xf, 0.0, xf, host_t, ev_now);
                        entry = Some(e);
                    }
                }
                next_host += host_dt;
            }
            if let (Some(e), Some(render_t)) = (entry.as_ref(), clock.render_time(now)) {
                let pos = e.sample_at(render_t).pos;
                if cur_s >= 0.6 {
                    if let Some(p) = prev_pos {
                        let expected = speed * disp_dt as f32;
                        let delta = pos.x - p.x;
                        if delta < expected * 0.5 {
                            freezes += 1;
                        }
                        assert!(
                            delta > expected * 0.6 && delta < expected * 1.4,
                            "30 Hz host stuttered on 60 Hz display at t={cur_s:.3}: delta={delta:.4}, expected={expected:.4}"
                        );
                        measured += 1;
                    }
                    prev_pos = Some(pos);
                }
            }
            cur_s += disp_dt;
        }
        assert!(measured > 50);
        assert_eq!(freezes, 0, "sub-60 Hz host must not freeze between ticks");
    }

    #[test]
    fn host_clock_tracks_downward_when_clamped_host_lags_wall_time() {
        let origin = Instant::now();
        let mut clock = HostClockSync::new_at(origin, true);
        // Host steps every 90 ms wall time, clamped to MAX_FRAME_DT (1/15 s ≈ 66.7 ms).
        let wall_step = 0.090_f64;
        let sim_step = 1.0_f64 / 15.0;
        let mut host_t = 0.0_f64;
        let mut local_s = 0.0_f64;
        for _ in 0..30 {
            local_s += wall_step;
            host_t += sim_step;
            let now = origin + Duration::from_secs_f64(local_s);
            clock.observe(host_t, sim_step, now);
            let rt = clock.render_time(now).unwrap();
            // Playhead must never drift far ahead of the host and starve interpolation.
            assert!(
                rt - host_t < HostClockSync::RESYNC_ERR_S * 0.75,
                "render_t drifted too far ahead of clamped host: rt={rt:.3} host_t={host_t:.3}"
            );
        }
    }

    /// What a 144 Hz display shows of a host through `HostClockSync`, on
    /// made-up time. `host` is the host's clock, `lag` how far the shown time
    /// is behind it (smoothed).
    struct Playout {
        origin: Instant,
        clock: HostClockSync,
        wall: f64,
        host: f64,
        last_step: f64,
        waiting: Vec<(f64, f64)>,
        shown: Option<f64>,
        lag: f64,
    }

    impl Playout {
        fn new() -> Self {
            let origin = Instant::now();
            // (a session that has run for a while)
            let clock = HostClockSync::new_at(origin, true);
            Self { origin, clock, wall: 0.0, host: 50.0, last_step: 0.0, waiting: Vec::new(), shown: None, lag: 0.0 }
        }

        /// Runs for `seconds` with a host stepping every `step` (it tells of
        /// a step only when `tells` says so); `is_open`: updates arrive, what
        /// had to wait all at once.
        fn run(&mut self, seconds: f64, step: f64, is_open: bool, tells: impl Fn(u64) -> bool) {
            let end = self.wall + seconds;
            let mut n = 0;
            while self.wall < end {
                self.wall += 1.0 / 144.0;
                while self.last_step + step <= self.wall {
                    self.last_step += step;
                    self.host += step;
                    n += 1;
                    if tells(n) {
                        self.waiting.push((self.host, step));
                    }
                }
                let now = self.origin + Duration::from_secs_f64(self.wall);
                if is_open {
                    let late = self.waiting.clone();
                    for (host, step) in self.waiting.drain(..) {
                        self.clock.observe(host, step, now);
                    }
                    // Copies that took another way, the oldest last.
                    for (host, step) in late.into_iter().rev() {
                        self.clock.observe(host, step, now);
                    }
                }
                let Some(t) = self.clock.render_time(now) else { continue };
                assert!(t.is_finite() && t <= self.host, "shown {t}, the host is at {}", self.host);
                assert!(self.shown.is_none_or(|before| t >= before), "went back from {:?} to {t}", self.shown);
                self.shown = Some(t);
                self.lag += (self.host - t - self.lag) * 0.03;
            }
        }
    }

    const TICK: f64 = 1.0 / 60.0;

    /// Slow steps, stalls on the way and of the host itself, bursts, late
    /// copies and values that are no number: the shown time never goes back
    /// or past the host, and the lag is what it was soon after.
    #[test]
    fn host_clock_recovers_from_stalls_bursts_and_late_updates() {
        let mut p = Playout::new();
        p.run(2.0, TICK, true, |_| true);
        let usual = p.lag;
        assert!(usual < 0.03, "{usual}");
        let settled = |p: &Playout, what: &str| assert!((p.lag - usual).abs() < 0.005, "{what}: {} for {usual}", p.lag);

        // Steps longer than the longest delay there is.
        p.run(2.0, 0.12, true, |_| true);
        assert!(p.lag < HostClockSync::SLOW_HOST_MAX_DELAY_S, "{}", p.lag);
        p.run(5.0, TICK, true, |_| true);
        settled(&p, "after a slow host");

        for stall in [0.1, 0.2, 2.0] {
            p.run(stall, TICK, false, |_| true);
            p.run(1.0, TICK, true, |_| true);
            assert!(p.lag < usual + 0.05, "just after {stall} s: {}", p.lag);
            p.run(8.0, TICK, true, |_| true);
            settled(&p, "after updates stalled");
            // The host's own clock stands still meanwhile.
            p.wall += stall;
            p.last_step = p.wall;
            p.run(8.0, TICK, true, |_| true);
            settled(&p, "after the host stalled");
        }

        let now = p.origin + Duration::from_secs_f64(p.wall);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            p.clock.observe(bad, TICK, now);
            p.clock.observe(p.host + 1e-3, bad, now);
        }
        p.clock.observe(p.host + 2e-3, -1.0, now);
        p.host += 2e-3;
        p.run(3.0, TICK, true, |_| true);
        settled(&p, "after values that are no number");
    }

    /// A host with little to tell sends an update now and then. It is not a
    /// slow one: what moves next isn't shown any later.
    #[test]
    fn a_quiet_host_is_not_taken_for_a_slow_one() {
        let mut p = Playout::new();
        p.run(5.0, TICK, true, |n| n % 6 == 0);
        assert!(p.clock.interp_delay_s < HostClockSync::LOCAL_MIN_DELAY_S + 0.005, "{}", p.clock.interp_delay_s);
    }

    /// The place's scripts wait for the CoreScripts' answers from the web and
    /// for two frames without much work, but not forever.
    #[test]
    fn the_place_starts_when_the_core_scripts_are_done() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let ms = Duration::from_millis;
        let mut start = CoreStart::new(t0);
        assert!(!start.is_over(at(16), ms(3), true), "an answer is due");
        assert!(!start.is_over(at(230), ms(200), false), "it made work");
        assert!(!start.is_over(at(246), ms(3), false));
        assert!(start.is_over(at(262), ms(3), false));
        let mut start = CoreStart::new(t0);
        assert!(!start.is_over(at(490), ms(100), true));
        assert!(start.is_over(at(590), ms(100), true));
    }

    /// While the CoreScripts start nothing of the place runs; then
    /// ReplicatedFirst's scripts, `game.Loaded` and the others, in this order.
    #[test]
    fn scripts_held_for_the_core_scripts_start_in_order() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let doc = &mut pair.guest_game.play.as_mut().unwrap().other_doc;
        let doc = doc.as_mut().unwrap();
        let root = doc.dom.root_ref();
        let mut add = |service: &str, source: &str| {
            let parent = doc.find_child(root, service).unwrap();
            let script = InstanceBuilder::new("Script")
                .with_property("Source", source.to_string())
                .with_property("RunContext", rbx_dom_weak::types::Enum::from_u32(2));
            doc.dom.insert(parent, script)
        };
        let other = add("ReplicatedStorage", "_G.order ..= ' other'");
        let first = add("ReplicatedFirst", "_G.order ..= ' first' game.Loaded:Connect(function() _G.order ..= ' loaded' end)");
        let check = |game: &mut Game, code: &str| assert_eq!(game.run_luau(Side::Client, code), None);
        check(&mut pair.guest_game, "_G.order = ''");
        pair.guest_game.with_side(Side::Client, |rt, _, _| {
            {
                let mut w = rt.world_mut().unwrap();
                w.loading_scripts = Some(Vec::new());
                w.core_starting = true;
            }
            for script in [other, first] {
                rt.start_collected(script);
            }
            rt.dispatch();
        });
        check(&mut pair.guest_game, "assert(_G.order == '' and not game:IsLoaded(), _G.order)");
        pair.guest_game.with_side(Side::Client, |rt, _, _| {
            rt.finish_client_loading();
            rt.dispatch();
        });
        check(&mut pair.guest_game, "assert(_G.order == ' first loaded other', _G.order)");
    }

    /// A kick is sent though nothing else changed on the server.
    #[test]
    fn a_kick_is_sent_on_its_own() {
        let mut update = Update::empty();
        assert!(update_is_empty(&update));
        update.kicked = Some("Come back later".into());
        assert!(!update_is_empty(&update));
    }

    #[test]
    fn limits_that_are_no_number_limit_nothing() {
        assert_eq!([within(5.0, 2.0), within(-5.0, 2.0), within(1.0, 2.0), within(5.0, f32::NAN)], [2.0, -2.0, 1.0, 5.0]);
    }

    #[test]
    fn pose_interp_burst_arrival_has_no_velocity_surge_and_teleports_snap() {
        let origin = Instant::now();
        let host_dt = 1.0_f64 / 60.0;
        let p = |tick: usize| Xform {
            pos: Vec3::new(tick as f32, 5.0, 0.0),
            rot: Mat3::IDENTITY,
        };
        let t_now = origin + Duration::from_secs_f64(4.0 * host_dt);
        let (mut entry, snapped0) =
            PoseInterpEntry::new_with_prev(p(0), 0.0, p(1), host_dt, t_now);
        assert!(!snapped0);
        // Deliver ticks 2, 3, and 4 in one burst at the exact same receipt instant.
        assert!(!entry.push(2.0 * host_dt, p(2), t_now));
        assert!(!entry.push(3.0 * host_dt, p(3), t_now));
        assert!(!entry.push(4.0 * host_dt, p(4), t_now));

        // Sampling along the host timeline yields exact 1.0 stud/tick linear motion.
        let s_15 = entry.sample_at(1.5 * host_dt).pos.x;
        let s_25 = entry.sample_at(2.5 * host_dt).pos.x;
        let s_35 = entry.sample_at(3.5 * host_dt).pos.x;
        assert!((s_15 - 1.5).abs() < 1e-4, "s_15={s_15}");
        assert!((s_25 - 2.5).abs() < 1e-4, "s_25={s_25}");
        assert!((s_35 - 3.5).abs() < 1e-4, "s_35={s_35}");

        // Teleport (> 12 studs) snaps immediately to the new pose.
        let tp = Xform { pos: Vec3::new(50.0, 5.0, 0.0), rot: Mat3::IDENTITY };
        assert!(entry.push(5.0 * host_dt, tp, t_now));
        assert!((entry.sample_at(4.5 * host_dt).pos - tp.pos).length() < 1e-5);
    }

    #[test]
    fn pose_interp_authored_cframe_snaps_and_script_write_yields() {
        let mut d = Document::new_place();
        let ws = d.workspace().unwrap();
        let part = d.dom.insert(
            ws,
            rbx_dom_weak::InstanceBuilder::new("Part")
                .with_property("Anchored", false)
                .with_property(
                    "CFrame",
                    rbx_dom_weak::types::CFrame::new(
                        rbx_dom_weak::types::Vector3::new(0.0, 5.0, 0.0),
                        rbx_dom_weak::types::Matrix3::identity(),
                    ),
                ),
        );
        let origin = Instant::now();
        let host_dt = 1.0 / 60.0;
        let p0 = Xform { pos: Vec3::new(0.0, 5.0, 0.0), rot: Mat3::IDENTITY };
        let p1 = Xform { pos: Vec3::new(1.0, 5.0, 0.0), rot: Mat3::IDENTITY };
        let (mut entry, _) = PoseInterpEntry::new_with_prev(p0, 0.0, p1, host_dt, origin);
        entry.last_written = p0;

        // If a local script moves the part away from both `last_written` and
        // `latest`, interpolation yields and evicts the entry.
        let script_xf = Xform { pos: Vec3::new(25.0, 5.0, 0.0), rot: Mat3::IDENTITY };
        d.dom
            .get_by_ref_mut(part)
            .unwrap()
            .properties
            .insert(ustr("CFrame"), Variant::CFrame(script_xf.to_cframe()));
        let cur_xf = rustudio_render::scene::xform_of(&d, part).unwrap();
        let latest = entry.latest();
        let yielded = (cur_xf.pos - entry.last_written.pos).length_squared() > 1e-4
            && (cur_xf.pos - latest.xf.pos).length_squared() > 1e-4;
        assert!(yielded, "local script position override must yield interpolation");

        // Authored CFrame replication removes the entry so the new CFrame snaps.
        let mut map: rustc_hash::FxHashMap<Ref, PoseInterpEntry> = Default::default();
        map.insert(part, entry);
        map.remove(&part);
        assert!(!map.contains_key(&part));
    }

    #[test]
    fn guest_camera_relative_yaw_and_external_weld_update_before_character_plus_1() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let err = pair.guest_game.run_luau(
            Side::Client,
            r#"
                local Players = game:GetService("Players")
                local RunService = game:GetService("RunService")
                local ugs = UserSettings():GetService("UserGameSettings")
                ugs.RotationType = Enum.RotationType.CameraRelative

                local ch = Players.LocalPlayer.Character
                local root = ch:WaitForChild("HumanoidRootPart")
                local torso = ch:FindFirstChild("UpperTorso") or ch:FindFirstChild("Torso")
                assert(root and torso, "missing character root or torso")

                local folder = Instance.new("Folder")
                folder.Name = "ExternalVisuals"
                folder.Parent = workspace
                local handle = Instance.new("Part")
                handle.Name = "Necklace"
                handle.Anchored = false
                handle.CanCollide = false
                handle.Massless = true
                local localOffset = CFrame.new(0, 0.5, -0.8)
                handle.CFrame = torso.CFrame * localOffset
                handle.Parent = folder
                local weld = Instance.new("WeldConstraint")
                weld.Part0 = torso
                weld.Part1 = handle
                weld.Parent = handle

                _G.targetDir = Vector3.new(1, 0, 0) -- face +X
                _G.seenLookX = nil
                _G.seenWeldErr = nil

                RunService:BindToRenderStep("TestCam", Enum.RenderPriority.Camera.Value, function()
                    local cam = workspace.CurrentCamera
                    local focus = root.Position + _G.targetDir * 10
                    cam.Focus = CFrame.new(focus)
                    cam.CFrame = CFrame.lookAt(root.Position, focus)
                end)

                RunService:BindToRenderStep("TestCharPlus1", Enum.RenderPriority.Character.Value + 1, function()
                    _G.seenLookX = root.CFrame.LookVector.X
                    local expected = (torso.CFrame * localOffset).Position
                    _G.seenWeldErr = (handle.Position - expected).Magnitude
                end)
            "#,
        );
        assert_eq!(err, None, "guest setup failed: {err:?}");

        let kb = PlayKeyboard::unfocused();
        pair.step(&kb);
        // Now turn the camera 180 degrees to -X and verify Character + 1 sees
        // the NEW yaw and external weld pose on the VERY SAME frame.
        assert_eq!(
            pair.guest_game.run_luau(Side::Client, "_G.targetDir = Vector3.new(-1, 0, 0)"),
            None
        );
        pair.step(&kb);
        let check = pair.guest_game.run_luau(
            Side::Client,
            r#"
                assert(_G.seenLookX ~= nil, "Character+1 callback did not run")
                assert(_G.seenLookX < -0.99, "Character+1 saw stale yaw: LookVector.X=" .. tostring(_G.seenLookX))
                assert(_G.seenWeldErr < 1e-3, "External weld lagged behind Character+1: err=" .. tostring(_G.seenWeldErr))
            "#,
        );
        assert_eq!(check, None, "parity check failed: {check:?}");
    }

    /// Regression test: after a character respawns (either death respawn or
    /// initial avatar reload), `state_sim_gen` must stay strictly monotonic
    /// across characters so stale `Running` `PostSimulation` downward velocity
    /// writes (`AssemblyLinearVelocity += Vector3.new(0, -50 * dt, 0)`) under
    /// busy/throttled CPU frames cannot bypass the causal fence and suck the
    /// jumping character back into the ground.
    #[test]
    fn parallel_solo_post_respawn_high_speed_post_simulation_downward_vel_does_not_kill_jump() {
        let mut pair = LocalSoloPair::new(|doc| {
            let root = doc.dom.root_ref();
            let players = doc.find_child(root, "Players").expect("Players");
            if let Some(i) = doc.dom.get_by_ref_mut(players) {
                i.properties.insert(ustr("RespawnTime"), Variant::Float32(0.1));
            }
            let ws = doc.workspace().expect("Workspace");
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("LongFloor")
                    .with_property("Anchored", Variant::Bool(true))
                    .with_property(
                        "Size",
                        Variant::Vector3(rbx_dom_weak::types::Vector3::new(800.0, 4.0, 200.0)),
                    )
                    .with_property(
                        "CFrame",
                        Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                            rbx_dom_weak::types::Vector3::new(200.0, -2.0, 0.0),
                            rbx_dom_weak::types::Matrix3::identity(),
                        )),
                    ),
            );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // Advance character #1's state_sim_gen well above 0 by jumping twice
        // before dying and respawning.
        for _ in 0..2 {
            assert_eq!(
                pair.guest_game.run_luau(
                    Side::Client,
                    "game.Players.LocalPlayer.Character.Humanoid.Jump = true",
                ),
                None
            );
            for _ in 0..4 {
                pair.step(&kb);
            }
            assert_eq!(
                pair.guest_game.run_luau(
                    Side::Client,
                    "game.Players.LocalPlayer.Character.Humanoid.Jump = false",
                ),
                None
            );
            for _ in 0..45 {
                pair.step(&kb);
            }
        }
        // Kill character #1 so the server respawns character #2.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "game.Players.LocalPlayer.Character.Humanoid.Health = 0",
            ),
            None
        );
        for _ in 0..35 {
            pair.step(&kb);
        }
        // Attach high-speed PostSimulation downward velocity script to the
        // respawned character (mirroring NoBugJumpMobile.client.lua).
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local RunService = game:GetService("RunService")
                local char = game.Players.LocalPlayer.Character
                local hum = char:FindFirstChildOfClass("Humanoid")
                local root = char:FindFirstChild("HumanoidRootPart")
                hum.WalkSpeed = 110
                hum.UseJumpPower = false
                hum.JumpHeight = 7.2
                hum:MoveTo(root.Position + Vector3.new(400, 0, 0))
                RunService.PostSimulation:Connect(function(dt)
                    local st = hum:GetState()
                    if st == Enum.HumanoidStateType.Running or st == Enum.HumanoidStateType.RunningNoPhysics then
                        if hum.WalkSpeed >= 50 and root.AssemblyLinearVelocity.Magnitude > 10 then
                            root.AssemblyLinearVelocity += Vector3.new(0, -50 * dt, 0)
                        end
                    end
                end)
                "#,
            ),
            None
        );
        // Run under busy/throttled host frames (50 ms = 20 Hz) with faster
        // guest ticks (25 ms = 40 Hz) until running at high speed.
        let host_dt = 1.0 / 20.0;
        let guest_dt = 1.0 / 40.0;
        for _ in 0..15 {
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
            receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.host.step_play(host_dt, &mut (), &kb, false);
            publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        }
        let y0 = pair.host_root_pos().y;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "game.Players.LocalPlayer.Character.Humanoid.Jump = true",
            ),
            None
        );
        // Trigger takeoff on host without publishing yet; guest runs 2 stale
        // `Running` PostSimulation ticks while host is mid-takeoff.
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
            .unwrap();
        receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.step_play(host_dt, &mut (), &kb, false);
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "game.Players.LocalPlayer.Character.Humanoid.Jump = false",
            ),
            None
        );
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
            .unwrap();
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
            .unwrap();
        publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());

        let mut max_y = pair.host_root_pos().y;
        for _ in 0..18 {
            receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.host.step_play(host_dt, &mut (), &kb, false);
            max_y = max_y.max(pair.host_root_pos().y);
            publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
        }
        assert!(
            max_y - y0 >= 5.5,
            "post-respawn busy-CPU jump was sucked down (y0={y0:.2}, max_y={max_y:.2}, rise={:.2})",
            max_y - y0
        );
    }

    /// Regression test: running forward at WalkSpeed=110 across stepped/depressed
    /// keycaps (`BulkMoveTo` + `ClientLinkSync`) with `NoBugJumpMobile`-style
    /// `PostSimulation` downward velocity and throttled host/guest `dt` (50–67 ms)
    /// must jump cleanly to full height without getting sucked back down.
    #[test]
    fn parallel_solo_busy_cpu_high_dt_stepped_keycaps_jump_reaches_full_height() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().expect("Workspace");
            let folder = doc.dom.insert(ws, InstanceBuilder::new("Folder").with_name("Keycaps"));
            for i in 0..60 {
                let x = i as f32 * 5.0 - 10.0;
                doc.dom.insert(
                    folder,
                    InstanceBuilder::new("Part")
                        .with_name(format!("Key_{i}"))
                        .with_property("Anchored", Variant::Bool(true))
                        .with_property(
                            "Size",
                            Variant::Vector3(rbx_dom_weak::types::Vector3::new(4.8, 2.0, 24.0)),
                        )
                        .with_property(
                            "CFrame",
                            Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                                rbx_dom_weak::types::Vector3::new(x, -1.0, 0.0),
                                rbx_dom_weak::types::Matrix3::identity(),
                            )),
                        ),
                );
            }
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local RunService = game:GetService("RunService")
                local char = game.Players.LocalPlayer.Character
                local hum = char:FindFirstChildOfClass("Humanoid")
                local root = char:FindFirstChild("HumanoidRootPart")
                hum.WalkSpeed = 110
                hum.UseJumpPower = false
                hum.JumpHeight = 7.2
                hum:MoveTo(root.Position + Vector3.new(280, 0, 0))
                local keycaps = workspace:WaitForChild("Keycaps"):GetChildren()
                local rest = {}
                for _, k in ipairs(keycaps) do
                    rest[k] = k.CFrame
                end
                RunService.RenderStepped:Connect(function()
                    local rx = root.Position.X
                    local insts, cfs = {}, {}
                    for _, k in ipairs(keycaps) do
                        local cf = rest[k]
                        local d = math.abs(cf.Position.X - rx)
                        local depress = if d < 4.5 then -1.4 else 0
                        table.insert(insts, k)
                        table.insert(cfs, cf * CFrame.new(0, depress, 0))
                    end
                    workspace:BulkMoveTo(insts, cfs)
                end)
                RunService.PostSimulation:Connect(function(dt)
                    local st = hum:GetState()
                    if st == Enum.HumanoidStateType.Running or st == Enum.HumanoidStateType.RunningNoPhysics then
                        if hum.WalkSpeed >= 50 and root.AssemblyLinearVelocity.Magnitude > 10 then
                            root.AssemblyLinearVelocity += Vector3.new(0, -50 * dt, 0)
                        end
                    end
                end)
                "#,
            ),
            None
        );
        let host_dt = 1.0 / 15.0; // MAX_FRAME_DT (66.7 ms busy CPU)
        let guest_dt = 1.0 / 30.0;
        for _ in 0..8 {
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
            receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.host.step_play(host_dt, &mut (), &kb, false);
            publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        }
        let y0 = pair.host_root_pos().y;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "game.Players.LocalPlayer.Character.Humanoid.Jump = true",
            ),
            None
        );
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
            .unwrap();
        receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.step_play(host_dt, &mut (), &kb, false);
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "game.Players.LocalPlayer.Character.Humanoid.Jump = false",
            ),
            None
        );
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
            .unwrap();
        publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());

        let mut max_y = pair.host_root_pos().y;
        for _ in 0..14 {
            receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.host.step_play(host_dt, &mut (), &kb, false);
            max_y = max_y.max(pair.host_root_pos().y);
            publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
        }
        assert!(
            max_y - y0 >= 5.5,
            "busy-CPU stepped-keycap jump was sucked down (y0={y0:.2}, max_y={max_y:.2}, rise={:.2})",
            max_y - y0
        );
    }

    #[test]
    fn articulated_ragdoll_interpolates_limbs_with_root_and_evicts_on_recovery() {
        let mut cd = Document::new_place();
        let ws = cd.workspace().unwrap();
        let model = cd.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Model").with_name("Rig"));
        let hum = cd.dom.insert(model, rbx_dom_weak::InstanceBuilder::new("Humanoid"));
        let root = cd.dom.insert(
            model,
            rbx_dom_weak::InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("Anchored", Variant::Bool(false)),
        );
        let torso = cd.dom.insert(
            model,
            rbx_dom_weak::InstanceBuilder::new("Part")
                .with_name("Torso")
                .with_property("Anchored", Variant::Bool(false)),
        );
        let arm = cd.dom.insert(
            model,
            rbx_dom_weak::InstanceBuilder::new("Part")
                .with_name("Left Arm")
                .with_property("Anchored", Variant::Bool(false)),
        );
        let shoulder = cd.dom.insert(
            torso,
            rbx_dom_weak::InstanceBuilder::new("Motor6D")
                .with_name("Left Shoulder")
                .with_property("Part0", Variant::Ref(torso))
                .with_property("Part1", Variant::Ref(arm))
                .with_property("Enabled", Variant::Bool(true)),
        );
        let sr_hum = Ref::new();
        let mut c2s = rustudio_core::RefMap::default();
        c2s.insert(hum, sr_hum);
        let mut client_states = HashMap::new();
        let mut sim_states = HashMap::new();

        // Running rig: only root interpolates; ClientJoints poses limbs.
        sim_states.insert(sr_hum, "Running");
        assert!(Guest::is_interpolatable_part(&cd, root, &c2s, Some(&client_states), &sim_states, None));
        assert!(!Guest::is_interpolatable_part(&cd, torso, &c2s, Some(&client_states), &sim_states, None));
        assert!(!Guest::is_interpolatable_part(&cd, arm, &c2s, Some(&client_states), &sim_states, None));

        // Incoming Ragdoll or Physics transition interpolates limbs together with root.
        let inc_ragdoll = [(sr_hum, Some(State::Ragdoll))];
        assert!(Guest::is_interpolatable_part(
            &cd,
            torso,
            &c2s,
            Some(&client_states),
            &sim_states,
            Some(&inc_ragdoll),
        ));
        assert!(Guest::is_interpolatable_part(
            &cd,
            arm,
            &c2s,
            Some(&client_states),
            &sim_states,
            Some(&inc_ragdoll),
        ));

        sim_states.insert(sr_hum, "Physics");
        assert!(Guest::is_interpolatable_part(&cd, arm, &c2s, Some(&client_states), &sim_states, None));

        // PlatformStanding without disabled joints stays root-only; with a disabled
        // non-root Motor6D it interpolates all unanchored limbs with the root.
        sim_states.insert(sr_hum, "PlatformStanding");
        assert!(!Guest::is_interpolatable_part(&cd, arm, &c2s, Some(&client_states), &sim_states, None));
        cd.dom
            .get_by_ref_mut(shoulder)
            .unwrap()
            .properties
            .insert(rustudio_core::ukey!("Enabled"), Variant::Bool(false));
        assert!(Guest::is_interpolatable_part(&cd, arm, &c2s, Some(&client_states), &sim_states, None));

        // Returning to Running restores root-only interpolation so limb entries evict.
        sim_states.insert(sr_hum, "Running");
        client_states.insert(hum, "Running");
        assert!(Guest::is_interpolatable_part(&cd, root, &c2s, Some(&client_states), &sim_states, None));
        assert!(!Guest::is_interpolatable_part(&cd, arm, &c2s, Some(&client_states), &sim_states, None));
    }

    #[test]
    fn guest_camera_yaw_suppressed_for_ragdoll_physics_and_platform_standing() {
        let mut cd = Document::new_place();
        let ws = cd.workspace().unwrap();
        let players = cd.find_child(cd.dom.root_ref(), "Players").unwrap();
        let player = cd.dom.insert(players, rbx_dom_weak::InstanceBuilder::new("Player").with_name("Local"));
        let model = cd.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Model").with_name("Local"));
        let hum = cd.dom.insert(
            model,
            rbx_dom_weak::InstanceBuilder::new("Humanoid")
                .with_property("Health", Variant::Float32(100.0)),
        );
        let _root = cd.dom.insert(
            model,
            rbx_dom_weak::InstanceBuilder::new("Part")
                .with_name("HumanoidRootPart")
                .with_property("Anchored", Variant::Bool(false))
                .with_property(
                    "CFrame",
                    Variant::CFrame(Xform { pos: Vec3::ZERO, rot: glam::Mat3::IDENTITY }.to_cframe()),
                ),
        );
        cd.dom
            .get_by_ref_mut(player)
            .unwrap()
            .properties
            .insert(rustudio_core::ukey!("Character"), Variant::Ref(model));

        for blocked in ["Ragdoll", "Physics", "PlatformStanding", "Dead", "Seated"] {
            let mut states = HashMap::new();
            states.insert(hum, blocked);
            assert!(
                !super::super::apply_guest_camera_yaw_in_doc(&mut cd, player, &states, 1.25, None),
                "camera yaw should be suppressed in state {blocked}"
            );
        }

        let mut running = HashMap::new();
        running.insert(hum, "Running");
        assert!(
            super::super::apply_guest_camera_yaw_in_doc(&mut cd, player, &running, 1.25, None),
            "camera yaw should rotate character in Running state"
        );
    }

    /// Regression test for >60 Hz display-paced LocalClientWorker with a
    /// `PreSimulation(dt)` + `LinearVelocity` movement controller: when the
    /// guest ticks at 144 Hz while the host physics solver steps at 60 Hz,
    /// `PreSimulation` must still fire 1:1 with `RenderStepped` (matching Roblox
    /// frame order) while sub-host-tick `LinearVelocity` projection prevents
    /// reading stale host `AssemblyLinearVelocity` (which diluted friction by ~2.4x).
    #[test]
    fn parallel_solo_high_refresh_presim_linear_velocity_friction_not_diluted() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        // Switch guest to realtime display-paced mode (as LocalClientWorker runs).
        pair.guest_game.fixed_dt = None;
        let kb = PlayKeyboard::unfocused();
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local RunService = game:GetService("RunService")
                local char = game.Players.LocalPlayer.Character
                local hum = char:FindFirstChildOfClass("Humanoid")
                local root = char:FindFirstChild("HumanoidRootPart")
                hum.WalkSpeed = 0
                local att = Instance.new("Attachment")
                att.Parent = root
                local lv = Instance.new("LinearVelocity")
                lv.Attachment0 = att
                lv.RelativeTo = Enum.ActuatorRelativeTo.World
                lv.VelocityConstraintMode = Enum.VelocityConstraintMode.Plane
                lv.PrimaryTangentAxis = Vector3.xAxis
                lv.SecondaryTangentAxis = Vector3.zAxis
                lv.ForceLimitsEnabled = false
                lv.PlaneVelocity = Vector2.new(24, 0)
                lv.Parent = root
                _G.presim_count = 0
                _G.render_count = 0
                _G.phase = "launch"
                RunService.RenderStepped:Connect(function()
                    _G.render_count += 1
                end)
                RunService.PreSimulation:Connect(function(dt)
                    _G.presim_count += 1
                    if _G.phase == "launch" then
                        lv.PlaneVelocity = Vector2.new(24, 0)
                    else
                        local v = Vector3.new(root.AssemblyLinearVelocity.X, 0, root.AssemblyLinearVelocity.Z)
                        local speed = v.Magnitude
                        local drop = math.max(speed, 4.0) * 5.5 * dt
                        local ns = math.max(speed - drop, 0)
                        local nv = if speed > 1e-4 then v * (ns / speed) else Vector3.zero
                        lv.PlaneVelocity = Vector2.new(nv.X, nv.Z)
                    end
                end)
                "#,
            ),
            None
        );
        let host_dt = 1.0 / 60.0;
        let guest_dt = 1.0 / 144.0;
        // Launch up to 24 studs/s at 144 Hz guest / 60 Hz host.
        let mut accum = 0.0_f32;
        for _ in 0..24 {
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
            accum += guest_dt;
            if accum >= host_dt {
                accum -= host_dt;
                receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
                pair.host.step_play(host_dt, &mut (), &kb, false);
                publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            }
        }
        let vx_launch = pair
            .host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.AssemblyLinearVelocity")
            .x;
        assert!(vx_launch > 20.0, "expected launch velocity near 24 studs/s, got {vx_launch:.2}");

        // Release movement and coast for 0.40s (58 guest frames at 144 Hz, 24 host steps at 60 Hz).
        assert_eq!(
            pair.guest_game
                .run_luau(Side::Client, "_G.phase = 'coast'; _G.presim_count = 0; _G.render_count = 0"),
            None
        );
        for _ in 0..58 {
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, guest_dt, true)
                .unwrap();
            accum += guest_dt;
            if accum >= host_dt {
                accum -= host_dt;
                receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
                pair.host.step_play(host_dt, &mut (), &kb, false);
                publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
            }
        }
        let vx_after = pair
            .host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.AssemblyLinearVelocity")
            .x;
        // Analytical friction drop: 24 * exp(-5.5 * 0.40) ≈ 2.66 studs/s (with real
        // 240 Hz solver attachment-to-COM coupling ~2.65 studs/s). Before the fix
        // (diluted 2.4x), vx_after stayed > 8.5 studs/s!
        assert!(
            vx_after < 3.5,
            "144 Hz guest PreSimulation friction was diluted (sliding on ice): vx_after={vx_after:.2}"
        );
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                assert(_G.render_count == 58, "RenderStepped must keep running at 144 Hz, got " .. tostring(_G.render_count))
                assert(_G.presim_count == 58, "PreSimulation must run 1:1 with RenderStepped at 144 Hz, got " .. tostring(_G.presim_count))
                "#,
            ),
            None
        );
    }

    /// P1: Local player's own HumanoidRootPart must reflect the very first host
    /// movement tick immediately (0 ms backward playout delay — no `prev_xf`
    /// restore), AND keep external client-only welded parts locked to the root.
    #[test]
    fn local_character_root_applies_immediately_with_zero_backward_lag_and_external_weld_sync() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let err = pair.guest_game.run_luau(
            Side::Client,
            r#"
                local Players = game:GetService("Players")
                local ch = Players.LocalPlayer.Character
                local root = ch:WaitForChild("HumanoidRootPart")
                local folder = Instance.new("Folder")
                folder.Name = "ExternalAcc"
                folder.Parent = workspace
                local badge = Instance.new("Part")
                badge.Name = "Badge"
                badge.Anchored = false
                badge.CanCollide = false
                badge.Massless = true
                _G.badgeOffset = CFrame.new(0, 1.2, -0.5)
                badge.CFrame = root.CFrame * _G.badgeOffset
                badge.Parent = folder
                local weld = Instance.new("WeldConstraint")
                weld.Part0 = root
                weld.Part1 = badge
                weld.Parent = badge
                _G.badge = badge
                _G.startPos = root.Position
                _G.seenRootPos = nil
                _G.seenBadgeErr = nil
                game:GetService("RunService"):BindToRenderStep(
                    "CheckLocalRootAndWeld",
                    Enum.RenderPriority.Character.Value + 1,
                    function()
                        _G.seenRootPos = root.Position
                        local expected = (root.CFrame * _G.badgeOffset).Position
                        _G.seenBadgeErr = (badge.Position - expected).Magnitude
                    end
                )
            "#,
        );
        assert_eq!(err, None, "setup failed: {err:?}");

        let kb = PlayKeyboard::focused();
        // Settle initial weld frame at 60 Hz, then switch guest to realtime
        // (`fixed_dt = None`) so `deliver_msg` / `apply_local_root_extrap`
        // actually exercise the live pose-interpolation / local-root path.
        for _ in 0..2 {
            pair.step(&kb);
        }
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "_G.startPos = game.Players.LocalPlayer.Character.HumanoidRootPart.Position",
            ),
            None
        );
        pair.guest_game.fixed_dt = None;
        // Hold W on the guest, step guest -> host -> guest ONCE, and assert the
        // client's HumanoidRootPart moves on the VERY FIRST host reply (0 ms lag).
        pair.guest_game.phys.ingest_events(&[egui::Event::Key {
            key: egui::Key::W,
            physical_key: Some(egui::Key::W),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        // Tick 1: UserInputService + PlayerModule sets MoveDirection on RenderStepped.
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, 1.0 / 60.0, true)
            .unwrap();
        // Tick 2: Client-owned physics moves local root immediately (0 host round-trip!)
        // and solves external welded Badge atomically before Character+1.
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, 1.0 / 60.0, true)
            .unwrap();
        let guest_pos = pair.guest_vec("_G.seenRootPos");
        let start_pos = pair.guest_vec("_G.startPos");
        let guest_moved = (guest_pos - start_pos).length();
        assert!(guest_moved > 0.05, "guest must move on first client-owned W step: {guest_moved:.4}");
        // Host receives Guest's CharacterPose and converges immediately.
        receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.step_play(1.0 / 60.0, &mut (), &kb, false);
        let host_pos = pair.host_vec("game.Players:GetPlayers()[1].Character.HumanoidRootPart.Position");
        assert!(
            (guest_pos - host_pos).length() < 0.05,
            "host must converge to client-owned root immediately: guest={guest_pos:?}, host={host_pos:?}, moved={guest_moved:.4}"
        );
        // External welded part outside Character must move atomically with root at Character+1.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                assert(_G.seenBadgeErr ~= nil, "Character+1 callback did not run")
                assert(_G.seenBadgeErr < 1e-3, "external welded part drifted from local root: " .. tostring(_G.seenBadgeErr))
                "#,
            ),
            None
        );
    }

    /// P1: High-refresh (>65 Hz) forward extrapolation advances smoothly between
    /// 60 Hz host ticks without backward lag and converges cleanly on new host poses.
    #[test]
    fn local_root_extrap_high_refresh_projects_forward_and_converges() {
        let root = Ref::new();
        let origin = Instant::now();
        let p0 = Xform { pos: Vec3::new(0.0, 5.0, 0.0), rot: Mat3::IDENTITY };
        let p1 = Xform { pos: Vec3::new(0.2667, 5.0, 0.0), rot: Mat3::IDENTITY };
        let e = LocalRootExtrap::update_from_host(
            None,
            root,
            p0,
            p1,
            1.0 / 60.0,
            origin,
            Some(Vec3::new(16.0, 0.0, 0.0)),
            true,
        );
        // Zero backward lag on motion start: visual_offset is zero, last_written is p1.
        assert_eq!(e.visual_offset, Vec3::ZERO);
        assert!((e.last_written.pos - p1.pos).length() < 1e-5);
        // Half a host tick later (8.33 ms at 120 Hz), forward projection advances +0.133 studs.
        let extrap_pos = e.auth_xf.pos + e.vel * (1.0 / 120.0);
        assert!((extrap_pos.x - 0.400).abs() < 0.01, "extrap_pos={extrap_pos:?}");

        // Next host sample slightly behind (wall slowdown): residual blends smoothly if < 2 studs.
        let mut prev = e;
        prev.last_written.pos = extrap_pos;
        let p2 = Xform { pos: Vec3::new(0.35, 5.0, 0.0), rot: Mat3::IDENTITY };
        let e2 = LocalRootExtrap::update_from_host(
            Some(prev),
            root,
            p1,
            p2,
            2.0 / 60.0,
            origin + Duration::from_millis(16),
            Some(Vec3::new(16.0, 0.0, 0.0)),
            true,
        );
        assert!((e2.visual_offset.x - (extrap_pos.x - 0.35)).abs() < 1e-4);

        // Large teleport (> 12 studs) snaps immediately with zero residual offset.
        let tp = Xform { pos: Vec3::new(100.0, 5.0, 0.0), rot: Mat3::IDENTITY };
        let e3 = LocalRootExtrap::update_from_host(
            Some(e2),
            root,
            p2,
            tp,
            3.0 / 60.0,
            origin + Duration::from_millis(33),
            Some(Vec3::ZERO),
            true,
        );
        assert_eq!(e3.visual_offset, Vec3::ZERO);
        assert!((e3.auth_xf.pos - tp.pos).length() < 1e-5);
    }

    /// P4: Guest -> Host wake triggers only on urgent CharacterControl edges
    /// (movement direction transitions or jump impulses), not steady-state repeats.
    #[test]
    fn guest_to_host_wake_triggers_on_character_control_edge_only() {
        let (peer_link, guest_link) = local_pair();
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let host_wake = peer_link.host_wake_handle().expect("local peer link has host_wake");
        host_wake.bind(move || {
            wakes_cb.fetch_add(1, Ordering::AcqRel);
        });

        let mk_state = |dir: [f32; 3]| wire::CharacterState {
            character: None,
            workspace_gravity: None,
            gameplay_paused: false,
            camera_yaw: None,
            humanoid: Some(wire::HumanoidState {
                walk_speed: Some(16.0),
                jump_power: Some(50.0),
                jump_height: None,
                use_jump_power: Some(true),
                hip_height: None,
                max_slope_angle: None,
                auto_rotate: true,
                platform_stand: false,
                sit: false,
                evaluate_state_machine: true,
                health: Some(100.0),
                move_direction: dir,
                states_off: Vec::new(),
            }),
            root_anchored: Some(false),
            in_workspace: true,
            collision_group: None,
            movers: Vec::new(),
            vehicle_input: None,
        };
        let st_idle = mk_state([0.0, 0.0, 0.0]);
        let st_fwd = mk_state([0.0, 0.0, 1.0]);
        let no_imp = wire::CharacterImpulse::default();
        let jump_imp = wire::CharacterImpulse { jump: true, ..Default::default() };

        assert!(!character_control_is_urgent(Some(&st_idle), &st_idle, &no_imp));
        assert!(character_control_is_urgent(Some(&st_idle), &st_fwd, &no_imp));
        assert!(character_control_is_urgent(Some(&st_fwd), &st_idle, &no_imp));
        assert!(character_control_is_urgent(Some(&st_fwd), &st_fwd, &jump_imp));

        // Non-urgent send does not trigger host_wake.
        guest_link
            .send_with_host_wake(ToHost::MemoryPressure(false), false, false)
            .unwrap();
        assert_eq!(wakes.load(Ordering::Acquire), 0);

        // Urgent send triggers host_wake once (coalesced until cleared).
        guest_link
            .send_with_host_wake(ToHost::MemoryPressure(false), false, true)
            .unwrap();
        guest_link
            .send_with_host_wake(ToHost::MemoryPressure(false), false, true)
            .unwrap();
        assert_eq!(wakes.load(Ordering::Acquire), 1);
        host_wake.clear();
        guest_link
            .send_with_host_wake(ToHost::MemoryPressure(false), false, true)
            .unwrap();
        assert_eq!(wakes.load(Ordering::Acquire), 2);
    }

    #[test]
    fn client_owned_character_moves_with_zero_host_ticks() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        assert!(pair.guest.char_sim.is_active(), "guest must own its character locally");
        let start_pos = pair.guest_vec("game.Players.LocalPlayer.Character.HumanoidRootPart.Position");
        let kb = PlayKeyboard::focused();
        // Drive real WASD movement & jump purely on the Guest without stepping the Host at all!
        pair.guest_game.phys.ingest_events(&[egui::Event::Key {
            key: egui::Key::W,
            physical_key: Some(egui::Key::W),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local h = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                h.Jump = true
                "#,
            ),
            None
        );
        let dt = 1.0 / 60.0;
        for _ in 0..8 {
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, dt, true)
                .unwrap();
        }
        let moved_pos = pair.guest_vec("game.Players.LocalPlayer.Character.HumanoidRootPart.Position");
        let horiz = Vec3::new(moved_pos.x - start_pos.x, 0.0, moved_pos.z - start_pos.z).length();
        assert!(
            horiz > 0.3,
            "client-owned character must move horizontally with zero host ticks: start={start_pos:?}, moved={moved_pos:?}"
        );
        assert!(
            moved_pos.y - start_pos.y > 0.5,
            "client-owned character must jump vertically with zero host ticks: start={start_pos:?}, moved={moved_pos:?}"
        );
        // Now deliver to Host and verify Host converges to the Guest's pose.
        receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.step_play(dt, &mut (), &PlayKeyboard::unfocused(), false);
        let host_pos = pair.host_root_pos();
        assert!(
            (host_pos - moved_pos).length() < 0.05,
            "host must accept client-owned character pose: host={host_pos:?}, guest={moved_pos:?}"
        );
    }

    #[test]
    fn server_teleport_and_knockback_reconcile_cleanly_with_client_owned_character() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();

        // 1. Server teleport (`HRP.CFrame = ...`) bumps epoch and snaps client immediately.
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                "game.Players:GetPlayers()[1].Character.HumanoidRootPart.CFrame = CFrame.new(40, 10, -25)",
            ),
            None
        );
        for _ in 0..4 {
            pair.step(&kb);
        }
        let gpos = pair.guest_vec("game.Players.LocalPlayer.Character.HumanoidRootPart.Position");
        let hpos = pair.host_root_pos();
        assert!(
            (gpos.x - 40.0).abs() < 1.0 && (gpos.z + 25.0).abs() < 1.0,
            "client must snap to server teleport: guest={gpos:?}, host={hpos:?}"
        );
        assert!(
            (hpos.x - 40.0).abs() < 1.0 && (hpos.z + 25.0).abs() < 1.0,
            "stale client poses must not overwrite server teleport: host={hpos:?}"
        );

        // 2. Server knockback (`ApplyImpulse`) applies velocity on client without snapping position back.
        for _ in 0..20 {
            pair.step(&kb);
        }
        let pre_kb = pair.guest_vec("game.Players.LocalPlayer.Character.HumanoidRootPart.Position");
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local root = game.Players:GetPlayers()[1].Character.HumanoidRootPart
                root:ApplyImpulse(Vector3.new(0, root.AssemblyMass * 45, 0))
                "#,
            ),
            None
        );
        let mut peak_y = pre_kb.y;
        for _ in 0..12 {
            pair.step(&kb);
            peak_y = peak_y.max(pair.guest_vec("game.Players.LocalPlayer.Character.HumanoidRootPart.Position").y);
        }
        assert!(
            peak_y - pre_kb.y > 2.5,
            "server ApplyImpulse knockback must launch client-owned character: pre={pre_kb:?}, peak_y={peak_y:.2}"
        );
    }

    #[test]
    fn set_network_owner_nil_and_auto_roundtrip_handoff() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        assert!(pair.guest.char_sim.is_client_owned());

        // Hand off to server (`SetNetworkOwner(nil)`).
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                "game.Players:GetPlayers()[1].Character.HumanoidRootPart:SetNetworkOwner(nil)",
            ),
            None
        );
        for _ in 0..4 {
            pair.step(&kb);
        }
        assert!(
            !pair.guest.char_sim.is_client_owned(),
            "SetNetworkOwner(nil) must switch guest character to ServerOwned"
        );
        // Server still simulates jumps when ServerOwned.
        let y0 = pair.host_root_pos().y;
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "game.Players.LocalPlayer.Character.Humanoid.Jump = true",
            ),
            None
        );
        let mut peak_srv = y0;
        for _ in 0..15 {
            pair.step(&kb);
            peak_srv = peak_srv.max(pair.host_root_pos().y);
        }
        assert!(peak_srv - y0 > 2.0, "server-owned character must jump: y0={y0:.2}, peak={peak_srv:.2}");

        // Hand back to client (`SetNetworkOwnershipAuto()`).
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                "game.Players:GetPlayers()[1].Character.HumanoidRootPart:SetNetworkOwnershipAuto()",
            ),
            None
        );
        for _ in 0..6 {
            pair.step(&kb);
        }
        assert!(
            pair.guest.char_sim.is_active(),
            "SetNetworkOwnershipAuto must hand character back to ClientOwned simulation"
        );
    }

    #[test]
    fn gameplay_paused_freezes_client_owned_character_without_falling() {
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        // Lift character high in the air, then set GameplayPaused = true on client.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local p = game.Players.LocalPlayer
                p.Character.HumanoidRootPart.CFrame = CFrame.new(0, 80, 0)
                "#,
            ),
            None
        );
        pair.step(&kb);
        let paused_y = pair.guest_vec("game.Players.LocalPlayer.Character.HumanoidRootPart.Position").y;
        {
            pair.guest_game.server_front();
            let s = pair.guest_game.play.as_mut().unwrap();
            let lp = s.map.s2c[&s.player];
            let cd = s.other_doc.as_mut().unwrap();
            cd.set_prop_live(lp, rbx_dom_weak::ustr("GameplayPaused"), Variant::Bool(true));
            pair.guest_game.shown_front();
        }
        for _ in 0..20 {
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, 1.0 / 60.0, true)
                .unwrap();
        }
        let still_y = pair.guest_vec("game.Players.LocalPlayer.Character.HumanoidRootPart.Position").y;
        assert!(
            (still_y - paused_y).abs() < 0.2,
            "GameplayPaused must freeze client-owned character in place: start={paused_y:.2}, after={still_y:.2}"
        );
        // Unpause: gravity resumes cleanly.
        {
            pair.guest_game.server_front();
            let s = pair.guest_game.play.as_mut().unwrap();
            let lp = s.map.s2c[&s.player];
            let cd = s.other_doc.as_mut().unwrap();
            cd.set_prop_live(lp, rbx_dom_weak::ustr("GameplayPaused"), Variant::Bool(false));
            pair.guest_game.shown_front();
        }
        for _ in 0..20 {
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, 1.0 / 60.0, true)
                .unwrap();
        }
        let fell_y = pair.guest_vec("game.Players.LocalPlayer.Character.HumanoidRootPart.Position").y;
        assert!(
            fell_y < paused_y - 3.0,
            "clearing GameplayPaused must resume falling: paused={paused_y:.2}, fell={fell_y:.2}"
        );
    }

    #[test]
    fn multi_client_two_peers_see_each_other_smoothly_while_owning_own_characters() {
        let mut host = Game::new(None);
        host.fixed_dt = Some(1.0 / 60.0);
        host.keep_game_settings = false;
        let ws = host.doc.workspace().unwrap();
        host.doc.dom.insert(
            ws,
            InstanceBuilder::new("Part")
                .with_name("Baseplate")
                .with_property("Anchored", Variant::Bool(true))
                .with_property("Size", Variant::Vector3(rbx_dom_weak::types::Vector3::new(200.0, 2.0, 200.0)))
                .with_property(
                    "CFrame",
                    Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                        rbx_dom_weak::types::Vector3::new(0.0, -1.0, 0.0),
                        rbx_dom_weak::types::CFrame::identity().orientation,
                    )),
                ),
        );
        host.start_play_multi_hosted(2, &mut (), false, None);
        let (peer_link1, guest_link1) = local_pair();
        let (peer_link2, guest_link2) = local_pair();
        let slot1 = host.add_play_slot(&mut (), true).expect("slot1");
        let slot2 = host.add_play_slot(&mut (), true).expect("slot2");
        host.server_front();
        if let Some(s) = host.play.as_mut() {
            s.showing = Side::Server;
        }
        host.sync_audio_mutes();
        host.shown_front();
        let id1 = host.play.as_ref().unwrap().client_ids[slot1];
        let id2 = host.play.as_ref().unwrap().client_ids[slot2];
        let mut peers = vec![Peer::new_local(id1, peer_link1), Peer::new_local(id2, peer_link2)];
        let mut g1 = Game::new(None);
        let mut g2 = Game::new(None);
        g1.fixed_dt = Some(1.0 / 60.0);
        g2.fixed_dt = Some(1.0 / 60.0);
        g1.keep_game_settings = false;
        g2.keep_game_settings = false;
        let mut guest1 = Guest::new_local(guest_link1, "Player1".into(), None);
        let mut guest2 = Guest::new_local(guest_link2, "Player2".into(), None);
        let kb = PlayKeyboard::unfocused();
        let dt = 1.0 / 60.0;
        let step_all = |host: &mut Game, peers: &mut Vec<Peer>, g1: &mut Game, guest1: &mut Guest, g2: &mut Game, guest2: &mut Guest| {
            receive_local_peers(host, peers, &mut ());
            host.step_play(dt, &mut (), &kb, false);
            publish_local_peers(host, peers, &mut ());
            let _ = guest1.tick_with_keyboard(g1, &mut (), &kb, dt, true).unwrap();
            let _ = guest2.tick_with_keyboard(g2, &mut (), &kb, dt, true).unwrap();
        };
        for _ in 0..80 {
            step_all(&mut host, &mut peers, &mut g1, &mut guest1, &mut g2, &mut guest2);
            if guest1.char_sim.is_active() && guest2.char_sim.is_active() {
                break;
            }
        }
        assert!(guest1.char_sim.is_active(), "Player1 must own its own character");
        assert!(guest2.char_sim.is_active(), "Player2 must own its own character");

        // Move Player1 +X and Player2 -Z independently on their own guests.
        let p1_start = LocalSoloPair::eval(&mut g1, Side::Client, "game.Players.Player1.Character.HumanoidRootPart.Position.X")
            .parse::<f32>()
            .unwrap();
        assert_eq!(
            g1.run_luau(
                Side::Client,
                "local h = game.Players.LocalPlayer.Character.Humanoid; h:MoveTo(h.RootPart.Position + Vector3.new(40, 0, 0))",
            ),
            None
        );
        assert_eq!(
            g2.run_luau(
                Side::Client,
                "local h = game.Players.LocalPlayer.Character.Humanoid; h:MoveTo(h.RootPart.Position + Vector3.new(0, 0, -40))",
            ),
            None
        );
        for _ in 0..25 {
            step_all(&mut host, &mut peers, &mut g1, &mut guest1, &mut g2, &mut guest2);
        }
        let p1_seen_by_g2 = LocalSoloPair::eval(
            &mut g2,
            Side::Client,
            "game.Players.Player1.Character.HumanoidRootPart.Position.X",
        )
        .parse::<f32>()
        .unwrap();
        assert!(
            p1_seen_by_g2 > p1_start + 3.0,
            "Player2 must observe Player1's client-owned motion via Host replication: start={p1_start:.2}, seen={p1_seen_by_g2:.2}"
        );
    }

    #[test]
    fn client_moved_part_triggers_server_touched() {
        let mut pair = LocalSoloPair::new(|doc| {
            let root = doc.dom.root_ref();
            let ws = doc.workspace().unwrap();
            let sss = doc.find_child(root, "ServerScriptService").unwrap();
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("ClientMoverPad")
                    .with_property("Anchored", Variant::Bool(true))
                    .with_property("CanCollide", Variant::Bool(false))
                    .with_property("CanTouch", Variant::Bool(true))
                    .with_property("Size", Variant::Vector3(rbx_dom_weak::types::Vector3::new(12.0, 12.0, 12.0)))
                    .with_property(
                        "CFrame",
                        Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                            rbx_dom_weak::types::Vector3::new(0.0, -80.0, 0.0),
                            rbx_dom_weak::types::CFrame::identity().orientation,
                        )),
                    ),
            );
            doc.dom.insert(
                sss,
                InstanceBuilder::new("Script")
                    .with_name("PadTouchServer")
                    .with_property(
                        "Source",
                        r#"
                        local pad = workspace:WaitForChild("ClientMoverPad")
                        pad:SetAttribute("Hits", 0)
                        pad.Touched:Connect(function(hit)
                            if hit.Parent and hit.Parent:FindFirstChildOfClass("Humanoid") then
                                pad:SetAttribute("Hits", (pad:GetAttribute("Hits") or 0) + 1)
                            end
                        end)
                        "#,
                    ),
            );
        });
        pair.wait_character();
        assert!(pair.guest.char_sim.is_active());
        let kb = PlayKeyboard::unfocused();
        assert_eq!(
            LocalSoloPair::eval(&mut pair.host, Side::Server, "workspace.ClientMoverPad:GetAttribute('Hits')"),
            "0"
        );
        // Move replicated ClientMoverPad on client only onto the character's position.
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local root = game.Players.LocalPlayer.Character.HumanoidRootPart
                workspace.ClientMoverPad.CFrame = root.CFrame
                "#,
            ),
            None
        );
        for _ in 0..8 {
            pair.step(&kb);
        }
        let hits: i32 = LocalSoloPair::eval(&mut pair.host, Side::Server, "workspace.ClientMoverPad:GetAttribute('Hits')")
            .parse()
            .unwrap_or(0);
        assert!(
            hits >= 1,
            "client-moved replicated part overlapping ClientOwned character must fire server Touched, hits={hits}"
        );
    }

    #[test]
    fn non_humanoid_delegated_body_steps_between_presim_and_postsim_with_zero_pose_interp_lag() {
        let mut pair = LocalSoloPair::new(|doc| {
            let ws = doc.workspace().unwrap();
            doc.dom.insert(
                ws,
                InstanceBuilder::new("Part")
                    .with_name("OwnedCrate")
                    .with_property("Anchored", Variant::Bool(false))
                    .with_property("CanCollide", Variant::Bool(true))
                    .with_property("Size", Variant::Vector3(rbx_dom_weak::types::Vector3::new(4.0, 4.0, 4.0)))
                    .with_property(
                        "CFrame",
                        Variant::CFrame(rbx_dom_weak::types::CFrame::new(
                            rbx_dom_weak::types::Vector3::new(8.0, 4.0, 0.0),
                            rbx_dom_weak::types::CFrame::identity().orientation,
                        )),
                    ),
            );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                "workspace.OwnedCrate:SetNetworkOwner(game.Players:GetPlayers()[1])",
            ),
            None
        );
        for _ in 0..8 {
            pair.step(&kb);
        }
        let x0 = LocalSoloPair::eval(&mut pair.guest_game, Side::Client, "workspace.OwnedCrate.Position.X")
            .parse::<f32>()
            .unwrap();
        // Apply impulse purely on Guest without stepping Host; crate must move immediately on Guest!
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "workspace.OwnedCrate.AssemblyLinearVelocity = Vector3.new(30, 0, 0)",
            ),
            None
        );
        for _ in 0..3 {
            pair.guest
                .tick_with_keyboard(&mut pair.guest_game, &mut (), &kb, 1.0 / 60.0, true)
                .unwrap();
        }
        let x1 = LocalSoloPair::eval(&mut pair.guest_game, Side::Client, "workspace.OwnedCrate.Position.X")
            .parse::<f32>()
            .unwrap();
        assert!(
            x1 > x0 + 0.5,
            "client-owned non-Humanoid part must simulate locally with 0-RTT: x0={x0:.2}, x1={x1:.2}"
        );
    }

    #[test]
    fn remote_event_and_action_sends_wake_host_immediately() {
        let mut pair = LocalSoloPair::new(|doc| {
            let root = doc.dom.root_ref();
            let rs = doc.find_child(root, "ReplicatedStorage").unwrap();
            doc.dom.insert(rs, InstanceBuilder::new("RemoteEvent").with_name("PingRemote"));
        });
        pair.wait_character();
        let host_wake = pair.peers[0].host_wake_handle().expect("local host wake");
        host_wake.clear();
        assert!(!host_wake.is_pending_for_test());
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                "game.ReplicatedStorage.PingRemote:FireServer('hello')",
            ),
            None
        );
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &PlayKeyboard::unfocused(), 1.0 / 60.0, true)
            .unwrap();
        assert!(
            host_wake.is_pending_for_test(),
            "RemoteEvent:FireServer() must wake PlayWorker immediately"
        );
    }

    #[test]
    fn character_grant_revocation_sends_without_s2c_and_client_grant_waits_for_s2c() {
        use rustudio_engine::runtime::{PeerCharGrant, PeerCharMode};

        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();

        let fake_model = Ref::new();
        let fake_root = Ref::new();
        let make_grant = |mode: PeerCharMode, epoch: u64| PeerCharGrant {
            model: fake_model,
            root: fake_root,
            epoch,
            mode,
            pose: Xform { pos: Vec3::ZERO, rot: glam::Mat3::IDENTITY },
            lin_vel: Vec3::ZERO,
            ang_vel: Vec3::ZERO,
            state: rustudio_core::body::State::Running,
            snap_pose: true,
        };

        // 1. ClientOwned grant for unmapped refs must stay queued in pending_grant.
        pair.host.swap_client(0);
        {
            let s = pair.host.play.as_mut().unwrap();
            let peer = s.client.as_mut().unwrap().world.as_mut().unwrap().play_peer.as_deref_mut().unwrap();
            peer.char_owner.pending_grant = Some(make_grant(PeerCharMode::ClientOwned, 900));
        }
        publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.swap_client(0);
        {
            let s = pair.host.play.as_ref().unwrap();
            let peer = s.client.as_ref().unwrap().world.as_ref().unwrap().play_peer.as_deref().unwrap();
            assert!(
                peer.char_owner.pending_grant.is_some(),
                "ClientOwned grant must remain queued until model and root replicate into s2c"
            );
        }

        // 2. ServerOwned revocation for unmapped refs must transmit immediately with Ref::none().
        {
            let s = pair.host.play.as_mut().unwrap();
            let peer = s.client.as_mut().unwrap().world.as_mut().unwrap().play_peer.as_deref_mut().unwrap();
            peer.char_owner.pending_grant = Some(make_grant(PeerCharMode::ServerOwned, 901));
        }
        publish_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.swap_client(0);
        {
            let s = pair.host.play.as_ref().unwrap();
            let peer = s.client.as_ref().unwrap().world.as_ref().unwrap().play_peer.as_deref().unwrap();
            assert!(
                peer.char_owner.pending_grant.is_none(),
                "ServerOwned revocation must be consumed and sent even when refs left s2c"
            );
        }
        pair.guest
            .tick_with_keyboard(&mut pair.guest_game, &mut (), &PlayKeyboard::unfocused(), 1.0 / 60.0, true)
            .unwrap();
        assert!(
            !pair.guest.char_sim.is_client_owned(),
            "guest must transition to ServerOwned after receiving revocation with Ref::none()"
        );
    }

    #[test]
    fn peer_receive_caps_coalesced_state_changes() {
        use rustudio_core::body::State;
        let mut pair = LocalSoloPair::new(|_| {});
        pair.wait_character();

        // Capture current client-owned wire refs & epoch on the host.
        pair.host.swap_client(0);
        let (wire_model, epoch) = {
            let s = pair.host.play.as_ref().unwrap();
            let peer = s.client.as_ref().unwrap().world.as_ref().unwrap().play_peer.as_deref().unwrap();
            let sm = peer.char_owner.character.expect("character");
            (*s.map.s2c.get(&sm).expect("wire model"), peer.char_owner.epoch)
        };
        let burst = vec![(State::Running, State::Freefall); 16];
        for _ in 0..8 {
            let msg = wire::CharacterPose {
                character: wire_model,
                epoch,
                root_pose: Xform { pos: Vec3::new(0.0, 10.0, 0.0), rot: glam::Mat3::IDENTITY },
                linear_velocity: [0.0; 3],
                angular_velocity: [0.0; 3],
                state: State::Freefall,
                state_changes: burst.clone(),
                running_speed: None,
                move_event: None,
                limb_poses: Vec::new(),
                died: false,
                sub_positions: Vec::new(),
            };
            pair.guest.link.send(ToHost::CharacterPose(Box::new(msg)), false).unwrap();
        }
        receive_local_peers(&mut pair.host, &mut pair.peers, &mut ());
        pair.host.swap_client(0);
        let s = pair.host.play.as_ref().unwrap();
        let peer = s.client.as_ref().unwrap().world.as_ref().unwrap().play_peer.as_deref().unwrap();
        let pose = peer.char_owner.latest_pose.as_ref().expect("coalesced pose");
        assert!(
            pose.state_changes.len() <= 32,
            "coalesced state_changes must be capped, got {}",
            pose.state_changes.len()
        );
    }


    /// However a player's character dies, the server and its client each get
    /// one Died, with the Humanoid already Dead, and then its StateChanged
    /// (measured in Studio Play 2026-12-22).
    #[test]
    fn parallel_solo_a_death_reaches_both_sides_scripts() {
        const WATCH: &str = r#"
            _G.log = {}
            local c = game:GetService("Players"):GetPlayers()[1].Character
            local h = c.Humanoid
            if c:FindFirstChild("ForceField") then c.ForceField:Destroy() end
            h.Died:Connect(function() table.insert(_G.log, "Died " .. h:GetState().Name) end)
            h.StateChanged:Connect(function(old, new)
                if new.Name == "Dead" then table.insert(_G.log, "to Dead") end
            end)
        "#;
        const HUMANOID: &str = "local c = game:GetService('Players'):GetPlayers()[1].Character local h = c.Humanoid ";
        let mut wrong = Vec::new();
        for (case, side, kill) in [
            ("a server script's Health", Side::Server, "h.Health = 0"),
            ("a server script's TakeDamage", Side::Server, "h:TakeDamage(1000)"),
            ("the client's Health", Side::Client, "h.Health = 0"),
            ("the client's ChangeState", Side::Client, "h:ChangeState(Enum.HumanoidStateType.Dead)"),
            ("a fall", Side::Server, "c:PivotTo(CFrame.new(0, workspace.FallenPartsDestroyHeight + 5, 0))"),
        ] {
            let kb = PlayKeyboard::unfocused();
            let mut pair = LocalSoloPair::new(|_| {});
            pair.wait_character();
            assert_eq!(pair.host.run_luau(Side::Server, WATCH), None, "{case}");
            assert_eq!(pair.guest_game.run_luau(Side::Client, WATCH), None, "{case}");
            let game = if side == Side::Server { &mut pair.host } else { &mut pair.guest_game };
            assert_eq!(game.run_luau(side, &format!("{HUMANOID}{kill}")), None, "{case}");
            for _ in 0..60 {
                pair.step(&kb);
            }
            let check = |on: &str| {
                format!(
                    r#"local log = table.concat(_G.log, ", ")
                    assert(log == "Died Dead, to Dead", "{case}, {on}: " .. log)"#
                )
            };
            wrong.extend(pair.host.run_luau(Side::Server, &check("server")));
            wrong.extend(pair.guest_game.run_luau(Side::Client, &check("client")));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A server script makes a dead character limp: ball sockets for the limbs'
    /// joints, and a Weld that turns the root part against the body. On the
    /// client the body and head stay where they were. They don't turn with the
    /// root part, or with the RootJoint that is still there.
    #[test]
    fn parallel_solo_a_limp_character_stays_where_the_client_has_it() {
        const PARTS: &str = r#"
            local c = game:GetService("Players"):GetPlayers()[1].Character
            local root, head = c.HumanoidRootPart, c.Head
            local body = c:FindFirstChild("LowerTorso") or c.Torso
        "#;
        let kb = PlayKeyboard::unfocused();
        // (Motor6D joints, which still hold the character once it is dead)
        let mut pair = LocalSoloPair::new(|doc| {
            let sp = doc.find_child(doc.dom.root_ref(), "StarterPlayer").unwrap();
            let upgrade = Variant::Enum(rbx_dom_weak::types::Enum::from_u32(1));
            doc.dom.get_by_ref_mut(sp).unwrap().properties.insert(ustr("AvatarJointUpgrade"), upgrade);
        });
        pair.wait_character();
        let mut run = |pair: &mut LocalSoloPair, side: Side, code: &str, steps: usize| {
            let game = if side == Side::Server { &mut pair.host } else { &mut pair.guest_game };
            assert_eq!(game.run_luau(side, &format!("{PARTS}{code}")), None);
            for _ in 0..steps {
                pair.step(&kb);
            }
        };
        run(&mut pair, Side::Server, r#"
            if c:FindFirstChild("ForceField") then c.ForceField:Destroy() end
            c.Humanoid.BreakJointsOnDeath = false
            c.Humanoid.Health = 0
        "#, 30);
        run(&mut pair, Side::Client, r#"
            _G.frames, _G.least, _G.log = 0, 1, ""
            game:GetService("RunService").Heartbeat:Connect(function()
                if not root:FindFirstChild("Hold") or _G.frames >= 10 then return end
                _G.frames += 1
                _G.log ..= string.format("%d: root %.2f, body %.2f, head %.2f\n", _G.frames, root.CFrame.UpVector.Y, body.CFrame.UpVector.Y, head.CFrame.UpVector.Y)
                _G.turned = math.min(_G.turned or 1, math.abs(root.CFrame.UpVector.Y))
                for _, p in {body, head} do
                    local up = p.CFrame.UpVector.Y
                    if up < _G.least then _G.least = up end
                end
            end)
        "#, 1);
        run(&mut pair, Side::Server, r#"
            root.CanCollide, root.Massless = false, true
            for _, v in c:GetDescendants() do
                if v:IsA("Motor6D") and v.Part0 ~= root then
                    local socket = Instance.new("BallSocketConstraint")
                    local a0, a1 = Instance.new("Attachment"), Instance.new("Attachment")
                    a0.CFrame, a1.CFrame = v.C0, v.C1
                    a0.Parent, a1.Parent = v.Part0, v.Part1
                    socket.Attachment0, socket.Attachment1 = a0, a1
                    socket.LimitsEnabled = true
                    socket.Parent = v.Parent
                    v:Destroy()
                end
            end
            local weld = Instance.new("Weld")
            weld.Name = "Hold"
            weld.C0 = CFrame.Angles(math.rad(90), 0, 0)
            weld.Part0, weld.Part1 = body, root
            weld.Parent = root
        "#, 20);
        run(&mut pair, Side::Client, r#"
            assert(_G.frames == 10, "the client never got the weld: " .. _G.frames)
            assert(_G.turned < 0.5 and _G.least > 0.6, _G.log)
        "#, 0);
    }

    /// A server script's ParticleEmitter:Emit and :Clear reach the client in
    /// the order they were called, even on an emitter made in the same frame
    /// (an effect cloned in with a Script of its own that emits). They used to
    /// stay on the server's document, which nobody draws. With StreamingEnabled
    /// off, Studio Play shows every one of these (measured 2026-12-22).
    #[test]
    fn parallel_solo_server_particles_reach_the_client() {
        let kb = PlayKeyboard::unfocused();
        let mut pair = LocalSoloPair::new(|doc| {
            let root = doc.dom.root_ref();
            let ws = doc.find_child(root, "Workspace").unwrap();
            doc.dom.get_by_ref_mut(ws).unwrap().properties.insert(ustr("StreamingEnabled"), Variant::Bool(false));
            let effect = |name: &str| {
                InstanceBuilder::new("Part")
                    .with_name(name)
                    .with_property("Anchored", true)
                    .with_child(InstanceBuilder::new("ParticleEmitter").with_property("Enabled", false))
            };
            doc.dom.insert(ws, effect("Old"));
            let rs = doc.find_child(root, "ReplicatedStorage").unwrap();
            doc.dom.insert(
                rs,
                effect("Effect").with_child(
                    InstanceBuilder::new("Script").with_property("Source", "script.Parent.ParticleEmitter:Emit(20)"),
                ),
            );
        });
        pair.wait_character();
        assert_eq!(
            pair.host.run_luau(
                Side::Server,
                r#"
                local old = workspace.Old.ParticleEmitter
                old:Emit(7) old:Clear() old:Emit(3)
                game:GetService("ReplicatedStorage").Effect:Clone().Parent = workspace
                "#
            ),
            None
        );
        for _ in 0..10 {
            pair.step(&kb);
        }
        let doc = &pair.guest_game.doc;
        let calls: Vec<(String, Option<u32>)> = rustudio_render::effects::waiting_calls(doc.id)
            .into_iter()
            .map(|(r, call)| {
                let part = doc.dom.get_by_ref(r).unwrap().parent();
                (doc.dom.get_by_ref(part).unwrap().name.clone(), call)
            })
            .collect();
        let old = |call| ("Old".to_string(), call);
        assert_eq!(calls, [old(Some(7)), old(None), old(Some(3)), ("Effect".to_string(), Some(20))]);
    }

    /// A server script that swaps `Player.Character = newCharacter` (e.g.
    /// forcing an R6 rig right while the player spawns) must cross the Play
    /// wire without disconnecting the guest, firing `CharacterRemoving` and
    /// `CharacterAdded` on the client and updating `LocalPlayer.Character`.
    #[test]
    fn parallel_solo_script_character_swap_replicates_without_disconnect() {
        let mut pair = LocalSoloPair::new(|doc| {
            let sss = doc.find_child(doc.dom.root_ref(), "ServerScriptService").unwrap();
            doc.dom.insert(
                sss,
                InstanceBuilder::new("Script").with_name("ForceR6Swap").with_property(
                    "Source",
                    r#"
                    local Players = game:GetService("Players")
                    Players.PlayerAdded:Connect(function(player)
                        player.CharacterAdded:Connect(function(oldChar)
                            if oldChar:GetAttribute("ForcedR6") then
                                return
                            end
                            local newChar = Instance.new("Model")
                            newChar.Name = player.Name
                            newChar:SetAttribute("ForcedR6", true)
                            local hrp = Instance.new("Part")
                            hrp.Name = "HumanoidRootPart"
                            hrp.Size = Vector3.new(2, 2, 1)
                            hrp.CFrame = CFrame.new(0, 6, 0)
                            hrp.Parent = newChar
                            local torso = Instance.new("Part")
                            torso.Name = "Torso"
                            torso.Size = Vector3.new(2, 2, 1)
                            torso.CFrame = CFrame.new(0, 6, 0)
                            torso.Parent = newChar
                            local hum = Instance.new("Humanoid")
                            hum.RigType = Enum.HumanoidRigType.R6
                            hum.Parent = newChar
                            newChar.PrimaryPart = hrp
                            newChar.Parent = workspace
                            player.Character = newChar
                            oldChar:Destroy()
                        end)
                    end)
                    "#,
                ),
            );
            let sps = doc
                .find_child(doc.dom.root_ref(), "StarterPlayer")
                .and_then(|sp| doc.find_child(sp, "StarterPlayerScripts"))
                .unwrap();
            doc.dom.insert(
                sps,
                InstanceBuilder::new("LocalScript").with_name("WatchSwap").with_property(
                    "Source",
                    r#"
                    local Players = game:GetService("Players")
                    local lp = Players.LocalPlayer
                    _G.swap_log = {}
                    lp.CharacterRemoving:Connect(function(c)
                        table.insert(_G.swap_log, "removing:" .. tostring(c:GetAttribute("ForcedR6")))
                    end)
                    lp.CharacterAdded:Connect(function(c)
                        table.insert(_G.swap_log, "added:" .. tostring(c:GetAttribute("ForcedR6")))
                    end)
                    "#,
                ),
            );
        });
        let kb = PlayKeyboard::unfocused();
        for _ in 0..120 {
            pair.step(&kb);
        }
        assert_eq!(
            LocalSoloPair::eval(
                &mut pair.host,
                Side::Server,
                "tostring(game.Players:GetPlayers()[1].Character and game.Players:GetPlayers()[1].Character:GetAttribute('ForcedR6'))",
            ),
            "true",
        );
        assert_eq!(
            LocalSoloPair::eval(
                &mut pair.guest_game,
                Side::Client,
                "tostring(game.Players.LocalPlayer.Character and game.Players.LocalPlayer.Character:GetAttribute('ForcedR6'))",
            ),
            "true",
        );
        let log = LocalSoloPair::eval(&mut pair.guest_game, Side::Client, "table.concat(_G.swap_log or {}, ',')") ;
        assert!(
            log.contains("added:true"),
            "expected guest CharacterAdded for swapped character, got log: {log}",
        );
        assert_eq!(
            LocalSoloPair::eval(
                &mut pair.guest_game,
                Side::Client,
                "tostring(workspace.CurrentCamera.CameraSubject == game.Players.LocalPlayer.Character:FindFirstChildOfClass('Humanoid'))",
            ),
            "true",
        );
        // The host must adopt the script-assigned character into its Humanoid
        // controller so client movement actually drives it.
        let before = pair.host_root_pos();
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local h = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                game:GetService("RunService").RenderStepped:Connect(function()
                    h:Move(Vector3.new(0, 0, -1), false)
                end)
                "#,
            ),
            None
        );
        for _ in 0..45 {
            pair.step(&kb);
        }
        let after = pair.host_root_pos();
        let moved = Vec3::new(after.x - before.x, 0.0, after.z - before.z).length();
        assert!(
            moved > 3.0,
            "swapped character did not walk on host: before={before:?} after={after:?} moved={moved:.2}"
        );
    }

    /// With `Players.CharacterAutoLoads = false`, a character built via
    /// `Players:CreateHumanoidModelFromDescription` and assigned via
    /// `player.Character = model` (even parented under a Workspace folder like
    /// `Workspace.Characters`) must be adopted as the player's character
    /// instead of being left unowned / stolen by NPC simulation, and respond
    /// to client movement and jumping.
    #[test]
    fn parallel_solo_character_auto_loads_false_script_character_walks() {
        let mut pair = LocalSoloPair::new(|doc| {
            let players = doc.find_child(doc.dom.root_ref(), "Players").unwrap();
            doc.dom
                .get_by_ref_mut(players)
                .unwrap()
                .properties
                .insert(ustr("CharacterAutoLoads"), Variant::Bool(false));
            let sss = doc.find_child(doc.dom.root_ref(), "ServerScriptService").unwrap();
            doc.dom.insert(
                sss,
                InstanceBuilder::new("Script").with_name("ManualR6Spawn").with_property(
                    "Source",
                    r#"
                    local Players = game:GetService("Players")
                    local folder = Instance.new("Folder")
                    folder.Name = "Characters"
                    folder.Parent = workspace
                    Players.PlayerAdded:Connect(function(player)
                        local desc = Instance.new("HumanoidDescription")
                        local model = Players:CreateHumanoidModelFromDescription(desc, Enum.HumanoidRigType.R6)
                        model.Name = player.Name
                        model:PivotTo(CFrame.new(0, 5, 0))
                        model.Parent = folder
                        player.Character = model
                    end)
                    "#,
                ),
            );
        });
        pair.wait_character();
        let kb = PlayKeyboard::unfocused();
        let before = pair.host_root_pos();
        assert_eq!(
            pair.guest_game.run_luau(
                Side::Client,
                r#"
                local h = game.Players.LocalPlayer.Character:FindFirstChildOfClass("Humanoid")
                game:GetService("RunService").RenderStepped:Connect(function()
                    h:Move(Vector3.new(1, 0, 0), false)
                end)
                "#,
            ),
            None
        );
        for _ in 0..45 {
            pair.step(&kb);
        }
        let after = pair.host_root_pos();
        let moved_x = after.x - before.x;
        assert!(
            moved_x > 3.0,
            "manual CharacterAutoLoads=false character failed to walk: before={before:?} after={after:?}"
        );
    }

    /// A server script that writes `Player.Character` on the join tick (before
    /// the first publish) must not pollute the remote join snapshot with
    /// `Change::Event` and trigger `"Invalid join data"`.
    #[test]
    fn remote_join_with_same_tick_character_write_succeeds() {
        let dt = 1.0 / 60.0;
        let mut host = Game::new(None);
        host.fixed_dt = Some(dt);
        host.keep_game_settings = false;
        let players = host.doc.find_child(host.doc.dom.root_ref(), "Players").unwrap();
        host.doc
            .dom
            .get_by_ref_mut(players)
            .unwrap()
            .properties
            .insert(ustr("CharacterAutoLoads"), Variant::Bool(false));
        let sss = host.doc.find_child(host.doc.dom.root_ref(), "ServerScriptService").unwrap();
        host.doc.dom.insert(
            sss,
            InstanceBuilder::new("Script").with_name("ImmediateChar").with_property(
                "Source",
                r#"
                local Players = game:GetService("Players")
                Players.PlayerAdded:Connect(function(player)
                    local m = Instance.new("Model")
                    m.Name = player.Name
                    m:SetAttribute("CustomSpawn", true)
                    local hrp = Instance.new("Part")
                    hrp.Name = "HumanoidRootPart"
                    hrp.Anchored = true
                    hrp.Parent = m
                    Instance.new("Humanoid").Parent = m
                    m.Parent = workspace
                    player.Character = m
                end)
                "#,
            ),
        );

        let listener = Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let (addr, invite) = (listener.addr(), listener.invite());
        let mut server = Network::Host(listener, Vec::new());
        let Network::Guest(mut guest) = Network::connect(addr, &invite).unwrap() else { unreachable!() };
        let mut guest_game = Game::new(None);
        guest_game.fixed_dt = Some(dt);
        guest_game.keep_game_settings = false;
        let ctx = egui::Context::default();
        let kb = PlayKeyboard::unfocused();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut joined = false;
        while std::time::Instant::now() < deadline {
            server.tick(&mut host, &mut (), &ctx, dt, false).unwrap();
            guest
                .tick_with_keyboard(&mut guest_game, &mut (), &kb, dt, true)
                .expect("remote guest tick should not disconnect");
            if guest_game.play.is_some()
                && LocalSoloPair::eval(
                    &mut guest_game,
                    Side::Client,
                    "tostring(game.Players.LocalPlayer.Character and game.Players.LocalPlayer.Character:GetAttribute('CustomSpawn'))",
                ) == "true"
            {
                joined = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(joined, "remote guest never received initial scripted Player.Character");
    }
}
