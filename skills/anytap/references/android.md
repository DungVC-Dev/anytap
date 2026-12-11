# Android

Needs `adb` (`brew install --cask android-platform-tools`, or Android Studio). On a phone: Developer options ›
USB debugging, then accept this Mac; Xiaomi also wants "USB debugging (Security settings)" for touches. No
other UI test (Appium, Maestro, uiautomator) may hold the phone.

- `id` is the resource name without `package:id/`. A view's label is its content description, else its text,
  else its hint. Compose test tags need `testTagsAsResourceId`. Frames are in dp.
- `back` presses Back. `edge_swipe` from the side is not the same: with three-button navigation it presses a row.
- `press_button`: `home`, `back`, `recents`, `volume_up`, `volume_down`.
- `launch` starts the app afresh; `launch_arguments` are `am start` extras: `["--es", "key", "value"]`.
- `type_text` takes any letters, except into a password field that already has text.
- `set_switch` takes the label of the switch's row.
- Permission buttons are matched as shown: `ALLOW` on one phone, `Allow` on another.
- `--log` keeps the app's logcat lines of the run in `app.log`.
