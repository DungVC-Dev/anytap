# Android

Needs `adb` (`brew install --cask android-platform-tools`, or Android Studio). On a phone: Developer options ›
USB debugging, then accept this Mac; Xiaomi also wants "USB debugging (Security settings)" for touches. No
other UI test (Appium, Maestro, uiautomator) may hold the phone. Google's Android CLI (`android layout`,
`android input`) keeps holding it after its command ends: anytap then FAILs with the command that frees it. The other
way round, run `anytap stop` first; if `android` already failed, force-stop its server too, as it does not recover.

- `id` is the resource name without `package:id/`. A view's label is its content description, else its text,
  else its hint. Compose test tags need `testTagsAsResourceId`. Frames are in dp.
- An element is also found by what else it says, when nothing else has that name: the texts inside a row that is
  pressed as one (`{"label": "Wi-Fi", "element_type": "Cell"}`), a field's error, a tooltip, the title of a pane
  (`says` in a dump), and, by a whole `label` only, the state of a switch or a slider (`"ON"`, `"40%"`; `state` in
  a dump). A title is for waits and checks, not for taps.
- Heads-up notifications, the volume panel and floating buttons are on the screen too; the status and navigation
  bars are not.
- `back` presses Back. `edge_swipe` from the side is not the same: with three-button navigation it presses a row.
- `press_button`: `home`, `back`, `recents`, `volume_up`, `volume_down`.
- `press_key` also takes `home`, `end`, `page_up`, `page_down`, `forward_delete` and `f1` to `f12`.
- `launch` starts the app afresh; `launch_arguments` are `am start` extras: `["--es", "key", "value"]`.
- `type_text` takes any letters, except into a password field that already has text.
- `set_switch` takes the label of the switch's row.
- Permission buttons are matched whatever their case (`ALLOW` on one phone, `Allow` on another) and quotes.
- `--log` keeps the app's logcat lines of the run in `app.log`.

## Touches, reads and waits

- A tap goes to the view as it is at that moment: the helper on the phone looks the view up again first. Moved
  since the read, it is touched at the same place in it; under the status or navigation bar, the keyboard or an
  edge panel, it is pressed through accessibility; under another app's window (a dialog, a menu) the step fails
  and says whose; gone, the step looks for it once more.
- What lies under the status bar, the navigation bar or the keyboard is touched in the part that shows (apps drawn
  edge to edge, as Android 15 has them). Frames follow the screen as it is now: turned, folded or unfolded (each
  screen of a foldable has its own size and density), split.
- The phone says when its screen changes: a read when nothing changed costs a few milliseconds, a wait answers at
  the change, and a list that coasts is waited for until it stops.

## Phone settings

The same steps as on an iPhone, through adb's shell; nothing is installed.

| Step | Fields | Android |
|---|---|---|
| `set_location` | `latitude`, `longitude`; or `route: [[lat, lon], …]` and `speed_kmh` (50 by default); `clear: true` | emulator: its own GPS (`emu geo fix`), any Android; phone: Android 12 or later (test providers, Location on) |
| `set_condition` | `profile`: `3G`, `DSL`, `Edge`, `LTE`, `Very Bad Network`, `Wi-Fi`, `Wi-Fi 802.11ac`, `100% Loss` (Airplane Mode), `off` | emulator: speed and delay; phone (Android 12+): download speed only. Airplane Mode: Android 11+ |
| `set_appearance` | `appearance`: `light` / `dark` | any |
| `orientation` | `value`: `portrait`, `landscape_left`, `landscape_right`, `portrait_upside_down` | any; an app that holds its orientation stays (the answer says so) |
| `set_clipboard`, `assert_clipboard` | `text`; `assert_clipboard` as `assert_value` (`equals`, `contains`, `matches`) | any |
| `set_permission` | `service` (`camera`, `microphone`, `location`, `photos`, `media-library`, `contacts`, `calendar`, `bluetooth`, `motion`, `health`, `local-network`, `notifications`, `phone`, `sms`, or an `android.permission.…` name), `action`: `grant` / `revoke` / `reset`; location's `option`: `never`, `while_using`, `always`; `package` (the flow's app by default) | any (the app must ask for it in its manifest) |

- A route plays while the flow goes on: the answer gives `route_seconds`; `pause` for it, or check the app on the way.
- What would outlive the run is undone: the network at the flow's end (`setup.keep_conditions: true` keeps it),
  the location and the orientation when the helper ends (`anytap stop`, 5 idle minutes), or when the next one
  starts if it was killed. `set_appearance` stays as set.
- Android ends an app whose permission is taken back: an app that was running is launched again. `reset` takes the
  permission back and lets the app ask again.
- A toast shows as a text for as long as it is up: `{"type": "wait", "label_contains": "Saved"}`.

## Where a step's time goes

`metrics.json` and `--json` carry `timings`: for each step that ran, `seconds` in all, and of them `find` (until the
target was on screen and found), `touch` (the tap or gesture itself) and `expect` (waiting for its `expect`). A slow
step with a large `expect` is an app that is slow to answer; a large `find` is a target that came late or a long
`scroll_to`. Every phone gives them.
