# anytap

Let your AI agent test an app on **any phone**: say what to check, get PASS/FAIL and screenshots.

| Test on | Needs |
|---|---|
| Android phone or emulator (Android 10+) | `adb` |
| iPhone (iOS 27+, USB) | nothing: no Xcode, no signing, no app installed on it |
| iOS Simulator, iPhone Duo, CarPlay, older iPhones | Xcode and Python 3, because Apple ships those with Xcode |

Apple silicon Macs.

## Install

As a plugin (the program is inside it):

```bash
# Claude Code
claude plugin marketplace add DungVC-Dev/anytap && claude plugin install anytap@anytap
# Codex
codex plugin marketplace add DungVC-Dev/anytap && codex plugin add anytap@anytap
```

Antigravity, Gemini CLI, Cursor, or all of them at once: clone this repository and run `bin/anytap setup`. Use
one way per agent.
Then start a new session.

- **Android:** `brew install --cask android-platform-tools`, turn on Developer options › USB debugging, accept the Mac.
- **iPhone:** plug it in, trust the Mac, turn on Settings › Privacy & Security › Developer Mode.

The first iPhone run may download Apple's developer disk image (over 100 MB, from the
[doronz88/DeveloperDiskImage](https://github.com/doronz88/DeveloperDiskImage) mirror; the iPhone accepts it only
with Apple's signature).

## Use

Ask your agent:

> Open Settings on my Android phone, go to Connections and take a screenshot.

> Run the login flow on every phone that is plugged in.

It answers:

```text
PASS task=login device=SM-S931B total=2.6s artifacts=file:///…/build/anytap/login/
```

Or by hand:

```bash
anytap flow.json --device all
anytap do '[{"type":"launch"},{"type":"tap_label","label":"General"}]' --app com.apple.Preferences
```

<details>
<summary>A flow for both iPhone and Android</summary>

```json
{
  "version": 1,
  "name": "about",
  "app": {"ios": "com.apple.Preferences", "android": "com.android.settings"},
  "actions": [
    {"type": "tap_label", "label": "General", "on": "ios"},
    {"type": "scroll_to", "label": "About phone", "on": "android"},
    {"type": "tap_first", "label_contains": "About"},
    {"type": "screenshot", "name": "about"}
  ]
}
```
</details>

## Features

| | Android | iPhone | Simulator, CarPlay (Xcode) |
|---|:---:|:---:|:---:|
| Tap, type, swipe, scroll, assert, screenshot | ✓ | ✓ | ✓ |
| Typing beyond a US keyboard (Vietnamese…) | ✓ | not yet | ✓ |
| Several phones at once | ✓ | ✓ | |
| PR evidence: captioned sheet on the Desktop | ✓ | ✓ | ✓ |
| App log (`--log`), Amplitude events | ✓ | ✓ | ✓ |
| Video, pinch, dark mode | | `anytap runner` (Xcode) | ✓ |

| Command | |
|---|---|
| `anytap <flow.json>`, `anytap do` | Run a flow, or a few steps |
| `anytap devices`, `check`, `stop`, `lock` | Phones |
| `anytap simulator`, `carplay`, `runner` | The Xcode engines |
| `anytap review`, `report`, `map`, `clean` | Their videos, results, screen maps and caches |
| `anytap evidence` | Redraw an evidence sheet |
| `anytap amplitude` | Compare what the app tracks with its plan |

Runs are in `build/anytap/` beside the flow and go after 3 days.

## Updates

```bash
claude plugin marketplace update anytap && claude plugin update anytap@anytap
codex plugin marketplace upgrade anytap
```

## Remove

```bash
claude plugin uninstall anytap@anytap && claude plugin marketplace remove anytap
codex plugin remove anytap@anytap && codex plugin marketplace remove anytap
bin/anytap setup --uninstall   # what `bin/anytap setup` added
rm -rf ~/Library/Caches/anytap ~/.local/share/anytap
```

## Credits

[iphone-control](https://github.com/Derrors/iphone-control) (MIT, `vendor/LICENSE-iphone-control`): the iPhone
engine is built on it. [AXe](https://github.com/cameroncooke/AXe) (MIT) and
[baguette](https://github.com/tddworks/baguette) (Apache-2.0) drive the Simulator and CarPlay. The Rust libraries'
notices are in `bin/THIRD-PARTY.txt`.
