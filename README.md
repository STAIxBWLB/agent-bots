# abot

`abot` validates bot declarations and runs bounded offline jobs. See the [offline runner guide](crates/abot-cli/README.md) for synthetic fixtures and prerequisites.

## Install

### Standalone from source

Use Rust 1.93 or later from the repository root. Put Cargo's binary directory (normally `$HOME/.cargo/bin`) on `PATH`.

```sh
cargo install --locked --path crates/abot-cli --bin abot
command -v abot
```

### Suite availability

The [Agent Suite catalog](https://github.com/STAIxBWLB/agent-suite/blob/main/catalog/v1.toml) does not yet include `abot`. If you have Suite installed, check `asuite list` for the IDs supported by your version. Use the source build until a release and catalog entry are available.
