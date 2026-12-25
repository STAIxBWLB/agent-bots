#!/bin/sh
# Also runs without network or Python in the glibc 2.17 image.
set -eu
binary=${1:?absolute binary path required}
version=${2:?expected workspace version required}
case "$binary" in /*) ;; *) exit 2 ;; esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/home" "$work/bin" "$work/workspace/.abot/bots"
cd "$work/workspace"
abot() {
  env -i HOME="$work/home" PATH="$work/bin" "$binary" "$@"
}
[ "$(abot --version)" = "abot $version" ]
expected='{"name":"abot","version":"'$version'","mcp":{"server":"abot","tools":[{"name":"abot_list","readOnly":true},{"name":"abot_show","readOnly":true},{"name":"abot_runs","readOnly":true},{"name":"abot_logs","readOnly":true}]}}'
[ "$(abot manifest --json)" = "$expected" ]
cat > .abot/bots/smoke.toml <<'TOML'
schema = 1
id = "smoke"
name = "Archive smoke test"
enabled = true
mode = "observe"
task = "Inspect synthetic input"
[run]
runner = "chat"
kind = "fixture"
pii = false
[skills]
use = ["synthetic"]
[access]
read_paths = ["input"]
write_paths = []
[limits]
max_turns = 1
timeout_sec = 1
max_runs_per_day = 1
cooldown_sec = 0
pause_after_failures = 1
TOML
abot validate smoke > validation
fingerprint=$(sed -n 's/^{"fingerprint":"\([a-f0-9]*\)"}$/\1/p' validation)
[ "${#fingerprint}" -eq 64 ]
[ "$(abot enable smoke --confirm "$fingerprint")" = '{"enabled":true}' ]
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | abot mcp > response
grep -Fq '"tools":[' response
grep -Fq '"name":"abot_list"' response
echo "Version, manifest, validation, confirmation and MCP passed for abot $version"
