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

# Offline agent runs

The [B2 integration tests](tests/b2.rs) install a synthetic resolver and [fixture](tests/fixtures/host.sh) in a disposable suite. Run them with `cargo test --locked -p abot-cli --test b2 -- --test-threads=2`. Keep the suite and workspace local and trusted. This fixture protocol does not sandbox executables or use live provider CLIs.

Set `run.runner = "agent"` in the declaration. B2 permits a subset of the four read tools below and the exact command `atask list`. The host receives only the declared subset as JSON. These entries do not authorize the parent to run commands. Choose one fixture in the separate suite profile for the declared run kind.

```toml
[agents.batch]
host = "claude"
on_prem = true
[agents.batch.attribution]
CLAUDECODE = "1"
```

- To exercise Codex, use `host = "codex"` and replace the attribution entry with `CODEX_THREAD_ID = "fixture-b2"`. Supply exactly one matching native marker. B2 accepts any nonempty thread identifier without whitespace, including non-ASCII ones, matching the ahub identity check. For private input the selected profile must be on premises.
- The only host paths are `abot/fixtures/fake-claude` and `abot/fixtures/fake-codex` under the suite home. Each run gets a fresh temporary working directory and home. The parent supplies the host configuration via `--settings` or `--config`, synthetic input via `--input`, and a one-based turn number via `--turn`.
- Each process returns one JSON object, either `{"status":"continue"}` to request a new turn or `{"status":"done","text":"..."}` to finish. The parent limits process launches to `max_turns` and applies one deadline across skill resolution and all turns. The core verifies and publishes the artifact with the same policy as chat.
- During skill resolution or a headless turn, SIGINT, SIGTERM and SIGHUP stop the child process group. The CLI removes temporary host files, records an interrupted attempt and exits 1. Check bot status before retrying. `abot run` handles these signals even if it inherits them as ignored, so `nohup` does not protect a run from SIGHUP.
- A clock rollback cannot replenish the daily quota. Only a later UTC day starts a new allowance.

# Recovery after a forced kill

- If SIGKILL ends `abot run` during skill resolution or a host turn, a short-lived guard holds the lock while it signals the process group at roughly 1 ms intervals for up to about 50 ms. A concurrent run may exit 75. This cannot cover a host that leaves its group or a kill that also stops the guard.
- Private input may remain in an owner-only `abot-` directory in system temporary storage outside the workspace. The next `run` or `enable` removes it before reading the declaration, even if the workspace moved or `TMPDIR` changed. If removal is refused, inspect `private_dir` in `.abot/state/<id>.json` locally. Verify the directory belongs to this user and bot, is not a link and has mode `0700`. Correct the entry or permissions before retrying. Keep the path private.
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

Run `abot mcp` in the workspace for newline-delimited JSON-RPC on stdio. Use `tools/list` to discover the four tools and `tools/call` to call one. No status request creates state or launches a runner.

| Tool | Arguments | Result |
| --- | --- | --- |
| `abot_list` | None | Valid bot IDs |
| `abot_show` | `id` | Enablement, confirmation, pause and attempt counters |
| `abot_runs` | Optional `id` | Latest 100 receipts with opaque run IDs, bot IDs, times and outcomes. Failed runs add `recovery` with `interrupted` and `paused`, each `true`, `false` or `null` when unknown. `paused` is the state recorded for that run. `abot_show` reports the current state. |
| `abot_logs` | `run_id` from `abot_runs` | Timing, known reason, pause state and artifact hash where available. Failed runs have the same `recovery` as in `abot_runs`. |

The server projects metadata only. It never reads artifact bodies or runner profiles for these queries.
