#!/usr/bin/env bash
# Compiles FastAgent.java to agent.dex, which the helper carries. Needs a JDK and the Android SDK
# (platform 35, build-tools); nobody else does. Run it after editing FastAgent.java.
set -euo pipefail
cd "$(dirname "$0")"
sdk="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
[[ -z "${JAVA_HOME:-}" ]] || export PATH="$JAVA_HOME/bin:$PATH"
jar="$(ls "$sdk"/platforms/android-35/android.jar)"
d8="$(ls "$sdk"/build-tools/*/d8 | tail -1)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
javac -nowarn --release 11 -cp "$jar" -d "$work" FastAgent.java
"$d8" --release --min-api 29 --lib "$jar" --output "$work" "$work"/*.class
cp "$work/classes.dex" agent.dex
shasum -a 256 FastAgent.java | cut -d' ' -f1 > agent.sha256
ls -l agent.dex
