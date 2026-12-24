---
description: Test phone and CarPlay together, on the Simulator or on Apple's CarPlay Simulator
argument-hint: "<screen or flow; simulator or iPhone on a cable>"
allowed-tools: Bash, Read, Grep, Glob, Write, Edit
disable-model-invocation: true
---

Read the `anytap` skill first and follow it. Then read its `references/carplay.md`. Test only this in CarPlay: `$ARGUMENTS`.

Run `anytap carplay doctor --target sim|hardware` first. A car that is not connected is VOID, not FAIL.
