// VoxKite meeting ASR sidecar: streaming Nemotron Unified 0.6B (FluidAudio,
// encoder 70_2_5, int8) per decision.meeting-realtime-stt.
//
// stdin:  raw little-endian Float32 PCM, mono, 16 kHz. EOF ends the stream.
// stdout: JSON lines — {"type":"ready"},
//         {"type":"word","text","start","end","join"} per finalized piece,
//         {"type":"done"}, or {"type":"error","message"}.
// usage:  meeting-asr --language <ru|en|auto>
//
// Pieces are sub-word tokens, emitted the moment the decoder finalizes them.
// `join: true` means the piece continues the previous one ("спо" + "льзовать").
// Waiting for a whole word instead would hold every word until the next one
// starts, adding ~0.4 s to a 0.5 s pipeline; readers join pieces instead.
import AVFoundation
import FluidAudio
import Foundation

struct Out: Encodable {
    let type: String
    var text: String? = nil
    var start: Double? = nil
    var end: Double? = nil
    var join: Bool? = nil
    var message: String? = nil
}

let encoder = JSONEncoder()
func emit(_ o: Out) {
    var data = try! encoder.encode(o)
    data.append(0x0A)
    FileHandle.standardOutput.write(data)
}

func fail(_ message: String) -> Never {
    emit(Out(type: "error", message: message))
    exit(1)
}

var langArg = "auto"
var it = CommandLine.arguments.dropFirst().makeIterator()
while let a = it.next() {
    if a == "--language", let v = it.next() { langArg = v } else { fail("unknown argument \(a)") }
}
guard let lang = NemotronUnifiedLanguage(rawValue: langArg) else { fail("unsupported language \(langArg)") }

let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 16000, channels: 1, interleaved: false)!
func makeBuffer(_ s: [Float]) -> AVAudioPCMBuffer {
    let buf = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(s.count))!
    buf.frameLength = AVAudioFrameCount(s.count)
    s.withUnsafeBufferPointer { src in buf.floatChannelData![0].update(from: src.baseAddress!, count: s.count) }
    return buf
}

// stdin reader thread -> async stream of sample chunks.
let (chunks, continuation) = AsyncStream<[Float]>.makeStream()
let reader = Thread {
    var rest = Data()
    while true {
        let data = FileHandle.standardInput.availableData
        if data.isEmpty { break }
        rest.append(data)
        let usable = rest.count - rest.count % 4
        if usable == 0 { continue }
        let samples: [Float] = rest.prefix(usable).withUnsafeBytes { raw in
            Array(raw.bindMemory(to: Float.self))
        }
        rest.removeFirst(usable)
        continuation.yield(samples)
    }
    continuation.finish()
}

// @s5d:decision decision.meeting-realtime-stt
let config = UnifiedConfig(leftFrames: 70, chunkFrames: 2, rightFrames: 5, family: .nemotronMultilingual(lang))
let asr = StreamingUnifiedAsrManager(config: config, encoderPrecision: .int8)
do {
    try await asr.loadModels()
} catch {
    fail("model load failed: \(error)")
}
emit(Out(type: "ready"))
reader.start()

var first = true
@MainActor func drainTokens() async {
    for tok in await asr.consumeTokenTimings() {
        let t = tok.token
        if t.isEmpty || t == "<blank>" || t == "<pad>" { continue }
        let boundary = t.hasPrefix("▁") || t.hasPrefix(" ")
        let text = t.replacingOccurrences(of: "▁", with: " ").trimmingCharacters(in: .whitespaces)
        if text.isEmpty { continue }
        emit(Out(type: "word", text: text, start: tok.startTime, end: tok.endTime, join: !boundary && !first))
        first = false
    }
}

do {
    for await samples in chunks {
        try await asr.appendAudio(makeBuffer(samples))
        try await asr.processBufferedAudio()
        await drainTokens()
    }
    _ = try await asr.finish()
    await drainTokens()
    emit(Out(type: "done"))
} catch {
    fail("transcription failed: \(error)")
}
