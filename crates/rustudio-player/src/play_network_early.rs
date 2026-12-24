//! A local client that starts while its server still loads the place.
//!
//! The CoreScripts take longer to start than anything else in a Play of a
//! small place, and as long as a big place takes to load. Roblox's client
//! runs them before its place reaches it, so ours can too: on the place's
//! services with the local player in them ([`EarlyPlace`]), next to the
//! server. The place then arrives as any later replication
//! (`replicate::place_arrives`), and its scripts start as after a join, once
//! the CoreScripts have started.

use super::*;

/// The DataModel a client starts on, made from the edit document as Play is
/// pressed.
pub(crate) struct EarlyPlace {
    services: Document,
    player: Ref,
}

impl EarlyPlace {
    pub(crate) fn new(place: &Document, live_ids: Option<(u64, u64)>, player: InstanceBuilder) -> Option<Self> {
        let mut services = replicate::services_of(place);
        crate::play::set_place_ids(&mut services, live_ids);
        let players = services.find_child(services.dom.root_ref(), "Players")?;
        let gui = InstanceBuilder::new("PlayerGui").with_name("PlayerGui");
        let player = services.dom.insert(players, player.with_child(gui));
        Some(Self { services, player })
    }
}

/// A client whose place has not arrived.
pub(super) struct Early {
    core: CoreStart,
    is_core_done: bool,
}

impl Early {
    fn fits(&self, session: &PlaySession, place: &Document) -> bool {
        let world = session.client.as_ref().and_then(|side| side.world.as_ref());
        session.authority == rustudio_core::authority::effective(place)
            && world.is_some_and(|w| w.signal_mode == SignalMode::of(place))
    }
}

impl Guest {
    /// Whether the client runs without its place.
    pub(super) fn is_early(&self) -> bool {
        self.early.is_some()
    }

    /// Whether it does and its CoreScripts are still starting.
    pub(crate) fn is_starting_early(&self) -> bool {
        self.early.as_ref().is_some_and(|e| !e.is_core_done)
    }

    /// Starts the client and its CoreScripts on `place`'s services. A client
    /// that can't waits for its place, as a remote one does.
    pub(crate) fn start_early(&mut self, game: &mut Game, place: EarlyPlace) {
        let EarlyPlace { services, player } = place;
        let began = Instant::now();
        // (no host: the editor's plugins load once the place is there)
        if let Err(e) = Self::join(game, services, player, None, self.local_avatar.clone(), self.untrusted.is_some()) {
            game.warn(format!("The client starts with its place: {e}"));
            self.forget_early(game);
            return;
        }
        if let (Some(tag), Some(s)) = (self.client_tag.as_ref(), game.play.as_mut()) {
            s.client_tag.clone_from(tag);
        }
        let is_core_done = !game
            .with_side(Side::Client, |rt, _, _| rt.world_mut().is_some_and(|w| w.core_starting))
            .unwrap_or(false);
        self.early = Some(Early { core: CoreStart::new(began), is_core_done });
        // (as every frame ends: the client's DataModel in front)
        game.shown_front();
    }

    /// A frame before the place: the CoreScripts go on starting, and nothing
    /// is sent. What they ask of the server waits in the client's outbox.
    pub(super) fn tick_early(&mut self, game: &mut Game, host: &mut dyn GameHost, dt: f32) {
        let Some(early) = self.early.as_mut().filter(|e| !e.is_core_done) else { return };
        let began = Instant::now();
        game.with_side(Side::Client, |rt, _, _| {
            rt.resume_legacy(f64::from(dt));
            rt.dispatch();
        });
        let Some(s) = game.play.as_mut() else { return };
        s.time += f64::from(dt);
        let now = s.time;
        let mut keys = game.capture_play_keys(&PlayKeyboard::unfocused());
        game.lua_pre_physics(RunMode::Play, dt, 0);
        game.lua_pre_physics(RunMode::Play, dt, 1);
        let phase = ServerPhase {
            mode: RunMode::Play,
            dt,
            realtime: true,
            part_touches: vec![],
            client_only: Default::default(),
            velocities: Default::default(),
            state_names: Default::default(),
            npc_events: vec![],
            hum_events: vec![],
            server_out: Default::default(),
            sim_frames: None,
        };
        game.finish_one_client(host, &phase, dt, 0, false, &mut keys, &phase.velocities, &phase.state_names);
        game.game_tick_end_client(now, false);
        game.collect_garbage(dt, host);
        let ended = Instant::now();
        let is_waiting = game
            .with_side(Side::Client, |rt, _, _| rustudio_engine::runtime::domains::web_social::is_waiting(&rt.lua))
            .unwrap_or(false);
        if early.core.is_calm(ended.saturating_duration_since(began), is_waiting) {
            rustudio_core::load_trace::mark("session: CoreScripts settled");
            early.is_core_done = true;
        }
    }

    /// The place reaches the client: into the DataModel it started on, or,
    /// when the server's scripts have since changed what a client is made
    /// for, into a new one.
    pub(super) fn place_reaches(
        &mut self,
        game: &mut Game,
        place: Document,
        player: Ref,
        host: Option<&mut dyn GameHost>,
        avatar: Option<rustudio_engine::avatar::AvatarLook>,
    ) -> Result<(), String> {
        let Some(early) = self.early.take() else { return Self::join(game, place, player, host, avatar, self.untrusted.is_some()) };
        if !game.play.as_ref().is_some_and(|s| early.fits(s, &place)) {
            self.forget_early(game);
            return Self::join(game, place, player, host, avatar, self.untrusted.is_some());
        }
        if !place.class_of(player).is_some_and(|c| c == "Player") {
            return Err("Missing joining player".into());
        }
        rustudio_core::load_trace::mark("session: join received");
        let mut started = std::mem::replace(&mut game.doc, place);
        if game.doc.path.is_none() {
            game.doc.path = started.path.take();
        }
        let groups = rustudio_core::collision_groups::shared_from_place(&game.doc);
        if let Some(s) = game.play.as_mut() {
            s.player = player;
            if let Some(w) = s.client.as_mut().and_then(|side| side.world.as_mut()) {
                w.groups = groups;
                w.untrusted_server = self.untrusted.is_some();
                w.avatar = avatar;
            }
        }
        game.with_side(Side::Client, |rt, place, map| {
            if let Some(place) = place {
                // (the wall time it waited is no time its timers have to make up)
                rt.reset_timer_walls();
                replicate::place_arrives(place, rt, map, &started, player);
            }
        });
        if let Some(host) = host {
            Self::load_editors_own(game, host);
        }
        rustudio_physics::physics::live::retire_document(started.id);
        if let Some(client) = game.play.as_mut().and_then(|s| s.other_doc.as_mut()) {
            client.title.clone_from(&game.doc.title);
            // (as in `join`: what the place's scripts write first is news)
            client.discard_marks_for(rustudio_core::doc::Reader::ClientPhysics);
        }
        game.sync_view_size();
        if early.is_core_done {
            self.core_start = None;
        }
        self.is_core_done = early.is_core_done;
        rustudio_core::load_trace::mark("session: place arrived");
        Ok(())
    }

    /// Ends what a client started early has, its place not in it.
    fn forget_early(&mut self, game: &mut Game) {
        self.early = None;
        let Some(session) = game.play.take() else { return };
        for doc in std::iter::once(&game.doc).chain(session.other_doc.as_ref()) {
            rustudio_physics::physics::live::retire_document(doc.id);
            rustudio_engine::gui::clear_styled_doc(doc.id);
            rustudio_engine::runtime::domains::world::misc::clear_wireframe_doc(doc.id);
        }
    }
}
