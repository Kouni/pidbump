# pidbump

Advance the PID counter until the **last allocated PID equals TARGET**, then stop. Built for macOS on Apple Silicon (arm64); Linux is supported for testing.

```bash
cargo build --release
./target/release/pidbump 100      # next new process gets the first free PID after 100
```

| Exit | Meaning |
|---|---|
| 0 | landed exactly on TARGET |
| 1 | refused before starting (bad argument, out of range, PID in use, another run active, process table nearly full), or overshoot (another process took the target first) |
| 2 | aborted mid-run: signal, 60 s timeout, fork failure, or kernel PID behaviour did not match the detected range; every child has been reaped |

## How it works

1. **Range.** macOS: XNU `PID_MAX` (99999) is a compile-time kernel constant, and no sysctl exposes it. After a wrap, allocation restarts at 100. The tool assumes this range and verifies it: it refuses to start if any live PID is at or above 99999, and aborts if the kernel ever hands out a PID outside the range or wraps before reaching the target. Linux: reads `/proc/sys/kernel/pid_max`.
2. **Prechecks.** It refuses a target that is in use as a process *or* as a process-group ID (XNU skips both), and refuses to start while another run is active for the same user (lock file in `$TMPDIR`).
3. **Probe.** 8 serial forks must consume at most 512 PIDs. Otherwise allocation is randomized or the system is spawning heavily, and the tool refuses.
4. **Bulk.** One worker per P-core (`hw.perflevel0.physicalcpu`, max 16) forks in parallel until 2000 PIDs before the target.
5. **Serial.** The rest is done one fork at a time, so the run lands exactly.

## Safety

- **Process table.** Free slots are computed from `kern.maxproc`, `RLIMIT_NPROC` and the live process count. 64 slots are always left free, and the worker count shrinks to fit. Peak usage is `2 × workers + 2` processes.
- **fork `EAGAIN`.** Backs off 5 ms per retry and gives up cleanly after 200 tries.
- **Target taken mid-run.** The in-use check runs once, before starting. If another process takes the target PID afterwards, the kernel skips it; pidbump stops on the next PID, prints `overshoot: last pid=N` and exits 1. It never laps again by itself: re-running costs nearly a full lap (16-33 s measured on GitHub's macOS arm64 runners, against the 60 s hard timeout). Exit 1 is shared with refusals before starting, so check stdout for `overshoot:` to know the counter moved.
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
