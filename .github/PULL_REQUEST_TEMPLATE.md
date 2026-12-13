## What this changes

<!-- One or two sentences. What does pidbump do differently after this? -->

## Why

<!-- Link the issue: "Fixes #123". No issue? Say what problem this solves. -->

## Type

- [ ] Bug fix
- [ ] Feature
- [ ] Docs, tests or CI only

## Checked

- [ ] `cargo test --locked` passes
- [ ] `RUSTFLAGS="--cfg pidbump_fake_macos" CARGO_TARGET_DIR=target/fakemac cargo test --locked` passes (Linux)
- [ ] `tests/integration.sh target/release/pidbump` passes
- [ ] If this touches how PIDs are burned or counted: `tests/integration.sh target/release/pidbump --full` passes on macOS
- [ ] New logic has a test; a bug fix has a test that fails without it
- [ ] `CHANGELOG.md` has a line under `Unreleased` (not needed for docs, tests or CI only)
- [ ] No new dependencies; every new `unsafe` block has a `// SAFETY:` comment

## Tested on

<!-- e.g. macOS 26.1 arm64, or "CI only" -->
