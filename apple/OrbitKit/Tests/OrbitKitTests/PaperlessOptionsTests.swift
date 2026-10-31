import Foundation
import Testing
@testable import OrbitKit

@Suite("Paperless install options")
struct PaperlessOptionsTests {
    @Test func languages() {
        #expect(PaperlessOptions.languages.count > 100)
        #expect(Set(PaperlessOptions.languages.map(\.code)).count == PaperlessOptions.languages.count)
        #expect(PaperlessOptions.languages.map(\.name) == PaperlessOptions.languages.map(\.name).sorted())
        #expect(PaperlessOptions.codes("deu+eng") == ["deu", "eng"])
        #expect(PaperlessOptions.languageNames("deu+chi_sim+xyz") == "German, Chinese (Simplified), xyz")
        #expect(PaperlessOptions.language("deu")?.builtIn == true)
        #expect(PaperlessOptions.language("pol")?.builtIn == false)
        let ocr = PaperlessOptions.defaultOCR
        #expect(ocr == "eng" || (ocr.hasSuffix("+eng") && PaperlessOptions.language(String(ocr.dropLast(4))) != nil))
    }

    @Test func search() {
        let names = { (q: String) in PaperlessOptions.languages.filter { PaperlessOptions.matches(q, [$0.name, $0.code]) }.map(\.code) }
        #expect(names("germ").contains("deu"))
        #expect(names("chi sim") == ["chi_sim"])
        #expect(names("SLOV").sorted() == ["slk", "slv"])
        #expect(PaperlessOptions.matches("", ["anything"]))
        #expect(PaperlessOptions.matches("sao paulo", ["America/Sao_Paulo"]))
        #expect(PaperlessOptions.matches("são", ["America/Sao_Paulo"]))
    }

    @Test func zones() {
        #expect(PaperlessOptions.zones.contains { $0.id == "Europe/Berlin" })
        let kolkata = PaperlessOptions.Zone(id: "Asia/Kolkata")
        #expect(kolkata.offset == "UTC+5:30" && kolkata.city == "Kolkata" && kolkata.region == "Asia")
        #expect(PaperlessOptions.Zone(id: "America/Argentina/Buenos_Aires").city == "Buenos Aires")
        #expect(PaperlessOptions.Zone(id: "UTC").offset == "UTC")
    }
}
