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
printf '%s|%s|%s\n' "$$" "$HOME" "$6" >> "$bin/launches"
test "$HOME" = "$TMPDIR"
test "$PWD" -ef "$HOME"
test -z "${AGENTHUB_PEER_ID-}${TEST_SECRET-}${CLAUDE_CODE_SESSION_ID-}"
case "${0##*/}" in
  fake-claude)
    test "$1" = "--settings"
    test "$CLAUDECODE" = "1"
    test -z "${CODEX_THREAD_ID-}" ;;
  fake-codex)
    test "$1" = "--config"
    case "$CODEX_THREAD_ID" in fixture-b2|스레드-b2) ;; *) exit 1 ;; esac
    test -z "${CLAUDECODE-}" ;;
  *) exit 1 ;;
esac
test "$2 $3 $4 $5" = "host.json --input input.json --turn"
/bin/cat "$2" > "$bin/config-copy"
/usr/bin/grep -q SKILL_MARKER "$4"
/usr/bin/grep -q INPUT_MARKER "$4"
/usr/bin/grep -q PROMPT_MARKER "$4"
echo SECRET_MARKER >&2
read -r mode < "$bin/mode"
case "$mode" in
  timeout) exec /bin/sleep 20 ;;
  closed) exec 1>&-; exec /bin/sleep 20 ;;
  exhaust) echo '{"status":"continue"}' ;;
  success)
    if test "$6" = 1; then
      echo '{"status":"continue"}'
    else
      echo '{"status":"done","text":"RESPONSE_MARKER"}'
    fi ;;
  *) exit 1 ;;
esac
