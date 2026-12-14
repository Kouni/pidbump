# Changelog

Each release's notes on GitHub are the matching section of this file.

## [Unreleased]

## [0.5.2] - 2026-12-14

### Added
- **`pidbump --version`** (or `-V`) prints the version, for example `pidbump 0.5.2`. `-v` stays what it was: say what the run does.

## [0.5.1] - 2026-12-14

One more kind of taken PID is seen. Everything else is unchanged.

### Fixed
- **A PID still in use as a session ID is now seen as taken.** The kernel skips those, but pidbump only looked at processes and process groups, so it could aim at such a PID and miss by one without a word. It now refuses the target (`pid N is in use (as a process, group or session ID)`) and counts such PIDs out for NTH. Not yet confirmed as the cause of any miss seen on a real Mac.

### Project
- The "passers-by" NTH test waited with a forked `grep` and `sleep`, which could land on the target and make pidbump refuse: on Linux this failed one full run in three. It now waits with shell builtins only (six full runs clean).

## [0.5.0] - 2026-12-14

pidbump is now silent when it lands. **This changes the output**: scripts that read `ok: last pid=N` must pass `-v` or use the exit code, which is unchanged.

### Changed
- **A run that lands prints nothing and exits 0.** The lines `pid range ...`, `stopping at ...`, `counted again ...` and `ok: last pid=N` are gone by default. Everything that is not a clean landing still prints as before: refusals, aborts, and `overshoot: last pid=N`.
  - Why: a line on the terminal can itself start a process. On the maintainer's Mac a status bar ran a script on every redraw, and that script took the target three times out of three. With pidbump's output sent to `/dev/null` it hit five times out of five.

### Added
- **`pidbump -v TARGET [NTH]`** prints those lines again.

### Known limits
- This closes the open point in 0.4.1: the misses seen there came from the terminal output, not from the count, and the 0.4.1 fix was unrelated to them.
- The five-out-of-five figure was measured with 0.4.1 and its output thrown away, not with this build.
- Your own command can still print before it starts the process you care about. That is yours to silence.

## [0.4.1] - 2026-12-14

One fix for NTH, and advice on how to use it. `pidbump TARGET` alone is unchanged.

### Fixed
- **NTH could arrive a few PIDs early.** Short-lived processes that sat between the stop and the target while pidbump did its sum were counted as taken; by the end of the lap they had exited and left holes. pidbump now counts again after the lap, and says so when the answer changed (`counted again after the lap: stopping at N instead of M`). A test that parks three such processes missed by four before the fix.

### Changed
- **README recommends putting pidbump and your command on one line** (`pidbump TARGET NTH && your-command`), so nothing gets in between: an idle Mac was measured starting 480 processes a minute in the background.

### Known limits
- The maintainer saw NTH hit reliably only after first bumping the counter far away from the target. The fix above covers one way that can happen; whether it was the cause on that machine is not confirmed.

### Project
- CI now runs on every branch, and new work goes on a branch instead of straight to `main`.

## [0.4.0] - 2026-12-14

pidbump can now aim at a process that is not the next one. `pidbump TARGET` alone works exactly as before, with the same exit codes.

### Added
- **`pidbump TARGET NTH`**: stop early, so that the NTH process started afterwards gets TARGET. For when the process you care about is not the next one, because the command you run starts others first. Example: `pidbump 200 61` stops at 139 and says so (`stopping at 139: ...`).
  - **PIDs already in use in between are counted out**, because the kernel jumps over them: with three taken, the stop moves back by three. A PID still in use as a process-group ID counts as taken too.
  - **It works across the wrap.** `pidbump 101 61` stops near 99940 and lets the kernel wrap by itself.
  - pidbump's own PID counts as free, since it is gone by the time you start anything.

### Known limits
- NTH is yours to measure (`pidbump 5000`, start the thing, look at its PID), and it changes with your prompt and shell startup files.
- The PIDs in use are looked at once, before the run. Any process that something else starts between the stop and yours puts you off by one. Running pidbump in a pipeline or under `/usr/bin/time` can do the same.
- If the only possible stop is pidbump's own PID, it refuses (exit 1) and asks you to run it again.

### Tested
- On real kernels (macOS arm64 and Linux, in CI): the 5th fork gets the target; the 8th fork gets it with three live processes in between; the 8th fork gets PID 101 after a stop at 99991.

## [0.3.3] - 2026-12-13

Documentation only. The program is the same as 0.3.2; this release exists so the README inside the archive matches the one on GitHub.

### Changed
- **README Speed section is shorter and has more data.** A worst-case lap on an Apple M1 Max takes 1.4-2.4 s (9 laps, median 1.7 s, the last four measured with 0.3.2). The table of shared-runner measurements is now two lines.

## [0.3.2] - 2026-12-13

pidbump now cleans up after itself completely, has a licence, and has been measured on a real Mac. How PIDs are burned, the command line and the exit codes are the same as in 0.3.1.

### Changed
- **The lock file is removed when a run ends**, on normal exit, signal or timeout. Before, an empty `pidbump-<uid>.lock` stayed in `$TMPDIR`. A file left by `kill -9` is not a stale lock: the lock died with the process, so the next run reuses the file and then removes it. After taking the lock, pidbump checks that the file it locked is still the one the name leads to, and retries if not, so removing the file cannot let two runs start. It only removes a file that is still its own.
- **A refused second run normally names the holder**: `another pidbump (pid N) is already running for this user`. It is still refused at once (exit 1), without waiting.
- **Licence.** pidbump is now licensed under GPL-3.0-or-later. Earlier releases shipped without a licence file. The release archive now includes `LICENSE`.

### Measured
- **A worst-case full lap takes 1.4-2.4 s on an Apple M1 Max** (macOS 27.2.1, five laps, measured with v0.3.1). GitHub's shared runners, the only numbers until now, have a median of 6.3 s.

### Project
- **Every `unsafe` block now states why it is sound**, and CI fails if one does not. Three blocks were missing the note; no behaviour changed.
- **Open-source housekeeping.** Issue forms, a pull request template, `CONTRIBUTING.md`, `SECURITY.md`, a code of conduct, and a README that admits what this tool is for. CI also runs clippy, and runs on pull requests with a read-only token.

### Known limits
- A holder that is suspended (`SIGSTOP`, Ctrl-Z) keeps the lock until it is resumed or killed.
- The binary is still not signed with an Apple Developer ID and is not notarized.

## [0.3.1] - 2026-12-13

Security hardening after a full review of the source. The way PIDs are burned, the command line and the exit codes are the same as in 0.3.0.

### Fixed
- **Lock file could be planted by another user.** pidbump now refuses to start unless its lock file (`$TMPDIR/pidbump-<uid>.lock`) is a regular file owned by the user running it, and says so. Before, a file placed there by someone else was opened and locked without a check. On macOS `$TMPDIR` is private to each user, so this mostly concerns Linux, where `/tmp` is shared.

### Changed
- **Release builds.** The token that can publish a release is now given only to the two workflow steps that need it and is removed from the checkout before anything is compiled or run. Manual releases are accepted from `main` only. CI builds with `--locked`, like the release build.
- **Test suite.** It keeps its files in a private temporary directory instead of fixed names in `/tmp`, puts `pid_max` back however the `--kernel` test ends, and prints where a run landed when it has to retry one.

### Known limits
- A lock file planted by another user in a shared `/tmp` still stops pidbump from starting; it is now refused with a clear message instead of being used.
- The binary is not signed with an Apple Developer ID and is not notarized.

## [0.3.0] - 2026-12-13

First release, and the first version built and tested on Apple Silicon (macOS 26, arm64). Changes are relative to the 0.2.0 prototype, which was only ever run on Linux.

### Changed
- **Renamed from pidjump to pidbump.** The binary, the lock file (`pidbump-<uid>.lock`) and the test-only build flag (`pidbump_fake_macos`) all carry the new name.
- **Overshoot now exits 3.** It used to share exit code 1 with refusals. 1 now always means "refused before starting, the PID counter was not touched"; 3 means "the counter moved, but another process took the target first". Scripts that treated 1 as overshoot need updating.
- **About four times faster.** The bulk phase burns PIDs with `posix_spawn` calls that fail at exec instead of with forks. A start-up check confirms this consumes PIDs on the running kernel and falls back to forks if it does not. Position is still read only from real forks, and the last 64 PIDs before the target and before the wrap are done one fork at a time, so the run lands exactly as before. Measured on GitHub's macOS arm64 runners, a full lap of 99,899 PIDs took 2.0-18.0 s (median 6.3 s, 52 laps) depending on how busy the VM was; with forks alone the same laps would take about 11-38 s.

### Fixed
- **Workers kept running after the main process was killed.** After `kill -9` on the main process, its workers went on forking for several seconds and held the lock, so the next run was refused. Each worker now checks before every fork that the main process is still alive, and stops at once if it is not.
- **Test suite on macOS.** It picked targets that were in use by other users' processes, miscounted threads against the process limit on Linux, and treated an honest overshoot as a failure. None of these were defects in pidbump itself.

### Added
- Documentation of what happens when the target PID is taken after the run has started: pidbump stops on the next PID, reports the overshoot and never laps again by itself.
- A release build for macOS arm64 with a SHA-256 checksum.

### Known limits
- A full lap in under 5 s is not guaranteed: it needs about 20,000 PIDs per second, which shared VMs often do not deliver. Real hardware was not measured.
- On Linux with the default `pid_max` of 4194304, a full lap usually does not fit in the 60 s timeout.
- The binary is not signed with an Apple Developer ID and is not notarized.
