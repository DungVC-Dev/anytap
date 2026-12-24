import UIKit
import Vision
import XCTest

// What is written on the screen, read from its picture.
enum ScreenText {
    struct Line {
        let text: String
        let frame: CGRect
    }

    struct Wanted {
        let text: String
        let isPart: Bool

        init?(_ action: [String: Any]) {
            guard let text = (action["text"] ?? action["text_contains"]) as? String, !text.isEmpty else { return nil }
            self.text = text
            isPart = action["text"] == nil
        }

        func matches(_ line: String) -> Bool {
            isPart ? line.localizedCaseInsensitiveContains(text) : line.caseInsensitiveCompare(text) == .orderedSame
        }
    }

    // Top first, in the points of `bounds`.
    static func lines(_ image: UIImage, in bounds: CGRect) throws -> [Line] {
        guard let picture = image.cgImage else { return [] }
        let request = VNRecognizeTextRequest()
        let known = (try? request.supportedRecognitionLanguages()) ?? []
        request.recognitionLanguages = ["en-US", "vi-VT"].filter(known.contains)
        request.usesLanguageCorrection = false
        let turned: [UIImage.Orientation: CGImagePropertyOrientation] = [.down: .down, .left: .left, .right: .right]
        try VNImageRequestHandler(cgImage: picture, orientation: turned[image.imageOrientation] ?? .up).perform([request])
        return (request.results ?? []).compactMap { seen in
            guard let best = seen.topCandidates(1).first else { return nil }
            let box = seen.boundingBox  // parts of the picture, up from its bottom
            return Line(text: best.string, frame: CGRect(x: bounds.minX + box.minX * bounds.width,
                                                         y: bounds.minY + (1 - box.maxY) * bounds.height,
                                                         width: box.width * bounds.width, height: box.height * bounds.height))
        }.sorted { ($0.frame.minY, $0.frame.minX) < ($1.frame.minY, $1.frame.minX) }
    }

    // One screen, upright, all of it the app's: its points are the screen's. Not so on an iPad, or a foldable's
    // squarer displays.
    static func isUprightPhone(_ app: XCUIApplication?, _ bounds: CGRect) -> Bool {
        guard !bounds.isInfinite, bounds.origin == .zero, bounds.height > bounds.width * 1.7,
              UIDevice.current.model.hasPrefix("iPhone"), let app else { return false }
        let orientation = NSSelectorFromString("interfaceOrientation")
        guard app.responds(to: orientation) else { return false }
        return (app.value(forKey: "interfaceOrientation") as? Int) == 1
    }
}
