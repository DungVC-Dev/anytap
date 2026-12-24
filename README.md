<div align="center">
  <img src="assets/anytap.png" width="176" alt="anytap logo">
  <h1>anytap</h1>
  <p><strong>Tell your coding agent what to check on any phone. Get a PASS/FAIL and screenshots you can review.</strong></p>

  <p>
    <img alt="macOS on Apple silicon" src="https://img.shields.io/badge/macOS-Apple_silicon-111111?style=flat-square&logo=apple">
    <img alt="iOS 27 or later" src="https://img.shields.io/badge/iOS-27%2B-147EFB?style=flat-square&logo=ios&logoColor=white">
    <img alt="Android 10 or later" src="https://img.shields.io/badge/Android-10%2B-3DDC84?style=flat-square&logo=android&logoColor=white">
    <img alt="Written in Rust" src="https://img.shields.io/badge/Rust-engine-B7410E?style=flat-square&logo=rust&logoColor=white">
    <a href="LICENSE"><img alt="License: PolyForm Shield 1.0.0" src="https://img.shields.io/badge/license-PolyForm%20Shield%201.0.0-6E7781?style=flat-square"></a>
  </p>

  <p>
    <a href=".claude-plugin/plugin.json"><img alt="Claude Code plugin" src="https://img.shields.io/badge/Claude_Code-plugin-D97757?style=flat-square&logo=anthropic&logoColor=white"></a>
    <a href="plugin.json"><img alt="Codex plugin" src="https://img.shields.io/badge/Codex-plugin-111111?style=flat-square&logo=openai&logoColor=white"></a>
    <a href="gemini-extension.json"><img alt="Gemini CLI extension" src="https://img.shields.io/badge/Gemini_CLI-extension-8E75B2?style=flat-square&logo=googlegemini&logoColor=white"></a>
    <a href=".antigravity-plugin/plugin.json"><img alt="Antigravity plugin" src="https://img.shields.io/badge/Antigravity-plugin-4285F4?style=flat-square&logo=google&logoColor=white"></a>
  </p>
</div>

## Why anytap?

- **No Xcode for phones.** A cabled iPhone or Android phone is enough: nothing to sign, no test app to install.
- **One flow, every phone.** The same steps run on iPhone and Android, on several phones at once.
- **Evidence you can review.** Screenshots, app logs, and a captioned sheet for your pull request.

<table>
  <tr>
    <td align="center" width="50%"><img src="assets/readme/iphone.jpg" width="240" alt="General settings on an iPhone after a passing run"></td>
    <td align="center" width="50%"><img src="assets/readme/android.jpg" width="240" alt="Settings on an Android emulator after a passing run"></td>
  </tr>
  <tr>
    <td align="center"><strong>iPhone</strong><br><code>PASS</code> Settings → General in 6.4s</td>
    <td align="center"><strong>Android emulator</strong><br><code>PASS</code> Settings in 3.1s</td>
  </tr>
</table>

## Quick start

### 1. Install the plugin

The program is inside the plugin; there is nothing else to install.

| Agent | Install |
|---|---|
| **Claude Code** | `claude plugin marketplace add DungVC-Dev/anytap`<br>`claude plugin install anytap@anytap` |
| **Codex** | `codex plugin marketplace add DungVC-Dev/anytap`<br>`codex plugin add anytap@anytap` |
| **Antigravity, Gemini CLI, Cursor** | `git clone https://github.com/DungVC-Dev/anytap`<br>`anytap/bin/anytap setup` (keep the folder) |

Then start a new session. `setup` adds the skills to Claude Code and Codex too: use one way per agent.

### 2. Connect a phone

| Phone | Once |
|---|---|
| **Android** | `brew install --cask android-platform-tools`; turn on **Developer options → USB debugging**; allow the Mac |
| **iPhone** | Plug it in, trust the Mac, turn on **Settings → Privacy & Security → Developer Mode** |

### 3. Ask for a check

In Claude Code, `/anytap:` lists the commands (in any agent, asking in your own words does the same):

| Command | What it does |
|---|---|
| `/anytap:test` | A screen or a flow on an iPhone or Android phone |
| `/anytap:android` | The same, on Android only |
| `/anytap:simulator` | On the iOS Simulator or iPhone Duo |
| `/anytap:carplay` | Phone and CarPlay together |
| `/anytap:auto` | Android Auto |
| `/anytap:amplitude` | Amplitude events against a tracking plan |
| `/anytap:evidence` | A captioned sheet of screenshots for a pull request |
| `/anytap:review` | The videos of a recorded session |
| `/anytap:devices` | What is plugged in and ready |

> Open Settings on my Android phone, go to Connections and take a screenshot.

> Run the login flow on every phone that is plugged in.

The agent writes the flow, runs it, and answers with one line per phone:

```text
PASS task=login device=SM-S931B total=2.6s artifacts=file:///…/build/anytap/login/
```

## Supported targets

| Target | Needs | Screenshots | Recording |
|---|---|:---:|:---:|
| Android 10+ phone or emulator | `adb` | Yes | No |
| iPhone, iOS 27+, USB | Nothing | Yes | With `anytap runner` (Xcode) |
| iPhone, iOS 26, USB | Nothing | Yes | With `anytap runner` (Xcode) |
| iPhone, iOS 17 to 25, USB | Nothing (tried on iOS 18.5, see below); prefer iOS 26 or 27 when you can | Yes | With `anytap runner` (Xcode) |
| iPhone before iOS 17 | Xcode: `anytap` uses its XCUITest runner by itself | Yes | Yes |
| iOS Simulator | Xcode | Yes | With `anytap simulator` |
| iPhone Duo | Xcode | Yes | Yes |
| Android Auto, with an Android phone | Google's Desktop Head Unit | Yes | No |
| CarPlay Simulator | Xcode | Yes | No |
| CarPlay with a USB iPhone | Xcode | Yes | Yes |

Apple ships the Simulator and CarPlay tools with Xcode, so those targets need it.

## How a run works

```mermaid
flowchart LR
    A[AI agent] --> T[anytap]
    T -->|USB| IP[iPhone, iOS 17+]
    T -->|adb| AN[Android phone or emulator]
    T -->|Xcode| X[Simulator, CarPlay, older iPhones]
    IP --> R[PASS/FAIL + screenshots]
    AN --> R
    X --> R
```

Flows are JSON. Runs are kept in `build/anytap/` beside the flow for 3 days.

## What it can do

| | Android | iPhone | Simulator, CarPlay |
|---|:---:|:---:|:---:|
| Tap, type, swipe, scroll, check, screenshot | Yes | Yes | Yes |
| Typing beyond a US keyboard (Vietnamese…) | Yes | Before iOS 27 | Yes |
| Several phones at once | Yes | Yes | No |
| Captioned evidence sheet for a pull request | Yes | Yes | Yes |
| App log, Amplitude events | Yes | Yes | Yes |
| Sideways, dark mode, clipboard, location (a point or a route), a slow network, permissions | Yes | Yes (sideways from iOS 26; a permission reset with `anytap runner`) | Yes |
| Pinch, two fingers, sliders and wheels | No | Yes (sideways from iOS 26) | Yes |
| A permission reset, Siri | A permission reset: yes | With `anytap runner`, which `anytap` hands the flow to by itself | Yes |

<details>
<summary><strong>An iPhone without the cable (Wi-Fi)</strong></summary>

Pair the Mac and the iPhone once, over the cable; Xcode is not needed:

```bash
anytap wifi                       # with the cable in; then pull it
anytap do '…' --device "My iPhone"
anytap wifi --forget --device "My iPhone"
```

- iOS 17 or later. Both must be on the same network, one that lets devices see each other (guest networks often do not),
  and the iPhone unlocked.
- An iPhone on Wi-Fi is used only when `--device` names it. `anytap devices` shows `wifi=not-paired` for one on the cable
  that is still to be paired, and `link=wifi` for one without the cable.
- It is slower than the cable: about 1.5 times for a flow, and 10 s more for the first command.
- `anytap runner` (Xcode) needs the cable.

</details>

<details>
<summary><strong>iOS 17 to 25 without Xcode</strong></summary>

Taps, long presses, swipes, drags, pinches, typing and buttons are real touches and keys, in any app, Apple's too
(`anytap devices` shows `engine=legacy`). Tried on one iPhone with iOS 18.5. What differs from iOS 26:

- A text is found as it is written on the screen: `Wi-Fi`, not `Wi-Fi, Home`. A button without a text, an `id`, a value
  or a proof that something is absent takes a slower look (2 to 5 s).
- Text that the phone's keyboard would change (Telex, Vietnamese) is pasted: anytap answers iOS's "Allow Paste" and puts
  the clipboard back.
- `back` taps the back button, and a swipe up from the bottom edge presses Home: these iPhones take no swipe from there.
- The first run after the iPhone restarted takes about 15 s more and needs the internet: Apple's developer disk image is
  put on it (downloaded once, 20 MB).
- `set_slider` and `set_picker` work only in your debug builds; `orientation` and a video need `anytap runner` (Xcode),
  which `anytap` hands the flow to by itself.
</details>

<details>
<summary><strong>A flow for both iPhone and Android</strong></summary>

```json
{
  "version": 1,
  "name": "about",
  "app": {"ios": "com.apple.Preferences", "android": "com.android.settings"},
  "actions": [
    {"type": "launch"},
    {"type": "tap_label", "label": "General", "on": "ios"},
    {"type": "scroll_to", "label_contains": "About", "on": "android"},
    {"type": "tap_first", "label_contains": "About"},
    {"type": "screenshot", "name": "about"}
  ]
}
```

Run by hand: `anytap flow.json --device all`.
</details>

<details>
<summary><strong>Commands</strong></summary>

| Command | Purpose |
|---|---|
| `anytap <flow.json>`, `anytap do` | Run a flow, or a few steps |
| `anytap suite <folder>` | Run every flow of a folder, with a JUnit file for CI |
| `anytap devices`, `check`, `stop`, `lock` | Phones |
| `anytap auto` | Android Auto |
| `anytap simulator`, `carplay`, `runner` | The Xcode engines |
| `anytap review`, `report`, `map`, `clean` | Their videos, results, screen maps and caches |
| `anytap evidence` | Redraw an evidence sheet |
| `anytap amplitude` | Compare what the app tracks with its tracking plan |

The full action list is in the [skill](skills/anytap/SKILL.md).
</details>

## FAQ

<details>
<summary><strong>Do I have to write the JSON flow?</strong></summary>

No. Describe the check; the agent writes and runs it.
</details>

<details>
<summary><strong>Does anything stay on my phone?</strong></summary>

No app is installed on the iPhone or Android phone. Only `anytap runner`, for what an iPhone before iOS 26 cannot
do without Xcode and for video, installs a test app. A flow's network condition ends with the flow; its location
and appearance go back when the helper ends (5 minutes idle, or `anytap stop`).
</details>

<details>
<summary><strong>How do I update?</strong></summary>

```bash
claude plugin marketplace update anytap && claude plugin update anytap@anytap
codex plugin marketplace upgrade anytap && codex plugin add anytap@anytap
```

anytap looks for a new version once a day. A clone updates itself (`git pull` by hand works too); a plugin
copy says the commands above when there is one. `anytap update status` shows what it found.
</details>

<details>
<summary><strong>How do I remove it?</strong></summary>

```bash
claude plugin uninstall anytap@anytap && claude plugin marketplace remove anytap
codex plugin remove anytap@anytap && codex plugin marketplace remove anytap
bin/anytap setup --uninstall   # only if you ran setup
rm -rf ~/Library/Caches/anytap ~/.local/share/anytap
```
</details>

## License and credits

[PolyForm Shield 1.0.0](LICENSE): use it, at work too, change it and pass it on, but do not make a competing product
with it, by hand or with an AI. The source can be read; it is not open source. See [LICENSING.md](LICENSING.md).

These keep their own license:

- The Rust libraries: [`bin/THIRD-PARTY.txt`](bin/THIRD-PARTY.txt).
- The developer disk image in [`ddi/`](ddi/) is Apple's.
