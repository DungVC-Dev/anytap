---
description: Test a screen or a flow on a phone: iPhone or Android
argument-hint: "<screen or flow; which phone>"
allowed-tools: Bash, Read, Grep, Glob, Write, Edit
disable-model-invocation: true
---

Read the `anytap` skill first and follow it. Test only this: `$ARGUMENTS`.

Pick the phone with `anytap devices`. Write the steps as one flow, run it, and report PASS or FAIL with the screenshots
that show it. Look at them yourself before you say PASS.
