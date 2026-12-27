// On-device recognition for one utterance. The gateway supplies 16 kHz mono
// PCM on stdin. This process neither opens the microphone nor saves a recording.
import AVFoundation
import Foundation
import Speech

private struct Message: Encodable {
    let event: String
    let text: String
    let confidence: Double?
}

private func emit(_ event: String, _ text: String, confidence: Double? = nil) {
    let value = Message(event: event, text: text, confidence: confidence)
    guard var data = try? JSONEncoder().encode(value) else { return }
    data.append(10)
    FileHandle.standardOutput.write(data)
}

private enum Failure: String, Error {
    case unsupported, language, audio, empty, tooLong, recognition
}

@available(macOS 26, *)
private func feed(_ stream: AsyncStream<AnalyzerInput>.Continuation) throws {
    defer { stream.finish() }
    guard let format = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 16_000,
                                     channels: 1, interleaved: false) else { throw Failure.audio }
    let input = FileHandle.standardInput
    var pending = Data()
    var size = 0
    while true {
        let data = input.availableData
        if data.isEmpty { break }
        size += data.count
        guard size <= 60 * 16_000 * 2 else { throw Failure.tooLong }
        pending.append(data)
        let bytes = pending.count & ~1
        if bytes == 0 { continue }
        let frames = AVAudioFrameCount(bytes / 2)
        guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: frames),
              let dst = buffer.int16ChannelData else { throw Failure.audio }
        buffer.frameLength = frames
        pending.withUnsafeBytes { src in
            _ = memcpy(dst.pointee, src.baseAddress!, bytes)
        }
        pending.removeFirst(bytes)
        stream.yield(AnalyzerInput(buffer: buffer))
    }
    if !pending.isEmpty || size == 0 { throw Failure.audio }
}

@available(macOS 26, *)
private func transcribe<M: SpeechModule>(
    _ module: M, text: @escaping @Sendable (M.Result) -> AttributedString
) async throws {
    let analyzer = SpeechAnalyzer(modules: [module])
    let (input, writer) = AsyncStream<AnalyzerInput>.makeStream()
    let output = Task.detached {
        var stable = ""
        var confidence: Double?
        var last = ""
        var sent = Date.distantPast
        for try await result in module.results {
            let segment = text(result)
            let value = stable + String(segment.characters)
            guard value.utf8.count <= 8192 else { throw Failure.tooLong }
            if result.isFinal {
                stable = value
                // One uncertain word can change a short interruption. Ignore
                // guessed punctuation and revisions of partial captions.
                for run in segment.runs {
                    guard let score = run.transcriptionConfidence, score.isFinite,
                          segment[run.range].characters.contains(where: { $0.isLetter || $0.isNumber })
                    else { continue }
                    confidence = min(confidence ?? score, score)
                }
            }
            // Send a replacement caption, never a second user command.
            if value != last && !value.isEmpty && (result.isFinal || -sent.timeIntervalSinceNow >= 0.08) {
                emit("partial", value)
                last = value
                sent = .now
            }
        }
        return (stable.trimmingCharacters(in: .whitespacesAndNewlines), confidence)
    }
    do {
        try await analyzer.start(inputSequence: input)
        try await Task.detached { try feed(writer) }.value
        try await analyzer.finalizeAndFinishThroughEndOfInput()
        let (result, confidence) = try await output.value
        guard !result.isEmpty else { throw Failure.empty }
        emit("final", result, confidence: confidence)
    } catch {
        writer.finish()
        output.cancel()
        await analyzer.cancelAndFinishNow()
        throw error
    }
}

@available(macOS 26, *)
private func run(language: String, check: Bool) async throws {
    let identifier = language == "auto" ? (Locale.preferredLanguages.first ?? Locale.current.identifier) : language
    let locale = Locale(identifier: identifier)
    // Use only installed languages. In particular, never fall back to network
    // dictation or initiate an asset download on receiving a microphone packet.
    if SpeechTranscriber.isAvailable,
       let selected = await SpeechTranscriber.supportedLocale(equivalentTo: locale),
       await SpeechTranscriber.installedLocales.contains(selected) {
        if check { emit("ready", selected.identifier); return }
        var preset = SpeechTranscriber.Preset.progressiveTranscription
        preset.attributeOptions.insert(.transcriptionConfidence)
        try await transcribe(SpeechTranscriber(locale: selected, preset: preset)) { $0.text }
    } else if let selected = await DictationTranscriber.supportedLocale(equivalentTo: locale),
              await DictationTranscriber.installedLocales.contains(selected) {
        if check { emit("ready", selected.identifier); return }
        var preset = DictationTranscriber.Preset.progressiveShortDictation
        preset.attributeOptions.insert(.transcriptionConfidence)
        try await transcribe(DictationTranscriber(locale: selected, preset: preset)) { $0.text }
    } else {
        throw Failure.language
    }
}

@main
private struct SpeechHelper {
    static func main() async {
        let args = CommandLine.arguments.dropFirst()
        if args.first == "--version" { print("kotodama-speech 1"); return }
        do {
            guard #available(macOS 26, *) else { throw Failure.unsupported }
            let check = args.first == "--check"
            let language = args.dropFirst(check ? 1 : 0).first ?? "auto"
            try await run(language: language, check: check)
        } catch {
            emit("error", (error as? Failure ?? .recognition).rawValue)
            exit(1)
        }
    }
}
