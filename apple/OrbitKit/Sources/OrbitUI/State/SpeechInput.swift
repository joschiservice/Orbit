import AVFoundation
import Foundation
import Observation
import Speech

/// Push-to-talk dictation with on-device recognition only (no wake word, no server).
@MainActor @Observable
public final class SpeechInput {
    public private(set) var isRecording = false
    public private(set) var transcript = ""
    public private(set) var error: String?
    public private(set) var level: Float = 0

    @ObservationIgnored private let recognizer = SFSpeechRecognizer(locale: Locale.current) ?? SFSpeechRecognizer(locale: Locale(identifier: "en-US"))
    @ObservationIgnored private var engine: AVAudioEngine?
    @ObservationIgnored private var request: SFSpeechAudioBufferRecognitionRequest?
    @ObservationIgnored private var task: SFSpeechRecognitionTask?

    public init() {}

    public var isAvailable: Bool { recognizer?.supportsOnDeviceRecognition ?? false }

    public func start() async {
        guard !isRecording else { return }
        error = nil
        transcript = ""
        guard await Self.authorize() else {
            error = "Speech recognition or microphone access is turned off in Settings."
            return
        }
        guard let recognizer, recognizer.isAvailable else { error = "Speech recognition is unavailable."; return }
        guard recognizer.supportsOnDeviceRecognition else {
            error = "On-device dictation isn't available for \(recognizer.locale.identifier). Download the language in Settings."
            return
        }
        do {
            #if os(iOS)
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.record, mode: .measurement, options: .duckOthers)
            try session.setActive(true, options: .notifyOthersOnDeactivation)
            #endif
            let engine = AVAudioEngine()
            let request = SFSpeechAudioBufferRecognitionRequest()
            request.requiresOnDeviceRecognition = true
            request.shouldReportPartialResults = true
            request.addsPunctuation = true
            let input = engine.inputNode
            let format = input.outputFormat(forBus: 0)
            input.installTap(onBus: 0, bufferSize: 1024, format: format) { [weak self] buffer, _ in
                request.append(buffer)
                let level = Self.rms(buffer)
                Task { @MainActor in self?.level = level }
            }
            engine.prepare()
            try engine.start()
            self.engine = engine
            self.request = request
            isRecording = true
            task = recognizer.recognitionTask(with: request) { [weak self] result, err in
                let text = result?.bestTranscription.formattedString
                let final = result?.isFinal ?? false
                let message = err?.localizedDescription
                Task { @MainActor in
                    guard let self else { return }
                    if let text { self.transcript = text }
                    if final || message != nil { self.finish() }
                }
            }
        } catch {
            self.error = error.localizedDescription
            finish()
        }
    }

    /// Stops listening; the final transcript stays in `transcript`.
    public func stop() {
        request?.endAudio()
        finish()
    }

    private func finish() {
        engine?.stop()
        engine?.inputNode.removeTap(onBus: 0)
        engine = nil
        request = nil
        task?.finish()
        task = nil
        isRecording = false
        level = 0
        #if os(iOS)
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        #endif
    }

    nonisolated private static func rms(_ buffer: AVAudioPCMBuffer) -> Float {
        guard let data = buffer.floatChannelData?[0], buffer.frameLength > 0 else { return 0 }
        var sum: Float = 0
        for i in 0..<Int(buffer.frameLength) { sum += data[i] * data[i] }
        return min(1, sqrt(sum / Float(buffer.frameLength)) * 8)
    }

    private static func authorize() async -> Bool {
        let speech = await withCheckedContinuation { (c: CheckedContinuation<Bool, Never>) in
            SFSpeechRecognizer.requestAuthorization { c.resume(returning: $0 == .authorized) }
        }
        guard speech else { return false }
        #if os(iOS)
        return await AVAudioApplication.requestRecordPermission()
        #else
        return await AVCaptureDevice.requestAccess(for: .audio)
        #endif
    }
}
