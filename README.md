# pidbump

[![ci](https://github.com/Kouni/pidbump/actions/workflows/ci.yml/badge.svg)](https://github.com/Kouni/pidbump/actions/workflows/ci.yml)

**For people who looked at `ps`, saw their shell was PID 48213, and felt a little sad about it.**

pidbump advances the kernel's PID counter until the **last allocated PID equals TARGET**, then stops. Whatever you start next gets the first free PID after it. Give it a second number and it aims at a later process instead: `pidbump 200 3 && your-command` gives PID 200 to the third process started after it. That is the whole tool. It has no config file, no plugins and no roadmap.

Built for macOS on Apple Silicon (arm64). Linux is supported so the tests have somewhere to run.

```bash
cargo build --release
./target/release/pidbump 100      # the next new process gets the first free PID after 100
./target/release/pidbump 200 2    # the 2nd process started afterwards gets PID 200
```

A run that lands prints nothing and exits 0; it only speaks when something went wrong. `pidbump -v 200` says what it does (`pid range ...`, `ok: last pid=200`), and `pidbump --version` (or `-V`) prints the version.

Or take the prebuilt arm64 binary from [Releases](https://github.com/Kouni/pidbump/releases).

## Aiming at one process

Often the process you care about is not the next one: the command you run starts a helper first, or a wrapper, or three. `pidbump TARGET NTH` stops early, so that the NTH process started afterwards gets TARGET. It does the subtraction for you, including the part you cannot do in your head: PIDs that are already taken in between do not count, because the kernel jumps over them.

```bash
pidbump 200 1 && your-command    # your-command is PID 200
pidbump 200 3 && your-command    # the third process started after it is PID 200
```

**Put both on one line, like above.** A Mac that looks idle can still start several processes per second in the background (480 a minute on the machine this was tried on). Every one of them that gets in between your stop and your process costs you one PID, so the gap must be milliseconds, not the second it takes to reach for the keyboard. Your prompt counts too: if it runs commands, they take PIDs before your next keystroke does.

A low target works as well: the count runs backwards across the wrap, so `pidbump 101 3` stops just below the top of the range and lets the kernel wrap on its own.

**It is silent on purpose.** A line printed on the terminal can itself start a process: a status bar that runs a script on every redraw did exactly that on the machine this was tried on, and took the target three times out of three. With the output thrown away it hit five times out of five. So use `-v` to look, not to aim.

To find NTH for something: run `pidbump 5000 1 && your-command`, see which PID the process you care about got, and subtract 4999.

Run pidbump plain. In `pidbump 200 1 | tee log` or `/usr/bin/time pidbump 200 1`, the helper next to it holds a PID while pidbump does its sum and gives it back afterwards. pidbump counts a second time after its lap to catch processes that were only passing through, but it cannot see one that outlives it.

## Why?

There is no good reason. Nothing runs faster with a low PID. Nothing is more secure with a round one. But some of us straighten picture frames in other people's houses, and some of us want the next terminal to open as PID 101 after six weeks of uptime. If you needed that explained, this tool is not for you, and you are probably happier for it.

What it costs: to reach a number behind the counter, the kernel has to go all the way around, so pidbump creates and destroys up to ~100,000 processes, in about two seconds on an M1 Max. Your fans may have an opinion.

## Before you run it at work

- **It is loud.** A lap is ~100,000 short-lived processes, most of them a `posix_spawn` that fails on purpose. Audit logs, EDR agents and process monitors will see every one. On a managed laptop, your security team may come and ask what you are doing, and "I wanted a tidy PID" is a hard sentence to say out loud.
- **It needs no privileges.** Do not run it as root, and never make it setuid.
- **It can miss.** If another process takes your target while pidbump is on its way, the kernel skips it and you get exit code 3. Nothing is broken; the universe just got there first.

## Exit codes

| Exit | Meaning |
|---|---|
| 0 | landed exactly on TARGET (with NTH: on the stop, which `-v` shows in `stopping at N`, or in `counted again` if it prints that); prints nothing without `-v` |
| 1 | refused before starting (bad argument, out of range, PID in use, another run active, process table nearly full, no possible stop for NTH); the PID counter was not touched |
| 2 | aborted mid-run: signal, 60 s timeout, fork failure, or kernel PID behaviour did not match the detected range; every child has been reaped |
| 3 | overshoot: the counter moved, but another process took the target (with NTH: the stop) first; stdout has `overshoot: last pid=N` |

## How it works

1. **Range.** macOS: XNU `PID_MAX` (99999) is a compile-time kernel constant, and no sysctl exposes it. After a wrap, allocation restarts at 100. The tool assumes this range and verifies it: it refuses to start if any live PID is at or above 99999, and aborts if the kernel ever hands out a PID outside the range or wraps before reaching the target. Linux: reads `/proc/sys/kernel/pid_max`.
2. **Prechecks.** With NTH, it first works out the stop: it walks back from TARGET, wrapping at the bottom of the range, until NTH-1 free PIDs lie in between, and uses that as the target from here on. It refuses a target that is in use as a process *or* as a process-group ID (XNU skips both), and refuses to start while another run is active for the same user (see Lock file under Safety).
3. **Probe.** 8 serial forks must consume at most 512 PIDs. Otherwise allocation is randomized or the system is spawning heavily, and the tool refuses.
4. **Calibrate.** A `posix_spawn` that fails at exec (the path is `/dev/null/x`, so nothing can ever run) still makes the kernel allocate and free one PID, at roughly a quarter of the cost of a fork. 32 of them must move the counter by at least 32, otherwise the tool stays on plain forks.
5. **Bulk.** One worker per P-core (`hw.perflevel0.physicalcpu`, max 16) burns PIDs with those failing spawns until 2000 PIDs before the target. Position is only ever read from a real fork. A blind burst covers at most half of the *free* PIDs left before the next landmark (live PIDs are counted out, since the kernel jumps over them), and all workers' bursts together stay inside half of the 2000 margin.
6. **Serial.** The main process closes the rest the same way, and the last 64 PIDs before the target, and before the wrap, are done one fork at a time. The run lands exactly and the wrap is still observed PID by PID.

## Speed

A worst-case run is one full lap of the counter (99,899 PIDs).

- **Apple M1 Max:** 1.4-2.4 s (9 laps, median 1.7 s, macOS 27). Smaller chips were not measured.
- **GitHub's shared macOS runners:** median 6.3 s, anywhere from 2 to 18 s (52 laps). Those VMs vary by 10x from one minute to the next.

The limit is the kernel, not the tool: creating and destroying a process serializes on kernel locks, so more workers stop helping after two or three. A run that has not finished after 60 s gives up. Linux at the default `pid_max` of 4194304 is 42 times the distance and will usually not fit in that.

## Safety

- **Process table.** Free slots are computed from `kern.maxproc`, `RLIMIT_NPROC` and the live process count. 64 slots are always left free, and the worker count shrinks to fit. Peak usage is `2 × workers + 2` processes.
- **fork `EAGAIN`.** Backs off 5 ms per retry and gives up cleanly after 200 tries.
- **Target taken mid-run.** The in-use check runs once, before starting. If another process takes the target PID afterwards, the kernel skips it; pidbump stops on the next PID, prints `overshoot: last pid=N` and exits 3. It never laps again by itself: re-running costs nearly a full lap (see Speed).
- **Lock file.** One run per user, held as a kernel `flock` on `$TMPDIR/pidbump-<uid>.lock`. A second run does not wait: it exits 1 at once and normally names the holder's PID. A running holder gives the lock up within its own 60 s timeout; only a suspended one (`SIGSTOP`, Ctrl-Z) can hold it longer, and then the PID in the message is the one to resume or kill. The file is removed when the run ends, including on a signal or timeout. After `kill -9` or a crash an empty-looking file stays behind, but the lock itself died with the process (and with its workers, which stop within moments), so the next run simply reuses the file and removes it. There is no stale lock to break and nothing to clean by hand. A lock file that is not a regular file owned by the user is refused.
- **Child processes.** Every child is reaped, so no zombies are left behind. Workers are owned by a guard that stops and reaps them on any exit path.
- **Signals.** SIGINT, SIGTERM, SIGHUP and the 60 s SIGALRM timeout each set a flag. The workers are then stopped and reaped. Only unreaped children are signalled, so a recycled PID can never be hit.
- **SIGKILL.** It can't be caught. Each worker checks before every fork that the main process is still its parent, so orphaned workers stop at once and the lock is released.
- **Runaway protection.** Besides the timer, a fork budget of one full lap stops the run if the kernel makes no progress.
- **No panics on runtime paths.** This is enforced by clippy `deny(unwrap_used, expect_used, panic, indexing_slicing)`. Output errors (closed stdout/stderr, broken pipe) are ignored. Arguments are read with `args_os`, so non-UTF-8 input can't panic. `panic = "abort"` is set in the release profile.
- **No vfork.** Current XNU has no shared-address-space vfork, so it would bring no speed-up, only undefined-behaviour risk.

## Tests

```bash
cargo test                                            # simulated-kernel unit tests (XNU + Linux rules)
tests/integration.sh target/release/pidbump           # real kernel, safe set
tests/integration.sh target/release/pidbump --full    # + one full wrap-around lap (the real use case)
```

The integration suite checks every scenario for: no crash (rc < 128), no leftover `pidbump` processes, and no new `pidbump` zombies. Run it as a normal user so the `ulimit` scenarios are exercised.

Developers on Linux can also run the macOS platform code against libc-signature test doubles:

```bash
RUSTFLAGS="--cfg pidbump_fake_macos" CARGO_TARGET_DIR=target/fakemac cargo test
```

## FAQ

**Does a low PID make anything faster?** No.

**Can I get PID 1?** No. That seat is taken, and on macOS allocation restarts at 100 after a wrap anyway.

**Why did I get 103 and not 101?** pidbump sets the *last allocated* PID. The next process gets the first free one after it, and 101 and 102 were busy. Also, your shell runs things when it starts. `pidbump TARGET NTH` accounts for both; see Aiming at one process.

**It printed `overshoot`. Do I run it again?** You can. It costs almost a full lap (see Speed). It never does this by itself.

**Is this a security tool?** No. Anything that trusts a PID to be unpredictable was already in trouble.

**Windows?** No.

## Contributing

Bug reports and small fixes are welcome; start with [CONTRIBUTING.md](CONTRIBUTING.md). Security problems go through [private reporting](SECURITY.md), not public issues. Issues and pull requests may get a first reply from an AI assistant; a human decides what is merged and released.

## License

Copyright (C) 2026 Kouni. Free software under the [GNU General Public License v3.0 or later](LICENSE), with no warranty. Yes, a copyleft licence for a tool that tidies process numbers. Tidiness should stay free.

## Changes

See [CHANGELOG.md](CHANGELOG.md).
