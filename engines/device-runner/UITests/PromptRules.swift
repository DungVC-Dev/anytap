import Foundation

// Which button the runner taps on a permission prompt. `optional_permission_labels` holds
// bare button labels and rules {"title_contains": …, "tap": …}. A rule whose title matches
// owns the prompt: when its button is missing nothing is tapped, so a bare "Don’t Allow"
// never answers a prompt a rule was written for. Bare labels answer in the order they are
// declared. Mirrors prompt_choice in the Simulator engine (src/simulator).
enum PromptRules {
    // iOS writes "Don’t Allow", people and agents type "Don't Allow"; Russian has a space that does not break. As folded in
    // src/screen.rs.
    static func folded(_ text: String) -> String {
        [("[’‘]", "'"), ("[“”]", "\""), ("[\u{2010}\u{2011}]", "-"), ("…", "..."),
         ("[\u{200b}-\u{200f}\u{202a}-\u{202e}\u{2060}-\u{2069}\u{ad}\u{feff}]", ""), ("[\\s\\p{Z}]", " ")]
            .reduce(text.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()) {
                $0.replacingOccurrences(of: $1.0, with: $1.1, options: .regularExpression)
            }
    }

    // The button as the prompt writes it.
    static func shown(_ label: String, in buttons: [String]) -> String? {
        buttons.first { folded($0) == folded(label) }
    }

    // The words of iOS for "allow" and "deny", which come with the request (prompts_for_runner in src/guard.rs).
    private static func words(_ list: String, _ entries: [Any]) -> [String] {
        entries.lazy.compactMap { (($0 as? [String: Any])?["words"] as? [String: Any])?[list] as? [String] }.first ?? []
    }

    // "allow" or "deny" for the prompt called `title`: a rule for it goes before the word that stands alone.
    static func intent(title: String, entries: [Any]) -> String? {
        let intent = { (value: Any?) in (value as? String).flatMap { ["allow", "deny"].contains($0) ? $0 : nil } }
        let rules = entries.compactMap { $0 as? [String: Any] }.filter {
            ($0["title_contains"] as? String).map { folded(title).contains(folded($0)) } ?? false
        }
        if !rules.isEmpty { return rules.lazy.compactMap { intent($0["tap"]) }.first }
        return entries.lazy.compactMap { intent($0) ?? intent(($0 as? [String: Any])?["answer"]) }.first
    }

    // The button for "allow" or "deny" on a system prompt, as prompt_answer in src/screen.rs. None when no button refuses or
    // allows a part: that is no permission prompt.
    static func answer(title: String, buttons: [(label: String, id: String)], entries: [Any]) -> String? {
        guard let answer = intent(title: title, entries: entries) else { return nil }
        let labels = buttons.map(\.label)
        let written = { (list: String) in words(list, entries).lazy.compactMap { shown($0, in: labels) }.first }
        let deny = buttons.first(where: { $0.id.hasSuffix("-deny-button") })?.label ?? written("deny")
        if answer == "deny" { return deny }
        guard deny != nil || written("partial") != nil else { return nil }
        return written("allow").flatMap { $0 == deny ? nil : $0 }
    }

    // Whether the button is the "Continue" of the prompt for contacts, which opens a sheet of its own.
    static func opensContacts(_ label: String, entries: [Any]) -> Bool {
        words("contacts", entries).contains { folded($0) == folded(label) }
    }

    static func choice(title: String, buttons: [String], entries: [Any]) -> String? {
        var owned = false
        for case let rule as [String: Any] in entries {
            guard let fragment = rule["title_contains"] as? String,
                  folded(title).range(of: folded(fragment), options: .caseInsensitive) != nil else { continue }
            owned = true
            if let tap = rule["tap"] as? String, let button = shown(tap, in: buttons) { return button }
        }
        if owned { return nil }
        return entries.lazy.compactMap { $0 as? String }.compactMap { shown($0, in: buttons) }.first
    }
}
