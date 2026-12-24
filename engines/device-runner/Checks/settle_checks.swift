import Foundation

// Checks of Settle.swift, which otherwise only runs on an iPhone: runner::tests compiles both for the Mac.
@main
struct SettleChecks {
    static var failures = 0

    static func check(_ condition: Bool, _ name: String) {
        if !condition {
            failures += 1
            print("FAIL \(name)")
        }
    }

    // `Settle.rest` over (second, value) steps with a clock of its own, a read taking 0.1 s.
    static func rest(_ steps: [(at: Double, value: Int?)], quiet: Double = 0.6, timeout: Double = 2.5) -> Int? {
        var clock = 0.0
        return Settle.rest(quiet: quiet, timeout: timeout, read: { () -> Int? in
            clock += 0.1
            return steps.last { $0.at <= clock }?.value ?? nil
        }, same: ==, now: { clock }, sleep: { clock += $0 })
    }

    static func main() {
        // As measured in Settings after a launch: the list lies at 699, at 743 from 0.3 s on.
        check(rest([(0, 699), (0.3, 743)]) == 743, "a row that loads late is waited for")
        check(rest([(0, 1)]) == 1, "a screen at rest is at rest")
        check(rest([(0, nil)]) == nil, "a screen that cannot be read is not at rest")
        check(rest([(0, 1), (0.5, nil), (0.7, 1)], timeout: 1) == nil, "an unreadable moment starts the wait again")
        check(rest((0..<30).map { (Double($0) * 0.2, $0) }) == nil, "a screen that keeps moving is never at rest")

        func page(_ title: String, _ labels: Set<String>, _ layout: [String]) -> Page { Page(title: title, labels: labels, layout: layout) }
        let general = page("General", ["Button About", "Button Keyboard"], ["Cell 16,380"])
        check(!general.wasLeft(for: page("General", ["Button About", "Button Keyboard"], ["Cell 0,98"])), "rows laid out anew are the same page")
        check(!general.wasLeft(for: page("", ["Button About", "Button Keyboard", "Button Wi-Fi"], [])), "two pages side by side: not left yet")
        check(general.wasLeft(for: page("Settings", ["Button About", "Button Keyboard"], ["Cell 16,380"])), "another title is another page")
        check(general.wasLeft(for: page("", ["Button Wi-Fi"], [])), "what the page said is gone")
        check(page("", [], ["a"]).wasLeft(for: page("", [], ["b"])), "a page without words goes by its layout")
        if failures > 0 { exit(1) }
        print("OK")
    }
}
