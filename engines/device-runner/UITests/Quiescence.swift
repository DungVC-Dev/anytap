import ObjectiveC
import XCTest

// XCUITest waits for the app to go idle before and after every event; a screen that
// animates forever (a GIF, a ticking clock) makes each tap pay the whole idle timeout,
// measured at 2.4 s per tap on an app with an animated dashboard. WebDriverAgent avoids this by swizzling the
// private wait on XCUIApplicationProcess; flows opt in with `setup.wait_for_idle: false`
// (or `--no-idle-wait` on `anytap runner do`) and rely on their own selector waits.
// The selectors are looked up at runtime, so an Xcode that renames them simply keeps
// waiting: `disable()` then returns false and nothing else changes.
enum Quiescence {
    // Every idle wait XCTest has, by class. The one on XCAXClient_iOS waits for all apps in front, so
    // SpringBoard's banner or Notification Center held up an event in another app.
    static let waits: [(owner: String, selectors: [String])] = [
        ("XCUIApplicationProcess", ["waitForQuiescenceIncludingAnimationsIdle:",
                                    "waitForQuiescenceIncludingAnimationsIdle:isPreEvent:",
                                    "waitForQuiescenceIncludingAnimationsIdle:usingActivity:isPreEvent:"]),
        ("XCAXClient_iOS", ["waitForQuiescenceOnAllForegroundApplicationsAsPreEvent:"]),
        ("XCUIApplication", ["_waitForQuiescence", "_waitForQuiescenceAsPreEvent:"]),
    ]

    private static var originals: [(Method, IMP)] = []

    // True while the wait is switched off: taps and launches then settle on their own.
    static var isActive: Bool { !originals.isEmpty }

    @discardableResult
    static func disable() -> Bool {
        guard originals.isEmpty else { return true }
        // The arguments (flags and an activity) come in registers, so a block that takes none may ignore them.
        let nothing: @convention(block) (AnyObject) -> Void = { _ in }
        for wait in waits {
            guard let owner = NSClassFromString(wait.owner) else { continue }
            for selector in wait.selectors {
                // One that returns a value is another method than the one known here: it stays.
                guard let method = class_getInstanceMethod(owner, NSSelectorFromString(selector)),
                      returnsNothing(method) else { continue }
                originals.append((method, method_setImplementation(method, imp_implementationWithBlock(nothing))))
            }
        }
        return !originals.isEmpty
    }

    private static func returnsNothing(_ method: Method) -> Bool {
        let type = method_copyReturnType(method)
        defer { free(type) }
        return type.pointee == CChar(UInt8(ascii: "v"))
    }

    static func restore() {
        for (method, original) in originals {
            method_setImplementation(method, original)
        }
        originals = []
    }
}
