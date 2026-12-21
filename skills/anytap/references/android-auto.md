# Android Auto

The phone's Android Auto on a car's screen in a window of this Mac: Google's Desktop Head Unit (Android Studio
› SDK Manager › SDK Tools › Android Auto Desktop Head Unit Emulator). The phone needs USB debugging and Android
Auto set up once.

```bash
anytap auto start [--device <name|id>]
anytap auto do '[{"type":"tap_label","label":"Maps"},{"type":"screenshot","name":"maps"}]' --out <dir>
anytap auto stop
```

Android tells no one what is on a car's screen, so labels are read from the picture: an icon with no words has
none; use `tap_point` on what `labels` or a screenshot shows.

Steps: `labels` `wait` `wait_absent` `assert_absent` `tap_label` `tap_point` `press_button` `screenshot`
`pause` `command` (`day`, `night`, `restrict all`, `mic begin`, …: any of the head unit's own).
