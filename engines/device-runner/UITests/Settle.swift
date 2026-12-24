import Foundation

// With XCUITest's idle wait switched off nothing waits for a push, a sheet or a launch to
// finish animating, so the runner reads the screen until two reads in a row agree.
enum Settle {
    // Reads until a read agrees with the one before it (the first read is compared with
    // `first`), or until `timeout` passes; returns the last value read.
    static func stable<T>(
        first: T,
        timeout: Double,
        interval: Double = 0.1,
        read: () -> T,
        same: (T, T) -> Bool,
        now: () -> Double = { Date().timeIntervalSinceReferenceDate },
        sleep: (Double) -> Void = { Thread.sleep(forTimeInterval: $0) }
    ) -> T {
        let deadline = now() + timeout
        var previous = first
        while true {
            let current = read()
            if same(previous, current) || now() >= deadline { return current }
            previous = current
            sleep(interval)
        }
    }

    // Reads until nothing changed for `quiet` seconds, or gives nil once `timeout` has passed: what was
    // read last is then not at rest. Two reads in a row can agree while a late row is still to come; an
    // unreadable screen (nil) never counts as rest.
    static func rest<T>(
        quiet: Double,
        timeout: Double,
        interval: Double = 0.1,
        read: () -> T?,
        same: (T, T) -> Bool,
        now: () -> Double = { Date().timeIntervalSinceReferenceDate },
        sleep: (Double) -> Void = { Thread.sleep(forTimeInterval: $0) }
    ) -> T? {
        let deadline = now() + timeout
        var kept: (value: T, since: Double)?
        while true {
            let started = now()
            if let current = read() {
                if let held = kept, same(held.value, current) {
                    if started - held.since >= quiet { return current }
                } else {
                    kept = (current, started)
                }
            } else {
                kept = nil
            }
            if now() >= deadline { return nil }
            sleep(interval)
        }
    }

    enum Seen<T> { case found(T), notFound, unreadable }

    // Reads until `matches`, or until `timeout` passes. `read` gives nil when the screen could not be
    // read: that says nothing about what is on it, so it never matches, not even "it is gone".
    // `.unreadable`: no read worked.
    static func until<T>(
        timeout: Double,
        interval: Double = 0.2,
        read: () -> T?,
        matches: (T) -> Bool,
        now: () -> Double = { Date().timeIntervalSinceReferenceDate },
        sleep: (Double) -> Void = { Thread.sleep(forTimeInterval: $0) }
    ) -> Seen<T> {
        let deadline = now() + timeout
        var wasRead = false
        while true {
            let current = read()
            if current != nil { wasRead = true }
            if let current, matches(current) { return .found(current) }
            sleep(interval)
            if now() >= deadline { return wasRead ? .notFound : .unreadable }
        }
    }
}

// Which page a screen shows, apart from where its parts lie: rows still being laid out, or a page that gave
// way to a swipe and sprang back, move every frame and are the same page.
struct Page: Equatable {
    let title: String
    let labels: Set<String>
    let layout: [String]

    static func == (lhs: Page, rhs: Page) -> Bool { lhs.title == rhs.title && lhs.labels == rhs.labels }

    // Another title, or something this page said is gone. Only a page that says nothing goes by its layout.
    func wasLeft(for other: Page) -> Bool {
        if !title.isEmpty, !other.title.isEmpty, title != other.title { return true }
        if labels.isEmpty { return layout != other.layout }
        return !labels.isSubset(of: other.labels)
    }
}
