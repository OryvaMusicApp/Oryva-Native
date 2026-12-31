#!/usr/bin/env bash
set -euo pipefail
umask 077
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
export HOME="$dir" XDG_CONFIG_HOME="$dir/config" ORYVA_TEST_PROFILE="$dir/config"
export XDG_DATA_HOME="$dir/data" XDG_RUNTIME_DIR="$dir/run" XDG_CURRENT_DESKTOP=GNOME
unset WAYLAND_DISPLAY
export XDG_SESSION_TYPE=x11
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME"
eval "$(printf 'test-only\n' | gnome-keyring-daemon --unlock --components=secrets)"
python3 -c 'from pathlib import Path
import runpy, sys
runpy.run_path("scripts/desktop-preview.py")["migration_runtime"](Path(sys.argv[1]), False)' "$dir"
electron="$dir/migration/electron"
fixture="$RUNNER_TEMP/upgrade/node_modules/electron/dist/electron"
# Ubuntu 24.04 restricts Chromium's sandbox namespaces on hosted runners.
if [[ ${GITHUB_ACTIONS:-} == true && $(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null) == 1 ]]; then
    cat > "$dir/sandbox.profile" <<EOF
profile oryva-fixture "$fixture" flags=(unconfined) {
    userns,
}
profile oryva-migration "$electron" flags=(unconfined) {
    userns,
}
EOF
    sudo apparmor_parser -r "$dir/sandbox.profile"
    trap 'sudo apparmor_parser -R "$dir/sandbox.profile"; rm -rf "$dir"' EXIT
fi
"$fixture" "$PWD/scripts/test-migration.cjs"
printf 'Oryva 1.8.21\n' | "$electron" | python3 -c '
import json, sys
data = json.load(sys.stdin)
assert data["backend"] == "hyprr"
assert data["tokens"] == {"accessToken": "fixture-a", "refreshToken": "fixture-b"}
owner, player = data["legacy_player"]
assert owner == "hyprr:42" and json.loads(player)["state"]["volume"] == 0.55
'
mkdir "$XDG_CONFIG_HOME/Lane"
empty=$(printf 'Oryva 1.8.21\n' | "$electron")
test -z "$empty"
