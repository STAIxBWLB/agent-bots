# abot

`abot` validates bot declarations and runs bounded offline jobs. See the [offline runner guide](crates/abot-cli/README.md) for synthetic fixtures and prerequisites.

## Install

### Verify and install an archive

When a release is available, download both `abot-<tag>-<target>.tar.gz` and `abot-<tag>-<target>.sha256` from [Releases](https://github.com/STAIxBWLB/agent-bots/releases). Use `aarch64` for arm64 or `x86_64` for Intel/AMD, followed by `-apple-darwin` for macOS or `-unknown-linux-gnu` for Linux. Linux requires glibc 2.17 or later.

In the download directory, set the tag and target to match your files. This example uses Apple silicon. Verify the checksum and GitHub attestation before installing the CLI.

```sh
set -eu
tag=v0.1.1
target=aarch64-apple-darwin
stem="abot-${tag}-${target}"
if command -v sha256sum >/dev/null; then
  sha256sum -c "$stem.sha256"
else
  shasum -a 256 -c "$stem.sha256"
fi
gh attestation verify "$stem.tar.gz" --repo STAIxBWLB/agent-bots
unpack=$(mktemp -d)
tar -xzf "$stem.tar.gz" -C "$unpack"
mkdir -p "$HOME/.local/bin"
install -m 755 "$unpack/abot" "$HOME/.local/bin/abot"
"$HOME/.local/bin/abot" --version
```

Put `$HOME/.local/bin` on `PATH`. Keep the included `LICENSE` with the binary when redistributing it.

### Standalone from source

Use Rust 1.93 or later from the repository root. Put Cargo's binary directory (normally `$HOME/.cargo/bin`) on `PATH`.

```sh
cargo install --locked --path crates/abot-cli --bin abot
command -v abot
```

### Suite availability

The [Agent Suite catalog](https://github.com/STAIxBWLB/agent-suite/blob/main/catalog/v1.toml) lists `abot` as an opt-in release tool with pin 0.1.1. Release 0.1.1 has no manifest, so Suite installs its binary only and registers no MCP server.

`abot manifest --json` declares the version and the four read-only status tools of `abot mcp`. Suite reads it at activation. `asuite sync --tools abot` then previews the MCP registration, and adding `--apply` writes it. This needs an active `abot` release that ships the manifest, and none is published yet. The catalog pin is a minimum version. Raising it is a planned catalog update, not a requirement. `abot` never edits host configuration itself.

## Cut a release

1. Keep the workspace version and lockfile in sync. Check the four build and smoke jobs on the release workflow PR. Pull requests have read-only permissions and skip signing. The workflow selects the release Rust toolchain. When updating it, include the matching standard library notice under `licenses/`.
2. Check the local binary and release policy with the same Rust version. The script uses synthetic CI and signing results. It needs Bash, Python 3 and `jq`.

   ```sh
   export RUSTUP_TOOLCHAIN=1.93.0
   export RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$PWD=/src"
   cargo fetch --locked
   cargo build --locked --offline --release --bin abot
   scripts/test-release.sh target/release/abot
   ```

3. After release approval, check that `ci.yml` passed on a push to `main` at the exact reviewed commit. Tag that commit with `v` and the workspace version, then push only that tag. A prerelease suffix such as `-rc.1` keeps the release in draft. Never move a release tag.
4. The workflow tests each archive on its platform, including offline Linux checks on glibc 2.17. It attests the four archives and compares all eight draft assets byte for byte with the tested files. Rerun the workflow for the same tag to recover a partial upload. An already published release stops the run.
5. Only stable tags with both macOS binaries signed and notarized publish automatically. If all signing values are absent, the draft notes explain why it remains unpublished. Partial signing configuration fails the build.
