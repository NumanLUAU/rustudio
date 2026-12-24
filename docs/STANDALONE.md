# Standalone games

A place can be exported to run outside the editor, in two shapes:

- **Hub games.** One hub server holds any number of games (`.rsgame` files).
  Players use one player client for every hub.
- **Single-player.** One executable with the game inside. It works offline and
  keeps its saved data on the machine.

## Build the templates

The export copies these executables, which must sit beside `rustudio` (or in
the folder `RUSTUDIO_TEMPLATE_DIR` names). `cargo build --release` alone does
not build them:

```sh
cargo build --release
cargo build --release -p rustudio-player \
    --bin rustudio-game-server --bin rustudio-game-client --bin rustudio-game-solo
```

On Linux `./install.sh` builds and installs them too.

## Export

In the editor: File > Export Standalone Game. On the command line:

```sh
rustudio --export-game my_place.rbxl out --build game,solo,hub,client \
    --name "My Game" --place-id 123 --universe-id 456 --assets embedded \
    --game-icon icon.png
```

| `--build` | Output |
| --- | --- |
| `game` | `My Game.rsgame`, for a hub (the default) |
| `solo` | the single-player executable (`--solo-name`, `--solo-icon`) |
| `hub` | a copy of the hub server (`--hub-name`, `--hub-icon`) |
| `client` | the player client with Studio content inside (`--client-name`, `--client-icon`) |

Other options: `--max-players`, `--max-servers`, `--creator-id`,
`--creator-type User|Group`.

PlaceId and UniverseId are filled in from a published place and can be changed.
They also name the game's saved data, so keep them the same between exports.
Without either, the data is named after the game.

`--assets fetch` leaves public assets out of the `.rsgame`; players download
them from Roblox. `--assets embedded` packs everything the exporter finds. A
single-player export always packs everything. Private assets need the exporting
machine to be signed in to Roblox. The export lists what it could not download.
Asset ids that a script only builds at run time cannot be found.

The export downloads 16 assets at once and starts what an asset refers to as
soon as it arrives. When Roblox rate limits one download, all of them wait.

## Single-player

On first start it asks for a player name (3 to 20 letters, digits or `_`) and
remembers it. The player's UserId is always 1. There is no Roblox sign-in and
nothing is fetched from the network.

DataStores are in `rustudio-games/<game id>/saves.db` under the user's local
data folder. Closing the window runs `game:BindToClose` first; closing it a
second time quits without waiting.

`--data DIR` keeps the data elsewhere. `--smoke SECONDS` plays without a
window, prints Output and exits through BindToClose.

## Hub

```sh
rustudio-game-server                      # window
rustudio-game-server --setup              # the same setup in a terminal, then serve
rustudio-game-server --headless           # serve with the saved settings
```

Other flags: `--data DIR` (default `hub-data` beside the executable),
`--games DIR`, `--port N`, `--name`, `--public-host`. Flags win over
`hub.json` in the data folder.

### Setup

The first launch of the window shows six steps, and `--setup` asks the same
questions on a machine without a display:

1. Hub name and port.
2. Roblox API key, with a button to open the key page and one to test the key.
3. Games: add `.rsgame` files. Each is listed with its icon, name and PlaceId.
4. Letting people join: the LAN address, an optional public host name, the
   ports to forward, and UPnP.
5. Keeping it running: restart after a crash (always on) and starting at
   sign-in.
6. Review, then save and start.

After that, launching the program serves at once with the saved settings. The
window opens on a dashboard with the uptime, the addresses players type, the
games with their players and servers, and the latest log lines. Settings opens
the steps again. Closing the window while the hub runs asks whether to stop it
or keep it running minimised. A program started by double click lets go of its
console window, so closing that cannot end the hub.

### Running all the time

The process you start is a supervisor. It runs the hub as a child with the same
arguments, data folder and environment.

- A crash, or 60 seconds without a heartbeat from the hub, starts it again after
  1 second, doubling up to 1 minute. Five minutes of running resets the delay.
- Stopping it on purpose (Stop and quit, Ctrl+C, typing `stop`, SIGTERM) ends
  both processes. So does a damaged `hub.json` or certificate and settings that
  do not check out: starting again would fail the same way.
- A port that is in use is tried again with the same growing delay.
- If the supervisor itself is ended, the hub saves and stops.
- If the hub dies, its game servers save and leave, and are ended after 10
  seconds if they cannot, so their ports are free for the new one.
- A game server that was up and then sends no heartbeat for about 70 seconds is
  ended. The next join starts a new one.
- Only one hub runs from a data folder.
- `supervisor.log` records every start and restart, `hub.log` the hub's output.
  Each is moved to `.old` at 1 MiB, so each keeps at most about 2 MiB.

The supervisor is not a service: it runs while you are signed in. "Start when I
sign in to Windows" is off unless you tick it. It adds one value under
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, and unticking it removes the
value. Nothing starts before somebody signs in, and a sleeping machine serves
nobody. On Linux and macOS use a systemd or launchd service that runs
`--headless`.

### Letting people join

Open to players, with `P` the port (default 53640):

- TCP `P`: web portal, read-only JSON (`GET /api/info`)
- UDP `P`: lobby
- UDP `P+1` up to `P+max_instances`: one per running game server

Forward these on the router for players outside your network. The UPnP option,
off by default, asks the router to do it: mappings last an hour, are renewed
while the hub runs and are removed when it stops. A router that only makes
permanent mappings gets those, and they stay if the hub is killed. Turning UPnP
on puts the hub on the internet, so read the limits below first.

The hub makes its own certificate on first run. Players type `host:port`. A
client trusts the certificate it sees first and refuses a different one later.
To check a hub on the first visit, or to accept a new certificate, a player
enters its fingerprint in the client's Fingerprint field, under Advanced
options (`--fingerprint` without a window). A headless hub prints it at start.
Text in the older `host:port#fingerprint` form is still accepted.

### Downloading

The player client fetches a game's files over up to 6 links to the hub at once,
largest files first, each signed in with the same session and held to the same
certificate. It opens the extra links only once the hub has given it a download
slot. A link that fails or is told the hub is busy puts its files back for the
others, so a hub that takes fewer links is still downloaded from. A file half
received when its link fails is fetched again from the start. Cancelling stops
every link, and each file is checked against its SHA-256 before it is cached.

The hub lets 8 users download at once, each over at most 8 links, and 8 GiB an
hour per user. A user's chunk requests (256 KiB each) are slowed past 2048 a
second over all their links. The hub stops reading a link's requests while 4 MB
are still waiting to be sent on it, and drops it after a minute of that. One address still has at most 8 connections, so
two people behind one router downloading at once share them: the second gets
fewer links.

## Sign-in on a hub

Players sign in as their Roblox account by putting a one-time code in the About
text of their profile. The client never asks for a password or a
`.ROBLOSECURITY` cookie, and the hub never receives one.

The client shows the steps, opens the profile page and checks again every 10
seconds until the code expires (10 minutes).

### The hub needs a Roblox API key

Roblox no longer returns a profile's description to requests without a key, so
the hub reads it through Open Cloud
(`GET https://apis.roblox.com/cloud/v2/users/{id}`, field `about`). The public
users endpoint is still tried first, in case the field comes back.

1. Open <https://create.roblox.com/dashboard/credentials?activeTab=ApiKeysTab>.
2. Create a key. Roblox asks for a name and at least one API operation.
3. Paste it into step 2 of the setup, or save it on one line as
   `roblox-api.key` in the hub's data folder, or set `RUSTUDIO_API_KEY` before
   starting the hub. The variable wins over the file. A hub started at sign-in
   only sees variables that are set for your account.

The key is not stored in `hub.json`, sent to clients, passed to game servers or
logged, and redirects are not followed with it. On Windows the file has the
data folder's permissions, so keep that folder private. A new key file is picked
up without a restart. Roblox expires a key after 60 days without use.

A player's About has to be visible to the key's owner, in practice to everyone,
and Roblox may replace words in it with `####`.

### Bound to one hub

A code only works on the hub it was made for. The hub sends a random challenge,
and the player's client computes the 12 words from that challenge and the
certificate of its live connection. The hub does the same with its own
certificate. A dishonest hub that passes another hub's challenge on gets words
the other hub does not accept. This is protocol version 4: hubs and clients of
other versions cannot talk to each other.

A hub cannot stop a player publishing a code for that same dishonest hub, but
such a code signs nobody in anywhere else.

## Game icons

`--game-icon` puts `icon.png` in the `.rsgame`, and the player client's game
list shows it. It is a PNG of at most 256 by 256 pixels and 256 KiB. The hub
leaves out one that is not, and the client checks the hash, size and dimensions
again before drawing it.

## Replacing a game

`universe-<id>` or `place-<id>` names a game's saved data, so a `.rsgame` with
the same id takes that data over. The hub window asks before replacing a game
and keeps the old file as `.rsgame.bak`. Copying a file into the games folder
by hand does not ask. Add only games from people you trust.

## Limits on players

A game server assumes the client is modified.

- A player steers only their own DragDetector drag.
- EnumItems from a client must exist, or arrive as nil.
- A remote call may hold 8 MiB. Calls waiting for a listener may hold 8 MiB per
  player and 64 MiB in all, and go when the player leaves.
- A frame may decode to 4 MiB, at 8 MiB a second (bursts of 32 MiB). A client
  over that is disconnected.
- Movement, limb and tool poses, and moves of parts the client owns are capped
  by distance. A touching part raises the speed limit by at most 250 studs a
  second, and parts the player owns not at all.
- Connections that have not signed in (hub) or sent a ticket (game server) are
  limited per address and dropped oldest first.

These numbers are chosen estimates, not Roblox's.

## Known gaps

- Server scripts can reach the hub machine's own network through HttpService.
  Run untrusted games on a machine where that does not matter.
- A hostile `.rsgame` can expand to 3 GB in memory and stop the hub from
  loading.
- A few addresses working together can still use up the shared sign-in budget
  or the spare connections of a game server.
- A single-player executable or `.rsgame` is not signed: run only those from
  people you trust.

## What is in the files

The game payload is compressed and encrypted, which keeps CoreScripts and
assets from casual extraction. The key travels with the file, so it does not
stop someone determined. Treat a `.rsgame` as the place file itself: give it
only to people who run a hub for you.

## Where the Studio content comes from

Every program looks for Roblox Studio itself: Roblox's installer and launchers
that keep a `Versions` folder (Bloxstrap, Fishstrap, Froststrap), Studio on
macOS and Vinegar on Linux. If there is none, the editor, the player client and
the single-player game ask for a folder holding `content`, `ExtraContent`,
`StudioContent` and `ReflectionMetadata.xml`, and remember it.

Exports do not pack Studio's files into the single-player game or the player
client unless you tick "Pack this Studio's CoreScripts and content" (CLI
`--pack-content`). Packed files are encrypted, but they are Roblox's files.
A `.rsgame` file always holds them, because the hub server needs them and never
sends them to players.

