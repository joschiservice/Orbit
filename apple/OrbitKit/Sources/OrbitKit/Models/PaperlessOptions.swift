import Foundation

/// Choices for the Paperless-ngx install sheet.
public enum PaperlessOptions {
    /// A Tesseract OCR language (`PAPERLESS_OCR_LANGUAGE` code).
    public struct Language: Hashable, Sendable, Identifiable {
        public let code: String
        public let name: String
        public var id: String { code }
        /// Shipped with the Paperless-ngx image; others download on the first start.
        public var builtIn: Bool { PaperlessOptions.builtInOCR.contains(code) }
    }

    public static let builtInOCR: Set<String> = ["eng", "deu", "fra", "ita", "spa"]

    /// Tesseract's languages (tessdata), by English name.
    public static let languages: [Language] = [
        ("afr", "Afrikaans"), ("amh", "Amharic"), ("ara", "Arabic"), ("asm", "Assamese"), ("aze", "Azerbaijani"),
        ("aze_cyrl", "Azerbaijani (Cyrillic)"), ("bel", "Belarusian"), ("ben", "Bengali"), ("bod", "Tibetan"),
        ("bos", "Bosnian"), ("bre", "Breton"), ("bul", "Bulgarian"), ("cat", "Catalan"), ("ceb", "Cebuano"),
        ("ces", "Czech"), ("chi_sim", "Chinese (Simplified)"), ("chi_tra", "Chinese (Traditional)"), ("chr", "Cherokee"),
        ("cos", "Corsican"), ("cym", "Welsh"), ("dan", "Danish"), ("deu", "German"), ("deu_latf", "German (Fraktur)"),
        ("div", "Dhivehi"), ("dzo", "Dzongkha"), ("ell", "Greek"), ("eng", "English"), ("enm", "English (Middle)"),
        ("epo", "Esperanto"), ("est", "Estonian"), ("eus", "Basque"), ("fao", "Faroese"), ("fas", "Persian"),
        ("fil", "Filipino"), ("fin", "Finnish"), ("fra", "French"), ("frm", "French (Middle)"), ("fry", "Frisian (Western)"),
        ("gla", "Scottish Gaelic"), ("gle", "Irish"), ("glg", "Galician"), ("grc", "Greek (Ancient)"), ("guj", "Gujarati"),
        ("hat", "Haitian Creole"), ("heb", "Hebrew"), ("hin", "Hindi"), ("hrv", "Croatian"), ("hun", "Hungarian"),
        ("hye", "Armenian"), ("iku", "Inuktitut"), ("ind", "Indonesian"), ("isl", "Icelandic"), ("ita", "Italian"),
        ("ita_old", "Italian (Old)"), ("jav", "Javanese"), ("jpn", "Japanese"), ("jpn_vert", "Japanese (vertical)"),
        ("kan", "Kannada"), ("kat", "Georgian"), ("kaz", "Kazakh"), ("khm", "Khmer"), ("kir", "Kyrgyz"),
        ("kmr", "Kurdish (Kurmanji)"), ("kor", "Korean"), ("kor_vert", "Korean (vertical)"), ("lao", "Lao"),
        ("lat", "Latin"), ("lav", "Latvian"), ("lit", "Lithuanian"), ("ltz", "Luxembourgish"), ("mal", "Malayalam"),
        ("mar", "Marathi"), ("mkd", "Macedonian"), ("mlt", "Maltese"), ("mon", "Mongolian"), ("mri", "Maori"),
        ("msa", "Malay"), ("mya", "Burmese"), ("nep", "Nepali"), ("nld", "Dutch"), ("nor", "Norwegian"),
        ("oci", "Occitan"), ("ori", "Odia"), ("pan", "Punjabi"), ("pol", "Polish"), ("por", "Portuguese"),
        ("pus", "Pashto"), ("que", "Quechua"), ("ron", "Romanian"), ("rus", "Russian"), ("san", "Sanskrit"),
        ("sin", "Sinhala"), ("slk", "Slovak"), ("slv", "Slovenian"), ("snd", "Sindhi"), ("spa", "Spanish"),
        ("spa_old", "Spanish (Old)"), ("sqi", "Albanian"), ("srp", "Serbian"), ("srp_latn", "Serbian (Latin)"),
        ("sun", "Sundanese"), ("swa", "Swahili"), ("swe", "Swedish"), ("syr", "Syriac"), ("tam", "Tamil"),
        ("tat", "Tatar"), ("tel", "Telugu"), ("tgk", "Tajik"), ("tha", "Thai"), ("tir", "Tigrinya"), ("ton", "Tongan"),
        ("tur", "Turkish"), ("uig", "Uyghur"), ("ukr", "Ukrainian"), ("urd", "Urdu"), ("uzb", "Uzbek"),
        ("uzb_cyrl", "Uzbek (Cyrillic)"), ("vie", "Vietnamese"), ("yid", "Yiddish"), ("yor", "Yoruba"),
    ].map { Language(code: $0.0, name: $0.1) }.sorted { $0.name < $1.name }

    public static func language(_ code: String) -> Language? { languages.first { $0.code == code } }

    /// `deu+eng` → `["deu", "eng"]`.
    public static func codes(_ value: String) -> [String] {
        value.split(whereSeparator: { "+, ".contains($0) }).map(String.init)
    }

    /// Names for a `deu+eng` value ("German, English"); unknown codes as they are.
    public static func languageNames(_ value: String) -> String {
        codes(value).map { language($0)?.name ?? $0 }.joined(separator: ", ")
    }

    /// Tesseract code for the device language plus English.
    public static var defaultOCR: String {
        let iso1 = Locale.current.language.languageCode?.identifier ?? "en"
        let english = Locale(identifier: "en")
        guard iso1 != "en", let name = english.localizedString(forLanguageCode: iso1),
              let lang = languages.first(where: { $0.name == name }) else { return "eng" }
        return "\(lang.code)+eng"
    }

    /// A time zone with its current offset.
    public struct Zone: Hashable, Sendable, Identifiable {
        public let id: String
        public init(id: String) { self.id = id }
        /// "Europe/Berlin" → "Berlin"
        public var city: String { id.split(separator: "/").last.map { $0.replacingOccurrences(of: "_", with: " ") } ?? id }
        public var region: String { id.contains("/") ? String(id.split(separator: "/").first!) : "" }
        /// "UTC+1", "UTC−3:30", "UTC"
        public var offset: String {
            let secs = TimeZone(identifier: id)?.secondsFromGMT() ?? 0
            if secs == 0 { return "UTC" }
            let h = abs(secs) / 3600, m = abs(secs) % 3600 / 60
            return "UTC\(secs < 0 ? "−" : "+")\(h)\(m > 0 ? String(format: ":%02d", m) : "")"
        }
    }

    public static let zones: [Zone] = TimeZone.knownTimeZoneIdentifiers.sorted().map { Zone(id: $0) }

    /// Case- and accent-insensitive match on any of `fields`; an empty query matches.
    public static func matches(_ query: String, _ fields: [String]) -> Bool {
        let q = query.trimmingCharacters(in: .whitespaces)
        guard !q.isEmpty else { return true }
        let words = q.split(separator: " ").map(String.init)
        let hay = fields.joined(separator: " ").replacingOccurrences(of: "_", with: " ")
        return words.allSatisfy { hay.range(of: $0, options: [.caseInsensitive, .diacriticInsensitive]) != nil }
    }
}
