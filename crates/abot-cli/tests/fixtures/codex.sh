#!/bin/sh
set -eu
bin=${0%/*}
gateway=$(cat "$bin/gateway" 2>/dev/null || echo 127.0.0.1:9876)
case "$1" in
  --version|app-server)
    # Without these, the real host uses the account's own home.
    test "$HOME" -ef "$PWD"
    test "$TMPDIR" = "$HOME/tmp"
    test "$CODEX_HOME" = "$HOME/config"
    test -d "$TMPDIR" && test -d "$CODEX_HOME"
    test -z "${ABOT_GATEWAY_KEY-}${CODEX_THREAD_ID-}${TEST_SECRET-}" ;;
esac
if test "$1" = --version; then
    test "$#" = 1
    : > "$bin/probed"
    echo 'codex-cli 0.180.0'
    exit
fi
if test "$1" = app-server; then
    test "$*" = "app-server --strict-config"
    read -r mode < "$bin/mode"
    read -r line; case "$line" in *'"initialize"'*) ;; *) exit 1 ;; esac
    read -r line; case "$line" in *'"initialized"'*) ;; *) exit 1 ;; esac
    read -r line; case "$line" in *'"id":2,"method":"configRequirements/read"'*) ;; *) exit 1 ;; esac
    read -r line; case "$line" in *'"id":3,"method":"config/read"'*) ;; *) exit 1 ;; esac
    requirements=null more='' config='{}'
    user='{"name":{"type":"user"},"config":{"model":"synthetic"}}'
    case "$mode" in
      managed-requirements) requirements='{"allowedSandboxModes":["read-only"]}' ;;
      managed-system) config='{"mcp_servers":{"other":{"command":"other"}}}' ;;
      managed-device) more=',{"name":{"type":"mdm"},"config":{"model_provider":"other"}}' ;;
      managed-two-users) more=",$user" ;;
      managed-exit) exit 0 ;;
      managed-hang) exec /bin/sleep 20 ;;
      managed-invalid) echo '{' ;;
    esac
    echo '{"id":1,"result":{}}'
    echo '{"method":"configWarning","params":{}}'
    if test "$mode" = managed-error; then
        echo '{"id":2,"error":{}}'
        echo '{"id":3,"error":{}}'
    else
        printf '{"id":2,"result":{"requirements":%s}}\n' "$requirements"
        printf '{"id":3,"result":{"layers":[%s,{"name":{"type":"system"},"config":%s}%s]}}\n' "$user" "$config" "$more"
    fi
    # Like the real server, stay until the input ends.
    cat > /dev/null
    exit
fi
test "$*" = "exec --strict-config --ephemeral --skip-git-repo-check --ignore-rules --json -"
printf '%s|%s|codex\n' "$$" "$HOME" >> "$bin/launches"
test "$HOME" -ef "$PWD"
test "$TMPDIR" = "$HOME/tmp"
test -d "$TMPDIR"
test "$CODEX_HOME" = "$HOME/config"
test "$PATH" = /usr/bin:/bin
# Only a token for the relay of this run, never the key.
test "${#ABOT_GATEWAY_KEY}" = 64
case "$ABOT_GATEWAY_KEY" in *[!0-9a-f]*) exit 1 ;; esac
case "$CODEX_THREAD_ID" in fixture-b2|스레드-b2) ;; *) exit 1 ;; esac
# PWD, SHLVL and _ are shell bookkeeping.
env | cut -d= -f1 | while read -r name; do
    case "$name" in
        PWD|SHLVL|_|HOME|TMPDIR|PATH|CODEX_HOME|CODEX_THREAD_ID|ABOT_GATEWAY_KEY) ;;
        *) exit 1 ;;
    esac
done
if grep -rq -e 'SYNTHETIC_TOKEN\|MARKER' -e "$gateway" "$HOME"; then exit 1; fi
cat "$CODEX_HOME/config.toml" > "$bin/config-copy"
cat "$CODEX_HOME/models.json" > "$bin/models-copy"
prompt=$(cat)
case "$prompt" in *SKILL_MARKER*) ;; *) exit 1 ;; esac
case "$prompt" in *INPUT_MARKER*) ;; *) exit 1 ;; esac
case "$prompt" in *PROMPT_MARKER*) ;; *) exit 1 ;; esac
echo "SECRET_MARKER SYNTHETIC_TOKEN" >&2
if test -f "$bin/serve"; then
    # Like the real host, run the server in its own process group and hold its input.
    abot=$(sed -n 's/^command = "\(.*\)"$/\1/p' "$CODEX_HOME/config.toml")
    mkfifo requests
    /usr/bin/perl -e 'setpgrp(0, 0); exec @ARGV' "$abot" mcp --root "$bin/../../.." < requests > replies &
    exec 3> requests
    echo '{"jsonrpc":"2.0","id":1,"method":"ping"}' >&3
    until test -s replies; do sleep 0.01; done
    if test -f "$bin/busy"; then
        echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"abot_runs","arguments":{}}}' >&3
    fi
    echo "$!" > "$bin/server"
fi
read -r mode < "$bin/mode"
address=http://$gateway/v1
relay=$(sed -n 's/^base_url = "\(.*\)"$/\1/p' "$CODEX_HOME/config.toml")
# The gateway of the tests closes every connection. The relay counts them all the same.
request() {
    printf '{}' | /usr/bin/curl -s -o /dev/null -H "Authorization: Bearer $ABOT_GATEWAY_KEY" \
        --data-binary @- "$relay/responses" || true
}
item() { printf '{"type":"item.%s","item":{"id":"item_%s","type":"%s"}}\n' "$1" "$2" "$3"; }
say() { printf '{"type":"item.completed","item":{"id":"item_%s","type":"agent_message","text":"%s"}}\n' "$1" "$2"; }
phase() { printf '{"type":"item.completed","item":{"id":"item_%s","type":"agent_message","phase":"%s","text":"%s"}}\n' "$1" "$2" "$3"; }
call() { item started "$1" mcp_tool_call; item completed "$1" mcp_tool_call; }
completed='{"type":"turn.completed","usage":{}}'
failed=$(printf '{"type":"turn.failed","error":{"message":"SERVER_MARKER %s"}}' "$address")
: > "$bin/ready"
echo '{"type":"thread.started","thread_id":"synthetic"}'
item completed 0 error
echo '{"type":"turn.started"}'
item completed 1 reasoning
case "$mode" in
  success) say 2 COMMENT; call 3; say 4 RESPONSE_MARKER; echo "$completed" ;;
  two-messages) say 2 DRAFT; say 3 RESPONSE_MARKER; echo "$completed" ;;
  continued) say 2 DRAFT; say 3 DRAFT; say 4 RESPONSE_MARKER; echo "$completed" ;;
  phased) phase 2 commentary COMMENT; phase 3 final_answer RESPONSE_MARKER; echo "$completed" ;;
  commentary) phase 2 commentary RESPONSE_MARKER; echo "$completed" ;;
  partial) phase 2 partial_answer RESPONSE_MARKER; echo "$completed" ;;
  no-call) say 2 RESPONSE_MARKER; echo "$completed" ;;
  no-newline) say 2 RESPONSE_MARKER; printf %s "$completed" ;;
  many-calls) call 2; call 3; item started 4 mcp_tool_call; item completed 5 new_kind; request; request; say 6 RESPONSE_MARKER; echo "$completed" ;;
  exhaust) n=2; while :; do request; call "$n"; n=$((n+1)); done ;;
  limit-quiet) request; request; request; exec /bin/sleep 20 ;;
  limit-closed) exec 1>&-; request; request; request; exec /bin/sleep 20 ;;
  limit-success) request; request; request; say 2 RESPONSE_MARKER; echo "$completed" ;;
  limit-failed) request; request; request; echo "$failed"; exit 1 ;;
  unknown) say 2 COMMENT; item updated 3 new_kind; echo "$completed" ;;
  exit) say 2 RESPONSE_MARKER; echo "$completed"; exit 1 ;;
  failed) echo "{\"type\":\"error\",\"message\":\"SERVER_MARKER $address\"}"; echo "$failed"; exit 1 ;;
  failed-zero) say 2 RESPONSE_MARKER; echo "$failed"; echo "$completed" ;;
  not-completed) say 2 RESPONSE_MARKER ;;
  completed-twice) say 2 RESPONSE_MARKER; echo "$completed"; echo "$completed" ;;
  completed-early) echo "$completed"; say 2 RESPONSE_MARKER ;;
  silent) echo "$completed" ;;
  blank) say 2 " "; echo "$completed" ;;
  comment) say 2 COMMENT; call 3; echo "$completed" ;;
  pending) say 2 COMMENT; item started 3 tool_call; echo "$completed" ;;
  overlap) item started 2 mcp_tool_call; say 3 COMMENT; item completed 2 mcp_tool_call; echo "$completed" ;;
  cut) say 2 RESPONSE_MARKER; echo "$completed" | cut -c1-20 ;;
  key) say 2 "text SYNTHETIC_TOKEN"; echo "$completed" ;;
  key-file) say 2 "text ${bin%/suite/abot/fixtures}/synthetic-key-file"; echo "$completed" ;;
  address) say 2 "text $address"; echo "$completed" ;;
  closed) exec 1>&-; exec /bin/sleep 20 ;;
  timeout) exec /bin/sleep 20 ;;
  *) exit 1 ;;
esac
