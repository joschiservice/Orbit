import Foundation
import Testing
@testable import OrbitKit

func fixture(_ name: String) throws -> Data {
    let url = try #require(Bundle.module.url(forResource: name, withExtension: "json", subdirectory: "Fixtures"))
    return try Data(contentsOf: url)
}

func decode<T: Decodable>(_ type: T.Type, _ name: String) throws -> T {
    try JSONCoding.decoder.decode(T.self, from: fixture(name))
}

/// Encode → decode round trip must be lossless.
func roundTrip<T: Codable & Equatable>(_ value: T) throws {
    let data = try JSONCoding.encoder.encode(value)
    let back = try JSONCoding.decoder.decode(T.self, from: data)
    #expect(back == value)
}

@Suite("serde JSON mirrors")
struct DecodingTests {
    @Test func taskSpecIntervalChangedNotifyAfterFirstMatch() throws {
        let t = try decode(TaskSpec.self, "task_spec_interval")
        #expect(t.id == "watch-hetzner")
        #expect(t.trigger == .interval(everySecs: 900))
        #expect(t.check.intent == "web.fetch")
        #expect(t.check.input["url"] == "https://status.hetzner.com")
        #expect(t.check.condition == .changed(path: "result.hash"))
        #expect(t.fuzzy == nil)
        #expect(t.action == .notify(title: "Hetzner status changed", body: "{{diff}}", url: "https://status.hetzner.com"))
        #expect(t.end == .afterFirstMatch)
        #expect(t.state == .armed)
        #expect(t.createdMs == 1_761_753_600_000)
        try roundTrip(t)
    }

    @Test func taskSpecEncodesExactlyLikeSerde() throws {
        let t = try decode(TaskSpec.self, "task_spec_interval")
        let json = try JSONValue(encoding: t)
        #expect(json["trigger"] == ["type": "interval", "every_secs": 900])
        #expect(json["check"]["condition"] == ["op": "changed", "path": "result.hash"])
        #expect(json["action"]["type"] == "notify")
        #expect(json["end"] == ["type": "after_first_match"])
        #expect(json["fuzzy"] == .null)
        #expect(json["state"] == "armed")
        #expect(json["created_by"] == "lUmA7cQ2v9X0b3kN8pRfT1sWyZ4eHjM6oAiDgVqLxEu")
    }

    @Test func taskSpecEventWithNestedConditionsAndDefaults() throws {
        let t = try decode(TaskSpec.self, "task_spec_event")
        guard case let .event(name, filter) = t.trigger, case let .or(any)? = filter else {
            Issue.record("expected event trigger with or filter"); return
        }
        #expect(name == "paperless.document_added")
        #expect(any.count == 3)
        #expect(any[0] == .contains(path: "event.payload.title", needle: "Rechnung"))
        #expect(any[1] == .not(cond: .exists(path: "event.payload.tags.0")))
        #expect(any[2] == .and(all: [.compare(path: "event.payload.id", cmp: .gte, value: 1000)]))
        #expect(t.check == Check())  // `{}` → all defaults
        #expect(t.fuzzy == FuzzyCheck(question: "Is this an invoice?", tier: .quick))  // default_quick
        guard case let .askFirst(intent, input, prompt) = t.action else { Issue.record("ask_first"); return }
        #expect(intent == "paperless.tag_document")
        #expect(input["tags"] == ["invoices"])
        #expect(prompt == "Tag it?")
        #expect(t.end == .onDate(atMs: 1_767_225_600_000))
        #expect(t.state == .draft)
        #expect(t.createdMs == 0 && t.createdBy.isEmpty)  // #[serde(default)] fields absent
        try roundTrip(t)
    }

    @Test func taskSpecCronIntentNever() throws {
        let t = try decode(TaskSpec.self, "task_spec_cron")
        #expect(t.trigger == .cron(expr: "0 8 * * Mon-Fri", tz: ""))
        #expect(t.check.condition == nil)
        #expect(t.action == .intent(intent: "orbit.notify", input: ["title": "Morning"]))
        #expect(t.end == .never)
        #expect(t.state == .paused)
        let back = try JSONValue(encoding: t)
        #expect(back["action"] == ["type": "intent", "intent": "orbit.notify", "input": ["title": "Morning"]])
    }

    @Test func serviceSpecDockerRuntime() throws {
        let s = try decode(ServiceSpec.self, "service_spec_docker")
        #expect(s.runtime == .docker(container: "uptime-kuma", image: "louislam/uptime-kuma:1", ports: ["3001:3001"], env: [],
                                     volumes: ["uptime-kuma:/app/data"]))
        #expect(s.desired == .stopped)
        #expect(s.webUI == "http://{host}:3001")
        let json = try JSONValue(encoding: s)
        #expect(json["runtime"]["type"] == "docker")
        #expect(json["runtime"]["container"] == "uptime-kuma")
        #expect(json["web_ui"] == "http://{host}:3001")
        try roundTrip(s)
    }

    @Test func allRuntimeVariantsWithDefaults() throws {
        let rs = try decode([Runtime].self, "runtimes")
        #expect(rs == [
            .docker(container: "minimal"),
            .compose(file: "/srv/paperless/docker-compose.yml", project: "paperless", main: "webserver"),
            .launchd(label: "dev.orbit.syncthing"),
            .systemd(unit: "caddy.service", user: true),
            .command(start: "lms server start", stop: "lms server stop"),
        ])
        #expect(rs.map(\.kind) == ["docker", "compose", "launchd", "systemd", "command"])
        for r in rs { try roundTrip(r) }
    }

    @Test func callerVariants() throws {
        let cs = try decode([Caller].self, "callers")
        #expect(cs == [
            .user(device: "lUmA7cQ2v9X0b3kN8pRfT1sWyZ4eHjM6oAiDgVqLxEu"),
            .assistant(device: "vPs3Hk9QmA2tZx7LcR5nW0yE8fJbU4oGdIiSaK1pVeM", conversationID: "conv-1"),
            .task(taskID: "watch-hetzner"),
            .mcp(device: "abc", client: "claude-desktop"),
            .system,
        ])
        #expect(cs.map(\.label) == ["user:lUmA7cQ2", "assistant:conv-1", "task:watch-hetzner", "mcp:claude-desktop", "system"])
        #expect(try JSONValue(encoding: cs[1]) == ["type": "assistant", "device": "vPs3Hk9QmA2tZx7LcR5nW0yE8fJbU4oGdIiSaK1pVeM",
                                                   "conversation_id": "conv-1"])
        #expect(try JSONValue(encoding: Caller.system) == ["type": "system"])
        for c in cs { try roundTrip(c) }
    }

    @Test func conflicts() throws {
        let cs = try decode([Conflict].self, "conflicts")
        #expect(cs.count == 2)
        #expect(cs[0].path == ["services", "uptime-kuma", "desired"])
        #expect(cs[0].winner == "stopped")
        #expect(cs[0].candidates.map(\.author) == ["luma", "Joschua's iPhone"])
        #expect(cs[0].candidates[1].value == "running")
        #expect(cs[1].winner == 32768)
        #expect(cs[1].candidates[1].value == ["nested": [1, 2.5, true, nil]])
        for c in cs { try roundTrip(c) }
    }

    @Test func orbitConfigWithMissingDefaultsAndUnderscoreKeys() throws {
        let cfg = try decode(OrbitConfig.self, "config")
        #expect(cfg.devices.count == 3)
        // Map keys must not be snake/camel-converted (device ids contain `_` and `-`).
        let vps = try #require(cfg.devices["vPs3Hk9Qm_A2tZx7-LcR5nW0yE8fJbU4oGdIiSaK1pVeM"])
        #expect(vps.anchor && vps.kind == .node && vps.os.isEmpty && !vps.revoked)
        #expect(cfg.devices["pHoN3"]?.kind == .client)
        #expect(cfg.devices["pHoN3"]?.pushEnv == "production")
        #expect(cfg.anchor?.device.name == "vps")
        #expect(cfg.nodes.map(\.device.name) == ["luma", "vps"])
        #expect(cfg.services["paperless"]?.runtime == .compose(file: "/srv/p.yml"))
        #expect(cfg.services["paperless"]?.desired == .running)
        #expect(cfg.adapters["paperless"]?.settings["token_secret"] == "paperless_token")
        #expect(cfg.models.quick.model == "google/gemma-4-26b-a4b")
        #expect(cfg.models.work.model == "qwen/qwen3.8-27b")  // ModelsConfig::default for the missing tier
        #expect(cfg.models.workIdleUnloadSecs == 600)
        #expect(cfg.grants["g1"]?.permission == .write)
        #expect(cfg.push.apnsTopic == "dev.orbit.ios")
        try roundTrip(cfg)
        let empty = try JSONCoding.decode(OrbitConfig.self, from: "{}")
        #expect(empty == OrbitConfig())
    }

    @Test func conversationWithStepsLinksDraft() throws {
        let c = try decode(Conversation.self, "conversation")
        #expect(c.status == "waiting_approval")
        #expect(c.messages.map(\.role) == ["user", "step", "assistant"])
        #expect(c.messages[0].tier == nil)
        #expect(c.messages[1].tier == .quick && c.messages[1].intent == "orbit.services.list")
        #expect(c.messages[1].output["count"] == 6)
        #expect(c.messages[2].links == [SourceLink(title: "Stromrechnung", url: "http://100.88.3.17:8000/documents/1284/details")])
        #expect(c.messages[2].tsMs == 0)  // missing → default
        #expect(c.draftTask?.fuzzy?.tier == .work)
        #expect(c.draftTask?.check.condition == .compare(path: "result.count", cmp: .gt, value: 0))
        #expect(c.pendingApprovals == ["apr-1"])
        try roundTrip(c)
    }

    @Test func clientViewsAndMisc() throws {
        let m = try JSONValue(data: fixture("misc"))
        let nodes: [NodeView] = try m["nodes"].decode()
        #expect(nodes[0].metrics?.cpuPct == 12.5)
        #expect(nodes[0].metrics?.services.first?.memBytes == 1_181_116_006)
        #expect(nodes[0].latencyMs == 24)
        #expect(nodes[0].primaryHost == "100.88.3.17")
        #expect(nodes[1].metrics == nil && nodes[1].latencyMs == nil && !nodes[1].online)

        let services: [ServiceState] = try m["services"].decode()
        #expect(services[0].state == .failed && services[0].sinceUnix == 1_761_700_000)
        #expect(services[1].state == .unknown)  // unknown enum value tolerated
        #expect(services[1].node.isEmpty)

        let a: Approval = try m["approval"].decode()
        #expect(a.permission == .write && a.state == .pending && a.taskID.isEmpty && a.decidedMs == 0)
        let audit: AuditEntry = try m["audit"].decode()
        #expect(audit.id == 42 && audit.detail.isEmpty && audit.approvalID.isEmpty)
        let ev: OrbitEvent = try m["event"].decode()
        #expect(ev.payload["state"] == "starting")
        let g: Glance = try m["glance"].decode()
        #expect(g.metrics == [GlanceMetric(label: "Inbox", value: "3")])
        let hit: SearchHit = try m["hit"].decode()
        #expect(hit.openInput["id"] == 1284 && hit.url.isEmpty)
        let intent: IntentDef = try m["intent"].decode()
        #expect(intent.permission == .read && !intent.internal && intent.node.isEmpty)
        #expect(intent.inputSchema["required"] == ["query"])
        let run: TaskRun = try m["run"].decode()
        #expect(run.outcome == "no_match")
        let change: ChangeInfo = try m["change"].decode()
        #expect(change.authorName == "luma")
        let status: ModelsStatus = try m["models_status"].decode()
        #expect(status.quick.available && !status.work.available)
        let edit: ConfigEdit = try m["edit"].decode()
        #expect(edit.ops == [.set(path: ["services", "paperless", "desired"], value: "stopped"), .delete(path: ["tasks", "old"])])
        #expect(try JSONValue(encoding: edit)["ops"][1] == ["op": "delete", "path": ["tasks", "old"]])
        let err: OrbitError = try m["error"].decode()
        #expect(err.code == .approvalRequired && err.approvalID == "apr-9")
    }

    @Test func jsonValueBasics() throws {
        let v = try JSONValue(parsing: #"{"result":{"items":[{"title":"a"}],"count":3}}"#)
        #expect(v.at(path: "result.items.0.title") == "a")
        #expect(v.at(path: "result.count").intValue == 3)
        #expect(v.at(path: "result.missing").isNull)
        #expect(JSONValue.number(3).compactString == "3")
        #expect(JSONValue.number(2.5).compactString == "2.5")
        #expect(OrbitEvent.glob("paperless.*", "paperless.document_added"))
        #expect(OrbitEvent.glob("*", "x"))
        #expect(!OrbitEvent.glob("web.*", "paperless.x"))
        #expect(OrbitEvent.glob("orbit.node.?nline", "orbit.node.online"))
    }

    @Test func hostParsing() {
        #expect(NodeView.host(of: "100.64.0.2:7443") == "100.64.0.2")
        #expect(NodeView.host(of: "[fd7a:115c::1]:7443") == "fd7a:115c::1")
        #expect(NodeView.host(of: "luma.tail0e1.ts.net:7443") == "luma.tail0e1.ts.net")
        #expect(NodeView.host(of: "fd7a::1") == "fd7a::1")
    }

    @Test func plainWords() throws {
        let t = try decode(TaskSpec.self, "task_spec_interval")
        #expect(t.trigger.plainWords == "Every 15 minutes")
        #expect(t.end.plainWords == "Stop after the first match")
        #expect(t.plainWords.contains("call web.fetch"))
    }
}

extension JSONValue {
    init(data: Data) throws { self = try JSONCoding.decoder.decode(JSONValue.self, from: data) }
}
