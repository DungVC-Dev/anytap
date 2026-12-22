---
name: anytap
description: Use when asked to run, verify, re-test or screenshot a screen or flow of an iPhone or Android app on a real phone, an Android emulator, the iOS Simulator, iPhone Duo, CarPlay or Android Auto, including system apps such as Settings, several phones at once, PR evidence, or Amplitude events against a tracking plan. Not for release, archive or full-suite runs.
---

# anytap

One command, `anytap`, drives phones from JSON steps. Nothing is installed on the phone and no Xcode is
needed, except where the table says so. If the shell does not find it, it
is `bin/anytap` of this plugin, two folders above this file's folder: call it by that full path. Else: install
it from https://github.com/DungVC-Dev/anytap.

| Test on | Use |
|---|---|
| iPhone, iOS 27 or later, USB | `anytap` (below) |
| iPhone, iOS 26, USB | `anytap` (below), through accessibility: no touch, see "iOS 26" below |
| Android 10 or later, phone or emulator | `anytap` (below); read [references/android.md](references/android.md) |
| iPhone, iOS 17 to 25, USB | `anytap` (below), limited and slow (prefer an iPhone with iOS 26 or 27), through the Accessibility Inspector's service: reads any app, presses only in debug builds; see "iOS 17 to 25" below |
| iPhone before iOS 17 | `anytap` takes it to `anytap runner` by itself (Xcode): same command and JSON |
| A video, or a step only XCUITest has | `anytap runner` (Xcode), which `anytap` hands such a flow to by itself: [references/runner.md](references/runner.md) |
| A booted iOS Simulator | `anytap … --device <its id>` (below; needs Xcode). It reads no text inside web pages |
| A Simulator turned sideways, recorded or with more than one display (iPhone Duo), pinch, dark mode | `anytap simulator` (Xcode): [references/simulator.md](references/simulator.md) |
| CarPlay | `anytap carplay` (Xcode): [references/carplay.md](references/carplay.md) |
| Android Auto | `anytap auto`: [references/android-auto.md](references/android-auto.md) |
| Amplitude events | [references/amplitude.md](references/amplitude.md) |
| A `--record` session's videos | [references/review.md](references/review.md) |
| Liquid Glass | [references/liquid-glass.md](references/liquid-glass.md) |

With a phone plugged in, use the phone. On a Simulator request without Xcode, say that the Simulator comes
with Xcode, and offer a phone.

## Run

```bash
anytap devices                       # then --device <id or name>; a,b or all runs on several at once
anytap flow.json [--device …] [--install <apk|ipa|app>] [--log] [--before] [--json]
anytap do '[{"type":"launch"},{"type":"tap_label","label":"About","expect":{"label":"Name"}}]' --app <id>
anytap check | stop | lock           # what is missing; free the phone; lock it
```

```json
{
  "version": 1,
  "name": "open-about",
  "expect": "About page on screen",
  "app": {"ios": "com.apple.Preferences", "android": "com.android.settings"},
  "actions": [
    {"type": "tap_label", "label": "General", "on": "ios"},
    {"type": "scroll_to", "label": "About phone", "on": "android"},
    {"type": "tap_first", "label_contains": "About", "expect": {"label_contains": "Model"}},
    {"type": "screenshot", "name": "about"}
  ]
}
```

A step with `"on"` runs only on that platform. `"app": {"bundle_id": …}` or `{"package": …}` is enough for
one. The Home Screen is the app `home`.

**Actions**: `launch` `activate` `terminate` `open_url` · `wait` `wait_absent` `wait_change` `assert_absent`
`assert_count` `assert_value` `dump` `screenshot` `pause` · `tap_label` `tap_first` `tap_nearest` `tap_point`
`tap_alert` `long_press` `double_tap` `drag` `swipe` `edge_swipe` `scroll_to` `pull_to_refresh` `back` ·
`type_text` `clear_text` `press_key` `key_combo` `dismiss_keyboard` `set_switch` `press_button` · iPhone and Android:
`orientation` `set_appearance` `set_clipboard` `assert_clipboard` `set_location` (a point, or a `route`)
`set_condition` (fields as in [references/runner.md](references/runner.md) and below) · Android only:
`set_permission` `grant` and `revoke` ([references/android.md](references/android.md)) · iPhone only: `pinch`
`two_finger_tap` `two_finger_drag` `set_slider` `set_picker`.
`scroll_to`'s and `swipe`'s `direction` is the way the finger moves: `up` (the default) shows what is below.

On an iPhone `type_text` takes only what a US keyboard has.

In a sandbox (Codex), anytap reaches no phone: request to run every `anytap` command outside it, from the first.

**Selectors**: `label`, `label_contains`, `id`, `value`, `element_type`, `enabled`, `label_is_empty`, `frame`.
Any step: `optional`, `timeout`, `post_delay`, `expect`. `tap_label` means a button unless `element_type` says
otherwise.

**Setup**: `launch`, `launch_arguments`, `optional_permission_labels` (the buttons that may answer prompts).

## Rules

- One flow: the shortest way to the state, then an assertion of the outcome. More cases only when asked.
- Every gesture carries an `expect`. The answer lists the visible labels: no `dump` or `pause` as a habit.
- Unknown screen: go step by step with `do`, then write the flow from what worked.
- After two failed reruns, stop and report. Never switch to another driver.
- A destructive-looking step (Delete, Pay, Send, Sign Out…) among several is refused; send it alone, and only
  when the user asked for it. Change no setting the user did not name.
- `busy` means another run holds the phone. Never stop a run that is not yours.
- Prompt answers: declare only the one that is safe, such as "Don't Allow".
- Finished: `anytap stop`. Until then (or 5 idle minutes) anytap keeps the phone's screen on.
- Relay each `file://` path as a link.

## Evidence

A flow that passes in a git checkout is filed by itself in `~/Desktop/<project> <ticket>/`, with a captioned
sheet; the ticket is the branch's `ABC-12`. `--before` files a run that failed at its outcome: the bug. Give it
words with `"evidence": {"ticket", "label", "caption", "case", "shots": ["name"]}`; `"evidence": false` turns it
off. To change a sheet, edit `source/sheet.json` there and run `anytap evidence <it>`.

## What only `anytap runner` does

anytap does these itself, with no Xcode, through the services Xcode's Device Hub uses:

| Step | iOS 27 | iOS 26 |
|---|---|---|
| `pinch`, `two_finger_tap`, `two_finger_drag` (several fingers in one touch report) | Yes | runner |
| `set_slider`, `set_picker` (a step at a time, as VoiceOver's swipe up and down) | Yes | Yes |
| `set_location` (`latitude`, `longitude`; `clear: true`) | Yes | Yes |
| `set_location` with `route` (`[[lat, lon], …]`, `speed_kmh`, 50 by default; `wait: true` waits for its end) | Yes | Yes |
| `set_condition` (`profile`: Network Link Conditioner's `3G`, `Edge`, `LTE`, `Very Bad Network`, `100% Loss`…, the phone's own such as `SlowNetwork3GGood`, or `off`; `condition`: `network` (default), `thermal`, `gpu`) | Yes | Yes |
| `set_appearance`, `set_clipboard`, `assert_clipboard` | Yes | Yes |
| `orientation` (portrait, portrait_upside_down, landscape_left, landscape_right) | Yes | runner |
| `press_key`: a character (`"a"`, `"A"`), `home`, `end`, `page_up`, `page_down`, `forward_delete`, `f1`–`f12` | Yes | `return` and `delete`; else runner (its keys only) |

- A question in a bubble with an arrow (iOS 27's "Discard Changes") is no alert: `tap_label` its button.
- `set_slider` steps as the slider does (UIKit: 10 %): without `tolerance` it stops at the nearest step.
- `set_location` holds until `clear: true`, `anytap stop` or 5 idle minutes. Clear it when done. An app that is already
  listening may show the old place until it asks again. A far place also moves the phone's clock (automatic time
  zone), which can take minutes to come back: use places in its own time zone.
- A flow that turned the phone ends upright. `set_clipboard`: an app may ask before it pastes.
- A route moves the location a point a second in the background; the phone stays at its last point. A
  `set_condition` lasts until the flow (or `do`) ends, failed or not; a wrong `profile` lists the phone's own.
  `set_appearance` goes back when the helper ends.

`set_permission` (reset) and `press_button` `siri` / `action` / `camera` exist only in XCUITest, on every iOS, and so
do the "runner" steps above on iOS 26. A flow or `do` with any of them goes, whole, to `anytap runner` by itself when
Xcode is on the Mac, after one `RUNNER step N: …` line that says why; without Xcode it fails with that reason.
`shake`, `push_notification` and `lock` as a step run on no iPhone (the runner refuses them too): use
`anytap simulator`, or `anytap lock` after the flow. The runner has no `set_condition` and no `route`: a request that
mixes them with a "runner" step fails before it starts, so put them in separate flows.
Speed, same Settings flows, warm: anytap 4.7–6.2 s against the runner's 7.6–11.9 s on iOS 26, and about a quarter
faster on iOS 27.

## iOS 26

iOS 26 gives anytap the screen's elements and screenshots, but takes no touch or key from a Mac (Apple: "Remote
control requires iOS 27.0 or later"). anytap then acts through accessibility, on elements only:

- `tap_label`, `tap_first`, `tap` with a selector, `tap_alert`, `set_switch`: the element is pressed.
  `tap_point` presses the smallest element at that point.
- `swipe`, `scroll_to`, `pull_to_refresh`: the list under the swipe moves a page. `back` works.
- `type_text` and `clear_text`: the field's text is set (the field must have the keyboard: tap it first, or
  give a selector). `press_key` `delete` removes a character, `return` presses the
  keyboard's Return. `long_press` opens the element's context menu.
- Through `anytap runner`, by itself (above): `double_tap`, `press_button`, other keys, `key_combo`,
  a `drag` that holds (give `"hold": 0` for a plain one), and the "runner"
  steps of the table.
- `set_picker` on a SwiftUI wheel: iOS 26 gives rows by number only, so `option` is the row's number from 0.

A view that reacts only to a touch, not to accessibility, does not answer a press: check the screen after it.

## iOS 17 to 25

Supported, but not well: several times slower than iOS 26, and presses reach only debug builds. Say so to the user when
their iPhone is one of these, and prefer an iPhone with iOS 26 or 27, or `anytap runner`, when there is one.

`anytap devices` shows `engine=legacy`. anytap reads the app in front through the service of Xcode's
Accessibility Inspector (labels, ids, values, kinds; ~25 ms an element), with no Xcode:

- Any app: `wait`, `wait_absent`, `assert_*`, `dump`, `screenshot`, `launch`, `activate`, `terminate`,
  `open_url`, `set_location`, `set_appearance`, `set_condition`, clipboard.
- Only an app built for debugging (run from Xcode or signed for development): `tap_label`, `tap_first`, tap by
  `id`, `back`, `tap_alert`, `set_switch`, `swipe`/`scroll_to` (a page at a time), `set_slider`, `set_picker`,
  `type_text`, `clear_text`, `press_key` `return` and `delete`, `dismiss_keyboard`. iOS ignores these actions in
  Apple's, App Store and TestFlight apps, so anytap refuses them there and says so.
- No frames: `dump` has none, and `tap_point`, `double_tap`, `long_press`, `drag`, `pinch`, two fingers, other keys,
  buttons, `pull_to_refresh`, `edge_swipe`, `tap_nearest` and `orientation` need `anytap runner`.
- A read moves VoiceOver's cursor through the screen: a long list scrolls while it is read.
- Text is typed key by key on the phone's keyboard (8 letters and a check: 7.6 s). A Telex keyboard or autocorrection changes it, and
  the step then fails and says what the field holds.
- A system prompt (a permission) can be read, not pressed, and covers every app until it is answered by hand or by
  `anytap runner`.
- Launch the app once and send all steps as one flow or as `do` calls on it: a step takes 2 to 10 s here.

A request with a step this engine cannot take runs, whole, through `anytap runner` when Xcode is on the Mac
(one `RUNNER step N: …` line says why); without Xcode it fails before it starts and lists every such step.
An iPhone before iOS 17 goes through `anytap runner` (`engine=runner`); without Xcode, anytap says so.
