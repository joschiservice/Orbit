# Orbit architecture (v1)

This document is the contract between crates and the Apple client. Types referenced
here live in `crates/orbit-core` (Rust) and `crates/orbit-proto` (wire).

## Processes

```
 iPhone app ─┐                        ┌─ Mac node: orbit-agent ── LM Studio (llm.chat, lmstudio.*)
 Mac app ────┼── QUIC/mTLS over ──────┤
 orbit CLI ──┘   Tailscale mesh       └─ VPS anchor: orbit-agent ── paperless-ngx (paperless.*)
                                                     ├─ orbit-mail (separate process) ── IMAP (Gmail, …)
                                                     ├─ web adapter (web.fetch)
                                                     ├─ assistant + scheduler (standing tasks)
                                                     └─ APNs push
```

* Every node runs `orbit-agent` (one static Rust binary, `crates/orbit-agent`).
* `orbit` CLI (`crates/orbit-cli`) and the Apple app (Swift, via `crates/orbit-ffi` UniFFI)
  are clients. The CLI on a node uses that node's `ORBIT_HOME` and device key.
* The app is its own enrolled `client` device with its own key and a local replica
  of the config log (offline edits, synced on reconnect).

## Crates and ownership

| Crate | Responsibility |
|---|---|
| `orbit-proto` | Protobuf messages (prost derive), framing. Source of truth for the wire. |
| `orbit-core` | Shared types (`OrbitConfig`, `ServiceSpec`, `IntentDef`, `TaskSpec`...), identity, traits. |
| `orbit-store` | SQLite per node; `Store::migrate(namespace, ...)`, `KvStore`. |
| `orbit-net` | QUIC (quinn) server + client, mTLS with ed25519 device certs, `OrbitClient` API. |
| `orbit-services` | Service control: Docker (bollard), compose, launchd, systemd, command; metrics (sysinfo); logs. |
| `orbit-config` | Replicated config log: Automerge + ed25519 signed changes, enrollment, conflicts. Implements `ConfigStore`. |
| `orbit-adapters` | `paperless`, `lmstudio` (also serves `llm.chat`), `web`, `nasa`, `mail` adapters. Implements `AdapterFactory`. |
| `orbit-mail` | The mail service (lib + `orbit-mail` binary, its own process): IMAP sync, Tantivy index, SQLite state, zstd blob archive, local HTTP API. See "Mail". |
| `orbit-assistant` | Assistant (one-off requests), task compiler, scheduler, condition eval, approvals, grants, audit. Implements `PermissionGate`, `RpcHandler`. |
| `orbit-push` | APNs HTTP/2 client with ES256 JWT. Implements `Notifier`. |
| `orbit-agent` | Composition: net server, intent router (`IntentInvoker`), reconcile loop, built-in intents, peer mesh, event fan-out. |
| `orbit-cli` | `orbit` binary: init/join/enroll, nodes, services, logs, intents, ask, tasks, approvals, mcp. |
| `orbit-ffi` | UniFFI bindings for Swift (`OrbitCore.xcframework`). |

## Files

`ORBIT_HOME` (default `~/.orbit`, see `orbit_core::paths`): `device.key`, `owner.key`
(owner's primary device only), `agent.toml` (`AgentSettings`), `secrets.toml`,
`config/` (config log), `orbit.db`, `cache/` (adapter file caches, `AdapterContext::cache_dir`),
`mail/` (orbit-mail data: `state.db`, `index/`, `blobs/`; see "Mail").

## Wire protocol

QUIC with ALPN `orbit/1`. Both sides present a self-signed X.509 cert whose key is the
device's ed25519 key; the peer's `DeviceId` = base64url(pubkey). The server accepts
enrolled devices (`OrbitConfig::is_enrolled`) and, for unenrolled peers, only
`Ping` and `Rpc{method:"enroll.join"}`.

One bidirectional stream per call: client writes one `Request` frame and finishes;
server writes 1..n `Response` frames and finishes. Errors are `Response::Error{code,message,data_json}`
with `code` = `ErrorCode` snake_case.

| Request | Response(s) |
|---|---|
| `Ping` | `Pong` |
| `ListServices` | `ServiceList` (services pinned to this node) |
| `ServiceAction{service, action}` | `ActionResult` (also records `desired` in config) |
| `TailLogs{service, lines, follow}` | stream of `LogLine` |
| `WatchMetrics{interval_ms, once}` | stream of `MetricsSample` |
| `ListIntents` | `IntentList` (this node's intents/events as JSON) |
| `InvokeIntent{name, input_json, caller_json, approval_id}` | `IntentResult{output_json}` |
| `Subscribe{patterns}` | stream of `EventMsg` |
| `ConfigPull{known_hashes}` | `ConfigChanges` |
| `ConfigPush{changes}` | `ConfigAck` |
| `Rpc{method, params_json}` | `RpcResult{result_json}` |

## Rpc methods (JSON)

Served by every node unless marked *(anchor)*. Clients send anchor methods to the
node with `anchor = true` in config.

| Method | Params → Result |
|---|---|
| `node.info` | `{}` → `{name, device_id, anchor, addrs, os, arch, version, uptime_secs}` |
| `glances.list` | `{}` → `[Glance]` (this node's adapters) |
| `search` | `{query, limit}` → `[SearchHit]` (this node's adapters + services + intents) |
| `config.get` | `{}` → `OrbitConfig` |
| `config.edit` | `ConfigEdit` → `{}` (signed by the serving node's device key) |
| `config.conflicts` | `{}` → `[Conflict]` |
| `config.resolve` | `{path, value}` → `{}` (writes the chosen value, clearing the conflict) |
| `config.history` | `{limit}` → `[ChangeInfo]` |
| `enroll.create_token` | `{name, kind}` → `{token, expires_ms, owner_key}` (node holding `owner.key` only) |
| `enroll.join` | `{token, name, kind, addrs, os}` → `{owner_key, device_id}` (allowed for unenrolled peers) |
| `enroll.revoke` | `{device_id}` → `{}` (owner node only) |
| `push.register` | `{token, env}` → `{}` (stores token on the calling client device in config) |
| `assistant.ask` *(anchor)* | `{text, conversation_id?, model?}` → `Conversation` (returns immediately, status `thinking`). `model`: `""` = Auto (quick/work tiers), a model id forces it for this and later turns (stored as `Conversation.model`), absent keeps the conversation's choice |
| `assistant.models` *(anchor)* | `{}` → `{auto: {quick, work}, models: [LlmModel], error}`: what Auto uses and the chat models Local AI can run (`llm.models`) |
| `assistant.get` *(anchor)* | `{id}` → `Conversation` |
| `assistant.list` *(anchor)* | `{limit}` → `[Conversation]` |
| `assistant.cancel` *(anchor)* | `{id}` → `Conversation`: stops the running turn; what was streamed of the answer is kept, followed by a `note` item "Stopped" |
| `assistant.delete` *(anchor)* | `{id}` → `{deleted}`: stops and removes the conversation (its approvals and draft task stay); emits `assistant.deleted` |
| `approvals.list` *(anchor)* | `{state?}` → `[Approval]` |
| `approvals.decide` *(anchor)* | `{id, approve, remember}` → `Approval` (`remember` adds a `Grant` for write) |
| `tasks.list` *(anchor)* | `{}` → `[TaskSpec]` (from config) |
| `tasks.arm` / `tasks.pause` / `tasks.resume` / `tasks.delete` *(anchor)* | `{id}` → `TaskSpec` / `{}` |
| `tasks.update` *(anchor)* | `TaskSpec` → `TaskSpec` |
| `tasks.runs` *(anchor)* | `{id, limit}` → `[TaskRun]` |
| `audit.list` *(anchor)* | `{limit, before_id?}` → `[AuditEntry]` |
| `models.status` | `{}` → `{quick:{available,node,model}, work:{...}}` |
| `push.set_key` | `{pem, secret?}` → `{secret, node}` (stores the APNs `.p8` in this node's `secrets.toml`; sent to the anchor by `orbit push configure`) |
| `nasa.set_key` | `{key, secret?}` → `{secret, node}` (stores an api.nasa.gov key, default secret `nasa_api_key`, in this node's `secrets.toml`; sent to the anchor by `orbit nasa key`, which also sets the adapter's `api_key_secret`) |
| `mail.setup` | `{bin?, listen?, print?}` → `{runtime, bin, unit_path, unit, token_secret, token_created, logs, node}`: installs and starts orbit-mail on the serving node (launchd `dev.orbit.mail` / systemd `orbit-mail.service`) and generates `mail_api_token` in its `secrets.toml`; `print` only renders the unit. Sent by `orbit mail setup`, which then registers service and adapter `mail` |
| `mail.set_secrets` | `{secrets?: {name: value}, remove?: [name]}` → `{node, secrets, removed}`: writes/removes `mail_*` secrets (never `mail_api_token`) in the serving node's `secrets.toml`. Sent by `orbit mail account add/rm` to the mail node |
| `apps.probe` | `{}` → `NodeApps` (this node: LLM runtimes found, orbit-mail binary, jobs; see "Apps") |
| `apps.install` | `{app: "mail"\|"llm"\|"paperless"\|"zettelrobbe", runtime?, account?, models?, bin?, paperless?: {username, password, ocr_language, time_zone}}` → `Job` (starts a background install on this node) |
| `apps.add_account` | `{account}` → `Job` (connect another mailbox; Mail must run on this node) |
| `apps.models` | `{runtime?}` → `{runtime, reachable, error?, downloaded: [{id, title, size_bytes, loaded, format}], suggested: [{id, title, note}]}` |
| `apps.set_models` | `{quick?, work?}` → `Job` (download missing models, then switch the tiers) |
| `apps.remove` | `{app}` → `{removed, node}` (stops a launchd/systemd unit Orbit installed, deletes service + adapter; data stays) |
| `apps.jobs` / `apps.cancel` | `{}` → `[Job]` / `{job}` → `Job` |
| `notifications.list` *(anchor)* | `{limit, since_ms?}` → `[{id, ts_ms, title, body, url, task_id}]` newest first (see "Ambient mode") |
| `ambient.feed` *(anchor)* | `{}` → `AmbientFeed` (see "Ambient mode") |

Agent extensions (served by every agent, used by the CLI; clients may use them too):

| Method | Params → Result |
|---|---|
| `mesh.status` (alias `nodes.list`) | `{}` → `[{device_id,name,online,anchor,addrs,version,os,arch,rtt_ms,is_self}]` as seen by this node |
| `intents.list` | `{}` → `{intents:[IntentDef], events:[EventDef]}`: this node's plus every online peer's (first wins by name) |
| `metrics.history` | `{since_ms?, limit?}` → `[MetricsView]` from the node's 24 h SQLite ring (default: last hour) |
| `config.known` | `{}` → `[hex change hash]` (internal: lets a peer compute what to `ConfigPush`) |

RPC forwarding: a method no local handler serves is forwarded once to the anchor when
the caller is not another node and this node is not the anchor. The `assistant.*`,
`tasks.*`, `approvals.*`, `audit.*`, `ambient.feed` and `notifications.list` handlers
are registered on the anchor only, so clients (CLI, app) can send them to any node.

Events (subscribe with globs): `orbit.service.state_changed`, `orbit.node.online`,
`orbit.node.offline`, `paperless.document_added`, `mail.received`, `assistant.updated`
(`{conversation_id, status}`), `assistant.deleted` (`{conversation_id}`), `approvals.created`,
`tasks.run` (`TaskRun`), `config.changed`.

Live progress (not stored, throttled): `llm.progress` (`LlmProgress`) is emitted by the
adapter serving a `llm.chat` that carries a `stream_id`: `stage` loading → reading (prompt
processing, until the first token) → thinking (reasoning tokens; `reasoning` = the last
~400 chars) → writing (`text` = reply so far). The assistant streams every model call of a
turn and re-emits `assistant.progress` `{conversation_id, stage, label, tier, model, text,
reasoning, progress, intent}`: `label` is ready to show ("Loading gemma-4-26b-a4b",
"Reading the prompt", "Thinking", "Writing", or what the step is for), `text` is the answer
so far (pulled out of the half-written JSON once the model commits to answering; empty
while routing or choosing an intent), and stage `calling` (+ `intent`) marks each intent
call. Clients keep the last one per conversation until `assistant.updated` reports a
finished status.

Event relay: the anchor subscribes to every online peer with patterns `["@own", "*"]` and
re-emits those events on its own bus (`event.node` keeps the origin), so the scheduler
and clients subscribed to the anchor see events from every node. `@own` is a marker
pattern that restricts a `Subscribe` stream to events whose `node` is the serving node,
which prevents relay loops. Peer identity can't be used for this because a node's CLI
shares the node's device key.

## Intents

Built-in (agent): `orbit.services.list` (read), `orbit.service.start|stop|restart|update`
(write, `{service}`), `orbit.logs.tail` (read, `{service, lines}`), `orbit.metrics.node`
(read), `orbit.notify` (read-level so tasks can always notify; `Notification`).

Adapters:

* `paperless.search {query, limit}` → `{count, documents:[{id,title,created,correspondent,tags,snippet,url}]}` (read)
* `paperless.get_document {id, max_chars}` → `{id,title,content,url,created,correspondent,tags}` (read)
* `paperless.upload {filename, content_base64, title?, tags?}` → `{task_id}` (write)
* `paperless.tag_document {id, tags}` (write), `paperless.list_tags` (read), `paperless.delete_document {id}` (destructive)
* event `paperless.document_added {id,title,url,created,correspondent,tags,content_excerpt}`
* `lmstudio.status`, `lmstudio.list_models` (read), `lmstudio.load_model|unload_model {model}` (write)
* `llm.chat` (internal, read): `ChatRequest` → `ChatResponse` (with `stream_id`, LM Studio
  streams and emits `llm.progress`; with `model`, that model is used instead of the tier's:
  it loads on demand and unloads after `work_idle_unload_secs` unless it is the quick
  tier's model, a forced model that isn't downloaded fails with `invalid_input`, and the
  router sends it to any node serving `llm.chat`); `llm.models` (internal) → `{models:
  [{id, title, loaded, size_bytes, vision}]}` (no embedding models); `llm.status` (internal) → `{quick:{available,model,loaded}, work:{...}}`
* `web.fetch {url, selector?}` → `{url,status,title,text,region_text,hash,fetched_ms,cached}` (read; ≤1 fetch per URL / 15 min, robots.txt respected; serves cache inside the window)

* `mail.search`, `mail.get`, `mail.thread`, `mail.accounts` (read), `mail.sync`, `mail.to_paperless` (write), event `mail.received` (see "Mail")

Intent routing: `IntentInvoker::invoke` resolves the intent name to the node(s) that
list it (cached `ListIntents` from each online peer, refreshed on connect and every 60 s),
prefers the local node, then any online node. A miss refreshes the peers' lists once
before failing, and peers' lists are also refreshed shortly after every config change
(adapters may have been added). `llm.chat` with a tier routes to an online node (local
first) whose `llm.status` reports `<tier>.available` (falling back to `loaded`), cached
10 s per node; none → `ErrorCode::Unavailable`, also when no node serves `llm.*` at all
(fuzzy checks then wait and the task shows "waiting for model").

Network `InvokeIntent` handling on the receiving node (`orbit-agent/src/router.rs`,
`entry_policy`):

1. forwarded by the anchor → trusted (the anchor gated it);
2. this node is the anchor → permission gate, route, audit;
3. automated caller (`Assistant`/`Task`/`Mcp`) from a client or CLI on a non-anchor →
   forwarded to the anchor, which holds approvals, grants and the audit log (falls back
   to the local gate if the anchor is offline);
4. forwarded by another node with a non-automated caller or an approval id → trusted;
   otherwise gated here.

For callers that are not nodes, the server overwrites `device` in `User`/`Mcp`/`Assistant`
callers with the TLS peer and downgrades a claimed `System` caller to `User`.

## Permissions

See `PermissionGate` in `orbit-core/src/traits.rs`. Enforced on the entry node (in practice
the anchor for automated callers, see above). The agent uses `orbit_assistant`'s gate
(`AssistantRuntime::gate()`); a denied call is still `record`ed for the audit log.

Agents only ever write leaf fields of their own `devices.<id>` entry (`addrs`, `os`,
`anchor`, and `push_token`/`push_env` via `push.register`), never `name`/`kind`/
`enrollment_sig`, so the owner signature stays valid.

## Config log

Automerge document whose JSON layout is `OrbitConfig`. Every change is signed by its
author device; a change is accepted when the signature verifies and the author is an
enrolled (non-revoked) device, or it is the owner-signed genesis/enrollment.
Every node and client holds a full copy; sync is `ConfigPull`/`ConfigPush` set
reconciliation by change hash. Concurrent writes to the same key surface as `Conflict`s.

## Standing tasks

`TaskSpec` (trigger/check/fuzzy/action/end) lives in config (`tasks.<id>`), so the app
can edit or pause offline. The anchor's scheduler runs armed tasks deterministically;
run history is anchor-local SQLite. Draft tasks are shown in plain words
(`explanation`) and armed by the user.

## Client API (orbit-ffi → Swift)

The Apple app links `OrbitCore.xcframework` built from `crates/orbit-ffi` (UniFFI proc
macros). The surface is deliberately JSON-centric so Swift mirrors `orbit-core` types
as `Codable` structs (snake_case keys, enums as snake_case strings, tagged enums as
`{"type": ...}` / `{"op": ...}` exactly as serde emits them).

```text
object OrbitClient
  constructor(data_dir: string) throws        // loads/creates device key + local config replica
  device_id() -> string
  is_enrolled() -> bool
  async join(token: string, device_name: string) throws   // enrolls this device as a `client`
  async call(method: string, params_json: string) throws -> string   // see below
  subscribe(patterns: [string], listener: EventListener) -> u64      // returns subscription id
  unsubscribe(id: u64)
callback interface EventListener { on_event(event_json: string) }   // orbit_core::Event JSON
error OrbitFfiError { code: string, message: string }               // code = ErrorCode
```

`call` methods (the client fans out across nodes and routes anchor methods):

| Method | Result |
|---|---|
| `nodes.list` | `[NodeView]` |
| `services.list` | `[ServiceState]` (all nodes) |
| `service.action {service, action}` | `{ok, message}` |
| `logs.tail {service, lines}` | `[LogLineView]` |
| `glances.list` | `[Glance]` (all nodes) |
| `intents.list` | `[IntentDef]` (all nodes, non-internal) |
| `intent.invoke {name, input}` | intent output JSON (caller = `User`) |
| `search {query, limit}` | `[SearchHit]` merged and sorted by score |
| `capture {filename, content_base64, title?, tags?}` | `{task_id}` (→ `paperless.upload`) |
| `config.get` / `config.edit` / `config.conflicts` / `config.resolve` / `config.history` | as the Rpc methods, but on the local replica (works offline; synced in background) |
| `config.sync` | `{pulled, pushed}` |
| `apps.list` | `[NodeApps]` (`apps.probe` of every online node, anchor first) |
| `apps.* {node?, …}` | the Rpc on `node`, else on the node running the app (`app`, default `llm`) |
| everything else (`assistant.*`, `approvals.*`, `tasks.*`, `audit.list`, `models.status`, `push.register`, `enroll.*`) | forwarded as `Rpc` (anchor methods to the anchor) |

```text
NodeView      { device_id, name, anchor, online, addrs[], os, latency_ms, version, metrics: MetricsView? }
MetricsView   { node, ts_ms, cpu_pct, mem_used, mem_total, load1, disk_used, disk_total,
                net_rx_bps, net_tx_bps, uptime_secs, services: [{name, cpu_pct, mem_bytes, net_rx_bps, net_tx_bps}] }
LogLineView   { service, ts_ms, stream, line }
```

Synthetic client events delivered to `subscribe` listeners besides node events:
`metrics.sample` (payload `MetricsView`, every ~2 s per online node),
`orbit.node.online` / `orbit.node.offline` (payload `{device_id, name}`).

## Ambient mode (fullscreen dashboard, Mac + iPad)

A calm fullscreen screen: a NASA photo (cached on the anchor), the time, and one
assistant item at a time in plain sentences. Two layouts share the same data:
`editorial` (full-bleed photo, sentence bottom-left) and `instrument` (photo blurred into
a colour field, orbit diagram, today's timetable). The UI accent/scrim colours are
extracted from the current image on the client.

### `nasa` adapter (kind `nasa`, runs on the anchor; `orbit init/join --anchor` adds it)

Settings: `api_key_secret` (secret name for an api.nasa.gov key; falls back to
`DEMO_KEY`), `queries` (NASA Image Library search terms for the rotation, default a
curated list: "webb nebula", "hubble galaxy", "earth from iss", "aurora iss", "mars
perseverance", "saturn cassini"), `rotation_size` (default 12), `max_dim` (default 3840).
Also `apod_url` / `library_url` (API base URLs, for tests), `startup_delay_secs`
(default 60) and `max_download_mb` (default 25).
Refreshes once a day (APOD + one library pick per day), downloads once, downscales to
`max_dim`, re-encodes JPEG, keeps `rotation_size` images under `ORBIT_HOME/cache/nasa/`.
Works offline from the cache. Never more than a handful of requests per day.

Implementation notes (`orbit-adapters/src/nasa.rs`): the cache directory is
`AdapterContext::cache_dir/<adapter id>` (`cache_dir` = `ORBIT_HOME/cache`). Ids are
`apod-YYYY-MM-DD` and `lib-<nasa_id>`. Library picks rotate through `queries` by day
number, skip ids cached or picked before, prefer `~orig` over `~large` (skipping files
over 25 MB) and landscape images at least 1920 px wide (up to 3 candidates per day).
Library credit: `photographer`, else `secondary_creator`, else `NASA/<center>`, else
`NASA`; APOD credit: `copyright`, else `NASA / APOD`. The background loop refreshes at
startup when the newest image is older than 20 h, then checks hourly; each part (APOD,
library) runs once per anchor-local calendar day and failed parts retry the next hour.
`fact` starts as the explanation's first sentence (≤ ~200 chars); after a refresh a
background job asks `llm.chat` (quick tier, `Caller::System`) once per image and caches
the answer in `index.json`. `nasa.today` is unavailable until the first image is cached.

```text
NasaImage { id, source: "apod"|"library", date: "YYYY-MM-DD", title, credit,
            explanation, fact, width, height, bytes, sha256 }
  // credit: APOD `copyright` or library photographer/center, always non-empty ("NASA" minimum)
  // fact: one sentence for the "About this image" item (quick tier if available, else the
  //       first sentence of `explanation`), cached per image
```

| Intent | Permission | Input → Output |
|---|---|---|
| `nasa.today` | read | `{}` → `NasaImage` (today's APOD if it is a still image, else the newest library pick) |
| `nasa.rotation` | read | `{limit?}` → `{images: [NasaImage]}` newest first |
| `nasa.image` | read | `{id, max_dim?}` → `{id, mime: "image/jpeg", width, height, content_base64}` (downscaled on request; clients cache by `sha256`) |
| `nasa.refresh` | write | `{}` → `{added: n}` |

### `ambient.feed` Rpc (anchor)

`{}` → `AmbientFeed`:

```text
AmbientFeed {
  generated_ms,
  items: [AmbientItem],             // ordered by importance; the client rotates through them
  status: { nodes_online, nodes_total, approvals_pending, quick_model_available,
            nodes: [{ name, online, cpu_pct, mem_pct }] },
  image: NasaImage?                 // = nasa.today when the nasa adapter is present
}
AmbientItem {
  id, kind: "approval" | "notification" | "upcoming" | "fact" | "status",
  kicker,                           // short, e.g. "Paperless · 20:54", "Waiting for you", "Tomorrow · 08:00"
  text,                             // one or two plain sentences, written for a person
  ts_ms,                            // when it happened / will happen
  source: { service?, node?, task_id?, approval_id? },
  actions: [{ label, kind: "approve" | "deny" | "open_url" | "open_task" | "open_approval", url?, approval_id?, task_id? }]
}
```

Sources: pending approvals (kind `approval`, actions approve/deny via `approvals.decide`),
notifications sent in the last 24 h (kind `notification`, persisted by the anchor's
notifier in SQLite; `url` → `open_url`), armed tasks with their next run in the next
24 h (kind `upcoming`), a `status` item only when something is wrong (node offline,
model offline), and the image `fact` last. Notification history: `notifications.list
{limit, since_ms?}` → `[{id, ts_ms, title, body, url, task_id}]`.

Implementation notes (`orbit-agent/src/ambient.rs`):

* Item order: approvals, status, notifications (newest first), upcoming (soonest
  first), fact. Absent optional fields in `source` and `actions` are omitted, `image`
  is always present (`null` when missing).
* `approval`: id `approval:<id>`, kicker "Waiting for you", text the `summary` as a
  question ("Okay to restart paperless?"), actions `approve`/`deny` with `approval_id`.
* `notification`: id `notification:<id>`, last 24 h, at most 10; kicker "<task title,
  else notification title> · HH:MM" ("Orbit · HH:MM" when the body is empty and the
  title becomes the text); `url` → `open_url`, `task_id` → `open_task`. Approval pushes
  (`orbit://approvals/…`) are left out since the approval item covers them.
* `upcoming`: id `upcoming:<task id>`, armed interval/cron tasks due within 24 h (next
  run as the scheduler computes it), kicker "Today · 08:00" / "Tomorrow · 08:00", text
  from the task explanation in first person ("I'll check paperless for …").
* `status`: one per offline node ("kitchen-mini is offline."), and the quick model when
  an `lmstudio` adapter is configured but `models.status` reports it unavailable.
* `fact`: id `fact:<image id>`, kicker "About this image", `ts_ms` = image date.
* `status.nodes[].cpu_pct` / `mem_pct` are 0 when no sample arrives in time.
* Each source runs concurrently with a 250 ms budget and degrades to empty.
* Notification history: the anchor's notifier is wrapped so every notification it sends
  is stored in SQLite (namespace `notifications`) for 30 days.

## Apps

Apps are Orbit-managed services with an adapter that the app can browse, install and
remove (the Apps tab; `crates/orbit-agent/src/apps.rs`). Every node serves `apps.*` about
itself; the client routes by `node`. Apps:

* `mail`: installs orbit-mail as a launchd job / systemd unit (`mail.setup`), waits for
  `/v1/health`, registers service + adapter `mail`, and optionally connects a first
  account: the password goes into that node's `secrets.toml` (`mail_<id>_password`), the
  account definition into `adapters.mail.settings.accounts`; the job waits until
  orbit-mail reports the account syncing (or its login error). orbit-mail has no
  published release yet, so the binary must already be next to orbit-agent.
* `llm` ("Local AI"): service `llm` + adapter `llm` of kind `lmstudio` or `ollama`, and
  the model tiers. One per Orbit: installing removes other `lmstudio`/`ollama` adapters.
  * `lmstudio` adopts an installed LM Studio (`~/.lmstudio/bin/lms`): opens the app on
    macOS if its server is down, runs `lms server start`, registers a `command` service
    (status = `curl` on `/v1/models`). Models download via `POST /api/v1/models/download`
    + `GET /api/v1/models/download/status/{job}`.
  * `ollama` downloads the latest release (`ollama-darwin.tgz`, `ollama-linux-{amd64,arm64}.tar.zst`)
    into `ORBIT_HOME/runtimes/ollama` and runs `ollama serve` as launchd `dev.orbit.ollama`
    / systemd `orbit-ollama.service` on `127.0.0.1:11434`; an Ollama that is already
    running is adopted instead. Models download via `POST /api/pull` (NDJSON progress).
  * Tier models are downloaded first and only then written to `models.{quick,work}.model`,
    so the assistant keeps working during a download. Without explicit models, models
    already downloaded are preferred. LM Studio's download API sometimes answers
    "failed" while it keeps downloading; the job then follows the model folder in
    `~/.lmstudio/models` until the model is listed (gives up after 2 min without progress).
* `paperless` and `zettelrobbe` run in Docker (`apps_compose.rs`): Orbit writes
  `ORBIT_HOME/apps/<app>/compose.yml` and a `.env` (0600, the app's secrets), pulls the
  images with byte progress (Docker API), runs `docker compose up -d` as project
  `orbit-<app>` and registers a `compose` service. Ports are published only on 127.0.0.1
  and the node's advertised (tailnet) IP. Removing runs `docker compose down`; volumes stay.
  * Paperless-ngx (`webserver` + Redis, SQLite, port 8000): the admin account from the
    install sheet is created on first start; Orbit then gets a token (`POST /api/token/`)
    into the `paperless_token` secret and registers the `paperless` adapter.
  * Zettelrobbe (port 3000) runs on the Paperless node. It joins `orbit-paperless_default`
    (`PAPERLESS_API_URL=http://webserver:8000`) or, for a Paperless not installed by Orbit,
    uses the adapter's URL with `127.0.0.1` → `host.docker.internal`. With Local AI it
    uses provider `custom` against the LLM gateway (below), model `quick`. Its login is
    created in its own setup page (`ALLOW_REMOTE_SETUP=yes`, reachable on the tailnet).

### LLM gateway (`llm_gateway.rs`)

Every agent serves an OpenAI-compatible endpoint for apps in containers on its node:
`127.0.0.1:7481` (Docker Desktop forwards `host.docker.internal` there) and, on Linux, the
`docker0` address (`host-gateway`). `GET /v1/models` lists `quick`, `work` and the
configured model names; `POST /v1/chat/completions` (text + `image_url` parts,
`response_format` json_schema/json_object, `stream` answered as one SSE chunk) becomes an
`llm.chat` call routed across the mesh, so the model can run on another node. Requests
need `Authorization: Bearer <llm_gateway_token>` (node secret, created when the gateway
starts). `POST /v1/embeddings` (`{input: string | [string], input_type?: document|query}`,
OpenAI response shape) becomes `llm.embed` with the configured embedding model
(`models.embed`, default `qwen3-embedding-0.6b`; Qwen3's query instruction is added for
queries); orbit-mail uses it for semantic search. `ORBIT_NO_LLM_GATEWAY=1` disables it.

Installs run as background jobs (in memory; one running job per app and node):

```text
Job  { id, app, node, title, state, steps: [Step], progress (0…1), message, started_ms, updated_ms, finished_ms? }
Step { id, title, state: pending|running|done|failed|skipped|cancelled, detail, progress? }
```

Every change is emitted as the event `apps.job` (payload `Job`; progress-only updates at
most every 0.8 s). When a job finishes, the node also sends a notification (push) with
`thread` = `apps-<job id>`, which is the APNs collapse id. The app shows progress as a
local notification with the same identifier, updated in place (start and result alert,
updates are passive), so the final push replaces it instead of adding a second one.

## Mail

### Process model

```
 orbit CLI / app / assistant ── intents ──► orbit-agent (mail adapter) ── HTTP 127.0.0.1:7480 ──► orbit-mail ── IMAP ──► Gmail / any IMAP
                                                ▲  PUT /v1/accounts (with secrets)                │
                                                └──────────── SSE /v1/events ◄────────────────────┘
```

* `orbit-mail` (`crates/orbit-mail`) is a first-party service in its own process, so a
  large initial sync never affects the agent's control plane. `orbit mail setup` installs
  it as a systemd unit / launchd job and registers it as the Orbit service `mail`
  (Runtime `systemd`/`launchd`, `web_ui` empty, adapter `mail`), so start/stop/restart/
  update/logs work like any service. It runs on the anchor (VPS) by default; any node works.
* The `mail` adapter (`orbit-adapters/src/mail.rs`) runs on the same node. Account
  definitions live in the replicated config (`adapters.mail.settings.accounts`, no
  secrets). Secrets resolve from that node's `secrets.toml`. The adapter pushes the full
  list with resolved secrets (`PUT /v1/accounts`) on start, after any config or secret
  change (the agent rebuilds the adapter), and whenever `GET /v1/health` reports another
  `accounts_rev`, e.g. after orbit-mail restarted. orbit-mail keeps the secrets in
  memory only. Before the first push after a restart, search still works over the
  accounts that were active last time, but nothing syncs.
* Data: `ORBIT_HOME/mail/` with `state.db` (SQLite WAL: accounts, per-folder
  UIDVALIDITY/UIDNEXT/HIGHESTMODSEQ/backfill cursor, message metadata, locations
  `(folder, UIDVALIDITY, UID) → message`, threads, daily download counters), `index/`
  (Tantivy), and `blobs/<aa>/<sha256>.eml.zst` (full mode, content-addressed).
  `orbit-mail reindex` rebuilds the index from `state.db` + blobs. A schema change
  recreates the index and reindexes automatically.

### Sync

* Gmail syncs only All Mail, found by the SPECIAL-USE `\All` attribute (the name is
  localized). It uses `X-GM-MSGID` as the stable id (message id
  `<account>.<16 hex msgid>`, which dedupes across labels), `X-GM-THRID` as the thread
  (`<account>.t<hex>`) and `X-GM-LABELS` as labels. IDLE runs on INBOX, and after a
  wake-up the sync fetches from All Mail. Web link:
  `https://mail.google.com/mail/u/<email>/#all/<hex msgid>`.
* Generic IMAP syncs the configured folders (default INBOX plus the `\Sent` folder,
  found by name when the server lacks SPECIAL-USE). Messages are located by
  folder+UIDVALIDITY+UID and deduplicated by Message-ID; folders become labels
  (`Inbox`, `Sent`, …). Threads come from References/In-Reply-To.
* Incremental sync checks UIDNEXT for new UIDs and, with CONDSTORE, uses
  `CHANGEDSINCE <HIGHESTMODSEQ>` for flag and label changes. When UIDVALIDITY changes,
  the folder is resynced: re-found messages keep their ids, and messages not found again
  count as deleted.
* The backfill runs newest first in batches of 50, fetching ids and sizes first to skip
  known messages, then bodies in chunks of 8 MB or less. It resumes after a restart from
  the persisted cursor, reports `sync.progress`, and stops for the day at
  `max_download_mb_per_day` (default 1024). `[THROTTLED]`/BYE responses back off
  exponentially (from 60 s up to 30 min). Auth failures wait 15 min or for a manual sync.
* Real time: IDLE is re-issued every 25 min, reconnects use exponential backoff, and
  servers without IDLE are polled every 2 min.
* Deletions are detected with `UID SEARCH ALL` against the known UIDs (every 10 min, after
  an EXPUNGE during IDLE, and on `POST /sync`). Light mode deletes the local copy; full
  mode keeps it with `deleted_on_server` (searchable via `is:deleted`).
* Read-only: EXAMINE, `BODY.PEEK[]`, never STORE/EXPUNGE.
* `mail.received` is emitted only for UIDs at or above the folder's baseline (its UIDNEXT
  when the folder was first seen, or after a UIDVALIDITY reset), with an INTERNALDATE
  less than 48 h old. It is not emitted for your own mail (sent, drafts, from the account
  address), and for generic IMAP only for INBOX. It is emitted after the message has been
  committed to the index.
* Modes: in `full`, everything is downloaded and indexed (text body, or HTML converted to
  text; attachment names; text of PDFs via `pdf-extract`, max 15 MB with a 20 s timeout,
  and of `text/*` parts and nested messages). In `light`, only mail from the last
  `light_days` (default 90) is kept: headers plus a 2 KB snippet, with at most 64 KB
  downloaded per message (`BODY.PEEK[]<0.65536>` for large messages). Older mail is
  pruned hourly. Full messages are fetched from the server on demand. Search falls back
  to the server for mail older than the window, using `X-GM-RAW "<query> before:<cutoff>"`
  on Gmail and RFC 3501 `SEARCH` built from the query (`TEXT`/`FROM`/`TO`/`CC`/`SUBJECT`/
  `SINCE`/`BEFORE`/`NOT`/`OR`) elsewhere. Server hits carry `source: "server"` and an id
  `<account>.s<uidvalidity>.<uid>.<hex folder>` that `GET /v1/messages/{id}` resolves
  on demand.

### Index and query language

Fields: `id`, `account`, `thread`, `date` (i64, fast + indexed), `from` (text) +
`from_addr` (raw), `to`, `cc`, `subject`, `body` (stored for snippets),
`attachment_names`, `attachment_text`, `labels` (facet, `/inbox`, `/work/clients`),
`has_attachment`, `folder`, `deleted`. The text tokenizer lower-cases and ASCII-folds.
`subject_de/_en`, `body_de/_en` and `attachment_text_de/_en` hold German- and
English-stemmed variants; bodies go into the variant of the language `whatlang` detects,
or both when detection is unreliable. Free text uses a dismax over all variants with
boosts subject 3 > from 2 > to 1.2 > body 1 > attachment names 0.8 > attachment text
0.6, BM25 scored. Queries without free text sort newest first. With fewer than 3 hits
the query is retried with fuzzy terms (distance 1 for 5+ characters) and prefixes (4+
characters, for German compounds). Snippets are highlighted (`<b>` in `snippet_html`).
There is one IndexWriter with a 50 MB heap, committed in batches, every 3 s, and before
events.

Syntax (Gmail-like): words (ANDed), `"phrase"`, `-term`, `a OR b`, `( … )`, `from:`, `to:`
(To + Cc), `cc:`, `subject:`, `label:`/`in:`, `account:`, `has:attachment`, `filename:`,
`before:`/`after:` (`YYYY/MM/DD`, `YYYY-MM-DD`, unix seconds), `newer_than:`/`older_than:`
(`h d w m y`), `is:deleted`.

### HTTP API (orbit-mail)

`127.0.0.1:7480` by default (non-loopback needs `--allow-remote`). Every endpoint except
`GET /v1/health` requires `Authorization: Bearer <token>`. The token comes from
`ORBIT_MAIL_TOKEN`, from `--token-file`, or from the `mail_api_token` secret.

| Endpoint | Body / result |
|---|---|
| `GET /v1/health` | `{ok, version, accounts_rev, accounts, uptime_secs}` |
| `PUT /v1/accounts` | `{accounts: [AccountSpec]}` → `{accounts_rev, accounts}` (the full desired list, secrets included) |
| `GET /v1/accounts` | `{accounts: [{id, email, provider, mode, state: connecting\|backfilling\|idle\|error, progress: {done, total}, counts: {messages, deleted_on_server}, last_sync_ms, last_error, folders, realtime: idle\|poll, paused_until_ms}], accounts_rev, semantic: {state: waiting\|indexing\|ready\|error, model, done, total, error?} \| null}` |
| `POST /v1/search` | `{q, account?, limit?, offset?}` → `{total, hits: [Hit], fuzzy, semantic, server_errors?}` |
| `GET /v1/messages/{id}?max_chars=` | `{id, account, thread_id, date_ms, from, from_name, to, cc, subject, message_id, text, text_truncated, text_source: archive\|server\|snippet, attachments: [{index, filename, mime, size}], labels, has_attachments, web_url, source, deleted_on_server, size}` |
| `GET /v1/messages/{id}/attachments/{index}` | bytes (`Content-Type`, `Content-Disposition`) |
| `GET /v1/messages/{id}/raw` | `message/rfc822` |
| `GET /v1/threads/{thread_id}` | `{thread_id, subject, count, messages: [Hit]}` (oldest first) |
| `POST /v1/accounts/{id}/sync`, `POST /v1/sync` | `{requested}` |
| `GET /v1/events` | SSE: `mail.received`, `sync.progress {account, state, done, total}`, `account.error {account, error}` |

```text
AccountSpec { id, email, provider: gmail|imap, host?, port?, tls?: tls|starttls|none, auth: app_password|oauth|password,
              mode: full|light, light_days?, folders?, username?, max_download_mb_per_day?, allow_insecure?,
              password?, oauth?: {client_id, client_secret, refresh_token, token_url?}, config_error? }
Hit { id, account, date_ms, from, from_name, to: [str], subject, snippet, labels, has_attachments, thread_id,
      source: "local"|"server", score }
```

### Semantic search (`semantic.rs`)

orbit-mail embeds every message through the local agent's `/v1/embeddings` (token
`llm_gateway_token` from `secrets.toml`; `ORBIT_LLM_GATEWAY` overrides the URL,
`ORBIT_MAIL_SEMANTIC=0` turns it off). A message becomes at most 2 chunks: a header
(subject, sender, date) plus ~1,200 chars of body without quoted replies, forwarded
history and signature. Vectors keep the first 512 dimensions, L2-normalised, as int8 with a
scale (`embeddings`, `embedded` tables in `state.db`), and all of them sit in memory; a
query scans them (a few ms for ~50k chunks) and takes each message's best chunk. The
background task embeds the newest mail first, then wakes on new mail; while Local AI or the
model is unavailable it backs off (state `waiting`). When the embedding model changes,
stored vectors of the old model are dropped and rebuilt.

Searches with free text on the first page rank the union of the keyword hits and up to
50 messages by meaning (cosine ≥ 0.3 and within 0.15 of the best; restricted to messages
that pass the query's other terms — `from:`, dates, labels, accounts, exclusions — via the
keyword index) by each message's similarity to the query plus a keyword bonus of
0.12 / (rank + 1) (half for the typo-tolerant retry). Plain rank fusion let weak keyword
hits of natural questions tie with the best match by meaning; on a test set of 32
questions about real mail (several languages) this ranking put the asked-for mail first
14 times and in the top 5 25 times, keyword search 2 and 2. Without Local AI, search is keyword-only (`semantic: false`).

### `mail` adapter (kind `mail`)

Settings: `base_url` (default `http://127.0.0.1:7480`), `token_secret` (default
`mail_api_token`), `accounts: [{id, email, provider, host?, port?, tls?, auth, mode,
light_days?, folders?, username?, max_download_mb_per_day?, password_secret?,
oauth_client_id?, oauth_client_secret?, oauth_refresh_secret?}]`. The secret names
default to `mail_<id>_password`, `mail_<id>_oauth_client_secret` and
`mail_<id>_oauth_refresh`. If a secret is missing, the account is pushed with
`config_error` and shows as `error`.

| Intent | Permission | Input → Output |
|---|---|---|
| `mail.search` | read | `{query, account?, limit?, offset?}` → `{total, hits, fuzzy}` |
| `mail.get` | read | `{id, max_chars?}` → message (as `GET /v1/messages/{id}`) |
| `mail.thread` | read | `{thread_id}` → thread |
| `mail.accounts` | read | `{}` → `{accounts}` |
| `mail.sync` | write | `{account?}` → `{requested}` |
| `mail.to_paperless` | write | `{id, attachments?: [index]\|"all", include_message?}` → `{id, uploaded: [{kind, filename, task_id}], task_ids}`. Default: all attachments, or the message as `.eml` (paperless-ngx consumes it natively) when there are none. Calls `paperless.upload` (as `System`) with the subject as title and the mail date as `created` |

Event `mail.received {id, account, date_ms, from, from_name, subject, snippet, labels,
has_attachments}` is forwarded from SSE, reconnecting with backoff. The glance shows
accounts, total messages and sync state/progress. Palette `search()` returns kind
`email` hits with `open_intent: mail.get`. The assistant's router and task compiler
prompts include mail examples: `mail.search` for "find the email from …", and
`mail.received` triggers with a `contains` condition or a fuzzy check for "is this
urgent?".

### OAuth

The user's own Google Cloud OAuth client (type Desktop app) runs the installed-app flow
with PKCE (S256), a loopback redirect on `127.0.0.1:<random port>`, `access_type=offline`,
`prompt=consent` and scope `https://mail.google.com/`. The refresh token is stored as a
secret on the mail node; access tokens are refreshed automatically 2 minutes before
expiry and sent as SASL XOAUTH2 (`user=<email>\x01auth=Bearer <token>\x01\x01`). The
consent screen must be "In production" (in Testing mode refresh tokens expire after 7
days; `invalid_grant` errors say so).
