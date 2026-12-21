# Amplitude events

Never read the workbook, a log or a whole report: each command prints one line and the rows that are wrong.
Work in a scratch folder.

1. `anytap amplitude plan <plan.xlsx> --out events.json`
2. `anytap amplitude code events.json <repo>/<App>/Sources --out static.json` compares the plan with the source, no
   phone needed: MISSING (not in the code), KEYS (properties differ), UNPLANNED (not in the plan). Often enough.
3. `anytap amplitude key <built .app> --project <repo>` (iPhone). Exit 2: the build sends to **production**. Stop and
   tell the user. `KEY unknown`: ask. On Android, ask which project the build sends to.
4. Run one flow per journey with `--log` (`anytap simulator` and `anytap runner`: `--app-log`).
5. `anytap amplitude match events.json <run folder or .har> --expect journey.json --out report.md`, where journey.json is
   `[{"event": "Home Viewed", "params": {"source": "tab"}, "once": true}]`. With `-` instead of events.json it lists
   what fired.

The app must print its events. The expected line is `[TRACKING][Amplitude] event=<name> params=<…>`, with the
parameters as JSON, Swift or Kotlin prints them. For any other line:
`--line 'Track: (?P<event>[^ ]+) (?P<params>\{.*\})'`.

Statuses: PASS, FAIL (wrong keys or value), MISSING, DUPLICATE (`once` fired twice), EXTRA (planned, not expected
here), UNPLANNED. MISSING is the app's fault only if the run reached the screen that fires it. `captured=0` means the
build prints no events; say that instead of reporting them all missing.

Before the first run of a task that could fire events, ask once whether to check them, unless the user already said.

## Only the plan, no source, no Xcode

A build from TestFlight, the App Store or an APK prints no events, so `code`, `key` and `match` have nothing to read:
what arrived in Amplitude is the only evidence. Before any run, ask in one message for what is missing:

1. The app installed on the phone (or the .ipa/.apk), and the account to sign in with, if one is needed.
2. A way to see the events. Both is best: the proxy shows what the app sent, MCP what Amplitude kept, so a
   difference tells whose fault it is. Offer both; one alone is enough to start:
   - Amplitude's MCP server connected in this agent, with read access. If its tools are not there, ask the user to
     add it and sign in.
   - Or a proxy on this Mac (mitmproxy, Charles, Proxyman) that the phone goes through, with its certificate
     trusted on the phone. The user sets the phone up (Wi-Fi proxy, certificate) and undoes it after; never change
     those settings yourself. It shows each event the moment it is sent, with no wait.
3. The project that build sends to (dev or staging). Never a Production project.
4. How to find the test phone in Amplitude: the test account's user ID, or the device ID (an app's debug menu often
   shows it). Without one, match by time and device model, and say that another tester in the same minutes can
   mix in.

Then: `plan`, one flow per journey on the phone, and read what was sent:
- MCP: wait about a minute, then query the events of that user or device since the flow started.
- Proxy: ask the user to export the session as HAR (Charles, Proxyman, mitmproxy, a browser), one file per
  journey, then `anytap amplitude match events.json journey.har --expect journey.json --who <user or device id>`.
  It finds Amplitude's requests by their body, so a custom server URL works too; base64 and gzip bodies are read.
  `captured=0` with "N Amplitude requests": another `--who`. An app that pins its certificates sends nothing
  through the proxy: say so and use MCP.
- Both: judge the app on the proxy, then confirm with MCP. Sent but not in Amplitude: blocked or filtered events,
  a transformation, or another project; report it as Amplitude's setup, not the app's fault. In Amplitude but
  changed (name, properties): the same.

Report as below. Not testable this way: why an event did not fire (no source), and events the phone cannot cause.
The project rule still holds: a build that sends to Production is not tested.

- With Amplitude's MCP tools, confirm what arrived. **Read only**: never create, change, delete or share anything,
  even when the plan and Amplitude disagree. Never query a Production project.
- Never tap buy, subscribe or restore. Backend events, real sign-in and purchases cannot be tested here: say so.
- Report one table per journey (Event | Status | Detail), then the app's faults, then what was not testable.
