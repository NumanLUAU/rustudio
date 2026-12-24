//! Server Authority input for a network Play slot. Wire refs are IDs in
//! that slot's filtered replica. No user/player ID travels with the input.
use super::super::sa_physics::ClientPhysics;
use super::*;
use rustudio_engine::input_stream::{self, ActionValue, InputFrame};
use rustudio_engine::runtime::domains::world::controls::{self, Kind, Val};
use rustudio_engine::runtime::{BindKind, PlayPeer};

pub(super) type Schemas = Vec<(Ref, Vec<(String, Kind, Val)>)>;

fn map_instance(value: &mut Val, refs: &rustudio_core::RefMap) {
    if let Val::Inst(r) = value {
        *r = refs.get(r).copied().unwrap_or_else(Ref::none);
    }
}

fn owned(doc: &Document, cs: Ref, player: Ref) -> bool {
    player.is_some()
        && doc.class_of(cs).is_some_and(|c| c == "ControlState")
        && matches!(doc.prop(cs, "Owner"), Some(Variant::Ref(r)) if r == player)
}

/// ControlState fields live in the VM, outside normal DOM replication.
/// Schemas are append-only. Send the initial state and new declarations
/// once per visible instance, including after respawn and stream-in.
pub(super) fn schemas(game: &mut Game, sent: &mut HashMap<Ref, usize>) -> Schemas {
    let Some(s) = game
        .play
        .as_ref()
        .filter(|s| s.authority.server && s.join_pending.is_none())
    else {
        return Vec::new();
    };
    let player = s.player;
    game.with_side(Side::Server, |rt, _, map| {
        let mut schemas = controls::export_schemas(&rt.lua);
        let Some(w) = rt.world_mut() else { return Vec::new() };
        sent.retain(|r, _| map.c2s.get(r).is_some_and(|cs| owned(w.d(), *cs, player)));
        schemas.retain_mut(|(id, fields)| {
            if !owned(w.d(), *id, player) {
                return false;
            }
            let Some(&wire) = map.s2c.get(id) else { return false };
            if sent.insert(wire, fields.len()) == Some(fields.len()) {
                return false;
            }
            *id = wire;
            for (_, _, val) in fields {
                map_instance(val, &map.s2c);
            }
            true
        });
        schemas
    })
    .unwrap_or_default()
}

pub(super) fn import(rt: &Runtime, map: &RepMap, mut schemas: Schemas) {
    if schemas.is_empty() {
        return;
    }
    for (_, fields) in &mut schemas {
        for (_, _, val) in fields {
            map_instance(val, &map.s2c);
        }
    }
    controls::import_schemas(&rt.lua, &schemas, &map.s2c);
}

fn to_wire(input: &mut InputFrame, refs: &rustudio_core::RefMap) {
    input.actions.retain_mut(|(id, _)| {
        let Some(&wire) = refs.get(id) else { return false };
        *id = wire;
        true
    });
    input.control.retain_mut(|(id, fields)| {
        let Some(&wire) = refs.get(id) else { return false };
        *id = wire;
        for (_, val) in fields {
            map_instance(val, refs);
        }
        true
    });
}

/// The client has no server VM. Run the client half of fixed simulation
/// with the same display / fixed-step split and sampling order as local Play.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn step(
    game: &mut Game,
    dt: f32,
    send: impl FnMut(InputFrame) -> Result<(), String>,
) -> Result<Option<u32>, String> {
    step_synced(game, dt, 1.0, false, send)
}

/// Like `step`, scaling the fixed-simulation accumulator by `rate` for smooth
/// client–server clock convergence and stamping `intended_frame` once synced
/// to the host's simulation clock.
pub(super) fn step_synced(
    game: &mut Game,
    dt: f32,
    rate: f64,
    clock_synced: bool,
    mut send: impl FnMut(InputFrame) -> Result<(), String>,
) -> Result<Option<u32>, String> {
    let Some(s) = game.play.as_mut().filter(|s| s.authority.fixed_simulation) else {
        return Ok(None);
    };
    let server_authority = s.authority.server;
    let fixed = s.fixed.get_or_insert_with(Default::default);
    let first = fixed.frame();
    let count = fixed.advance_scaled(f64::from(dt), rate);
    if count == 0 {
        return Ok(Some(0));
    }
    let player = s.player;
    let mut sim = server_authority.then(|| s.sa_physics.take()).flatten();
    let mut history = if server_authority {
        std::mem::take(&mut s.sa_client_inputs)
    } else {
        Default::default()
    };
    let sim_dt = count as f32 / mech::SIM_HZ as f32;
    game.lua_pre_physics(RunMode::Play, sim_dt, 0);
    game.lua_pre_physics(RunMode::Play, sim_dt, 1);
    let result = game.with_side(Side::Client, |rt, _, map| {
        let rs = {
            let mut w = rt.world_mut().ok_or("missing Play client")?;
            if server_authority {
                let d = w.d();
                let hrp = map
                    .s2c
                    .get(&player)
                    .and_then(|local| d.prop(*local, "Character"))
                    .and_then(|r| match r {
                        Variant::Ref(c) => d.find_named(c, "HumanoidRootPart"),
                        _ => None,
                    });
                if w.predicted.character.map(|c| c.0) != hrp {
                    w.predicted.character = hrp.map(|root| (root, w.time));
                }
            }
            w.d().find_child(w.d().dom.root_ref(), "RunService")
        };
        for frame in first..first + u64::from(count) {
            let input = if server_authority {
                let mut inp = input_stream::collect_client(&rt.lua, frame)
                    .map_err(|e| rustudio_engine::runtime::describe_error(&e))?;
                if clock_synced {
                    inp.intended_frame = Some(frame);
                }
                // Keep the guest VM's refs for rollback. Only the packet names
                // the corresponding instances in the host's filtered replica.
                let mut wire = inp.clone();
                to_wire(&mut wire, &map.c2s);
                send(wire)?;
                Some(inp)
            } else {
                None
            };
            rt.sim_binds(BindKind::Animation, frame);
            if let Some(rs) = rs {
                rt.queue_frame_hook(rs, "PreAnimation", 1.0 / mech::SIM_HZ);
                rt.dispatch();
            }
            if let Some(inp) = input.as_ref() {
                if let Some(mut w) = rt.world_mut() {
                    ClientPhysics::begin(&mut sim, &mut w, Some(inp), None);
                }
            }
            rt.sim_binds(BindKind::Simulation, frame);
            if let Some(mut w) = rt.world_mut() {
                if server_authority {
                    ClientPhysics::finish(&mut sim, rt, &mut w, frame);
                }
                w.sim.frame = frame + 1;
            }
            if let Some(inp) = input {
                history.push_back((frame, inp));
                while history.len() > mech::SA_HISTORY_FRAMES {
                    history.pop_front();
                }
            }
        }
        Ok(Some(count))
    });
    if server_authority {
        let s = game.play.as_mut().ok_or("missing Play session")?;
        s.sa_client_inputs = history;
        s.sa_physics = sim;
        if let Some(&(frame, _)) = s.sa_client_inputs.back() {
            s.sa_client_frame = frame;
            s.sa_stepped = true;
        }
        game.gather_stitch_keys();
    }
    result.ok_or("missing Play client")?
}

/// Queue an incoming client input frame on the server:
/// 1. Reject stale inputs whose `intended_frame < server_frame` (too old).
/// 2. Reject out-of-order / duplicate `frame <= last_input`.
/// 3. Reject when buffer is at capacity (`SA_SERVER_INPUT_CAPACITY`), advancing
///    `last_input` only on insertion so rejected steps can still be admitted.
pub(super) fn queue(peer: &mut PlayPeer, input: InputFrame, server_frame: Option<u64>) {
    if let (Some(intended), Some(cur)) = (input.intended_frame, server_frame) {
        if intended < cur {
            return;
        }
    }
    if peer.last_input.is_some_and(|f| input.frame <= f)
        || peer.inputs.len() >= mech::SA_SERVER_INPUT_CAPACITY
    {
        return;
    }
    peer.last_input = Some(input.frame);
    peer.inputs.push_back(input);
}

fn valid_action(doc: &Document, r: Ref, value: &ActionValue, player: Ref) -> bool {
    if !doc.class_of(r).is_some_and(|c| c == "InputAction") || !doc.is_ancestor(player, r) {
        return false;
    }
    let kind = doc::enum_u32(doc.prop(r, "Type")).unwrap_or(0);
    match (doc::enum_item_name("InputActionType", kind).as_deref(), value) {
        (Some("Bool"), ActionValue::Bool(_)) => true,
        (Some("Direction1D"), ActionValue::Num(x)) => (*x as f32).is_finite(),
        (Some("Direction2D" | "ViewportPosition"), ActionValue::V2(v)) => v.is_finite(),
        (Some("Direction3D"), ActionValue::V3(v)) => v.is_finite(),
        _ => false,
    }
}

/// Check ownership against the real server document at consumption time.
/// An object may have changed owner or streamed out while in flight.
/// Clear stale inputs and pop when `intended_frame <= server_frame`, holding future inputs.
pub(in crate::play) fn consume(game: &mut Game, server_frame: u64) -> bool {
    let Some(s) = game.play.as_mut() else { return false };
    let Some(peer) = s
        .client
        .as_mut()
        .and_then(|c| c.world.as_mut())
        .and_then(|w| w.play_peer.as_mut())
    else {
        return false;
    };
    while peer
        .inputs
        .front()
        .and_then(|f| f.intended_frame)
        .is_some_and(|intended| intended < server_frame)
    {
        peer.inputs.pop_front();
    }
    if peer
        .inputs
        .front()
        .and_then(|f| f.intended_frame)
        .is_some_and(|intended| intended > server_frame)
    {
        return true;
    }
    let Some(mut input) = peer.inputs.pop_front() else {
        return true;
    };
    peer.consumed_input = Some(input.frame);
    let player = s.player;
    if player.is_none() {
        return true;
    }
    let refs = &s.map.c2s;
    let mut seen = HashSet::new();
    input
        .actions
        .retain(|(id, v)| seen.insert(*id) && refs.get(id).is_some_and(|r| valid_action(&game.doc, *r, v, player)));
    input.control.retain_mut(|(id, fields)| {
        let Some(&cs) = refs.get(id) else { return false };
        if !seen.insert(*id) || !owned(&game.doc, cs, player) {
            return false;
        }
        controls::filter_peer_fields(game.doc.id, cs, fields);
        for (_, val) in fields.iter_mut() {
            map_instance(val, refs);
        }
        !fields.is_empty()
    });
    input.camera = input.camera.filter(|cam| {
        let rot = cam.cframe.rot;
        cam.cframe.pos.is_finite()
            && rot.is_finite()
            && (rot.determinant() - 1.).abs() < 0.01
            && (rot.transpose() * rot).abs_diff_eq(Mat3::IDENTITY, 0.01)
            && (1.0..=120.0).contains(&cam.fov)
            && cam.viewport.is_finite()
            && cam.viewport.min_element() > 0.
    });
    game.with_side(Side::Server, |rt, _, map| {
        if let Err(e) = input_stream::apply_server(&rt.lua, &input, &map.c2s, player) {
            if let Some(mut w) = rt.world_mut() {
                w.output.push((
                    Level::Warn,
                    format!("Play input: {}", rustudio_engine::runtime::describe_error(&e)),
                ));
            }
        }
        rt.dispatch();
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustudio_engine::runtime::security::GAME;

    #[test]
    fn input_queue_keeps_accepted_edges_and_retries_rejected_steps() {
        let mut peer = PlayPeer::default();
        let action = Ref::new();
        let sample = |frame| InputFrame {
            frame,
            actions: vec![(action, ActionValue::Bool(frame == 0))],
            ..Default::default()
        };
        for frame in 0..12 {
            queue(&mut peer, sample(frame), None);
        }
        assert_eq!(peer.inputs.len(), 8);
        assert_eq!(peer.last_input, Some(7));
        assert_eq!(peer.inputs.pop_front().unwrap().actions, sample(0).actions);
        assert_eq!(peer.inputs.pop_front().unwrap().actions, sample(1).actions);
        // Ignore duplicates even after making room. A frame rejected for
        // lack of space was never accepted, so it can still be admitted.
        for frame in [7, 3, 8, 8, 9] {
            queue(&mut peer, sample(frame), None);
        }
        assert_eq!(
            peer.inputs.iter().map(|i| i.frame).collect::<Vec<_>>(),
            (2..10).collect::<Vec<_>>()
        );
    }

    #[test]
    fn guest_actions_controls_and_camera_reach_only_the_owning_player() {
        let mut host = Game::new(None);
        let dt = 1.0 / 60.;
        host.fixed_dt = Some(dt);
        rustudio_core::authority::set_server(&mut host.doc);
        host.start_play_multi(0, &mut (), false, None);
        for i in 0..2 {
            assert_eq!(host.add_play_slot(&mut (), true), Some(i));
        }
        let ctx = egui::Context::default();
        let tick = |host: &mut Game| {
            host.play_tick(&ctx, dt, &mut (), true, false);
        };
        for _ in 0..45 {
            tick(&mut host);
        }
        let server =
            |host: &mut Game, code: &str| assert_eq!(host.run_luau_as(Side::Server, code, GAME), None, "{code}");
        server(
            &mut host,
            r#"
            _G.presses = 0
            local score = Instance.new("NumberValue")
            score.Name = "PredictedScore"
            score.Value = 10
            score.Parent = workspace
            for _, p in game.Players:GetPlayers() do
                local ctx = Instance.new("InputContext")
                ctx.Name = "Test"
                local a = Instance.new("InputAction")
                a.Name = "Use"
                a.Type = Enum.InputActionType.Bool
                a.Parent = ctx
                ctx.Parent = p
                a.Pressed:Connect(function() _G.presses += 1 end)
                local c = Instance.new("ControlState")
                c.Name = "Probe" .. p.Name
                c.Owner = p
                c:AddIntField("Count", 0, 0, 9)
                c:AddInstanceField("Target")
                c.Parent = workspace
            end
            game:GetService("RunService"):BindToAnimation(function()
                _G.observed = workspace.ProbePlayer1:GetState().Count
            end, Enum.StepFrequency.Hz60)
        "#,
        );
        for _ in 0..3 {
            tick(&mut host);
        }
        host.server_front();
        host.swap_client(0);
        let mut sent = HashMap::new();
        let initial = schemas(&mut host, &mut sent);
        assert!(schemas(&mut host, &mut sent).is_empty());
        let s = host.play.as_mut().unwrap();
        let player = s.map.s2c[&s.player];
        let doc = s.other_doc.as_mut().unwrap();
        let other_cs = doc.find_named(doc.workspace().unwrap(), "ProbePlayer2").unwrap();
        assert!(!sent.contains_key(&other_cs));
        let other = doc
            .find_named(doc.find_child(doc.dom.root_ref(), "Players").unwrap(), "Player2")
            .unwrap();
        let other_action = doc.find_named(other, "Use").unwrap();
        let mut publisher = wire::Publisher::default();
        let snapshot = Update {
            simulation: None,
            lifecycle: vec![],
            ack: None,
            bodies: vec![],
            char_grant: None,
            char_impulses: Vec::new(),
            kicked: None,
            welcome: Some(("test".into(), player)),
            rtt: None,
            persistent_loaded: false,
            schemas: initial,
            changes: publisher.changes(doc),
            calls: Vec::new(),
            scripts: Vec::new(),
            streamed: Vec::new(),
            welcome_more: false,
            server_frame: None,
            server_input_depth: None,
            host_time: 0.0,
            host_step: 0.0,
        };
        host.shown_front();
        let mut guest = Game::new(None);
        let packet: Update = decode(&encode(&snapshot).unwrap()).unwrap();
        let (title, player) = packet.welcome.unwrap();
        Guest::join(&mut guest, wire::bootstrap(title, packet.changes).unwrap(), player, None, None, false).unwrap();
        guest
            .with_side(Side::Client, |rt, _, map| import(rt, map, packet.schemas))
            .unwrap();
        let run =
            |guest: &mut Game, code: &str| assert_eq!(guest.run_luau_as_active_client(code, GAME), None, "{code}");
        run(
            &mut guest,
            r#"
            local p = game.Players.LocalPlayer
            p.Test.Use:Fire(true)
            workspace.ProbePlayer1:UpdateFields({Count = 6, Target = p})
            workspace.CurrentCamera.CFrame = CFrame.new(10, 20, 30)
            local rs, score = game:GetService("RunService"), workspace.PredictedScore
            rs:SetPredictionMode(score, Enum.PredictionMode.On)
            _G.n, _G.replay, _G.rollbacks = 0, 0, 0
            rs.Rollback:Connect(function() _G.rollbacks += 1 end)
            rs:BindToSimulation(function()
                _G.n += 1
                if _G.n == 1 then score.Value = 99 end
                if rs:IsResimulating() then
                    _G.replay = score.Value
                    _G.input = workspace.ProbePlayer1:GetState().Count
                end
            end, Enum.StepFrequency.Hz60)
        "#,
        );
        let mut batch = Vec::new();
        assert_eq!(step(&mut guest, 0., |_| panic!()).unwrap(), Some(0));
        assert_eq!(
            step(&mut guest, 2. * dt, |frame| {
                batch.push(frame);
                Ok(())
            })
            .unwrap(),
            Some(2)
        );
        run(&mut guest, "assert(_G.n == 2)");
        let s = guest.play.as_ref().unwrap();
        assert_eq!(s.sa_client_frame, 1);
        let world = s.client.as_ref().unwrap().world.as_ref().unwrap();
        let root = world.predicted.character.unwrap().0;
        let local = s.map.s2c[&player];
        for (frame, stored) in &s.sa_client_inputs {
            assert!(stored
                .control
                .iter()
                .any(|(_, fields)| fields.contains(&("Target".into(), Val::Inst(local)))));
            let snap = world.predicted.snapshot_at(*frame).unwrap();
            assert!(snap.instances[&root].physics.is_some());
        }
        assert_eq!(s.sa_client_inputs.len(), 2);
        let wire_root = s.map.c2s[&root];
        batch[0].actions.push((other_action, ActionValue::Bool(true)));
        batch[0].control.push((other_cs, vec![("Count".into(), Val::Num(5.))]));
        let (_, fields) = batch[1]
            .control
            .iter_mut()
            .find(|(_, fs)| fs.iter().any(|(k, _)| k == "Count"))
            .unwrap();
        fields.push(("Count".into(), Val::Num(500.)));
        fields.push(("Target".into(), Val::Bool(false)));
        batch[1].camera.as_mut().unwrap().fov = f32::NAN;
        host.server_front();
        host.swap_client(0);
        let peer = host.client_world().unwrap().play_peer.as_mut().unwrap();
        for frame in batch {
            let packet = encode(&ToHost::Input(frame)).unwrap();
            let ToHost::Input(input) = decode(&packet).unwrap() else {
                panic!()
            };
            queue(peer, input, None);
        }
        host.shown_front();
        tick(&mut host);
        server(
            &mut host,
            r#"
            assert(_G.observed == 6, tostring(_G.observed))
            assert(game.Players.Player1.Test.Use:GetState())
            assert(not game.Players.Player2.Test.Use:GetState())
            assert(workspace.ProbePlayer2:GetState().Count == 0)
        "#,
        );
        // The guest ran frames 0 and 1. The host only consumed frame 0.
        // Its acknowledgement must rewind frame 0, then replay frame 1.
        host.server_front();
        host.swap_client(0);
        let mut targets = sync::Targets::default();
        targets.subscribe(vec![wire_root], host.play.as_ref().unwrap()).unwrap();
        let ack = targets.capture(&mut host).unwrap();
        host.shown_front();
        let packet: sync::Ack = decode(&encode(&ack).unwrap()).unwrap();
        packet.reconcile(&mut guest);
        run(
            &mut guest,
            r#"
            assert(_G.n == 3 and _G.rollbacks == 1)
            assert(_G.replay == 10 and _G.input == 6)
            assert(workspace.PredictedScore.Value == 10)
        "#,
        );
        tick(&mut host);
        tick(&mut host);
        // GetState omits Instance fields in Studio. Inspect the receiving
        // VM's state directly to check the second reference remap.
        host.server_front();
        host.swap_client(0);
        assert_eq!(
            host.client_world().unwrap().play_peer.as_ref().unwrap().consumed_input,
            Some(1)
        );
        let owner = host.play.as_ref().unwrap().player;
        let controls = host
            .with_side(Side::Server, |rt, _, _| controls::owned_fields(&rt.lua, owner))
            .unwrap();
        assert!(controls
            .iter()
            .any(|(_, fields)| fields.contains(&("Target".into(), Val::Inst(owner)))));
        host.shown_front();
        server(
            &mut host,
            r#"
            assert(_G.presses == 1, tostring(_G.presses))
            assert(_G.observed == 9, tostring(_G.observed))
            assert(workspace.ProbePlayer1:GetState().Target == nil)
            local cam = game.Players.Player1:GetCameraState()
            assert(cam.CFrame.Position == Vector3.new(10,20,30), tostring(cam.CFrame.Position))
        "#,
        );
    }

    #[test]
    fn server_input_queue_and_consume_match_studio_step_alignment() {
        let mut peer = PlayPeer::default();
        let sample = |frame, intended| InputFrame {
            frame,
            intended_frame: Some(intended),
            ..Default::default()
        };
        // Drop inputs whose intended_frame < current server step.
        queue(&mut peer, sample(10, 9), Some(10));
        assert!(peer.inputs.is_empty());
        assert_eq!(peer.last_input, None);

        // Accept current and future intended frames in order.
        queue(&mut peer, sample(10, 10), Some(10));
        queue(&mut peer, sample(11, 12), Some(10));
        assert_eq!(peer.inputs.len(), 2);
        assert_eq!(peer.last_input, Some(11));

        // Verify consume holds future frame (intended=12) on server_frame=11 and pops on 12.
        let mut host = Game::new(None);
        let dt = 1.0 / 60.0;
        host.fixed_dt = Some(dt);
        rustudio_core::authority::set_server(&mut host.doc);
        host.start_play_multi(0, &mut (), false, None);
        assert_eq!(host.add_play_slot(&mut (), true), Some(0));
        host.server_front();
        host.swap_client(0);
        {
            let p = host.client_world().unwrap().play_peer.as_mut().unwrap();
            queue(p, sample(10, 10), Some(10));
            queue(p, sample(11, 12), Some(10));
        }
        assert!(consume(&mut host, 10));
        assert_eq!(host.client_world().unwrap().play_peer.as_ref().unwrap().consumed_input, Some(10));
        host.client_world().unwrap().play_peer.as_mut().unwrap().consumed_input = None;
        // At server_frame=11, front has intended_frame=12 (> 11): must stay queued!
        assert!(consume(&mut host, 11));
        assert_eq!(host.client_world().unwrap().play_peer.as_ref().unwrap().consumed_input, None);
        assert_eq!(host.client_world().unwrap().play_peer.as_ref().unwrap().inputs.len(), 1);
        // At server_frame=12, front matches and is consumed!
        assert!(consume(&mut host, 12));
        assert_eq!(host.client_world().unwrap().play_peer.as_ref().unwrap().consumed_input, Some(11));
        assert!(host.client_world().unwrap().play_peer.as_ref().unwrap().inputs.is_empty());
        // Stale front entry (intended=13) is discarded when server jumps to 15.
        {
            let p = host.client_world().unwrap().play_peer.as_mut().unwrap();
            queue(p, sample(12, 13), Some(13));
            queue(p, sample(13, 15), Some(13));
        }
        assert!(consume(&mut host, 15));
        assert_eq!(host.client_world().unwrap().play_peer.as_ref().unwrap().consumed_input, Some(13));
        assert!(host.client_world().unwrap().play_peer.as_ref().unwrap().inputs.is_empty());
        host.shown_front();
    }

    #[test]
    fn server_authority_guest_syncs_fixed_clock_on_late_join_and_stall() {
        let mut host = Game::new(None);
        let dt = 1.0 / 60.0;
        host.fixed_dt = Some(dt);
        rustudio_core::authority::set_server(&mut host.doc);
        host.start_play_multi(0, &mut (), false, None);
        let ctx = egui::Context::default();
        // Host runs 200 ticks BEFORE the guest joins (simulating CoreScripts init delay).
        for _ in 0..200 {
            host.play_tick(&ctx, dt, &mut (), true, false);
        }
        let slot = host.add_play_slot(&mut (), true).unwrap();
        let id = host.play.as_ref().unwrap().client_ids[slot];
        let (peer_link, guest_link) = local_pair();
        let mut peers = vec![Peer::new_local(id, peer_link)];
        let mut guest = Guest::new_local(guest_link, "Player1".into(), None);
        let mut guest_game = Game::new(None);
        guest_game.fixed_dt = Some(dt);

        // Pump host until join_pending completes and WelcomeDoc is published.
        let kb = PlayKeyboard::unfocused();
        for _ in 0..10 {
            receive_local_peers(&mut host, &mut peers, &mut ());
            host.play_tick(&ctx, dt, &mut (), true, false);
            publish_local_peers(&mut host, &mut peers, &mut ());
            if guest.tick_with_keyboard(&mut guest_game, &mut (), &kb, dt, true).unwrap() {
                break;
            }
        }
        let host_frame = host.play.as_ref().unwrap().fixed.as_ref().unwrap().frame();
        let guest_frame = guest_game.play.as_ref().unwrap().fixed.as_ref().unwrap().frame();
        assert!(host_frame >= 200, "host_frame={host_frame}");
        assert!(
            guest_frame >= host_frame && guest_frame <= host_frame + 6,
            "late-joining guest must sync near host_frame={host_frame}, got guest_frame={guest_frame}"
        );
        // Guest `time()` matches FixedSim timeline (not 0.0!).
        let guest_time = guest_game
            .with_side(Side::Client, |rt, _, _| rt.world_mut().map(|w| w.sim.frame))
            .flatten()
            .unwrap();
        assert_eq!(guest_time, guest_frame);

        // Steady-state ticks: guest stays slightly ahead of host and host consumes
        // guest inputs cleanly without falling behind or overflowing.
        for _ in 0..20 {
            receive_local_peers(&mut host, &mut peers, &mut ());
            host.play_tick(&ctx, dt, &mut (), true, false);
            publish_local_peers(&mut host, &mut peers, &mut ());
            guest.tick_with_keyboard(&mut guest_game, &mut (), &kb, dt, true).unwrap();
        }
        let host_frame2 = host.play.as_ref().unwrap().fixed.as_ref().unwrap().frame();
        let guest_frame2 = guest_game.play.as_ref().unwrap().fixed.as_ref().unwrap().frame();
        assert!(
            guest_frame2 >= host_frame2 && guest_frame2 <= host_frame2 + 6,
            "steady-state drift: host={host_frame2}, guest={guest_frame2}"
        );

        // Simulate a 50-frame guest stall while host keeps ticking.
        for _ in 0..50 {
            receive_local_peers(&mut host, &mut peers, &mut ());
            host.play_tick(&ctx, dt, &mut (), true, false);
            publish_local_peers(&mut host, &mut peers, &mut ());
        }
        // On the next guest tick, guest drains updates and snaps back onto host timeline.
        guest.tick_with_keyboard(&mut guest_game, &mut (), &kb, dt, true).unwrap();
        let host_frame3 = host.play.as_ref().unwrap().fixed.as_ref().unwrap().frame();
        let guest_frame3 = guest_game.play.as_ref().unwrap().fixed.as_ref().unwrap().frame();
        assert!(
            guest_frame3 >= host_frame3 && guest_frame3 <= host_frame3 + 6,
            "post-stall recovery: host={host_frame3}, guest={guest_frame3}"
        );
    }
}
