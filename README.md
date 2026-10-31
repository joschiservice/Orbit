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

**Updating** a node later: `deploy/update.sh` builds, installs the binaries that changed and
restarts the services that run them (`orbit-mail`, `orbit-agent`). `--pull` runs
`git pull --ff-only` first; `deploy/update.sh --host vps` does that over ssh in the VPS's
checkout (`REMOTE_REPO`, default `~/Orbit`). Run `deploy/update.sh --link` once to keep the
binaries in `~/.orbit/bin` behind symlinks in `/usr/local/bin`; after that updates don't need sudo.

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

### Mail

Orbit syncs your mail into a local, searchable archive and turns new mail into events
("tell me when an email from the landlord arrives"). It runs as its own service,
`orbit-mail`, next to the agent, by default on the VPS. A big initial sync therefore
never slows down the control plane. Everything is embedded: Tantivy for search, SQLite
for sync state, and zstd-compressed `.eml` files as the archive. There are no extra
servers. Sync is read-only: Orbit never changes your mailbox or marks anything as read.

**1. Install it on the VPS** (`deploy/install.sh` also installs the `orbit-mail` binary):

```sh
mac$ orbit mail setup --node vps     # the VPS agent writes a systemd unit (launchd on macOS) for
                                     # `orbit-mail serve`, generates the API token into its
                                     # secrets.toml and starts it; registers service + adapter `mail`
mac$ orbit services                  # mail … running
```

orbit-mail is then a normal Orbit service: `orbit restart mail`, `orbit logs mail`,
`orbit update mail`. Its API listens on `127.0.0.1:7480` on that node only.

**2. Add Gmail accounts with an app password** (the simplest option). App passwords need
2-Step Verification on the Google account. Create one at
<https://myaccount.google.com/apppasswords> (any name, e.g. "Orbit"):

```sh
orbit mail account add you@gmail.com --app-password      # prompts for the 16-letter password (hidden)
orbit mail account add work@company.com --gmail --app-password   # Google Workspace address
orbit mail accounts                                      # state, backfill progress, counts
```

The login is tested before anything is saved, and the common failures are explained:
wrong app password, 2-Step Verification missing, or IMAP disabled by a Workspace admin.
The password is stored in the mail node's `secrets.toml`, never in the replicated config.
Use `--password-stdin` to pipe it in.

**Or with OAuth 2.0**, using your own Google Cloud OAuth client:

1. In the Google Cloud console create a project, enable the Gmail API, and configure the
   OAuth consent screen. Set its publishing status to **In production**: in "Testing"
   mode Google expires refresh tokens after 7 days.
2. Create credentials → OAuth client ID → **Desktop app**, and download the JSON.
3. Run `orbit mail account add you@gmail.com --oauth --client-secret-file ~/Downloads/client_secret_….json`.
   The browser opens Google's consent page (the URL is printed too) and Orbit receives
   the code on a loopback port. Because the app is your own and unverified, Google shows
   a one-time warning: choose Advanced → Go to … (unsafe). The scope is
   `https://mail.google.com/`. The refresh token is stored as a secret on the mail node,
   and access tokens are refreshed automatically.

**Other providers** use plain IMAP:
`orbit mail account add me@posteo.de --imap posteo.de:993 --password` (add `--starttls` for
port 143). By default Orbit syncs INBOX and the Sent folder; pick others with `--folders INBOX,Archive`.

**Modes:**

* `--mode full` (default): downloads everything and indexes headers, the text body, attachment
  names, and the text of PDF and text attachments. Raw messages are kept as compressed
  blobs. Mail deleted on the server stays in the archive, marked `is:deleted`.
* `--mode light --light-days 90`: keeps only headers and a ~2 KB snippet for the last 90 days.
  Full messages are fetched from the server on demand, and older mail is found by
  server-side search (results show `source: server`).

**Search** (`orbit mail search '…'`, the `mail.search` intent, the palette, the assistant)
uses a Gmail-like syntax: `from:` `to:` `cc:` `subject:` `label:`/`in:` `account:`
`has:attachment` `filename:pdf` `before:2024/12/31` `after:2024-01-01` `newer_than:7d`
`older_than:1y` `"exact phrase"` `-exclude` `a OR b` `is:deleted`. Free text is BM25-ranked.
German and English words match their stems ("Kündigungsfristen" finds "Kündigungsfrist").
When a query returns few results, Orbit retries it typo-tolerantly and also matches word
prefixes, so "heizung" finds "Heizungswartung".

```sh
orbit mail search 'from:hausverwaltung kündigung'
orbit call mail.get '{"id":"<id from search>"}'
orbit call mail.to_paperless '{"id":"<id>"}'     # attachments (or the .eml) into paperless
orbit events 'mail.*'                             # mail.received as new mail arrives (IDLE)
orbit ask "tell me when an email from my landlord arrives"
```

**Disk and bandwidth.** The first sync of a large mailbox takes a while. The backfill is
newest first and resumes after restarts, and it stays under 1 GB per account per day
(`--max-download-mb-per-day`). Gmail allows about 2.5 GB/day of IMAP downloads, which
leaves room for your phone and other clients. New mail arrives within seconds through
IMAP IDLE, or every 2 minutes on servers without IDLE. As a rough guide, measured with
1,000 synthetic ~10 KB messages: the search index needs about 5–6 MB per 1,000 messages,
the zstd blobs about half the raw size, and orbit-mail uses about 40 MB of RAM while
backfilling. Mail with large attachments needs correspondingly more blob space.

**Backups.** Back up `ORBIT_HOME/mail/blobs/` (the archive itself) and `state.db`. The
index can be rebuilt any time with `orbit-mail reindex`: stop the service first with
`orbit stop mail`, run it on the node, then `orbit start mail`. `orbit-mail stats` shows
counts and disk usage.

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

**3. Enroll the app.** If the agent on this Mac holds the owner key (it ran `orbit init`),
there is nothing to do: the agent keeps a one-time client token in
`~/.orbit/local-join.json` (readable only by you, rotated after use), and the app joins
with it on first launch. Set `ORBIT_NO_LOCAL_JOIN=1` on the agent to turn this off.

Otherwise, create a token on the owner node and paste it under **Settings → Join your Orbit**:

```sh
orbit enroll mac-app --client      # prints a one-time token
```

The app connects to your nodes, and Mission Control shows them with live metrics. Its
device key and config replica live in the app group container
(`~/Library/Group Containers/<TEAM>.dev.orbit/orbit`), or in
`~/Library/Application Support/dev.orbit/` for unsigned builds. If the app shows
"Simulated Orbit", `log stream --predicate 'subsystem == "dev.orbit"'` says why.

**iPhone:** select the `OrbitiOS` scheme and your phone (the phone needs Tailscale).
Enroll it with `orbit enroll iphone --client`, or create the invite in the Mac app's
Settings and scan its QR code with the phone. Running on a device, and using push,
the share extension and the shared app group, all need signing: set `DEVELOPMENT_TEAM`
in `apple/project.yml` and rerun `xcodegen generate`. The push topic is the iOS bundle
id, `dev.orbit.ios`.

**Apps.** The Apps tab (iPhone: Settings → Apps) installs Mail, Local AI, Paperless-ngx
and Zettelrobbe on a node of your choice and shows each install step live, also as a notification that updates in
place. Local AI uses LM Studio when a node has it (Orbit opens it and starts its server)
or downloads and runs Ollama; pick the quick and work models there and Orbit downloads
the missing ones before switching. Mail needs the `orbit-mail` binary on that node
(`deploy/install.sh` installs it); the account password goes only to that node.
Paperless-ngx and Zettelrobbe need Docker on their node. Zettelrobbe is connected to
Paperless and, through an OpenAI-compatible endpoint the agent serves for containers
(`127.0.0.1:7481`), to Local AI wherever it runs; you only create its login.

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
| `orbit adapter add ID --kind paperless\|lmstudio\|web\|nasa\|mail [--service S] [--on NODE \| --node NODE] [--setting k=v]…` / `adapter rm ID` | Adapters |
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
| `orbit mail setup [--node N] [--bin P] [--listen A] [--print]` | Install orbit-mail on a node (systemd/launchd), generate its API token, register service + adapter `mail` |
| `orbit mail account add EMAIL [--gmail \| --imap HOST:PORT [--starttls]] [--app-password \| --oauth --client-id ID --client-secret-file F \| --password] [--password-stdin] [--mode full\|light] [--light-days N] [--folders A,B]` / `mail account rm ID` | Mail accounts (login checked before saving; secrets go to the mail node) |
| `orbit mail accounts` / `mail search QUERY [--account ID]` / `mail sync [ID]` | Mail status, search, sync now |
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
  orbit-adapters    paperless, lmstudio (llm.chat), web, nasa, mail
  orbit-mail        the mail service (lib + `orbit-mail` binary): IMAP sync, Tantivy search, blob archive
  orbit-assistant   assistant, task compiler, scheduler, approvals, grants, audit
  orbit-push        APNs notifier
  orbit-agent       the node daemon (lib + `orbit-agent` binary): composition, router, mesh
  orbit-cli         the `orbit` binary
  orbit-ffi         UniFFI bindings for the Apple app
apple/              Swift app (macOS, iOS, widget, share extension)
deploy/             compose, systemd, launchd, install.sh, update.sh
docs/ARCHITECTURE.md  the contract between crates and clients
```

Files under `ORBIT_HOME`: `device.key`, `owner.key` (owner node only), `agent.toml`,
`secrets.toml`, `config/` (the config log), `orbit.db`, `mail/` (orbit-mail: `state.db`, `index/`, `blobs/`).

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
real-IMAP tests of `orbit-mail` run against GreenMail in Docker and are `#[ignore]`d
(`cargo test -p orbit-mail --test greenmail -- --ignored`). `scripts/mail-e2e.sh` runs a
full end-to-end flow (agent + `orbit mail setup` + GreenMail; `MEASURE=1` adds a
1,000-message backfill measurement). The real-paperless tests in `orbit-adapters` are `#[ignore]`d; see
`crates/orbit-adapters/tests/fixtures/paperless-compose.yml`.
