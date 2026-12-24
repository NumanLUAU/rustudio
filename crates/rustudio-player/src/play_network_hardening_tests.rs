//! Dedicated server joins, what it refuses from a client, and what a guest
//! refuses from an unknown server.
use super::*;
use rbx_dom_weak::types::{CFrame, Vector3};
use rbx_dom_weak::WeakDom;
use rustudio_engine::runtime::Xfer;

const DT: f32 = 1.0 / 60.0;

fn part(game: &mut Game, name: &str, pos: Vector3, size: Vector3) -> Ref {
    let ws = game.doc.workspace().unwrap();
    game.doc.dom.insert(
        ws,
        InstanceBuilder::new("Part")
            .with_name(name)
            .with_property("Anchored", true)
            .with_property("Size", size)
            .with_property("CFrame", CFrame::new(pos, CFrame::identity().orientation)),
    )
}

const SERVER_SCRIPT: &str = r#"
local Players = game:GetService("Players")
local log = Instance.new("Folder")
log.Name = "Log"
log.Parent = workspace
log:SetAttribute("Started", true)
log:SetAttribute("Max", Players.MaxPlayers)
log:SetAttribute("Joined", 0)
log:SetAttribute("Left", 0)
log:SetAttribute("Fired", 0)
log:SetAttribute("Chats", 0)
log:SetAttribute("Clicks", 0)
local remote = Instance.new("RemoteEvent")
remote.Name = "Ping"
remote.Parent = game:GetService("ReplicatedStorage")
remote.OnServerEvent:Connect(function() log:SetAttribute("Fired", log:GetAttribute("Fired") + 1) end)
for _, name in {"Near", "Far"} do
    local d = Instance.new("ClickDetector")
    d.MouseClick:Connect(function() log:SetAttribute("Clicks", log:GetAttribute("Clicks") + 1) end)
    d.Parent = workspace:WaitForChild(name)
end
Players.PlayerAdded:Connect(function(p)
    log:SetAttribute("Joined", log:GetAttribute("Joined") + 1)
    log:SetAttribute("User_" .. p.UserId, p.Name .. "/" .. p.DisplayName)
    p.Chatted:Connect(function() log:SetAttribute("Chats", log:GetAttribute("Chats") + 1) end)
end)
Players.PlayerRemoving:Connect(function() log:SetAttribute("Left", log:GetAttribute("Left") + 1) end)
game:BindToClose(function() log:SetAttribute("Closed", true) end)
"#;

/// Reads what the server sent, as a client would.
fn drain(link: &Link) {
    while let Ok(Some(_)) = link.recv() {}
}

fn place() -> Game {
    let mut game = Game::new(None);
    game.keep_game_settings = false;
    part(&mut game, "Baseplate", Vector3::new(0.0, -1.0, 0.0), Vector3::new(512.0, 2.0, 512.0));
    part(&mut game, "Near", Vector3::new(6.0, 1.0, 0.0), Vector3::new(2.0, 2.0, 2.0));
    part(&mut game, "Far", Vector3::new(200.0, 1.0, 0.0), Vector3::new(2.0, 2.0, 2.0));
    game.doc.ensure_services();
    let sss = game.doc.find_child(game.doc.dom.root_ref(), "ServerScriptService").unwrap();
    game.doc.dom.insert(sss, InstanceBuilder::new("Script").with_property("Source", SERVER_SCRIPT));
    game
}

struct Server {
    game: Game,
    net: Network,
    listener: Listener,
    ctx: egui::Context,
}

impl Server {
    fn new(max_players: usize) -> Self {
        Self {
            game: place(),
            net: Network::host_dedicated(ServerPolicy { max_players }),
            listener: Listener::bind("127.0.0.1:0".parse().unwrap()).unwrap(),
            ctx: egui::Context::default(),
        }
    }

    fn tick(&mut self) {
        self.net.tick(&mut self.game, &mut (), &self.ctx, DT, false).unwrap();
    }

    fn link_pair(&self) -> (Link, Link) {
        let client = Link::connect(self.listener.addr(), &self.listener.invite()).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(server) = self.listener.accept() {
                return (server, client);
            }
            assert!(std::time::Instant::now() < until, "no link");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn admit(&mut self, user_id: i64) -> (Result<u64, String>, Link) {
        let (server, client) = self.link_pair();
        let identity =
            PlayerIdentity { user_id, name: format!("user{user_id}"), display_name: format!("User {user_id}") };
        (self.net.admit(&mut self.game, &mut (), server, identity), client)
    }

    fn eval(&mut self, code: &str) {
        assert_eq!(self.game.run_luau(Side::Server, code), None, "{code}");
    }
}

#[test]
fn dedicated_server_runs_empty_admits_many_and_closes_cleanly() {
    let mut server = Server::new(10);
    for _ in 0..30 {
        server.tick();
    }
    server.eval("assert(workspace.Log:GetAttribute('Started') and workspace.Log:GetAttribute('Max') == 10)");
    assert!(server.net.peer_ids().is_empty());

    let mut links = Vec::new();
    for user in 1..=10i64 {
        let (id, link) = server.admit(1000 + user);
        id.unwrap();
        links.push(link);
        server.tick();
    }
    for _ in 0..30 {
        server.tick();
        links.iter().for_each(drain);
    }
    assert_eq!(server.net.peer_ids().len(), 10);
    server.eval(
        "local log = workspace.Log
         assert(log:GetAttribute('Joined') == 10, log:GetAttribute('Joined'))
         assert(log:GetAttribute('User_1001') == 'user1001/User 1001', log:GetAttribute('User_1001'))
         local p = game.Players:GetPlayerByUserId(1010)
         assert(p and p.CharacterAppearanceId == 1010)",
    );
    assert!(server.admit(2000).0.unwrap_err().contains("full"));

    links.clear();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !server.net.peer_ids().is_empty() {
        assert!(std::time::Instant::now() < until, "peers did not leave");
        server.tick();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(server.game.play.is_some(), "the last leave ended Play");
    server.eval("assert(workspace.Log:GetAttribute('Left') == 10, workspace.Log:GetAttribute('Left'))");

    let (id, _link) = server.admit(1001);
    id.unwrap();
    assert!(server.admit(1001).0.is_err(), "the same user twice");
    server.game.request_stop(&mut ());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while server.game.play.is_some() && !server.game.close_finished() {
        assert!(std::time::Instant::now() < until);
        server.tick();
    }
    server.eval("assert(workspace.Log:GetAttribute('Closed') == true)");
}

#[test]
fn kicked_player_is_disconnected_once() {
    let mut server = Server::new(4);
    let (id, _link) = server.admit(7);
    id.unwrap();
    for _ in 0..30 {
        server.tick();
    }
    server.eval("game.Players.user7:Kick('bye')");
    for _ in 0..30 {
        server.tick();
    }
    assert!(server.net.peer_ids().is_empty());
    server.eval("assert(#game.Players:GetPlayers() == 0 and workspace.Log:GetAttribute('Left') == 1)");
}

/// A server with one admitted player, its character standing.
fn joined() -> (Server, Link) {
    let mut server = Server::new(4);
    let (id, link) = server.admit(42);
    id.unwrap();
    for _ in 0..240 {
        server.tick();
        drain(&link);
        std::thread::sleep(std::time::Duration::from_millis(2));
        if server.game.play.as_ref().is_some_and(|s| s.character.is_some()) {
            break;
        }
    }
    for _ in 0..30 {
        server.tick();
    }
    assert!(server.game.play.as_ref().unwrap().character.is_some(), "no character");
    (server, link)
}

impl Server {
    /// Sends one message as the client would and lets the server act on it.
    fn send(&mut self, link: &Link, msg: ToHost) {
        link.send(encode(&msg).unwrap(), false).unwrap();
        for _ in 0..8 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            self.tick();
            drain(link);
        }
    }

    fn wire(&self, server: Ref) -> Ref {
        self.game.play.as_ref().unwrap().map.s2c[&server]
    }

    fn find(&mut self, path: &[&str]) -> Ref {
        let mut at = self.game.doc.dom.root_ref();
        for name in path {
            at = self
                .game
                .doc
                .dom
                .get_by_ref(at)
                .and_then(|i| i.children().iter().copied().find(|c| {
                    self.game.doc.dom.get_by_ref(*c).is_some_and(|c| c.name == *name)
                }))
                .unwrap_or_else(|| panic!("missing {name}"));
        }
        at
    }

    fn peer(&mut self) -> &mut rustudio_engine::runtime::PlayPeer {
        let s = self.game.play.as_mut().unwrap();
        s.client.as_mut().unwrap().world.as_mut().unwrap().play_peer.as_deref_mut().unwrap()
    }

    fn refused(&self) -> u64 {
        let Network::Dedicated(d) = &self.net else { unreachable!() };
        d.peers[0].strict.as_ref().unwrap().refused
    }

    fn root_pos(&self) -> Vec3 {
        let c = self.game.play.as_ref().unwrap().character.as_ref().unwrap();
        rustudio_render::scene::xform_of(&self.game.doc, c.rig.root).unwrap().pos
    }
}

#[test]
fn dedicated_server_refuses_spoofed_character_values_and_teleports() {
    let (mut server, link) = joined();
    let character = {
        let model = server.game.play.as_ref().unwrap().character.as_ref().unwrap().model;
        server.wire(model)
    };
    let state = wire::CharacterState {
        character: Some(character),
        workspace_gravity: Some(1.0),
        gameplay_paused: false,
        camera_yaw: None,
        humanoid: Some(wire::HumanoidState {
            walk_speed: Some(500.0),
            jump_power: Some(900.0),
            jump_height: Some(900.0),
            use_jump_power: Some(true),
            hip_height: Some(40.0),
            max_slope_angle: Some(90.0),
            auto_rotate: true,
            platform_stand: false,
            sit: false,
            evaluate_state_machine: true,
            health: Some(1.0e9),
            move_direction: [0.0, 0.0, 0.0],
            states_off: Vec::new(),
        }),
        root_anchored: Some(true),
        in_workspace: false,
        collision_group: Some("Ghost".into()),
        movers: Vec::new(),
        vehicle_input: None,
    };
    let impulse = wire::CharacterImpulse {
        root_pose: Some(Xform { pos: Vec3::new(0.0, 500.0, 0.0), rot: glam::Mat3::IDENTITY }),
        linear_velocity: Some([0.0, 500.0, 0.0]),
        ..Default::default()
    };
    server.send(&link, ToHost::CharacterControl(Box::new(wire::CharacterControl { state, impulse })));
    let peer = server.peer();
    let h = peer.humanoid.clone().expect("control arrived");
    assert_eq!(h.walk_speed, Some(16.0));
    assert!(h.jump_height.unwrap() <= 7.3 && h.hip_height.is_none() && h.health.is_none());
    assert!(h.use_jump_power.is_none());
    assert!(peer.workspace_gravity.is_none() && peer.root_anchored.is_none() && peer.collision_group.is_none());
    assert!(peer.in_workspace && peer.root_pose.is_none() && peer.linear_velocity_writes.is_empty());

    let before = server.root_pos();
    let epoch = server.peer().char_owner.epoch;
    let pose = |to: Vec3, epoch: u64| wire::CharacterPose {
        character,
        epoch,
        root_pose: Xform { pos: to, rot: glam::Mat3::IDENTITY },
        linear_velocity: [0.0; 3],
        angular_velocity: [0.0; 3],
        state: State::Running,
        state_changes: Vec::new(),
        running_speed: None,
        move_event: None,
        limb_poses: Vec::new(),
        died: false,
        sub_positions: Vec::new(),
    };
    server.send(&link, ToHost::CharacterPose(Box::new(pose(before + Vec3::X * 2.0, epoch))));
    assert!((server.root_pos().x - before.x - 2.0).abs() < 0.5, "a step is taken");
    server.send(&link, ToHost::CharacterPose(Box::new(pose(before + Vec3::X * 300.0, epoch))));
    assert!((server.root_pos().x - before.x).abs() < 10.0, "a teleport is not");
    assert!(server.peer().char_owner.epoch > epoch, "the client is corrected");

    // The server's own teleport needs no allowance from the client's budget.
    server.eval("game.Players.user42.Character:PivotTo(CFrame.new(100, 5, 100))");
    for _ in 0..4 {
        server.tick();
    }
    let epoch = server.peer().char_owner.epoch;
    let there = server.root_pos();
    server.send(&link, ToHost::CharacterPose(Box::new(pose(there + Vec3::Z, epoch))));
    assert!((server.root_pos() - there).length() < 4.0 && server.peer().char_owner.epoch == epoch);
}

#[test]
fn dedicated_server_kills_a_character_whose_client_claims_the_dead_state() {
    let (mut server, link) = joined();
    let character = server.peer().char_owner.character.expect("character");
    let character = server.wire(character);
    let pose = wire::CharacterPose {
        character,
        epoch: server.peer().char_owner.epoch,
        root_pose: Xform { pos: server.root_pos(), rot: glam::Mat3::IDENTITY },
        linear_velocity: [0.0; 3],
        angular_velocity: [0.0; 3],
        state: State::Dead,
        state_changes: Vec::new(),
        running_speed: None,
        move_event: None,
        limb_poses: Vec::new(),
        died: false,
        sub_positions: Vec::new(),
    };
    server.send(&link, ToHost::CharacterPose(Box::new(pose)));
    for _ in 0..4 {
        server.tick();
    }
    server.eval("assert(game.Players.user42.Character.Humanoid.Health == 0, 'still alive')");
}

#[test]
fn dedicated_server_refuses_far_and_foreign_actions_and_floods() {
    let (mut server, link) = joined();
    let click = |server: &mut Server, name: &str| {
        let det = server.find(&["Workspace", name, "ClickDetector"]);
        let det = server.wire(det);
        ToHost::Action(vec![wire::GuestAction::ClickDetector { det, event: "MouseClick".into() }])
    };
    let far = click(&mut server, "Far");
    server.send(&link, far);
    server.eval("assert(workspace.Log:GetAttribute('Clicks') == 0, 'far click')");
    let near = click(&mut server, "Near");
    server.send(&link, near);
    server.eval("assert(workspace.Log:GetAttribute('Clicks') == 1, 'near click')");

    server.eval(
        "local t = Instance.new('Tool') t.Name = 'Loose' t.RequiresHandle = false t.Parent = workspace
         local mine = Instance.new('Tool') mine.Name = 'Mine' mine.RequiresHandle = false
         mine.Parent = game.Players.user42.Backpack",
    );
    for _ in 0..4 {
        server.tick();
    }
    let loose = server.find(&["Workspace", "Loose"]);
    let loose = server.wire(loose);
    let refused = server.refused();
    server.send(
        &link,
        ToHost::Action(vec![wire::GuestAction::EquipTool { tool: Some(loose), by_parent: false }]),
    );
    assert_eq!(server.refused(), refused + 1);
    server.eval("assert(workspace:FindFirstChild('Loose'), 'equipped a tool it does not have')");

    let ping = server.find(&["ReplicatedStorage", "Ping"]);
    let ping = server.wire(ping);
    let calls = (0..5000).map(|_| Call { inst: ping, kind: CallKind::Event, args: vec![Xfer::Num(1.0)] }).collect();
    server.send(&link, ToHost::Calls(calls));
    server.eval(
        "local n = workspace.Log:GetAttribute('Fired')
         assert(n > 0 and n <= 1500, n)",
    );

    let chat = (0..40).map(|i| wire::GuestAction::Chat(format!("m{i}"))).collect();
    server.send(&link, ToHost::Action(chat));
    server.send(&link, ToHost::Action(vec![wire::GuestAction::Chat("x".repeat(5000))]));
    server.eval(
        "local n = workspace.Log:GetAttribute('Chats')
         assert(n > 0 and n <= 9, n)",
    );

    server.send(&link, ToHost::ClientLinkSync(Box::default()));
    assert!(server.peer().client_link.is_none());
}

#[test]
fn unknown_server_changes_lose_bytecode_and_client_only_containers() {
    let dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let (root, core, module, script, inner) = (dom.root_ref(), Ref::new(), Ref::new(), Ref::new(), Ref::new());
    let create = |id, parent, class: &str, source: &str| wire::Change::Create {
        id,
        parent,
        class: class.into(),
        name: class.into(),
        props: vec![("Source".into(), Variant::String(source.into()))],
    };
    let mut screen = wire::Untrusted::default();
    let mut changes = vec![
        create(core, root, "CorePackages", ""),
        create(module, core, "ModuleScript", "return 1"),
        create(inner, module, "ModuleScript", "return 1"),
        create(script, root, "LocalScript", "\u{6}\u{3}bytecode"),
    ];
    screen.screen(&mut changes);
    assert_eq!(changes.len(), 2);
    let wire::Change::Create { props, .. } = &changes[1] else { unreachable!() };
    assert_eq!(props[0].1, Variant::String(String::new()));
    let mut later = vec![
        wire::Change::Set(script, "Source".into(), Some(Variant::String("\u{3}x".into()))),
        wire::Change::Set(module, "Source".into(), Some(Variant::String("return 2".into()))),
        wire::Change::Parent(script, core),
        wire::Change::Set(script, "Source".into(), Some(Variant::String("\nprint(1)".into()))),
    ];
    screen.screen(&mut later);
    let sources: Vec<_> = later
        .iter()
        .map(|c| match c {
            wire::Change::Set(_, _, Some(Variant::String(s))) => s.as_str(),
            _ => panic!("kept a refused change"),
        })
        .collect();
    assert_eq!(sources, ["", "\nprint(1)"]);
}

#[test]
fn deeply_nested_remote_tables_cross_the_wire() {
    let nested = |depth: usize| {
        (0..depth).fold(Xfer::Num(1.0), |v, _| {
            Xfer::Dict(vec![(Box::from(&b"k"[..]), v)].into_boxed_slice())
        })
    };
    // Built and dropped on a roomy thread: the value itself is recursive.
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(move || {
            let frame = |depth| {
                let call = Call { inst: Ref::new(), kind: CallKind::Event, args: vec![nested(depth)] };
                encode(&ToHost::Calls(vec![call])).unwrap()
            };
            assert!(decode::<ToHost>(&frame(150)).is_ok(), "FireServer's deepest dictionary");
            assert!(decode::<ToHost>(&frame(299)).is_ok());
            assert!(decode::<ToHost>(&frame(400)).is_err());
        })
        .unwrap()
        .join()
        .unwrap();
}
