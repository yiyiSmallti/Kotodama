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

// Private pipe for spoken replies. No audio device, temporary file or shell.
// Send a fixed preamble so that a mixed install cannot play error JSON as PCM.
private final class VoicePipe {
    private var rate: UInt32?
    private let output = FileHandle.standardOutput

    func write(_ buffer: AVAudioBuffer) -> Bool {
        guard let pcm = buffer as? AVAudioPCMBuffer else { exit(1) }
        if pcm.frameLength == 0 { return true }
        let format = pcm.format
        guard format.channelCount == 1, let hz = UInt32(exactly: format.sampleRate),
              (8000...96000).contains(hz), hz % 10 == 0,
              rate == nil || rate == hz else { exit(1) }
        if rate == nil {
            rate = hz
            var le = hz.littleEndian
            output.write(Data("KTV1".utf8) + Data(bytes: &le, count: 4))
        }
        let count = Int(pcm.frameLength)
        if let samples = pcm.floatChannelData?[0] {
            let words = (0..<count).map { i -> Int16 in
                let x = samples[i]
                return x.isFinite ? Int16(max(-1, min(1, x)) * 32767).littleEndian : 0
            }
            words.withUnsafeBytes { output.write(Data($0)) }
        } else if let samples = pcm.int16ChannelData?[0] {
            output.write(Data(bytes: samples, count: count * 2))
        } else {
            exit(1)
        }
        return false
    }
}

@MainActor
private func synthesize(language: String) async throws {
    guard ["zh-CN", "zh-TW", "en-US"].contains(language),
          let voice = AVSpeechSynthesisVoice(language: language) else { throw Failure.language }
    let synthesizer = AVSpeechSynthesizer()
    // Warm the selected voice while the model works. Discard every warm-up
    // buffer. No synthesizer calls speak(), including on failure or timeout.
    let primer = AVSpeechUtterance(string: language == "en-US" ? "Hi" : "好")
    primer.voice = voice
    await withCheckedContinuation { finished in
        synthesizer.write(primer) { buffer in
            if (buffer as? AVAudioPCMBuffer)?.frameLength == 0 { finished.resume() }
        }
    }
    var data = Data()
    while let chunk = try FileHandle.standardInput.read(upToCount: 8193 - data.count), !chunk.isEmpty {
        data.append(chunk)
        guard data.count <= 8192 else { throw Failure.tooLong }
    }
    guard let text = String(data: data, encoding: .utf8),
          !text.isEmpty else { throw Failure.empty }
    let utterance = AVSpeechUtterance(string: text)
    utterance.voice = voice
    let pipe = VoicePipe()
    await withCheckedContinuation { finished in
        synthesizer.write(utterance) { buffer in
            if pipe.write(buffer) { finished.resume() }
        }
    }
    withExtendedLifetime(synthesizer) {}
}

@main
private struct SpeechHelper {
    static func main() async {
        let args = CommandLine.arguments.dropFirst()
        if args.first == "--version" { print("kotodama-speech 1"); return }
        if args.first == "--synthesize" {
            // Never write JSON on the PCM pipe, even on failure.
            do { try await synthesize(language: args.dropFirst().first ?? "") }
            catch { exit(1) }
            return
        }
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
