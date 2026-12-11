
import AVFoundation
// shrink <in> <out> <longSide> <kbps>: H.264 MP4, aspect kept, never upscaled, no audio.
let args = CommandLine.arguments
guard args.count == 5, let longSide = Double(args[3]), let kbps = Int(args[4]) else {
    FileHandle.standardError.write("usage: shrink <in> <out> <longSide> <kbps>\n".data(using: .utf8)!)
    exit(2)
}
let source = AVURLAsset(url: URL(fileURLWithPath: args[1]))
let target = URL(fileURLWithPath: args[2])
try? FileManager.default.removeItem(at: target)
guard let track = source.tracks(withMediaType: .video).first else {
    FileHandle.standardError.write("no video track\n".data(using: .utf8)!)
    exit(1)
}
let natural = track.naturalSize
let scale = min(1, longSide / max(natural.width, natural.height))
let width = Int((natural.width * scale / 2).rounded()) * 2
let height = Int((natural.height * scale / 2).rounded()) * 2
do {
    let reader = try AVAssetReader(asset: source)
    let output = AVAssetReaderTrackOutput(track: track, outputSettings: [
        kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
    ])
    output.alwaysCopiesSampleData = false
    reader.add(output)
    let writer = try AVAssetWriter(outputURL: target, fileType: .mp4)
    let input = AVAssetWriterInput(mediaType: .video, outputSettings: [
        AVVideoCodecKey: AVVideoCodecType.h264,
        AVVideoWidthKey: width,
        AVVideoHeightKey: height,
        AVVideoScalingModeKey: AVVideoScalingModeResizeAspect,
        AVVideoCompressionPropertiesKey: [
            AVVideoAverageBitRateKey: kbps * 1000,
            AVVideoProfileLevelKey: AVVideoProfileLevelH264HighAutoLevel,
        ],
    ])
    input.expectsMediaDataInRealTime = false
    input.transform = track.preferredTransform
    writer.add(input)
    guard reader.startReading(), writer.startWriting() else {
        FileHandle.standardError.write("cannot start: \(reader.error ?? writer.error as Any)\n".data(using: .utf8)!)
        exit(1)
    }
    var started = false
    while let sample = output.copyNextSampleBuffer() {
        if !started {
            writer.startSession(atSourceTime: CMSampleBufferGetPresentationTimeStamp(sample))
            started = true
        }
        while !input.isReadyForMoreMediaData { usleep(2000) }
        if !input.append(sample) { break }
    }
    input.markAsFinished()
    let done = DispatchSemaphore(value: 0)
    writer.finishWriting { done.signal() }
    done.wait()
    guard started, reader.status == .completed, writer.status == .completed else {
        FileHandle.standardError.write("failed: \(reader.error ?? writer.error as Any)\n".data(using: .utf8)!)
        exit(1)
    }
    print("\(width)x\(height)")
} catch {
    FileHandle.standardError.write("failed: \(error)\n".data(using: .utf8)!)
    exit(1)
}
