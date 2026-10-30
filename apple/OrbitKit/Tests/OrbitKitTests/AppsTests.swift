import Foundation
import Testing
@testable import OrbitKit
@testable import OrbitUI

@Suite("Apps: probe, install jobs, models")
struct AppsTests {
    let backend = MockBackend(tick: false, speed: 0.01)
    var api: OrbitAPI { OrbitAPI(backend: backend, kind: .mock) }

    @Test func probeListsOnlineNodes() async throws {
        let apps = try await api.apps()
        #expect(Set(apps.map(\.node)) == ["luma", "vps"])
        #expect(apps.first { $0.node == "luma" }?.runtimes.lmstudio.installed == true)
        #expect(apps.first { $0.node == "vps" }?.anchor == true)
    }

    @Test func mailInstallEmitsJobsAndRegistersTheApp() async throws {
        let sink = EventSink()
        _ = backend.subscribe(["apps.job"], sink.handler())
        let job = try await api.installMail(node: "vps", account: MailAccountInput(email: "me@gmail.com", password: "abcd efgh ijkl mnop"))
        #expect(job.app == .mail)
        #expect(job.steps.map(\.id) == ["binary", "service", "health", "register", "account"])
        // A second install while one runs is refused.
        await #expect(throws: OrbitError.self) { _ = try await api.installMail(node: "vps", account: nil) }
        try await waitUntil {
            sink.events.withLock { evs in evs.contains { (try? $0.payload.decode() as AppJob)?.state == .done } }
        }
        let last: AppJob = try #require(sink.events.withLock { $0.last }.flatMap { try? $0.payload.decode() })
        #expect(last.progress == 1)
        #expect(last.steps.allSatisfy { $0.state == .done })
        let cfg = try await api.config()
        #expect(cfg.adapters["mail"]?.node == "vps")
        #expect(cfg.services["mail"] != nil)
        let accounts = try await api.invoke("mail.accounts")
        #expect(accounts["accounts"].arrayValue?.count == 1)

        try await api.removeApp(.mail)
        #expect(try await api.config().adapters["mail"] == nil)
    }

    @Test func localAISwitchesRuntimeAndModels() async throws {
        let models = try await api.localModels()
        #expect(models.runtime == .lmstudio)
        #expect(models.downloaded.contains { $0.id == "google/gemma-4-26b-a4b" })
        let job = try await api.installLocalAI(node: "luma", runtime: .ollama)
        #expect(job.steps.first?.id == "download")
        try await waitUntil {
            let jobs: [AppJob] = try await api.call("apps.jobs")
            return jobs.first { $0.id == job.id }?.state == .done
        }
        let cfg = try await api.config()
        #expect(cfg.adapters["llm"]?.kind == "ollama")
        #expect(cfg.adapters["lmstudio"] == nil, "one Local AI per Orbit")
        #expect(cfg.models.quick.model == "gemma4")
    }

    @Test func dockerAppsInstallNextToPaperless() async throws {
        // The mock Orbit already runs Paperless-ngx on vps.
        await #expect(throws: OrbitError.self) { _ = try await api.installPaperless(node: "luma", PaperlessInput(password: "secret123")) }
        await #expect(throws: OrbitError.self) { _ = try await api.installZettelrobbe(node: "luma") }
        let job = try await api.installZettelrobbe(node: "vps")
        #expect(job.steps.map(\.id) == ["docker", "files", "pull", "start", "health", "register"])
        try await waitUntil {
            let jobs: [AppJob] = try await api.call("apps.jobs")
            return jobs.first { $0.id == job.id }?.state == .done
        }
        let cfg = try await api.config()
        #expect(cfg.services["zettelrobbe"]?.node == "vps")
        #expect(try await api.apps().allSatisfy { $0.docker.available })
        try await api.removeApp(.zettelrobbe)
        #expect(try await api.config().services["zettelrobbe"] == nil)
    }

    @Test func paperlessInputEncodesSnakeCase() throws {
        let v = try JSONValue(encoding: PaperlessInput(username: "me", password: "pw", ocrLanguage: "deu+eng", timeZone: "Europe/Berlin"))
        #expect(v["ocr_language"].stringValue == "deu+eng")
        #expect(v["time_zone"].stringValue == "Europe/Berlin")
    }

    @Test func jobDecodesAgentJSON() throws {
        let json = """
        {"id":"job_1","app":"llm","node":"mac","title":"Installing Local AI (LM Studio)","state":"running",
         "steps":[{"id":"runtime","title":"Find LM Studio","state":"done","detail":"LM Studio 0.4.20","progress":null},
                  {"id":"model-quick","title":"Download gemma","state":"running","detail":"7.4 of 12.0 GB","progress":0.62}],
         "progress":0.81,"message":"","started_ms":1,"updated_ms":2,"finished_ms":null}
        """
        let job = try JSONCoding.decode(AppJob.self, from: json)
        #expect(job.app == .llm)
        #expect(job.current?.id == "model-quick")
        #expect(job.current?.progress == 0.62)
        #expect(job.finishedMs == nil)
    }
}

@Suite("Apps: model defaults")
@MainActor
struct AppsModelDefaultsTests {
    @Test func prefersDownloadedModels() {
        let gb: UInt64 = 1 << 30
        let have = [
            LocalModels.Model(id: "google/gemma-4-31b-qat", title: "", sizeBytes: 18 * gb),
            LocalModels.Model(id: "qwen/qwen3.6-35b-a3b", title: "", sizeBytes: 21 * gb),
            LocalModels.Model(id: "zai-org/glm-4.7-flash", title: "", sizeBytes: 23 * gb),
            LocalModels.Model(id: "text-embedding-nomic-embed-text-v1.5", title: "", sizeBytes: 0),
        ]
        let p = InstallSheet.pickDownloaded(have)
        #expect(p.quick == "qwen/qwen3.6-35b-a3b")
        #expect(p.work == "zai-org/glm-4.7-flash")
    }
}
