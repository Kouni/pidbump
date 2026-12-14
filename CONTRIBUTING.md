# Contributing to pidbump

Thanks for caring about a tool whose only job is to make a number look nicer.

## The scope, honestly

pidbump does one thing: it moves the PID counter to where you want it and stops. It will stay small. A fix, a faster or safer way to do that one thing, or support for a kernel that behaves differently are all welcome. Config files, daemons, a GUI, or "while you're in there, could it also…" will most likely get a friendly no.

If you are not sure, open a feature request first. It is cheaper than a pull request that gets declined.

## Reporting a bug

Use the [bug report form](https://github.com/Kouni/pidbump/issues/new/choose). It asks for the exact command, the exit code and what was printed. Those three answer most questions before anyone has to ask them, so please fill them in rather than describing them.

The exit code already says a lot:

| Exit | Is it a bug? |
|---|---|
| 0 | Not unless the PID it printed is not the one you asked for |
| 1 | Usually not: it refused to start and says why on stderr |
| 2 | Maybe: it stopped mid-run. The stderr line is what we need |
| 3 | Usually not: another process took the target first. A bug only if it happens nearly every time on a quiet machine |
| 128 or more, or it hung | Yes. Please report it |

Security problems do not go in public issues. See [SECURITY.md](SECURITY.md).

## Building and testing

You need a stable Rust toolchain (1.77 or newer). Nothing else.

```bash
cargo build --release --locked
cargo test --locked
cargo clippy --release --locked -- -D warnings         # CI runs this too
tests/integration.sh target/release/pidbump            # real kernel, safe set
tests/integration.sh target/release/pidbump --full     # + full laps: ~100,000 processes each
```

On Linux, also type-check the macOS code path against test doubles:

```bash
RUSTFLAGS="--cfg pidbump_fake_macos" CARGO_TARGET_DIR=target/fakemac cargo test --locked
```

Things that will surprise you once:

- **`--full` really does lap the PID counter.** On Linux with the default `pid_max` of 4194304 it is skipped; set `kernel.pid_max=32768` first if you want it (CI does).
- **Run the integration suite as a normal user**, not root, so the `ulimit` scenarios are exercised.
- **The repository uses SHA-256 git objects.** Use a recent git. `actions/checkout@v4` cannot fetch it, which is why the workflows fetch by hand.
- **No Mac?** CI runs every push to `main` and every pull request on macOS arm64 and Linux.

## Pull requests

- Work on a branch, not on `main`. One change per pull request, and keep it small.
- A bug fix comes with a test that fails without the fix. New logic comes with a test.
- No new dependencies. `libc` is the only one, and that is on purpose.
- No `unwrap`, `expect`, `panic!` or indexing on runtime paths; clippy enforces it. Every `unsafe` block has a `// SAFETY:` comment saying why it is sound; clippy enforces that too.
- Add a line under `## [Unreleased]` in `CHANGELOG.md` if a user could notice the change. Release notes are generated from that file.
- Leave the version in `Cargo.toml` alone. The maintainer bumps it at release time.
- If you change how PIDs are burned or counted, say what you measured and where. "Faster on my machine" needs a number and a machine.

CI must be green on both macOS and Linux. It gives pull requests a read-only token and no secrets.

## Who answers

Issues and pull requests may get a first reply, labels or a review from an AI assistant (Claude), working from the rules in [CLAUDE.md](CLAUDE.md). A human decides what is merged and what is released. If the assistant got something wrong, say so in the thread.

## Licence of contributions

pidbump is licensed under [GPL-3.0-or-later](LICENSE). By sending a pull request you agree that your contribution is under the same licence.
