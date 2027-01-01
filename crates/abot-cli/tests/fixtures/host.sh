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
printf '%s|%s|%s\n' "$$" "$HOME" "${18}" >> "$bin/launches"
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
test "$#" = 20
test "$1 $2 $3 $4 $5" = "-p --bare --strict-mcp-config --mcp-config host.json"
test "$6 $7 $8 $9 ${10}" = "--no-session-persistence --output-format json --permission-mode dontAsk"
test "${11}" = --tools
test -z "${12}"
test "${13}" = --allowedTools
test "${15}" = --disallowedTools
test "${17} ${18} ${19} ${20}" = "--max-turns 2 --model synthetic"
test ! -e input.json
case "${14}" in
  mcp__abot__abot_show)
    test "${16}" = mcp__abot__abot_list,mcp__abot__abot_runs,mcp__abot__abot_logs ;;
  "")
    test "${16}" = mcp__abot__abot_list,mcp__abot__abot_show,mcp__abot__abot_runs,mcp__abot__abot_logs
    test "$(cat host.json)" = '{"mcpServers":{}}' ;;
  *) exit 1 ;;
esac
cat host.json > "$bin/config-copy"
read -r mode < "$bin/mode"
case "$mode" in
  write-first) printf '%262144s' '' ;;
  no-read) echo '{"subtype":"error_max_turns"}'; exit 1 ;;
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
  exhaust) subtype=error_max_turns; code=1 ;;
  exit) code=1 ;;
  subtype) subtype=error_during_execution ;;
  error) error=true ;;
  denial) denials='[{"tool_name":"mcp__abot__abot_show"}]' ;;
  blank) result=" " ;;
  unauthorized) code=1; error=true; result="SERVER_MARKER $ANTHROPIC_BASE_URL $ANTHROPIC_AUTH_TOKEN INPUT_MARKER" ;;
  key) result="text $ANTHROPIC_AUTH_TOKEN" ;;
  address) result="text $ANTHROPIC_BASE_URL" ;;
  bare-ip) result="Gateway 127.0.0.1." ;;
  other-hosts) result="127.0.0.10 and 127.0.0.123:9876" ;;
  key-file) result="text ${bin%/suite/abot/fixtures}/synthetic-key-file" ;;
  success|write-first) ;;
  *) exit 1 ;;
esac
printf '{"subtype":"%s","is_error":%s,"permission_denials":%s,"result":"%s","num_turns":3}\n' "$subtype" "$error" "$denials" "$result"
exit "$code"
