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
| iPhone, iOS 26, USB | `anytap` (below); see "iOS 26" below |
| Android 10 or later, phone or emulator | `anytap` (below); read [references/android.md](references/android.md) |
| iPhone, iOS 17 to 25, USB | `anytap` (below); see "iOS 17 to 25" below; prefer an iPhone with iOS 26 or 27 when there is one |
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
anytap suite flows/ [--junit out.xml] [--retries 1]   # every flow of a folder; `suite runner|simulator` for those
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
`assert_count` `assert_value` `dump` `screenshot` `pause` `wait_text` · `tap_label` `tap_first` `tap_nearest` `tap_point` `tap_text`
`tap_alert` `long_press` `double_tap` `drag` `swipe` `edge_swipe` `scroll_to` `pull_to_refresh` `back` ·
`type_text` `clear_text` `press_key` `key_combo` `dismiss_keyboard` `set_switch` `press_button` · iPhone and Android:
`orientation` `set_appearance` `set_clipboard` `assert_clipboard` `set_location` (a point, or a `route`)
`set_condition` (fields as in [references/runner.md](references/runner.md) and below) · Android only:
`set_permission` `grant` and `revoke` ([references/android.md](references/android.md)) · iPhone only: `pinch`
`two_finger_tap` `two_finger_drag` `set_slider` `set_picker`.
`scroll_to`'s and `swipe`'s `direction` is the way the finger moves: `up` (the default) shows what is below.

- `tap_text`, `wait_text` (`text`: a whole line, or `text_contains`; any case): read from a picture of the screen. Only for a
  game or a canvas whose elements `labels` does not show. A tap needs an `expect`; near a floating bar use `tap_label`.

On an iPhone `type_text` takes only what a US keyboard has. A field without a caption is found by its placeholder, until it
holds text: then by `"element_type": "TextField"` or its `id`.

In a sandbox (Codex), anytap reaches no phone: request to run every `anytap` command outside it, from the first.

**Selectors**: `label`, `label_contains`, `id`, `value`, `element_type`, `enabled`, `label_is_empty`, `frame`.
Any step: `optional`, `timeout`, `post_delay`, `expect`. `tap_label` means a button, or the one
list row or text of that name when no button has it, unless `element_type` says otherwise.

**Setup**: `launch`, `launch_arguments`, `optional_permission_labels` (`"allow"`, `"deny"` or a list).

## Rules

- One flow: the shortest way to the state, then an assertion of the outcome. More cases only when asked.
- Every gesture carries an `expect`. The answer lists the visible labels: no `dump` or `pause` as a habit.
- Unknown screen: go step by step with `do`, then write the flow from what worked.
- After two failed reruns, stop and report. Never switch to another driver.
- A destructive-looking step (Delete, Pay, Send, Sign Out…) among several is refused; send it alone, and only
  when the user asked for it. Change no setting the user did not name.
- `note="'Save' is disabled"` on a PASS line: the tap went to a button that takes none.
- `busy` means another run holds the phone. Never stop a run that is not yours.
- `crash=file://….ips` in a FAIL line: the app under test crashed (iPhone). Read that report before a rerun.
- `touched=no` in a FAIL line: the step sent nothing to the phone, so it is safe to send again. `touched=yes`: it did, or
  may have. Look at the screen before you repeat a Send, a Pay or a toggle. No word: that step only looks.
- **System prompts** (camera, tracking, location, …) cover the app, and every step fails until one is answered. Declare the
  answer, not the button: `"optional_permission_labels": "deny"` in a flow's `setup`, `--prompt-labels deny` for a `do`
  (each `do` anew). anytap finds the button of any permission, on iPhone and Android, in the phone's language. `"allow"`
  takes "while using the app" and full access: use it when what is tested needs the permission, otherwise `deny`.
  Different answers in one flow: rules by a part of the title, then the answer for the rest, such as
  `[{"title_contains": "camera", "tap": "allow"}, "deny"]`; a button's own label works in both places.
  The title is compared in the phone's language: on a Vietnamese phone "camera" may match and "photo" does not, and the
  prompt then gets the answer for the rest. A system question that is no permission is left alone: `tap_alert`.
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
| `pinch`, `two_finger_tap`, `two_finger_drag` (several fingers in one touch report) | Yes | Yes |
| `set_slider`, `set_picker` (a step at a time, as VoiceOver's swipe up and down) | Yes | Yes |
| `set_location` (`latitude`, `longitude`; `clear: true`) | Yes | Yes |
| `set_location` with `route` (`[[lat, lon], …]`, `speed_kmh`, 50 by default; `wait: true` waits for its end) | Yes | Yes |
| `set_condition` (`profile`: Network Link Conditioner's `3G`, `Edge`, `LTE`, `Very Bad Network`, `100% Loss`…, the phone's own such as `SlowNetwork3GGood`, or `off`; `condition`: `network` (default), `thermal`, `gpu`) | Yes | Yes |
| `set_appearance`, `set_clipboard`, `assert_clipboard` | Yes | Yes |
| `orientation` (portrait, portrait_upside_down, landscape_left, landscape_right) | Yes | Yes |
| `press_key`: a character (`"a"`, `"A"`), `home`, `end`, `page_up`, `page_down`, `forward_delete`, `f1`–`f12` | Yes | Yes |

- A question in a bubble with an arrow (iOS 27's "Discard Changes") is no alert: `tap_label` its button.
- `set_slider` steps as the slider does (UIKit: 10 %): without `tolerance` it stops at the nearest step.
- `set_location` holds until `clear: true`, `anytap stop` or 5 idle minutes. Clear it when done. An app that is already
  listening may show the old place until it asks again. A far place also moves the phone's clock (automatic time
  zone), which can take minutes to come back: use places in its own time zone.
- A flow that turned the phone ends upright. `set_clipboard`: an app may ask before it pastes.
- A route moves the location a point a second in the background; the phone stays at its last point. A
  `set_condition` lasts until the flow (or `do`) ends, failed or not; a wrong `profile` lists the phone's own.
  `set_appearance` goes back when the helper ends.

`set_permission` (reset) and `press_button` `siri` / `action` / `camera` exist only in XCUITest, on every iOS. A flow or `do` with any of them goes, whole, to `anytap runner` by itself when
Xcode is on the Mac, after one `RUNNER step N: …` line that says why; without Xcode it fails with that reason.
`shake`, `push_notification` and `lock` as a step run on no iPhone (the runner refuses them too): use
`anytap simulator`, or `anytap lock` after the flow. The runner has no `set_condition` and no `route`: a request that
mixes them with a "runner" step fails before it starts, so put them in separate flows.
Speed, same Settings flows, warm: anytap 4.7–6.2 s against the runner's 7.6–11.9 s on iOS 26, and about a quarter
faster on iOS 27.

## iOS 26

Touches and keys are real, as on iOS 27: taps, `double_tap`, `long_press`, `swipe`, `drag` (held too), `pinch`,
`press_button` and `press_key`. What differs:

- `type_text` sets the field's text at once, so a Telex keyboard or autocorrection does not change it. With text
  selected (`double_tap`, `long_press`) it types keys, which replace the selection.
- `orientation` turns the phone; an app that does not turn, such as Settings, stays upright.
- The screen is kept on while a flow runs. `launch` wakes a sleeping iPhone without a passcode; with one, unlock it first.
- `set_picker` on a SwiftUI wheel: iOS 26 and 27 give rows by number only, so `option` is the row's number from 0.
- iOS 26 now and then brings a restarted app up black. `launch` starts it again by itself, up to twice, and then fails
  with "came up black".

## An iPhone on Wi-Fi

- It must be paired with this Mac once, over the cable: `anytap wifi --device <name>`. When the user wants to go without
  the cable and `anytap devices` shows `wifi=not-paired`, or the iPhone is not listed, **tell them**: plug it in, let you run
  `anytap wifi`, then pull the cable. Do not pair an iPhone they did not mean.
- After that always pass `--device <name>`. Same network, iPhone unlocked. "away" in `anytap devices` means it is not heard.
- The first command takes about 10 s more; give a `wait` its default timeout or longer.

## iOS 17 to 25

`anytap devices` shows `engine=legacy`. Touches and keys are real, in any app. What differs from iOS 26:

- Select by the text as it is written on the screen (`"label": "Wi-Fi"`, not `"Wi-Fi, Home"`): that look takes about
  0.3 s. `id`, `value`, `enabled`, an `element_type`, `dump`, `assert_value` and the absence of a text that was never on the
  screen read the elements one by one (2 to 5 s, and a long list scrolls meanwhile): use them only where a text does not do.
- A button without a text: `tap_point`. In an app built for debugging its label or `id` works too.
- `type_text` takes any text. What the phone's keyboard would change is pasted; anytap answers "Allow Paste" and puts the
  clipboard back. `press_key` types plain keys: a Telex keyboard changes them.
- `back` taps the back button; `edge_swipe` from the bottom presses Home, from the right does nothing.
- `set_slider` and `set_picker` need an app built for debugging. `orientation` needs `anytap runner`.
- `anytap runner …` (Xcode) still runs any flow on these iPhones, for a user who prefers it.

A request with a step this engine cannot take runs, whole, through `anytap runner` when Xcode is on the Mac
(one `RUNNER step N: …` line says why); without Xcode it fails before it starts and lists every such step.
An iPhone before iOS 17 goes through `anytap runner` (`engine=runner`); without Xcode, anytap says so.
