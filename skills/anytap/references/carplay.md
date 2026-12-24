# CarPlay flows

`anytap carplay` combines the existing phone engines with a driver for the car surface. Phone steps
default to `"surface":"phone"`; car steps say `"surface":"car"`. Every car step needs a descriptive
`name` or `comment`, because coordinates alone are not reviewable.

## Rig checks

```sh
anytap carplay doctor --target sim [--udid agent-tmp-...]
anytap carplay doctor --target hardware [--device <name-or-udid>]
```

Doctor is read-only and prints `OK`, `WARN`, or `FAIL` with a fix. Simulator runs use a disposable
simulator named `agent-tmp-*`; the launcher refuses every other one, so do not reuse a person's.

**Xcode 27** (no Simulator.app): nothing to arm or install. The run boots the simulator, attaches a
car to its TV-out screen and leaves it attached for the next run; a car that does not come up gets one
reboot. The size is always 720×480 (`720x480@1`, the default there); a flow that asks for another
one fails and says so. Coordinates from 0 through 1 fit every size. To take the car away, reboot the
simulator.

**Xcode 26.6** at `/Applications/Xcode.app`: its `Simulator.app`, an iOS 26.5 runtime by default, an armed CarPlay display, and `baguette`. The launcher resolves
`ANYTAP_BAGUETTE`, `$ANYTAP_BAGUETTE_DIR/baguette`, the pinned copy under
`~/.local/share/anytap/baguette`, `$ANYTAP_BIN_DIR/baguette`, `~/.local/bin`, then `PATH`. Install a
missing pin with `anytap tools install baguette`; doctor never installs it.
For an iOS 27 runtime, point `setup.carplay_arm_script` at the project's iOS-27 arming script.
Only one Simulator.app and one CarPlay window may run at once. The launcher opens menus only
through System Events and never sends mouse clicks to Simulator.app.

Never run `xcrun simctl io ... screenshot --display external`: on iOS 27 it remodes TVOut and
restarts CarPlay. `anytap simulator` and XCUITest cannot see the car framebuffer either.

Hardware runs need Apple's standalone CarPlay Simulator from Additional Tools, an unlocked iPhone
over USB, and a DEV/STG build with the right CarPlay entitlement. Quit and relaunch the whole
CarPlay Simulator app after every device install; reopening only its session window is insufficient.
When `app.install_path` is present, the launcher installs through the existing device engine and
performs that full app relaunch automatically.
If the screen says **Automaker UI**, or its toolbar is **Disconnected**, the case is `VOID`, not
`FAIL`. Use `carplay_connect` / `carplay_disconnect` for CPR route-loss cases.

Simulator.app has no video-in-car. A committed `carplay-video` build can be hidden there; browse
tests normally use a throwaway audio-entitled build created outside the app repository. Never edit or
commit the project's entitlement. Point the flow at the resulting `.app` with `app.prebuilt: true`,
`app.app_path`, and `setup.fresh_install: true`. Rebuild normally before judging release behavior.
Cases marked 🚗 need a video-capable Apple CarPlay Simulator profile or a real car, not Simulator.app.

## Displays

With Xcode 27 there is one size, 720×480. With Xcode 26.6 the flow default is `widescreen`. Override one run with exactly one display:

```sh
anytap carplay run flow.json --target sim --display widescreen
anytap carplay run flow.json --target sim --display standard
anytap carplay run flow.json --target sim --display 720x480@1
```

| Name | Pixels | Scale | Purpose |
|---|---:|---:|---|
| `widescreen` | 1920×720 | 2 | default / normal review |
| `standard` | 800×480 | 2 | small head unit / clipping check |
| `hd` | 1280×720 | 2 | optional |
| `WxH@S` | custom | custom | project-specific or iOS 27 fallback |

`widescreen` adds no run-name suffix. A non-default selection gets a name such as
`browse@cp-standard`. Changing the size shuts down and reboots the simulator, so one command accepts
one size. Run the command again only when the user explicitly asks for another size; never add the
small-head-unit pass by default. If the requested display is already armed, the launcher skips
re-arming and the reboot. When the size differs, it exits Simulator.app through System Events to
clear the cached CarPlay mode, but refuses if any non-`agent-tmp-*` Simulator window is open; it does
not shut down or delete the user's simulator devices. The project owns arming:

```json
"setup": {
  "carplay_display": "widescreen",
  "carplay_arm_script": "/absolute/project/tools/carplay_sim_display.sh"
}
```

The launcher calls the script as `<script> <udid> <width> <height> <scale>`. It never copies or
modifies project scripts.

## Actions

A `car_tap` does not check that anything changed: follow it with `car_wait_stable` and look at the
picture. With Xcode 26.6 car input uses one persistent `baguette input --display carplay` session, sends a warm-up
event, and heals/retries once if input fails. Coordinates can be display pixels or normalized
numbers from 0 through 1.

```json
{"surface":"car","type":"car_tap","name":"Open TV card","x":0.55,"y":0.42}
{"surface":"car","type":"car_swipe","name":"Next shelf","x1":1700,"y1":500,"x2":500,"y2":500}
{"surface":"car","type":"car_screenshot","name":"TV shelves"}
{"surface":"car","type":"car_wait_stable","name":"Loaded shelves","timeout":8}
```

Apple's CarPlay Simulator app also takes the buttons around its screen:

```json
{"surface":"car","type":"carplay_connect","name":"Plug in","timeout":20}
{"surface":"car","type":"car_press","name":"Back","button":"back"}
{"surface":"car","type":"car_press","name":"Choose","button":"select"}
```

`button` is `carplay`, `back`, `home`, `siri`, `up`, `down`, `left`, `right`, `select` (the knob), `play`, `pause`,
`previous` or `next`. A press needs no pointer, except `select`. `car_tap` and `car_swipe` are in the window's points (or parts of it
from 0 to 1): they bring that window to the front, use the Mac's pointer for a moment, then put both back, so do not
use the mouse during a run. The app that runs anytap needs Accessibility and Screen Recording permission. The app keeps
a window for each iPhone it has seen; anytap uses the one with the name of the flow's iPhone.

Phone steps on hardware go through anytap's own engine and need no runner; `"engine":"runner"` under `app` sends them
through XCUITest. macOS window
capture is black for protected video; that is not proof that the car got no picture. For a cast/HLS
case, fetch `live.m3u8`, `init.mp4`, and the newest segment from the iPhone's 169.254 address,
concatenate init + segment, and extract one frame with ffmpeg as the product runbook describes.

Every successful run automatically saves final phone and car screenshots. `--record` is hardware-only
and records Apple's standalone CarPlay Simulator window. Simulator.app runs reject it clearly; use
`car_screenshot` / `car_wait_stable` instead. An optional top-level `"case":"CPR-01"` is printed and written to
`metrics.json`; `anytap report` uses it as the row key.

For widgets, verify the actual car render (background removal/mirror, margins, current lyric line)
and the app's `buildMarker`; a running Live Activity does not prove the CarPlay widget is advancing.
