
import AVFoundation
import AppKit
let args = CommandLine.arguments
if args[1] == "duration" {
    for raw in args[2...] {
        let asset = AVURLAsset(url: URL(fileURLWithPath: raw))
        print(CMTimeGetSeconds(asset.duration))
    }
    exit(0)
}
let asset = AVURLAsset(url: URL(fileURLWithPath: args[1]))
let out = args[2]
let gen = AVAssetImageGenerator(asset: asset)
gen.appliesPreferredTrackTransform = true
gen.requestedTimeToleranceBefore = .zero
gen.requestedTimeToleranceAfter = CMTime(seconds: 0.2, preferredTimescale: 600)
gen.maximumSize = CGSize(width: 402, height: 900)
for raw in args[3...] {
    guard let t = Double(raw) else { continue }
    guard let cg = try? gen.copyCGImage(at: CMTime(seconds: t, preferredTimescale: 600), actualTime: nil) else { continue }
    let rep = NSBitmapImageRep(cgImage: cg)
    try? rep.representation(using: .png, properties: [:])?.write(to: URL(fileURLWithPath: "\(out)/\(raw).png"))
}
