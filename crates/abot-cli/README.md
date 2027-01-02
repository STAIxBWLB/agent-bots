# Offline chat run

Build the CLI using the [standalone installation guide](../../README.md#install). It also explains how to check Suite availability.

Use a disposable workspace with synthetic text files, a trusted `askill` on PATH and a loopback stub. The [integration tests](tests/b1.rs) provide all three. Run them from the repository root with Rust 1.93.

```sh
CARGO_BUILD_JOBS=2 cargo test --locked -p abot-cli --test b1 -- --test-threads=2
```

Copy the test's `SPEC` into `.abot/bots/brief.toml` in the disposable workspace. Put UTF-8 input under `inputs/`. The configured skill must resolve through `askill resolve synthetic --json` to an absolute `skillMd` path.

Set the separate profile in `$ASUITE_HOME/abot/config.toml` (default suite home `~/.agenthub/suite`). Match the profile key to `run.kind` and the port to your stub.

```toml
[profiles.batch]
address = "127.0.0.1:18080"
model = "synthetic"
on_prem = true
```

To reach a chat endpoint on a private network, use its address and add a key file. The values below are synthetic.

```toml
[profiles.batch]
address = "10.0.0.10:8080"
model = "synthetic"
on_prem = true
key_file = "/absolute/path/to/key"
```

- `address` must be a literal IP address and port. Only loopback, private IPv4 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`) and IPv6 unique local (`fc00::/7`) addresses are accepted. An IPv4-mapped IPv6 address is judged as its IPv4 address. Host names, addresses with an IPv6 zone other than `%0` (no zone) and all other addresses are refused, whatever `on_prem` says.
- `key_file` is optional for loopback and required for any other address. It must be an absolute path to a regular file, not a link, that you own and that has no group or other permissions, for example mode `0600`. Without surrounding whitespace, it must hold 1 to 4096 visible ASCII characters. Keep it outside the bot workspace.
- The runner reads the key just before the request and sends it as `Authorization: Bearer`. A reply that contains the key is refused as `invalid_output`, so use a key that cannot occur in ordinary text.
- A declaration with `pii = true` requires `on_prem = true`, otherwise it is refused with `pii_requires_on_prem`. `abot` cannot verify `on_prem`. Set it only if the endpoint and every model it routes to are on premises. The address and `key_file` rules above still apply.
- Transport is plain HTTP. Anyone on the network path can read the key and the input unless your network encrypts that traffic.

Run `abot validate brief`, inspect the declaration, then use its SHA-256 with `abot enable brief --confirm <fingerprint>` and execute `abot run brief` from that workspace. All commands emit JSON. Reconfirm after any byte change or to resume a paused bot. Reconfirmation preserves quotas and cooldowns.

- The runner sends one POST to `/v1/chat/completions`. The endpoint returns one assistant message with string content and `finish_reason` set to `stop`. No redirects, proxies, retries or tools.
- Read roots are workspace-relative files or directories. The checkpoint covers the sorted JSON map of paths to contents (1 MiB, up to 1024 entries). Read and write roots must not overlap. Hidden components, links and names containing a colon or backslash are refused. Finding one of these in an input directory pauses the bot until you remove the offending entry and reconfirm.
- Report, draft and propose modes replace `<write_paths[0]>/<id>.md` with nonempty UTF-8 text up to 256 KiB. Observe requires empty write paths and emits only a receipt. The runner cannot choose a destination.
- A run reserves quota before invoking the adapter. Daily limits reset at UTC midnight. Exit 0 covers success and recorded skips, 1 covers refusal or failure, 2 indicates usage errors and 75 indicates lock contention.
- Keep `.abot/state/` out of version control. It holds locks, confirmations, counters, checkpoints and JSON receipts under `runs/`. Only verified output followed by a saved receipt advances the checkpoint. A crash before the receipt is saved can replay the input.
- Path checks assume a trusted local workspace and resolver. They do not provide OS isolation against concurrent filesystem mutation.

# Run Claude Code or Codex as an agent

Use a trusted Claude Code or Codex installation and non-private input. **The host runs as the current user without an operating system sandbox. Claude Code has the key in its environment. Codex gets only a token for the run. Nothing stops the host from contacting other machines.** In a check on macOS, the pinned versions made no attempt to reach another machine and no DNS lookup, as [described below](#check-network-destinations). The gateway uses plain HTTP. A private working directory and disabled tools do not restrict what the executable itself can do.

Set `run.runner = "agent"`, `run.kind = "batch"` and `run.pii = false` in the bot declaration. Set `limits.max_turns` to the maximum number of model requests. List only the read-only tools you need in `access.mcp_tools`, for example `["abot_show"]`. Omit `access.allow_cmds` or use an empty list. Validation rejects commands, including `atask list`, with `forbidden_commands`. Agent runs refuse `pii = true` with `private_input_unsupported` even when the profile says `on_prem = true`, because no barrier keeps the host from sending the input elsewhere.

Use a matching profile in `$ASUITE_HOME/abot/config.toml`. These values are synthetic.

```toml
[agents.batch]
host = "claude"
binary = "/absolute/path/to/claude"
version = "2.1.358"
address = "127.0.0.1:18080"
model = "synthetic"
key_file = "/absolute/path/to/key"
on_prem = true
attribution = { CLAUDECODE = "1" }
```

For Codex, change these fields. Use the native executable, because the `codex` command installed by npm is a Node script.

```toml
host = "codex"
binary = "/absolute/path/to/native/codex"
version = "0.180.0"
attribution = { CODEX_THREAD_ID = "synthetic" }
```

- Use the chat address and key file rules above. Agent profiles require a key file even on loopback. Subscription logins are unsupported. Supply exactly one native attribution marker.
- After resolving the skill, `abot` resolves the absolute executable path once, following installer links. The target must be a regular executable owned by the current user or root with no group or other write permission. The version probe runs with a cleared environment. A mismatch returns `host_version_mismatch` before the key file is read.
- One host process runs the full tool loop. Its working directory, home, configuration and temporary files are private to the run. The parent passes the skill, task and inputs on standard input and publishes the artifact itself.
- Claude Code runs with `--bare`, `--max-turns`, no retries and no session persistence. It receives the gateway and key through `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN`.
- Built-in shell and file tools are disabled in Claude Code. Only declared tools on the bundled `abot mcp` server are allowed. An empty tool list configures no server. Before accepting a reply, `abot` checks the startup event from Claude Code. The server must be connected and the available tools must be exactly the declared ones, otherwise the run fails with `agent_failed`. Claude Code sends the model request even when the server fails to start, so such a run can still use the gateway. A server that stops after startup is not detected. A permission denial, host error or busy gateway fails the attempt and counts toward `pause_after_failures`. The next scheduled run can retry if the bot is still enabled and within its limits.
- Codex runs `codex exec` with a generated `config.toml`: read-only sandbox, no approvals, no retries, and the web, shell, app and agent features off. It gets the address of a local relay and, in `ABOT_GATEWAY_KEY`, a random token that works only there and only for that run. It does not get the gateway address or the key. The gateway must support the Responses API at `/v1/responses`.
- Codex chooses tools by model name, so `abot` replaces its model catalog to give every model the same tools. These are the declared `abot mcp` tools, `request_user_input`, which nobody can answer, and three MCP resource tools that find nothing to read. Codex also uses its default settings for every model, including context size.
- Codex has no request limit, so `abot` counts the requests in a relay on a free port of `127.0.0.1` that exists only during the run. The gateway never gets more than `max_turns` requests. The next one is refused and the run ends with `turn_limit`. Parallel tool calls in one response do not count separately. When a conversation gets long, Codex sends an extra request to summarize it, and that request counts too. The relay forwards only `POST /v1/responses` with a body of up to 16 MiB and refuses redirects. If `abot` cannot listen on a local port, the run fails with `relay_unavailable`. Of the headers, it passes on only the content and accept headers.
- Codex also reads system settings such as `/etc/codex/config.toml`. These can add tools or replace the gateway. Before the prompt is sent, `abot` asks Codex for its effective settings and refuses the run with `agent_failed` if any system, device management or managed requirement applies. On such a machine, use Claude Code instead.
- A Codex server that exits at startup fails the run before any model request. A server that does not respond is stopped by the deadline. Codex runs `abot mcp` in a separate process group. The server ends by itself when Codex ends.
- A Codex reply must be the last message, after every tool call. A comment before a tool call, or a message that Codex marks as commentary or partial, is never published.
- One `timeout_sec` deadline covers skill resolution, the version probe and the host. Reaching the model request limit returns `turn_limit`. Failure leaves the checkpoint and any prior artifact unchanged. Host error text is discarded. Replies containing the key, key path or gateway IP address are refused, whatever port or brackets surround the address. A longer IPv6 address that contains it, such as `2001:db8:fd00::1` for the gateway `fd00::1`, is refused too. The event stream may total 16 MiB, and a longer one returns `output_too_large`.

## Check a host version

The [B2 tests](tests/b2.rs) use a fake [Claude Code](tests/fixtures/host.sh) and a fake [Codex](tests/fixtures/codex.sh). The [opt-in conformance tests](tests/b3d.rs) use the installed executables, a temporary home, synthetic credentials and a loopback stub. CI skips them. Before changing a version pin, set the synthetic test profile in [tests/fixtures/mod.rs](tests/fixtures/mod.rs) to the candidate version and rerun conformance against that executable. Check the exact tools, a server that exits at once, the authentication header, the exact number of requests, failure handling and files left after termination.

```sh
ABOT_CLAUDE_BIN=/absolute/path/to/claude ABOT_CODEX_BIN=/absolute/path/to/native/codex CARGO_BUILD_JOBS=2 dot admit -- cargo test --locked -p abot-cli --test b3d -- --ignored --test-threads=2
```

To check one host, add `pinned_claude` or `pinned_codex` before `--`.

## Check network destinations

Repeat this check on macOS when you change a version pin. Use only synthetic input and a loopback stub as the gateway.

This sandbox profile allows everything but makes the kernel log each outbound connection that does not go to the local machine, and each use of the DNS service. Child processes are included.

```text
(version 1)
(allow default)
(allow network-outbound (with report))
(allow network-outbound (remote ip "localhost:*"))
```

Save it as `observe.sb`. Watch the log in one terminal and run the bot in another:

```bash
/usr/bin/log stream --style compact --predicate 'sender == "Sandbox" AND eventMessage CONTAINS "network-outbound"'
```

```bash
sandbox-exec -f observe.sb /usr/bin/nc -z -w1 192.0.2.1 10001
sandbox-exec -f observe.sb abot run <id>
sandbox-exec -f observe.sb /usr/bin/nc -z -w1 192.0.2.1 10002
```

The first and last commands try an unused documentation address. Both must appear in the log as `nc`, otherwise the log missed events and the run does not count. No line may name `abot`, `claude` or `codex`.

Check these cases for each host, each with new input. With unchanged input, `abot` skips the run with exit 0 and does not start the host. The stub must have received the expected request.

- A tool call, then an answer after more than a minute. Set `timeout_sec` high enough.
- A bot without tools, which starts no MCP server.
- A request that the stub refuses.
- A run killed during a request.

On 2027-01-02, Claude Code 2.1.358 and codex-cli 0.180.0 passed. Started without the settings of `abot`, both tried DNS and port 443 at once. The check only observes. It does not cover Linux, longer runs, other ports of the local machine or connections that a system service makes for the host.

## Interruptions and quotas

- During skill resolution, the version check or host execution, SIGINT, SIGTERM and SIGHUP stop the child process group. The CLI removes temporary host files, records an interrupted attempt and exits 1. Check bot status before retrying. `abot run` handles these signals even if it inherits them as ignored, so `nohup` does not protect a run from SIGHUP.
- A clock rollback cannot replenish the daily quota. Only a later UTC day starts a new allowance.

# Recovery after a forced kill

- If SIGKILL ends `abot run` during skill resolution, the version check or host execution, a short-lived guard holds the lock while it signals the process group at roughly 1 ms intervals for up to about 50 ms. A concurrent run may exit 75. This cannot cover a host that leaves its group or a kill that also stops the guard.
- Host files may remain in an owner-only `abot-` directory in system temporary storage outside the workspace. The next `run` or `enable` removes it before reading the declaration, even if the workspace moved or `TMPDIR` changed. If removal is refused, inspect `private_dir` in `.abot/state/<id>.json` locally. Verify the directory belongs to this user and bot, is not a link and has mode `0700`. Correct the entry or permissions before retrying. Keep the path private.
- Once confirmed, the bot removes its staging files in state and the currently declared output directory. A chat or agent attempt with no receipt gets an `interrupted` receipt at its original time. It counts once against quota and the pause limit. `run` then applies the usual limits. Explicit `enable` resets failures and resumes the bot.
- If a signal ends a chat run during the HTTP request, the next `run` or `enable` removes the empty temporary home and records one `interrupted` failure for the reserved attempt.
- Even when cleanup fails, the bot saves the actual outcome and blocks further runs until cleanup succeeds. After cleanup and confirmation, recovery uses the existing receipt to restore the checkpoint and reset failures on success or count one failure, without adding a second receipt for that attempt.
- If an older build was killed after publishing a receipt named by file number but before saving state, an upgrade records `interrupted` and may replay the input because two runs can share the same bot and timestamp.
- Recovery after power loss depends on the files that survived.

# Compare daily coverage offline

Run `abot compare brief --reference reference.jsonl --utc-offset +09:00`. Use a signed offset from `-23:59` to `+23:59`. The reference must be a workspace-relative UTF-8 file up to 16 MiB under the input path rules. Use one JSON object per date.

```jsonl
{"date":"2024-02-28","items":[],"artifacts":0}
{"date":"2024-02-29","items":["inputs/report","inputs/note.txt"],"artifacts":1}
```

- An item is a declared file or an immediate child of a declared directory that contributes at least one file. Its ID is the workspace-relative path. Keep the reference and successful receipts private. CLI and MCP output omit item names.
- Stage each day's inputs separately. Comparison reads receipts without locking or launching a runner. It combines successful runs by local date and counts a replaced artifact once. Daily quotas still use UTC.
- Exit 0 means every day matches. Exit 1 indicates a mismatch or unusable evidence, including an unlisted successful day inside the range or an older success without items. Unknown item counts are `null`. Exit 2 indicates incorrect usage.

# Read-only status

Run `abot mcp` in the workspace for newline-delimited JSON-RPC on stdio. From another directory, use `abot mcp --root /absolute/path/to/workspace`. Use `tools/list` to discover the four tools and `tools/call` to call one. No status request creates state or launches a runner.

| Tool | Arguments | Result |
| --- | --- | --- |
| `abot_list` | None | Valid bot IDs |
| `abot_show` | `id` | Enablement, confirmation, pause and attempt counters |
| `abot_runs` | Optional `id` | Latest 100 receipts with opaque run IDs, bot IDs, times and outcomes. Failed runs add `recovery` with `interrupted` and `paused`, each `true`, `false` or `null` when unknown. `paused` is the state recorded for that run. `abot_show` reports the current state. |
| `abot_logs` | `run_id` from `abot_runs` | Timing, known reason, pause state and artifact hash where available. Failed runs have the same `recovery` as in `abot_runs`. |

The server projects metadata only. It never reads artifact bodies or runner profiles for these queries.
