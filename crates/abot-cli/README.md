# Offline chat run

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

Run `abot validate brief`, inspect the declaration, then use its SHA-256 with `abot enable brief --confirm <fingerprint>` and execute `abot run brief` from that workspace. All commands emit JSON. Reconfirm after any byte change or to resume a paused bot. Reconfirmation preserves quotas and cooldowns.

- The runner sends one POST to `/v1/chat/completions`. The stub returns one assistant message with string content and `finish_reason` set to `stop`. No redirects, proxies, retries or tools.
- Read roots are workspace-relative files or directories. The checkpoint covers the sorted JSON map of paths to contents (1 MiB, up to 1024 entries). Read and write roots must not overlap. Hidden components, links and names containing a colon or backslash are refused. Finding one of these in an input directory pauses the bot until you remove the offending entry and reconfirm.
- Report, draft and propose modes replace `<write_paths[0]>/<id>.md` with nonempty UTF-8 text up to 256 KiB. Observe requires empty write paths and emits only a receipt. The runner cannot choose a destination.
- A run reserves quota before invoking the adapter. Daily limits reset at UTC midnight. Exit 0 covers success and recorded skips, 1 covers refusal or failure, 2 indicates usage errors and 75 indicates lock contention.
- Keep `.abot/state/` out of version control. It holds locks, confirmations, counters, checkpoints and JSON receipts under `runs/`. Only verified output followed by a saved receipt advances the checkpoint. A crash before checkpoint publication can replay the input.
- Path checks assume a trusted local workspace and resolver. They do not provide OS isolation against concurrent filesystem mutation.
