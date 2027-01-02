#!/bin/sh
set -eu
bin=${0%/*}
if test "$1" = --version; then
    test "$#" = 1
    test -z "${ANTHROPIC_AUTH_TOKEN-}${ANTHROPIC_BASE_URL-}${TEST_SECRET-}${CLAUDECODE-}${HOME-}"
    : > "$bin/probed"
    echo '2.1.358 (Claude Code)'
    exit
fi
printf '%s|%s|%s\n' "$$" "$HOME" "${19}" >> "$bin/launches"
test "$HOME" -ef "$PWD"
test "$TMPDIR" = "$HOME/tmp"
test -d "$TMPDIR"
test "$CLAUDE_CONFIG_DIR" = "$HOME/config"
test -d "$CLAUDE_CONFIG_DIR"
test "$PATH" = /usr/bin:/bin
test "$CLAUDECODE" = 1
test "$CLAUDE_CODE_MAX_RETRIES" = 0
test "$CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" = 1
test "$ANTHROPIC_AUTH_TOKEN" = SYNTHETIC_TOKEN
test "$ANTHROPIC_BASE_URL" = http://127.0.0.1:9876
# PWD, SHLVL and _ are shell bookkeeping.
env | cut -d= -f1 | while read -r name; do
    case "$name" in
        PWD|SHLVL|_|HOME|TMPDIR|PATH|CLAUDE_CONFIG_DIR|CLAUDECODE|CLAUDE_CODE_MAX_RETRIES|CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC|ANTHROPIC_AUTH_TOKEN|ANTHROPIC_BASE_URL) ;;
        *) exit 1 ;;
    esac
done
test "$#" = 21
test "$1 $2 $3 $4 $5" = "-p --bare --strict-mcp-config --mcp-config host.json"
test "$6 $7 $8 $9 ${10} ${11}" = "--no-session-persistence --output-format stream-json --verbose --permission-mode dontAsk"
test "${12}" = --tools
test -z "${13}"
test "${14}" = --allowedTools
test "${16}" = --disallowedTools
test "${18} ${19} ${20} ${21}" = "--max-turns 2 --model synthetic"
test ! -e input.json
server='{"name":"abot","status":"connected"}' tool='"mcp__abot__abot_show"'
case "${15}" in
  mcp__abot__abot_show)
    test "${17}" = mcp__abot__abot_list,mcp__abot__abot_runs,mcp__abot__abot_logs ;;
  "")
    server='' tool=''
    test "${17}" = mcp__abot__abot_list,mcp__abot__abot_show,mcp__abot__abot_runs,mcp__abot__abot_logs
    test "$(cat host.json)" = '{"mcpServers":{}}' ;;
  *) exit 1 ;;
esac
cat host.json > "$bin/config-copy"
read -r mode < "$bin/mode"
case "$mode" in
  mcp-failed|mcp-exhaust) server='{"name":"abot","status":"failed"}' tool='' ;;
  mcp-pending) server='{"name":"abot","status":"pending"}' tool='' ;;
  mcp-status) server='{"name":"abot","status":"failed"}' ;;
  mcp-none) server='' ;;
  mcp-one) server='{"name":"abot","status":"connected"}' ;;
  mcp-other) server='{"name":"other","status":"connected"}' ;;
  mcp-two) server='{"name":"abot","status":"connected"},{"name":"other","status":"connected"}' ;;
  tool-missing) tool='' ;;
  tool-extra) tool='"mcp__abot__abot_show","Bash"' ;;
esac
init=$(printf '{"type":"system","subtype":"init","mcp_servers":[%s],"tools":[%s]}' "$server" "$tool")
case "$mode" in
  write-first) printf '%262144s' '' ;;
  no-read) echo "$init"; echo '{"type":"result","subtype":"error_max_turns"}'; exit 1 ;;
  blocked) exec /bin/sleep 20 ;;
esac
prompt=$(cat)
case "$prompt" in *SKILL_MARKER*) ;; *) exit 1 ;; esac
case "$prompt" in *INPUT_MARKER*) ;; *) exit 1 ;; esac
case "$prompt" in *PROMPT_MARKER*) ;; *) exit 1 ;; esac
echo "SECRET_MARKER $ANTHROPIC_AUTH_TOKEN $ANTHROPIC_BASE_URL" >&2
subtype=success error=false denials='[]' result=RESPONSE_MARKER code=0
case "$mode" in
  timeout) exec /bin/sleep 20 ;;
  closed) exec 1>&-; exec /bin/sleep 20 ;;
  exhaust|mcp-exhaust) subtype=error_max_turns; code=1 ;;
  exit) code=1 ;;
  subtype) subtype=error_during_execution ;;
  error) error=true ;;
  denial) denials='[{"tool_name":"mcp__abot__abot_show"}]' ;;
  blank) result=" " ;;
  unauthorized) code=1; error=true; result="SERVER_MARKER $ANTHROPIC_BASE_URL $ANTHROPIC_AUTH_TOKEN INPUT_MARKER" ;;
  key) result="text $ANTHROPIC_AUTH_TOKEN" ;;
  address) result="text $ANTHROPIC_BASE_URL" ;;
  long-address) result=$(printf '%262145s' "$ANTHROPIC_BASE_URL") ;;
  bare-ip) result="Gateway 127.0.0.1." ;;
  other-hosts) result="127.0.0.10, 127.0.0.123:9876 and ::ffff:7f00:10:9876" ;;
  mapped-ip) result="Gateway ::ffff:7f00:1:9876" ;;
  key-file) result="text ${bin%/suite/abot/fixtures}/synthetic-key-file" ;;
  success|write-first|mcp-*|tool-*|init-*|result-*|stream-*) ;;
  *) exit 1 ;;
esac
reply=$(printf '{"type":"result","subtype":"%s","is_error":%s,"permission_denials":%s,"result":"%s","num_turns":3}' "$subtype" "$error" "$denials" "$result")
# The real host emits an event before init and message events after it.
stream() {
    echo '{"type":"system","subtype":"ui_invalidate"}'
    test "$mode" = init-missing || echo "$init"
    case "$mode" in
      init-twice) echo "$init" ;;
      result-twice) echo "$reply" ;;
      stream-*) printf "{\"type\":\"assistant\",\"text\":\"%${pad}s\"}\n" '' ;;
    esac
    echo '{"type":"assistant"}'
    test "$mode" = result-missing || echo "$reply"
    case "$mode" in
      result-early) echo '{"type":"assistant"}' ;;
      result-cut) printf '{"type":' ;;
    esac
}
pad=1
case "$mode" in
  stream-max) size=16777216 ;;
  stream-over) size=16777217 ;;
  *) size= ;;
esac
if test -n "$size"; then
    pad=$((size - $(stream | wc -c) + 1))
    stream | wc -c > "$bin/bytes"
fi
stream
exit "$code"
