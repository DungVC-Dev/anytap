# Usage reference

For mixed phone + CarPlay flows and display presets, see [carplay.md](carplay.md). Those flows use
`anytap carplay run`, add `surface: "car"` only to car-display steps, and may carry a top-level
`case` such as `CPR-01` for reporting.

## Prerequisites

- The iPhone is trusted and available through Xcode/CoreDevice.
- Developer Mode is enabled.
- The device OS satisfies the app deployment target.
- Development signing and provisioning already work in Xcode.

## Common commands

Run a generated or user-provided Simulator UI flow with automatic app freshness checking:

```bash
scripts/fast_ui.py /absolute/path/to/task-flow.json
```

Fastest repeat when the cached app definitely matches current source:

```bash
scripts/fast_ui.py /absolute/path/to/task-flow.json --reuse-app
```

Keep the app's console (stdout/stderr, for example `[TRACKING][Amplitude]` lines) as
`<artifacts>/app.log`, named as `app_log=` on the PASS/FAIL line:

```bash
scripts/fast_ui.py /absolute/path/to/task-flow.json --app-log
```

Every `simctl launch` of `app.bundle_id` in the run appends to it: the first launch and each
`launch` or `activate` step. The first launch always starts the app afresh (a NOTE says so when
`relaunch: false` is ignored), because the console of an app that is already running cannot be
attached. Other apps, and the app started another way after a `terminate` (`open_url`, a tap on its
icon), are not captured. A failed or interrupted run keeps its log too. Full runs only, not
`start`/`do`.
Matching the events against a tracking plan: "Amplitude events in the same run" in `SKILL.md`.

Build a new flow step by step on the live app instead of rerunning the whole flow to find
labels (`anytap simulator` takes the same verbs):

```bash
scripts/fast_ui.py start /abs/draft-flow.json      # build if needed, fresh install, launch; prints labels
scripts/fast_ui.py do '{"type":"tap_label","label":"Settings"}'   # one action or a JSON array
scripts/fast_ui.py labels                           # what is on screen now (--settle N to wait)
scripts/fast_ui.py save [/abs/flow.json]            # write the recorded actions, then verify with a full run
```

`start` needs only the draft's `app` and `setup`. Each `do` runs through the same action code
as a full run and prints `OK steps=N … labels=[…]` or `FAIL step=N error=…`; failed steps,
`dump`, `screenshot` and `labels` are not recorded. `save` adds `"settle": true` to every
`scroll_to` / `swipe` that has no `settle` of its own (a replay has no think time between
steps) and runs the saved flow once from a fresh install (`--no-verify` skips that).
`--udid` picks a session when several simulators have one. State a session changes
(appearance, location, …) is not undone until the next full run on that simulator.

Refresh the cached app once before fanning flows out to several simulators:

```bash
scripts/fast_ui.py /absolute/path/to/any-flow.json --build-only   # prints READY
```

The app is built once per repository, not per simulator or worktree. DerivedData defaults to
`~/Library/Caches/anytap/dd/<repo-name>-<git-common-dir-hash>/`; the fingerprint
excludes the simulator UDID, and a file lock in that shared directory serializes concurrent
builds. `ANYTAP_DERIVED_DATA_ROOT` changes the shared root; `app.derived_data` remains an explicit
per-flow override. The engine finds the built `.app` by bundle ID, so normal flows omit `app_path`.
Flows running in parallel on different simulators should
all pass `--reuse-app`. Artifacts land in
`build/fast-ui/<task>/<timestamp>-<udid8>-<pid>/`, so parallel runs never
overwrite each other.

One run per simulator: a run holds a lock on its UDID, and a second run (or a session `do`)
on the same simulator fails at once with `simulator busy: … is running <flow> (pid …)`
(`FAST_UI_LOCK_WAIT=<seconds>` waits instead). Every change a run makes to the simulator is
journalled beside that lock and undone in teardown: seeded preferences, the app (terminated),
appearance, content size, location, status bar, permissions granted with `set_permission`.
SIGTERM / SIGHUP / Ctrl-C still run teardown and write `metrics.json` with
`status=interrupted` (exit 130). A run killed with SIGKILL leaves the journal dirty; the next
run on that simulator prints `WARN dirty=1 … repaired …` and undoes it before starting.
The simulator keychain survives an uninstall: a fresh install resets it only on simulators
named `fastui-…` / `fastwf-…`, or when `setup.reset_keychain` is true.

### SwiftLint and other build failures

Test builds skip SwiftLint by default: `xcodebuild` runs with a no-op `swiftlint` shim
(`scripts/shims/`) first on `PATH`, so a run-script phase that calls plain `swiftlint`
finishes at once and its violations cannot fail the build (measured: a no-op build 6–9 s → 2–3 s).
The engine prints `lint=shimmed` or `lint=not-shimmable (<reason>)`: a phase that runs
swiftlint by path (`${PODS_ROOT}/SwiftLint/swiftlint`, `/opt/homebrew/bin/swiftlint`),
through `mint run`, after prepending to `PATH` in a zsh phase, or the SwiftLint build-tool
plugin is not bypassed (a sh/bash phase that prepends to `PATH`, SwiftLint's README form, is:
`swiftlint` reaches it as an exported shell function, which wins over `PATH`). `anytap runner`
builds of an app's own tests skip SwiftLint the same way; the build cache (`build_inputs` fingerprint) still skips those builds when nothing
changed. `"skip_lint": false` in `app`, or `FAST_UI_SKIP_LINT=0`, lints as usual.
A failed build names the failing phase and the first `error:` line, and the full log is
written to `<derived_data>/.fastui-build.log`.

`--record` captures the simulator screen (`simctl io recordVideo`) and re-encodes it at
review quality: H.264 MP4, long side 960 px, ~800 kbit/s, so a 20 s clip is 0.5–2 MB
and plays in any browser or PR attachment. The re-encode only replaces the recording when
it succeeded and came out smaller (`FAST_VIDEO_LONG_SIDE=0` keeps the original). On
PASS the clip becomes `<artifacts-root>/<task>/final.mp4` (`final-<session>.mp4`
when `--session` is set, so two sessions never overwrite each other) and every
older clip of that task is deleted; on FAIL the clip stays as `run.mp4` in that
run's folder. The artifacts root defaults to `<project_root>/build/fast-ui`, which
is scratch space: pass `--artifacts-root <dir>` (or `FAST_UI_ROOT`) to keep runs,
screenshots and videos somewhere durable, e.g. the QA report folder, and set
`FAST_UI_KEEP_DAYS=0` there. Every run first prunes the root: run folders and
final videos untouched for 3 days are deleted (`FAST_UI_KEEP_DAYS` overrides; `0`
disables). `anytap runner` prunes its root the same way. A PASS run filed as evidence
(below) in the default root keeps only its `metrics.json` (and `app.log`, when the run kept one).
`--session <name>` (or `FAST_UI_SESSION`) tags `metrics.json`;
`scripts/fast_ui_report.py --root <project>/build/fast-ui --session <name>`
(launcher `anytap report`) collates every tagged run into a flow × simulator
table; `--since YYYYmmdd-HHMMSS` works without tags; `--json` for raw cells.

The engine boots the simulator (`simctl bootstatus -b`) before building, so a
shut-down device fails in seconds instead of after a full build.

At the end of the work, give the Mac its memory back:

```bash
scripts/fast_ui.py shutdown --list               # only list booted simulators + running apps
scripts/fast_ui.py shutdown                      # every booted simulator
scripts/fast_ui.py shutdown --simulator <udid>   # only this one
```

It ends a recorder left running first and prints `SHUTDOWN simulators=<name (udid)>, …`
(`SHUTDOWN none booted` when there was nothing to do).

The runner prints one PASS/FAIL line and stores screenshots, failure hierarchy,
and per-step timings under `build/fast-ui/<task>/<timestamp>/`. Add `--json`
only when full machine-readable results are needed.

## Dynamic UI flow format

A flow contains app/build configuration, fresh-install state, and an ordered
list of generic actions. Feature-specific labels belong only in flow files.

Supported actions:

- `wait`: wait for a selector.
- `pause`: hold for `seconds` without touching the UI.
- `wait_absent`: wait until nothing matches the selector (a popup closed, a
  sheet dismissed); fails if it is still there at `timeout`.
- `assert_absent`: poll for `seconds` and fail the moment the selector appears.
  This is how a "must NOT show" case is proven — never infer absence from a tap
  that happens to succeed (a full-screen cover can leave the tab bar tappable).
- `tap_label`: accessibility tap; resolves the selector through the same polling
  loop as `wait`, so a permission alert that appears between actions is dismissed
  instead of swallowing the tap. Pass `optional: true` to skip that resolution and
  tolerate a missing control.
- `tap_point`: tap a declared coordinate.
- `long_press`: hold for `duration` seconds (default 1) on a selector, resolved as `tap_label`
  resolves it, or on `x`/`y`: a context menu, or a Home Screen widget's `Edit Widget`.
- `double_tap`: two taps on a selector or `x`/`y` (zoom a photo, like a post).
- `drag`: one finger from `from` to `to`, each `[x, y]` or a selector (the first match, top-left
  first). It rests `hold` seconds on `from` first (default 0.6; `0` drags at once), which a drag
  and drop or a list reorder needs; `duration` is the move (on the iPhone, XCUITest's own speed
  when it is left out). `edge_swipe` takes `duration` the same way.
- `edge_swipe`: from one point inside `edge` (`left`, `right`, `top`, `bottom`), `at` (0–1, default
  0.5) along it, `distance` (0–1, default 0.8; a back swipe that stops at half the screen springs back) of
  the screen inward: back swipe (`left`), Control
  Center (`top`, `at` 0.9), Notification Center (`top`, `at` 0.3), home (`bottom`).
- `press_key`: `key` `delete`, `return`, `tab`, `escape`, `space`, `up`, `down`, `left` or `right`,
  `count` times.
- `key_combo`: `key` (one letter or digit, or a `press_key` name) held with `modifiers`, a list of
  `command`, `shift`, `option`, `control`: `{"type": "key_combo", "key": "a", "modifiers":
  ["command"]}` selects all in a field; iPad and hardware-keyboard shortcuts.
- `clear_text`: taps the text field a selector names (a caption with the same label is skipped;
  else the first text field on screen) near its trailing edge, selects all and deletes. The
  iPhone fails if text is left; the Simulator, where AXe shows a placeholder as the value,
  returns what the field shows afterwards as `value`.
- On the iPhone, `type_text`, `press_key`, `key_combo` and `clear_text` need a focused field and
  say so otherwise (XCUITest would end the runner).
- Simulator edge swipes, measured on iOS 26.5: back (`left`), Control Center (`top`, `at` 0.9) and
  the lock screen's swipe up (`bottom`) work; Notification Center never opens; go home with
  `press_button` `home`, since a `bottom` swipe with the keyboard up stays in the app and on the
  Home Screen it can start icon editing.
- `press_button`: `home` (it does not close an open Control Center; `edge_swipe` `bottom` does;
  on the iPhone the next steps act on SpringBoard until an action names another `app`);
  `siri` (on the iPhone with the request as `text`, which the screen map never keeps);
  `lock` on the Simulator only (a locked iPhone needs its passcode, so it is locked only outside a
  flow, with `anytap runner lock` when the user agrees; a second `lock` wakes the
  Simulator on its lock screen and `edge_swipe` `bottom` unlocks it); `volume_up` /
  `volume_down` on the iPhone only.
- `set_slider`: the slider matched by `id` or `label` (required on both engines) to `value` from
  0 to 1. On the iPhone it
  lands within a few percent (0.7 read back 73 %). On the Simulator AXe refuses a slider whose
  selector matches two nested elements, which SwiftUI often makes; move its thumb with `drag`.
- iPhone only (the Simulator says why): `two_finger_tap` on a selector or `element_type`
  (`{"type": "two_finger_tap", "element_type": "Map"}` zooms a map out; `taps`, default 1),
  `two_finger_drag` (two fingers side by side: `{"type": "two_finger_drag", "dy": -0.25,
  "element_type": "Map"}` tilts an Apple Maps map; `dy` is the travel as a fraction of the element's
  height, negative = up, `spread` the gap between the fingers in points (60), `duration` in
  seconds (0.6), `at` (0-1, default 0.5) how far down the element the travel is centred; the whole
  app when no selector is given. A sheet under the fingers drags instead of the map, so on a
  map with a sheet open at its middle height use `"at": 0.3`; built on private XCTest classes, so an
  Xcode that drops them refuses the action with the reason),
  `pinch` with `scale` (above 1 zooms in) and `rotate` with `radians` (two fingers; on the
  element a selector or `element_type` names — `Map`, `ScrollView`, `WebView`, `Image`, `Cell`,
  `Table`, …; an unknown name is refused — else the whole app; XCUITest starts a zoom-out with
  the fingers near the element's edges, so on a full-screen map under a sheet it drags the sheet
  instead), `orientation` with
  `value` `portrait`, `landscape_left`, `landscape_right` or `portrait_upside_down` (a flow turns
  the iPhone back to portrait when it ends; a `do` leaves it; apps that only run upright, such as
  Settings, do not turn), `set_picker` with the wheel's own text as `value` (`07`, not `7`) and
  its `index` (default 0). A value the wheel does not have ends XCTest's whole test: the FAIL
  line quotes XCTest's list of the wheel's values, and the next request starts a new runner.
- Simulator only: `shake` (the Simulator's Shake). XCUITest has no shake on an iPhone.
- `swipe`: gesture from `from` to `to` coordinates, or `direction`
  (`up`/`down`/`left`/`right`, the way the finger moves: `up` scrolls content down).
- `scroll_to`: swipe in `direction` (default `up`) until the selector is on screen,
  at most `max_swipes` (default 6) times; fails with the visible labels otherwise.
- `tap_first`: filter nodes, sort by frame keys, and tap the first match.
- `tap_nearest`: tap a target closest to one unambiguous anchor, e.g. the ⓘ of one
  Wi-Fi row: `{"type": "tap_nearest", "target": {"label": "More Info"},
  "anchor": {"label": "Office", "element_type": "StaticText"}}`. `axis` is `y`
  (same row, default) or `x` (same column).
- `screenshot`: save one named image. It first taps away any prompt declared in
  `setup.optional_permission_labels` that is on screen (one tree read, skipped when the flow
  declares none), so a prompt raised during a `pause` stays out of the image. Then it shoots
  until two shots 0.25 s apart differ by at most `stable_ratio` (default 0.005) of the screen
  below the status bar, for at most `stable_timeout` s (default 3), and keeps the last one: a
  popup still sliding or a toast still fading is never the image. A screen that never settled
  is named in the PASS line as `unsettled=<name>`: that image is not evidence. A ticking timer
  stays under the ratio; `"stable": false` takes one plain shot (a video or animation on purpose).
  On iPhone Duo it targets the display selected by the latest `duo` step; `"display":"outer"`
  or `"inner"` overrides it.
- `motion`: capture frames and assert a minimum changed-pixel ratio in a
  normalized `[left, top, right, bottom]` region.
- `dump`: write the on-screen nodes to `<name>-ui.json` (one flat JSON list: `label`,
  `type`, `id`, `value`, `frame`, tap `center`; a few tens of KB) and print the visible
  labels (screen order, status-bar digits removed) in the PASS line. Use it once to
  discover a selector; remove it from the final flow.
- `type_text`: type `text` into the focused field (US keyboard characters).
- `launch` / `terminate`: `simctl launch` / `terminate` the flow's app, or `"app":
  "<bundle id>"`; `launch` takes `launch_arguments`.
- `open_url`: `simctl openurl` with `url` (deep links, universal links). It hands the link straight
  to the app, with no prompt. A link tapped in Safari raises "Open in “<App>”?" (`Cancel` / `Open`)
  instead; Safari's page content is not in the accessibility tree, so tap the link with `tap_point`.

### Gestures, keyboard, controls, assertions and device state

A gesture target is a selector (the same keys as `wait`) on the action itself, `x`/`y`, or
for `drag` a `from`/`to` that is either a selector mapping or an `[x, y]` point. Where an
engine cannot do an action it fails with a message naming the one that can. Columns: Sim =
`anytap simulator`, iPhone = `anytap runner`.

| Action | Keys | Sim | iPhone |
|---|---|---|---|
| `long_press` | target, `duration` (1.0 s) | ✓ | ✓ |
| `double_tap` | target | ✓ | ✓ |
| `two_finger_tap` | optional selector (default: whole app) | – | ✓ |
| `drag` | `from`, `to`, `hold` (0.6 s still before moving: reorder, drag-and-drop, Home Screen icons), `duration` (0.8 s) | ✓ | ✓ |
| `pinch` | optional selector, `scale` (>1 zooms in), `velocity` | – | ✓ |
| `rotate` (earlier `rotate_gesture`) | optional selector, `radians` (π/2) or `degrees` | – | ✓ |
| `swipe` on an element | selector + `direction`: the swipe stays inside that frame (swipe-to-delete a row) | ✓ | ✓ |
| `back` | swipe from the left edge | ✓ | ✓ |
| `edge_swipe` | `edge`: `left`/`right`/`top` (Notification Center)/`bottom` (home indicator) | ✓ | ✓ |
| `pull_to_refresh` | optional selector of the list | ✓ | ✓ |
| `type_text` | `text`; optional selector taps the field first; `clear: true` empties it first | ✓ | ✓ |
| `clear_text` | optional field selector (else the focused field) | ✓ | ✓ |
| `press_key` | `key`: `return`/`enter`, `delete`/`backspace`, `tab`, `space`, `escape`; Sim also `up`/`down`/`left`/`right`; `count` | ✓ | ✓ (no arrows) |
| `dismiss_keyboard` | optional `button` (a toolbar "Done"); else Return, repeated while the keyboard stays | ✓ | ✓ |
| `set_switch` | selector, `on`: true/false; taps only when needed, then waits for the new value; result `toggled` | ✓ | ✓ |
| `set_slider` | selector, `percent` 0–100 or `value` 0–1, `tolerance` (2) | ✓ | ✓ |
| `set_picker` | selector, `option` (row text; `value` too) or, on the Simulator, `index` (row number) | ✓ | ✓ (`option`; without a selector `index` picks the wheel) |
| `tap_alert` | `button`: a button inside a system or app alert, waited for; `system: true` only a system alert; `optional: true` passes (`skipped`) when no alert came | ✓ | ✓ |
| `assert_value` | selector, `attribute` (`value`/`label`), `equals` / `not_equals` / `contains` / `matches` (regex); polls until `timeout` | ✓ | ✓ |
| `assert_count` | selector, `count` / `min` / `max`; a box counts once; result `count` | ✓ | ✓ |
| `press_button` | `button`: `home`; Sim also `lock`, `side`, `siri`, `apple_pay`; iPhone also `volume_up`, `volume_down`, `action`, `camera` | ✓ | ✓ |
| `activate` | brings the app (or `app`) to the front without relaunching | ✓ | ✓ |
| `orientation` (earlier `set_orientation`) | `value` (or `orientation`): `portrait`, `portrait_upside_down`, `landscape_left`, `landscape_right` | – | ✓ |
| `set_appearance` | `light` / `dark`, mid-flow | ✓ | ✓ |
| `set_location` | `latitude`, `longitude`, or `clear: true` | ✓ | ✓ (iOS 16.4+) |
| `set_permission` | `service` (`photos`, `camera`, `location`, `contacts`, `microphone`, …), `action` (required) `grant`/`revoke`/`reset` | ✓ | `reset` only |
| `push_notification` | `title`/`body`, or a whole APNs `payload`; `app` | ✓ | – |
| `status_bar` | `time`, `battery_level`, `battery_state`, `wifi_bars`, `cellular_bars`, `data_network`, `operator_name`, …, or `clear: true` | ✓ | – |
| `set_clipboard` / `assert_clipboard` | `text` / `equals`, `contains`, … | ✓ | ✓ |
| `open_url` | `url` | ✓ | ✓ (iOS 16.4+) |
| `duo` | `pose`: `closed`, `open`, `book`, `tabletop`; optional `orientation`: `portrait`, `landscape` (Xcode 27.1 iPhone Duo) | ✓ | – |

Selectors also take `enabled: false` to find a disabled control (`assert_count` with
`"enabled": false, "max": 0` proves nothing on screen is disabled); `dump` marks disabled nodes.

What the Simulator needs, measured on Xcode 27.0 with AXe 1.8 and iOS 27:

- A switch flips only for a touch held ~0.3 s; AXe's taps, `--tap-style physical` included,
  leave it alone. `set_switch` does this. AXe reports a switch as `CheckBox` on iOS 27 (it
  accepts `Switch` too); a scroll view's scroll bars are `Slider`s, so `set_slider` skips them.
- The back gesture, row swipe actions and edge swipes ignore `axe swipe` (a fling); the engine
  sends them as `axe drag`, every touch move. Plain `swipe` without a selector is still a fling,
  so scrolling keeps its momentum.
- A key is dropped when AXe sends it right as a session opens or closes, like a tap: keys and
  typed text go out in one `axe batch` with a sleep before and after (a lone `axe type` lost
  the last character). iOS still applies smart punctuation: `'` and `"` arrive curly, and two
  spaces become ". ".
- The status bar may be missing from the AX tree: prove a `status_bar` override with a
  `screenshot` (simctl shows `9:41` as `09:41`).
- AX reports an empty text field's value as its placeholder. A SwiftUI `Slider` reports a
  fraction (`0.5`), a UIKit one a percentage (`50%`); a SwiftUI wheel `Picker` is a `Slider`
  whose value is the row index, so pick by `index` there, by `option` on a UIKit picker.
- A system alert that appears while the flow is typing swallows the tap that focused the field.
  When the app asks for a permission at launch, answer it first with
  `{"type": "tap_alert", "button": "Allow", "system": true, "optional": true}`: iOS drops a
  permission request made in the first 40–60 s after a boot under load, so the prompt may
  never come and a required `tap_alert` would fail for nothing.
- SwiftUI `.draggable` / `.dropDestination` never lifts on the Simulator (a 1.5 s hold
  included); drag-and-drop between views needs the iPhone. Home Screen icons do move with
  `drag`.
- `push_notification` fails until the app has notification permission; the error says so.
- `simctl pbcopy` exits 0 but leaves an iOS 27 simulator's pasteboard empty, so
  `set_clipboard` fails there with that message; use an Xcode 26 simulator or the iPhone.
- `double_tap` sends both taps in one AXe session, which is a double tap only while AXe
  delivers a touch in well under 0.3 s. On a slow Simulator (measured 0.73 s per touch event
  right after a CoreSimulator restart) the two taps arrive as two single taps; prove double
  taps on the iPhone, where XCUITest's `doubleTap()` has no such gap.

Any tap or swipe may carry `"settle": true` (or a number of seconds, default 2.5): after the
gesture the engine polls until two consecutive hierarchies match, then continues. It costs the
whole timeout on a screen that never stops animating, so it is opt-in per action;
`setup.settle_after_actions: true` turns it on for a whole flow.

Every `wait` timeout failure prints `visible labels: [Add Widget (StaticText), …]` for the
screen the flow stopped on, with each label's element type; when the wanted label exists under
another type it says so (`'X' exists as StaticText, not Button: add element_type or use
tap_first`), and otherwise lists the closest labels, so a wrong selector is fixed from the
FAIL line alone. `tap_label` without `element_type` taps the one node of any type carrying
the label when no Button does, and reports `fallback_type` in the results.

Visual capture uses Simulator's native framebuffer rather than AXe. Passing
flows capture nothing unless they contain `screenshot` or `motion`; passing
`motion` frames are deleted by default. Set `keep_frames: true` only when the
images themselves are needed. A failing run always keeps one screenshot and UI
hierarchy for diagnosis.

`post_delay` is capped at AXe's 10-second limit and the remainder is held by the
runner, so a longer settle time is expressed directly rather than by chaining
gestures. Prefer `pause` over a one-pixel `swipe` when a flow only needs to wait:
a swipe can scroll the screen it was meant to leave alone.

Selectors accept `label`, `label_contains`, `label_is_empty`, `id` (the
accessibilityIdentifier, `AXUniqueId`), `value` (`AXValue`: "1"/"0" for a switch, the text of
a field), `element_type`, and bounds nested under `frame`, such as `{"frame": {"min_y": 400,
"max_width": 200}}` (`min_`/`max_` of `x`, `y`, `width`, `height`). `id` is the most stable
key when the app sets identifiers; `tap_label` takes every key too. Missing or ambiguous
required selectors fail closed. Optional system prompts are declared under
`setup.optional_permission_labels`. The runner dismisses them from the same UI
hierarchy polling loop used by selectors (`wait`, the taps, `dump`, absence checks) and right
before a `screenshot`, so prompts that appear late do not need fixed sleeps or a separate
retry loop. `pause`, `tap_point` and `swipe` read no tree: a prompt raised during them stays
up until the next of those actions. Declare the prompt's label rather than tapping it by
coordinate; its position moves while it animates in.

Bare labels answer in the order they are declared, so two prompts that share a button name
get the same answer: notifications and tracking both have `Allow`. A rule names the button
for one kind of prompt by a fragment of its title (case-insensitive), and is checked before
the bare labels:

```json
"optional_permission_labels": [
  {"title_contains": "Notifications", "tap": "Allow"},
  {"title_contains": "track", "tap": "Ask App Not to Track"},
  {"title_contains": "location", "tap": "Allow While Using App"},
  "Cancel"
]
```

A rule whose title matches owns that prompt: when its button is missing (another iOS
version, another language) nothing is tapped and the step times out showing the prompt's
labels, instead of a bare `Don’t Allow` answering it. Whichever button is tapped sets that
permission for the rest of the run (and what analytics records), so declare the answer the
test needs. A prompt that is itself under test gets its own step, not an entry here.

A bare label outside any sheet is tapped only while a system screen is up: an in-app
button with the same label is the app's own UI and is left alone. One wait taps at most 4
prompts. A system alert the flow saw but never dismissed is reported on the PASS line as
`WARN system_alert_seen=…` (`setup.system_alert: "fail"` turns that into a FAIL), and
`scroll_to` fails at once when a system alert covers the app instead of swiping it.

System sheets that block a Simulator flow and their dismiss labels: notification
permission (`Allow` / `Don’t Allow`), App Tracking Transparency (`Ask App Not to Track` /
`Allow` on iOS 26, `Allow Tracking` before), location (`Allow While Using App` / `Don’t
Allow`), StoreKit sandbox sign-in "You must enter both your
Apple Account and password." (`Cancel`). Declare all of them in
`setup.optional_permission_labels` for any flow that reaches a paywall or
StoreKit call; the sheet persists across fresh installs. A flow that taps a link in Safari is the
exception: `Cancel` also dismisses its "Open in “<App>”?" prompt and the link is lost, so declare
`Open` there instead.

The App Store review sheet ("Enjoying <App>? … Not Now", from `requestReview`) is not in the
accessibility tree, so no label can dismiss it, and it swallows the next tap while it is up. Find
`Not Now` on a `screenshot` and close it with `tap_point` before the next tap.

`tap_nearest` may declare a `success` selector and one or more `dismiss`
selectors. If a declared modal appears instead of success, the runner dismisses
it, resolves the original anchor/target again, retries once, and requires the
success selector. This keeps paywalls and other gates in flow data rather than
feature-specific Python.

Scalar preferences support booleans, numbers, and strings; `null` removes the key before
launch (`{"seenChristmasPopupVersion": null}` shows a once-only popup again). On a kept install
the app's own preferences plist wins over the simulator's user domain, so the engine stops the
app and changes the key in both (with `setup.relaunch: false` it does not stop the app). It
first journals what the app's plist held for each seeded key; after the run (or when the next
run repairs a killed one) that value is put back, typed, and a key the app did not have is removed
again. `--keep-state` keeps the seeded values. The app's plist is never written when it cannot
be read, and `anytap simulator session start` (which has no teardown) seeds only the user
domain, so nothing that cannot be restored is overwritten. On an iPhone
`null` is refused: preferences there are launch arguments, which can override a key but not
remove it, so give the value the app reads as unset. For a Codable value
stored as JSON `Data` in UserDefaults, use `{"$json_data": {...}}`; the runner
encodes that object as UTF-8 data before launch. Keep model-specific fixtures in
the flow file, never in the engine.

Matrix variants: `setup.appearance` (`light`/`dark`), `setup.content_size`
(a `simctl ui content_size` name), or `--appearance` / `--content-size` on the
command line, which win over the flow. The runner applies them with `simctl ui`
before launch, restores the simulator's previous values after the run (pass or
fail), and names the task `<flow>@dark@xxl` so each variant is its own report
row. An app that forces its own theme from stored settings needs that setting
seeded in `preferences` as well.

### iPhone Duo (Xcode 27.1)

Put `"simulator":"iPhone Duo"` in the app block (a UDID still works). The engine selects
`/Applications/Xcode 27.1.app` automatically; set `DUO_XCODE` or `DEVELOPER_DIR` for another path.
It resolves one unique available name, boots a shut-down device and opens Device Hub. Pose changes
use Device Hub's Accessibility controls, so macOS must allow the
terminal/agent under Privacy & Security › Accessibility.

```json
{"actions":[
  {"type":"duo","pose":"closed"},
  {"type":"screenshot","name":"home-outer.png"},
  {"type":"duo","pose":"open"},
  {"type":"screenshot","name":"home-inner.png"},
  {"type":"duo","pose":"book"},
  {"type":"screenshot","name":"home-book.png"},
  {"type":"duo","pose":"tabletop"},
  {"type":"screenshot","name":"home-tabletop.png"}
]}
```

Defaults: `closed` selects the outer framebuffer in portrait; `open` is flat inner landscape;
`book` folds that landscape display on its vertical hinge; `tabletop` is inner portrait with a
horizontal fold. `closed` and `open` accept either `orientation`; `book+portrait` and
`tabletop+landscape` are rejected because rotating either produces the other fold meaning.
Screenshots and failure captures follow the selected display. To capture a particular
framebuffer without changing pose, add `"display":"outer"` or `"inner"` to `screenshot` or
`motion`.

For a reviewable pose matrix, run the same flow four times with `--duo-pose closed`, `open`,
`book` and `tabletop`, plus one shared `--session`. Add `--duo-orientation portrait|landscape`
(or `setup.duo_orientation`) only for a requested orientation variant. Default rows are named
`@duo-<pose>`; non-default rows include it, such as `@duo-closed-landscape`.
`--record` targets that pose's display. A recording has one framebuffer, so a flow that switches
pose mid-run should use screenshots for those switches; use fixed-pose matrix rows for video.

With `--record`, every step also stores the visible labels in `metrics.json`
(`step_labels`, with the second it ended in the video); `anytap review` prints
them per SHEET and copies them into the review notes.

Prebuilt app: `"app": {"bundle_id": "…", "prebuilt": true, "simulator": "<UDID>",
"project_root": "<dir>"}` drives whatever is installed on the simulator (a system app such as
`com.apple.Preferences`, a build Xcode installed) without `project`, `derived_data` or
`app_path`. `fresh_install` then defaults to false; set it true only together with an
`app_path` to reinstall; with `fresh_install: false` a prebuilt app is driven exactly as
installed, even when `app_path` differs.

A built app with `fresh_install: false` keeps its data but never runs a stale build: the engine
compares the .app it just built (or reused) with the installed one (executable, Debug dylib,
signed resource list; every file when the build is unsigned) and installs over it, data kept,
only when they differ (`NOTE installed the current build … over the older one (data kept)`, or
`NOTE installed …: it was not on the simulator`). An unchanged build is not reinstalled. Start such a flow with `{"type": "launch"}`.

If an `axe` call fails with a SimulatorKit/PrivateFrameworks error, the selected Xcode may need a
newer AXe. `anytap tools` compares the version pinned in `vendor/tools.json` with the local
copy under `~/.local/share/anytap/axe`; `anytap tools install axe` restores that exact verified pin and
`anytap tools update axe` updates it only when the user requests that change. On
Xcode 27 AXe also needs Device Hub running; the engine opens it when it is not.
Pillow is only needed by `motion`, `anytap review` and `anytap evidence`.

For a new task, generate the smallest temporary flow containing only its
state/actions/assertions, then remove it after the run. Save reusable flows only
when the user requests persistence. The engine itself should never be changed
for a new screen.

## Physical iPhone (`anytap runner`)

The same flow JSON runs on a device. Unused keys (`simulator`, `derived_data`,
`app_path`, `fresh_install`) are ignored; `app.device` or `--device` picks the
iPhone (required when several are connected).

```bash
anytap runner flow.json --device "My iPhone"          # one-shot, ~14 s
anytap runner serve --device "My iPhone"              # keep a runner alive, ~5 s
anytap runner flow.json --device "My iPhone"          # via the runner, ~5 s
anytap runner do '{"type":"tap_label","label":"Continue"}' --device <d>   # ~1 s
anytap runner do '{"type":"screenshot","name":"now"}' --device <d> --out <dir>
anytap runner stop --device <d>
anytap runner lock --device <d>                       # stop + lock the screen, only if the user agrees
```

- The runner (`device-runner/`, its `.xcodeproj` committed; regenerate with `xcodegen
  generate` after editing `project.yml`) is cached per Xcode + signing profile + runner
  source in `~/Library/Caches/anytap/runner`; `--rebuild-runner` forces a rebuild.
- `--device` takes a UDID, the full name, or a unique part of the name.
- `do` skips XCUITest's wait-for-idle by default (`--idle-wait` keeps it); a flow skips it with
  `setup.wait_for_idle: false`. The runner then waits for the layout itself; the report shows
  `wait_for_idle`.
- Signing: an existing development profile that lists the device and matches a
  non-revoked keychain identity; never the bundle id of an installed app.
  `FAST_DEVICE_PROFILE=<uuid>` pins one.
- `setup.preferences` → launch arguments (one launch, never persisted);
  `setup.content_size` → `-UIPreferredContentSizeCategoryName`; `setup.appearance`
  → `XCUIDevice.appearance`, restored after the flow.
- Artifacts: `<project_root>/build/fast-device/<task>/<run>/` (`FAST_DEVICE_ROOT`).
- `--record` (one-shot runs) keeps XCTest's own screen recording of the iPhone and
  re-encodes it at the same review quality as the Simulator: a PASS keeps
  `<artifacts-root>/<task>/final[-<session>].mp4`, a FAIL `run.mp4` in its run folder.
  Without `--record` no clip is kept, a failing flow included: the runner reports a FAIL
  in its result file, so for XCTest the test passed and its recording is deleted.
  The full-resolution original stays inside `result.xcresult`. Details in
  [device.md](runner.md).
- `--session <name>` (or `FAST_UI_SESSION`, shared with the Simulator engine) tags
  `metrics.json`, so `anytap report` and `anytap review` collate device runs too (the
  column is the iPhone's UDID prefix).

## Reviewing recordings

`scripts/fast_ui_review.py --root <artifacts-root> --session <name> [--interval 1.0]
[--change-threshold 0.01] [--columns 6] [--out <dir>]` (launcher `anytap review`)
reads every `metrics.json` of the session that has a video (Simulator or iPhone runs) and writes
`<out>/<task>-<sim>.png`: a header with the case name, status and the flow's
`expect` text, then one frame at the end of each flow step (labelled with the
step name) plus one every `--interval` seconds. Interval frames whose pixels
changed less than `--change-threshold` (share, 0–1) against the previous kept
frame are dropped; step frames are always kept. Each `SHEET` line reports
`frames=kept/total` and `tokens≈` (pixels / 750, rough image token cost).

It also writes `<out>/review-notes-<session>.json`:

```json
{"a01-native": {"simulator": "452BF01E", "status": "pass", "expect": "...",
                "sheet": "...png", "video": "...mp4", "verdict": null, "note": ""}}
```

The reviewer fills `verdict` (`OK` / `product bug` / `flow bug`) and `note`;
running the tool again keeps them. The `NOTES ... pending=N` line counts cases
without a verdict.

`--combined <video.mp4> --manifest <items.json> [--title-seconds 2.5] [--tolerance 0.5]`
verifies a concatenated deliverable instead: the manifest is the list of
`{path, title, subtitle}` the file was built from (one title card per clip). The
tool reads every clip's duration, samples the middle of each title card and the
last second of each clip into `combined-titles.png` / `combined-ends.png`, writes
`combined-timeline.json`, and prints `COMBINED items=N expected=…s actual=…s
delta=…s OK|MISMATCH` (exit 2 on mismatch).

Frames come from AVFoundation through a Swift helper, so no ffmpeg is needed. The
sheets are meant to be read one by one; the PASS line only proves the selectors
resolved. Device runs carry no per-step times, so their sheets use the interval grid
only.

## Evidence folder (filed after every flow run)

A flow run on either engine is filed as PR evidence when it passed, or when it is a
**before** run (`--before`, or `"evidence": {"role": "before"}`) that failed at or after its
outcome step. Nothing else is filed: `do`, `--build-only`, other failures.

```
~/Desktop/<project> <ticket>/          ANYTAP_EVIDENCE_DIR overrides ~/Desktop
  <ticket>.jpg                         captioned sheet: attach it
  <case>.mp4, <case>-before.mp4        the run's clip (--record), already 960 px
  source/sheet.json                    anytap evidence spec: edit, then render again
  source/shots/<case>/<role>-<shot>.jpg   720 px, JPEG 80, ~50–150 KB
```

- **Ticket**: the flow's `evidence.ticket`, else `ANYTAP_EVIDENCE_TICKET`, else the upper-case
  keys in the git branch of `project_root` (`feature/PRJ-12_PRJ-13-x` → `PRJ-12 PRJ-13`), else
  the branch name. A `project_root` outside git with no ticket given files nothing.
- **Project**: `evidence.project`, else `ANYTAP_EVIDENCE_PROJECT`, else the main checkout's folder
  name, so a `git worktree` of the base branch files into the ticket's folder. A plain copy
  (`cp`, `git archive`) of the base branch needs `ANYTAP_EVIDENCE_TICKET` and
  `ANYTAP_EVIDENCE_PROJECT`.
- **Outcome step**: the action with `"outcome": true`, else the last action that is not a
  `screenshot`, `dump`, `motion` or `pause`. A before run is usually the after flow on the base
  build: it fails at the `wait` for the fixed state, and that screen is the bug. A failure
  earlier (launch, a tap on the way) is a broken flow and is not filed. A before FAIL files the
  flow's screenshots it reached plus `failure.png`.
- **Case**: `evidence.case`, else `<task>-<device>`, so a matrix files one case per variant and
  device. A re-run of a case replaces its images and clip and keeps the cell's text and place in
  the sheet; a cell deleted from `cells` and listed in `"removed"` is not added back.
- **Text**: `evidence.label` (default `<task> · <device>`, `· before` added for before cells),
  `evidence.caption` (default: the flow's `expect`), `evidence.before_caption`.
  `evidence.shots` picks and orders the shots; `evidence.sheet` names another sheet
  (`<sheet>.jpg`, spec `source/sheet-<sheet>.json`).

```json
"evidence": {"label": "G2 · Off", "caption": "reopen: false → no paywall",
             "before_caption": "paywall on every reopen", "shots": ["main"]}
```

- The PASS/FAIL line ends with `evidence=file://…` when the run was filed, or
  `evidence_error=…` when filing failed; the run's own result never changes.
- A filed PASS run in the default root (`build/fast-ui`, `build/fast-device`) keeps only
  `metrics.json` (plus `app.log` from `--app-log`, so its events can still be matched), its `video` pointing at the filed clip, so `anytap report`, `anytap review` and
  `anytap evidence` `task` cells still work. A root set with `--artifacts-root`,
  `FAST_UI_ROOT` or `FAST_DEVICE_ROOT` is copied from, never emptied.
- `ANYTAP_EVIDENCE=0` or `"evidence": false` in the flow files nothing (throwaway runs).
- **Flows**: keep a ticket's flows in `source/flows/` of its folder.
  `anytap evidence --folder <project_root>` prints `FOLDER path=… flows=…` and creates that
  folder; outside git it fails and says to set `ANYTAP_EVIDENCE_TICKET`. A flow there is outside
  the repo, so it names `app.project_root` as an absolute path. The shared DerivedData and built
  app are derived from that root.
- The folder is the user's to attach and delete after the merge; the tool never uploads.

## Evidence sheet for a PR (`anytap evidence`)

`scripts/fast_evidence_sheet.py <spec.json>` (launcher `anytap evidence`) lays chosen
screenshots side by side with a title, a label and a caption per cell, for a PR or a
ticket. It is not a review tool: `anytap review` samples a recording, this one shows the
outcome of each case.

```json
{
  "title": "PRJ-12 · Paywall gating (Staging, iPhone iOS 26.6)",
  "root": "/abs/MyApp/build/evidence-prj-12/device",
  "out": "/abs/MyApp/build/evidence-prj-12/pr/gating.jpg",
  "columns": 7,
  "cells": [
    {"task": "gating-prod", "shot": "1-paywall", "label": "G1 · Production", "caption": "paywall on reopen"},
    {"task": "gating-off", "shot": "main", "label": "G2 · Off", "caption": "reopen: false →\nno paywall"},
    {"image": "/abs/before.png", "label": "Before", "caption": "the bug"}
  ]
}
```

- `root` is the `--artifacts-root` the flows ran with. A `task` cell takes `<shot>.png`
  from that task's newest **passing** run (`metrics.json` status `pass`; Finder files
  and failing runs are skipped); `"run": "<run folder>"` pins one, e.g. a "before" shot
  from a failing run. An `image` cell takes any file. Relative paths resolve against the
  spec file. A filed PASS run keeps only `metrics.json`; its `task` cells take the filed shot.
- Captions wrap to the cell (`\n` forces a break); the font covers Vietnamese and other
  diacritics. Cells are 360 px wide (`cell_width`), `columns` per row (default 7).
- `out` ending in `.jpg` (the default) writes JPEG quality 80: seven phone shots are
  ~300 KB and still readable at 2× zoom. `.png` keeps it lossless (~3× larger).
- Every cell is checked first; one FAIL line lists every missing shot together with the
  shots that run does have. Success prints `SHEET cells=… size=WxH kb=… tokens≈… path=file://…`.
  Read the sheet back before handing it over.

## Matrix: appearance and Dynamic Type

Both engines take `setup.appearance` / `setup.content_size` or the CLI overrides
`--appearance light|dark` and `--content-size <simctl name>`, and suffix the task
(`flow@dark@xxl`) so `anytap report` shows each variant as its own row. The
Simulator engine sets `simctl ui` and restores the previous values afterwards;
the device runner sets `XCUIDevice.appearance` (restored after the flow) and
passes the size as `-UIPreferredContentSizeCategoryName`, which lasts one launch.
An app that pins its own theme (e.g. an `appThemeMode` setting) or uses fixed point
sizes ignores these; seed the theme via preferences, and treat text that does
not grow at `accessibility-*` sizes as a product finding.

The Simulator additionally takes `setup.duo_pose` / `--duo-pose closed|open|book|tabletop` and
`setup.duo_orientation` / `--duo-orientation portrait|landscape`. It suffixes the task
`@duo-<pose>` (or `@duo-<pose>-<orientation>` when non-default) and, with `--record`, records the
outer framebuffer for `closed` or the inner framebuffer for the other poses.

## Step-by-step requests (`do`)

`anytap simulator do '<action or array>' [--simulator <udid or unique full name>] [--app <bundle id>] [--out <dir>]
[--prompt-labels <labels>]` runs actions on what the Simulator shows now (no build, install,
launch or preferences) and prints `PASS <type>|actions=N [screenshot=…] [ui=…] labels=[…]` or
`FAIL … step=K type=… error=… labels=[…]`; `anytap runner do` prints the same on the iPhone.

- An array stops at its first failure. `expect` (a selector object) and `expect_timeout`
  (default 2 s) on any action wait for the screen the step leads to, so a wrong guess stops
  there; an `optional` tap that found nothing skips its `expect`.
- In an array, a gesture whose label, `label_contains` or `id` reads like Delete, Remove, Erase,
  Reset, Pay, Buy, Purchase, Subscribe, Send, Sign Out, Log Out, Unpair, Forget, Xóa, Gỡ, Đăng
  xuất, Thanh toán, Mua, Gửi or Đặt lại (`deleteAccountButton` and `btn_delete` count) refuses the
  whole request before anything runs, unless it carries `"confirm": true`. It is a word list,
  not an understanding of the app: add words with `FAST_GUARD_WORDS="archive, block"`;
  `tap_point`, `drag` and `swipe` are never checked; one-action requests and flows are not checked.
- A request that is not JSON, not objects, or has a non-object `expect` is refused the same way,
  on stderr. If every step ran but the closing tree read failed, the line says
  `PASS … read=failed (…)`: do not send the steps again.
- `FAST_SIMULATOR` / `FAST_UI_APP` are the defaults for `--simulator` / `--app`, `FAST_DEVICE` for
  `--device` on every `anytap runner` command. `--app` also names the bundle id the screen map
  records the steps under.

## Screen map (`anytap map`)

Every `anytap simulator` flow and every `anytap runner` flow or `do` adds what it read anyway
to a map of the app: which screens it saw, the selectable nodes on each (label, id, element
type per engine), and which step led from one screen to the next. Nothing extra is read or
tapped. The map lives in `~/Library/Caches/anytap/map/<bundle id>.json`, one per app, shared
by Simulator and iPhone runs.

```bash
anytap map                                    # every app with a map, size and file
anytap map com.apple.Preferences              # one line per screen and the steps from launch
anytap map com.apple.Preferences --find about # selector, types and steps for a label or id
anytap map com.apple.Preferences --screen s4  # every node of one screen
anytap map com.apple.Preferences --path-to about  # a guarded request to that screen, for `do`
anytap map clear com.apple.Preferences        # or: anytap map clear --all
```

- `--path-to <text>` prints `PATH … steps=N [select=…]` and one JSON array: the recorded steps
  from an entry screen (launch the app first) to the screen titled with the text (else the one
  showing it), each with an `expect` that only the next screen shows. Paste it into `do`: one
  request, one stop at the first surprise.
- A screen is known by its navigation title and its controls; scrolling stays on one screen.
- Only steps that succeeded become paths; a selector that timed out never does. A step with no
  tree read before it (a `tap_point` right after a `swipe`) starts from an unknown screen.
- A flow's last step has no destination unless an action after it read the tree; a `do` always
  ends with a read.
- Screens not seen for 60 days are dropped, at most 400 per app. A map is a hint from earlier
  runs: the flow still verifies, and deleting the folder is always safe.
- Labels can include user data (names, emails). Long text is not kept, but never copy a map
  into a repo, PR or ticket.
- `FAST_UI_MAP=0` turns recording off; a map that cannot be saved prints
  `map=not-saved (<reason>)` and never changes PASS/FAIL.

## Environment variables

- `FAST_UI_ROOT`: artifacts root for `anytap simulator` (runs, screenshots, videos).
- `FAST_UI_SESSION`: default `--session` for both engines.
- `FAST_VIDEO_LONG_SIDE` / `FAST_VIDEO_KBPS`: review-quality re-encode of recordings
  (960 / 800); `FAST_VIDEO_LONG_SIDE=0` keeps the original clip.
- `FAST_UI_KEEP_DAYS`: prune age for that root; `0` disables pruning.
- `FAST_UI_SKIP_LINT`: `0` lets SwiftLint run in test builds (default: skipped through the shim).
- `FAST_UI_LOCK_WAIT`: seconds a run waits for a busy simulator (0: fail at once).
- `FAST_UI_LOCK_DIR`: where the per-simulator locks and journals live
  (`~/Library/Caches/fast-ui/locks`).
- `FAST_UI_APP_LOG_DIR`: where `--app-log` spools the console during a run
  (`~/Library/Caches/fast-ui/app-log`; the simulator cannot write to `/tmp`). The file moves into
  the run folder at the end and the spool is deleted; a spool left by a killed run is replaced by
the next run on that simulator, and `anytap clean` lists it.
- `ANYTAP_DERIVED_DATA_ROOT`: shared Simulator build cache root
  (`~/Library/Caches/anytap/dd`).
- `FAST_DEVICE_ROOT`: artifacts root for `anytap runner`.
- `ANYTAP_EVIDENCE`: `0` files no evidence. `ANYTAP_EVIDENCE_DIR`: where evidence folders go
  (`~/Desktop`). `ANYTAP_EVIDENCE_TICKET` / `ANYTAP_EVIDENCE_PROJECT`: name the folder when the
  branch or checkout cannot (a copy of the base branch).
- `FAST_DEVICE_PROFILE`: provisioning profile UUID or path for the device runner.
- `FAST_DEVICE_DEVELOPER_DIR`: Xcode to build/run the device runner with.
- `FAST_DEVICE_PORT` / `FAST_DEVICE_IDLE`: runner port (8765) and idle timeout in seconds (300).
- `FAST_GUARD_WORDS` / `FAST_GUARD_SINGLE=1`: more destructive words; check one-action `do`
  requests too (the `ui-explorer` subagent sets it).
- `FAST_DEVICE_CACHE`: runner cache root.
- `FAST_DEVICE` / `FAST_SIMULATOR` / `FAST_UI_APP`: defaults for `--device`, `--simulator` and
  `--app` (step-by-step `do`).
- `FAST_UI_MAP=0`: no screen map recording; `FAST_UI_MAP_DIR`: map folder
  (`~/Library/Caches/anytap/map`).

## Cache model

The engine stores its app-build fingerprint, build lock and repo metadata inside the shared or
explicitly configured DerivedData directory. Every git worktree resolves the same cache key from
the real path of `git rev-parse --git-common-dir`. It never compares source timestamps with the `.app`
directory timestamp, because incremental Xcode builds can preserve an older
output timestamp and otherwise trigger the same build forever. If inputs change
during a build, no new fingerprint is committed and the next invocation safely
rebuilds once more.

Legacy flows that name `<project>/build/fast-ui-dd` keep working: when their `app_path` is also
inside that old default, the engine maps both paths to the shared cache and recommends removing
the keys. It does not delete the old directory. `anytap clean` reports shared-cache sizes, lists
entries whose git common dir vanished, and `--max-dd-gb N` adds least-recently-used entries until
the remaining live cache fits the cap; both are dry-runs without `--yes`.

## Troubleshooting

- Several iPhones connected → pass `--device` (name or UDID); the launcher never guesses.
- `is busy: another runner holds it` → another agent is serving that iPhone; use a
  different one. Never `stop` a runner you did not start.
- `no usable development profile` → sign in to Xcode once (Settings › Accounts)
  and run any app on that iPhone, or set `FAST_DEVICE_PROFILE`.
- `Unable to Install … identity no longer valid` → a revoked certificate; rerun
  with `--rebuild-runner` after removing it from the keychain.
- The device must be unlocked, in Developer Mode, trusting this Mac, with
  Settings › Developer › Enable UI Automation on if iOS asks.
- A tap reports PASS but nothing changed → check `labels` in the output; only
  on-screen elements match, so the target may need a `swipe` first.
