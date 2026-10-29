# Orbit

Orbit is personal infrastructure that you run yourself. A small agent on each of your
machines (say a Mac with LM Studio and a Linux VPS with paperless-ngx) joins a private
mesh over Tailscale. Through that mesh you get:

* **Control:** start, stop, update and tail the logs of services (Docker, docker compose,
  launchd, systemd, plain commands) on any node, from the `orbit` CLI or the Apple app.
* **Typed intents:** each service adapter exposes actions such as `paperless.search`,
  `paperless.upload`, `web.fetch` and `lmstudio.load_model`. They come with JSON Schemas
  and a permission level, and are routed to whichever node serves them.
* **Assistant and standing tasks:** the anchor node runs an assistant on your own models
  (LM Studio "quick" and "work" tiers). It answers one-off requests and compiles
  requests like "tell me when the tax office letter arrives" into deterministic tasks
  that notify you by push.
* **Safety:** automated callers (assistant, tasks, MCP clients) may read freely. Writes
  need your approval or a standing grant, and destructive actions always need approval.
  Everything automated is audited.

The configuration is a signed, replicated Automerge log. Every node and client holds a
copy, edits work offline, and concurrent edits show up as conflicts you resolve.

## Quickstart: Mac + VPS

Both machines need Tailscale up (`tailscale ip -4` must work). Orbit listens on UDP 7443
(QUIC with mutual TLS).

```sh
# On each machine: build and install `orbit` + `orbit-agent` into /usr/local/bin.
deploy/install.sh            # or see "Linux build" below for the VPS
```

**1. The Mac is the first node** (it holds `owner.key`; back that file up).
To make the VPS the anchor instead, drop `--anchor` here and pass it to `join` in step 2.

```sh
orbit init --name mac --anchor     # anchor: assistant, scheduler, push, event relay
orbit agent install                # launchd job dev.orbit.agent (logs: ~/.orbit/agent.log)
orbit nodes
```

**2. Enroll the VPS:**

```sh
mac$ orbit enroll vps              # prints a one-time token (valid 1 h)
vps$ orbit join 'orbit1.eyJ…'      # or: orbit join @token.txt
vps$ orbit agent install           # systemd unit (user unit unless root)
mac$ orbit nodes                   # both online
```

Without Tailscale, use `--transport static --advertise <host>:7443` on `init`/`join`.

**3. paperless-ngx on the VPS** (compose file in `deploy/paperless/`):

```sh
vps$ docker compose -p paperless -f deploy/paperless/docker-compose.yml up -d
mac$ orbit service add paperless --node vps --compose /path/on/vps/deploy/paperless/docker-compose.yml \
       --project paperless --main webserver --web-ui 'http://{host}:8000'
# API token: curl -X POST -d username=admin -d password=… http://127.0.0.1:8000/api/token/
vps$ orbit secret set paperless_token <token>          # node-local, never replicated
mac$ orbit adapter add paperless --kind paperless --service paperless \
       --setting base_url=http://127.0.0.1:8000
mac$ orbit call paperless.search '{"query":"invoice"}'
mac$ orbit events 'paperless.*'                        # paperless.document_added from the VPS
```

**4. LM Studio on the Mac:**

```sh
orbit service add lmstudio --node mac --command-start 'lms server start' \
  --command-stop 'lms server stop' --command-status 'lms server status | grep -q "is running"'
orbit adapter add lmstudio --kind lmstudio --service lmstudio --setting base_url=http://127.0.0.1:1234
orbit models set --quick google/gemma-4-26b-a4b --work qwen/qwen3.8-27b --work-idle-secs 600
orbit models                       # which node serves each tier
orbit ask "which documents from the tax office arrived this year?"
```

**5. Push notifications** (an APNs key from your Apple developer account; the app
registers its device token itself):

```sh
orbit push configure --team-id ABCDE12345 --key-id XYZ987 --topic dev.orbit.ios \
  --key-file ~/Downloads/AuthKey_XYZ987.p8          # key goes into the anchor's secrets.toml
orbit push test
```

**6. MCP** (Claude Desktop, or any MCP client): every non-internal intent becomes a tool.
Writes wait for your approval (`orbit approvals approve <id>` or the app).

```json
{
  "mcpServers": {
    "orbit": { "command": "/usr/local/bin/orbit", "args": ["mcp"], "env": { "ORBIT_HOME": "/Users/you/.orbit" } }
  }
}
```

### Ambient mode

A calm fullscreen dashboard in the Mac and iPad app: a NASA photo, the time, and one
assistant item at a time (approvals waiting for you, today's notifications, what's
coming up, problems, a fact about the photo). The anchor assembles it in one RPC,
`ambient.feed` (see docs/ARCHITECTURE.md "Ambient mode").

Photos come from the `nasa` adapter on the anchor (`orbit init/join --anchor` adds it;
on an existing install run `orbit adapter add nasa --kind nasa --node <anchor>`). Once a
day it takes NASA's Astronomy Picture of the Day (when it is a still image) and one
pick from the NASA Image Library, downscales them to 3840 px and keeps a rotation of 12
under `~/.orbit/cache/nasa/`, so it keeps working offline. Settings (`--setting k=v`):
`queries` (library search terms, one per day in turn), `rotation_size`, `max_dim`.

It works with NASA's shared `DEMO_KEY`, which is rate limited. A free personal key from
<https://api.nasa.gov> avoids that:

```sh
orbit nasa key YOUR_KEY       # stored as secret nasa_api_key on the anchor
orbit call nasa.refresh       # fetch now instead of waiting for the daily refresh
orbit ambient                 # what the dashboard shows (--json for the raw feed)
```

## Apple app (macOS and iOS)

Needs Xcode 27+, XcodeGen (`brew install xcodegen`) and an agent running on the Mac
(Quickstart step 1). The Mac app is its own enrolled `client` device.

**1. Build the Rust core** (rerun after changing Rust code):

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim   # once
scripts/build-xcframework.sh       # → apple/OrbitCore.xcframework + Swift bindings
```

Without this step the app still builds, but runs on a built-in mock backend with
made-up nodes (Settings shows which backend is active).

**2. Generate the Xcode project and run:**

```sh
cd apple
xcodegen generate                  # creates Orbit.xcodeproj (gitignored; rerun after editing project.yml)
open Orbit.xcodeproj               # scheme "Orbit" → My Mac, ⌘R
```

Or from the command line, unsigned:

```sh
xcodebuild -project Orbit.xcodeproj -scheme Orbit -destination 'platform=macOS' \
  -derivedDataPath build/dd CODE_SIGNING_ALLOWED=NO build
open build/dd/Build/Products/Debug/Orbit.app
```

**3. Enroll the app** (once per device):

```sh
orbit enroll mac-app --client      # prints a one-time token
```

In the app, paste the token under **Settings → Join your Orbit**. The app connects to
your nodes, and Mission Control shows them with live metrics. Its device key and config
replica live in the app group container, or in `~/Library/Application Support/dev.orbit/`
for unsigned builds.

**iPhone:** select the `OrbitiOS` scheme and your phone (the phone needs Tailscale).
Enroll it with `orbit enroll iphone --client`, or create the invite in the Mac app's
Settings and scan its QR code with the phone. Running on a device, and using push,
the share extension and the shared app group, all need signing: set `DEVELOPMENT_TEAM`
in `apple/project.yml` and rerun `xcodegen generate`. The push topic is the iOS bundle
id, `dev.orbit.ios`.

Development switches (environment variables or launch arguments): `ORBIT_MOCK=1` forces
the mock backend, `ORBIT_DATA_DIR` uses a different identity/replica directory, and
`ORBIT_JOIN_TOKEN` + `ORBIT_DEVICE_NAME` enroll automatically on launch.

## CLI reference

Global flags: `--home DIR` (or `ORBIT_HOME`, default `~/.orbit`), `--node NAME` (target a
node), `--addr HOST:PORT`, `--json`. The CLI uses the local agent's device key and talks
to the local agent, to the node that owns a service, or to the anchor. Anchor-only RPCs
are forwarded, so every command works from any node.

| Command | What it does |
|---|---|
| `orbit init --name N [--anchor] [--listen A] [--advertise A] [--transport tailscale\|static]` | First node: owner key, device key, config genesis, agent.toml (the anchor also gets the `web` and `nasa` adapters) |
| `orbit enroll NAME [--client] [--ttl S]` | Join token (on the node holding owner.key) |
| `orbit join TOKEN\|@FILE [--name N] [--anchor] …` | Enroll this machine and pull the config |
| `orbit revoke NAME\|DEVICE_ID` | Revoke a device (owner node) |
| `orbit nodes` | Nodes: online, anchor, address, version, CPU, memory, uptime |
| `orbit services` / `orbit ls` | Services on all nodes with live and desired state |
| `orbit start\|stop\|restart\|update SERVICE` | Act on a service (records the desired state; the node's reconcile loop keeps it) |
| `orbit logs SERVICE [-n 100] [-f]` | Logs from the owning node |
| `orbit metrics [--node N] [-w]` | Node metrics (stream with `-w`) |
| `orbit service add NAME --node N (--docker C [--image I --port P --env E --volume V] \| --compose F [--project P --main S] \| --launchd L [--plist P] \| --systemd U [--user] \| --command-start … --command-stop … [--command-status/logs/update …]) [--web-ui URL] [--adapter ID] [--stopped]` | Define a service |
| `orbit service rm NAME` | Remove a service definition |
| `orbit adapter add ID --kind paperless\|lmstudio\|web\|nasa [--service S] [--on NODE \| --node NODE] [--setting k=v]…` / `adapter rm ID` | Adapters |
| `orbit secret set NAME VALUE` / `secret ls` | Node-local secrets (the agent reloads them automatically) |
| `orbit intents [--all]` | Reachable intents |
| `orbit call INTENT ['{json}'\|@file.json]` | Invoke an intent as the user |
| `orbit search QUERY` | Services, intents and documents on all nodes |
| `orbit events [PATTERN…]` | Live events (from the anchor, so it includes every node's) |
| `orbit config show\|history\|conflicts` / `config set a.b '<json>'` / `config resolve a.b '<json>'` | Replicated config |
| `orbit ask TEXT` | Assistant one-off request; prints the transcript |
| `orbit tasks [ls\|arm\|pause\|resume\|rm\|runs ID]` | Standing tasks |
| `orbit approvals [ls [--all]\|approve ID [--remember]\|deny ID]` | Approvals |
| `orbit audit [--limit N]` | Audit log |
| `orbit models [status\|set --quick K --work K --work-idle-secs N]` | Model tiers |
| `orbit push configure … \| push test` | APNs |
| `orbit ambient` | The ambient-mode feed (items, status, today's image) |
| `orbit nasa key KEY [--secret NAME]` | api.nasa.gov key for the `nasa` adapter (stored on the anchor) |
| `orbit mcp` | MCP server over stdio |
| `orbit rpc METHOD ['{json}']` | Raw RPC (see docs/ARCHITECTURE.md) |
| `orbit agent install [--bin P] [--print] \| agent uninstall` | launchd / systemd |

## Layout

```
crates/
  orbit-proto       wire protocol (prost messages, framing)
  orbit-core        shared types, identity, traits (Adapter, IntentInvoker, ConfigStore, …)
  orbit-store       per-node SQLite
  orbit-net         QUIC + mTLS with ed25519 device certs; Server/Handler, OrbitClient/NodeConn/Peer
  orbit-services    docker / compose / launchd / systemd / command runtimes, node metrics
  orbit-config      signed Automerge config log, enrollment, conflicts
  orbit-adapters    paperless, lmstudio (llm.chat), web
  orbit-assistant   assistant, task compiler, scheduler, approvals, grants, audit
  orbit-push        APNs notifier
  orbit-agent       the node daemon (lib + `orbit-agent` binary): composition, router, mesh
  orbit-cli         the `orbit` binary
  orbit-ffi         UniFFI bindings for the Apple app
apple/              Swift app (macOS, iOS, widget, share extension)
deploy/             compose, systemd, launchd, install.sh
docs/ARCHITECTURE.md  the contract between crates and clients
```

Files under `ORBIT_HOME`: `device.key`, `owner.key` (owner node only), `agent.toml`,
`secrets.toml`, `config/` (the config log), `orbit.db`.

### Linux build

Either build on the VPS (`deploy/install.sh`), or cross-compile static binaries on the Mac:

```sh
cargo install cargo-zigbuild && brew install zig && rustup target add x86_64-unknown-linux-musl
cargo zigbuild --release --target x86_64-unknown-linux-musl -p orbit-agent -p orbit-cli
scp target/x86_64-unknown-linux-musl/release/orbit{,-agent} vps:/tmp/dist/
ssh vps 'BIN_DIR=/tmp/dist sh /path/to/deploy/install.sh'
```

## Development

```sh
cargo test --workspace
cargo test -p orbit-agent --test e2e --test phase2     # two-node end-to-end tests on localhost
```

Docker tests in `orbit-services` use the local Docker daemon (skipped if absent). The
real-paperless tests in `orbit-adapters` are `#[ignore]`d; see
`crates/orbit-adapters/tests/fixtures/paperless-compose.yml`.
