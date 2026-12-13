# Review

- Compare the complete diff with the phase spec issue. Name each acceptance criterion the PR claims and the test that proves it. Report which files were read and which were not.
- Tag each finding with its pass (bugs, security, compliance), severity, evidence (`file:line` or a reproduction) and provenance: introduced, pre-existing or indeterminate. Move pre-existing findings to a follow-up issue.
- Important: a run of a declaration whose current fingerprint is not confirmed, or an accepted send, approval, completion or synchronization grant.
- Important: PII input that can reach a runner that is not on premises.
- Important: a model call made without holding the bot's lock, or while the bot is paused, in cooldown or over its quota.
- Important: a read or write outside the declared paths, or a path violation that leaves the bot able to run again without a new confirmation.
- Important: a checkpoint that advances before the output is verified and the receipt is saved.
- Important: prompt, response or secret text in a receipt, log or error message, or a model name, account or credential in a declaration.
- Important: a bot process that stays alive between runs, or a runner that applies its own proposals.
- Important: a site-specific hostname, address, account or person name in a tracked file.
- Important: an error message that omits the cause or the next step when it is the only signal of a refused or failed run. Otherwise it is a nit. Where a value must stay private, the message names the class of cause and how to check it.
- Check that tests run offline with synthetic fixtures in temporary directories.
- Check that every workflow job has a timeout, superseded PR runs are cancelled, and one commit is not built twice without a stated reason.
- Review each new head in full against the spec. A fix claim or an earlier disposition is not evidence.
- Do not report: formatting `rustfmt` enforces, lints Clippy enforces in CI, naming preferences, `ponytail:` comments that state their ceiling and upgrade path, or the style of the generated `Cargo.lock`. A lockfile change without a matching manifest change stays reportable. At most five nits.
