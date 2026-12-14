#!/usr/bin/env bash
# Real-kernel integration tests for pidbump. Runs on macOS (bash 3.2) and Linux.
#
#   tests/integration.sh target/release/pidbump            # safe default set
#   tests/integration.sh target/release/pidbump --full     # + full wrap-around run (the real use case)
#   tests/integration.sh target/release/pidbump --kernel   # Linux + root only: change pid_max mid-run
#
# Every test also asserts: no crash (exit code < 128), no leftover pidbump processes, no new zombies.
set -u

BIN=${1:?usage: integration.sh PATH_TO_PIDBUMP [--full] [--kernel]}
shift
FULL=0 KERNEL=0
for a in "$@"; do
    case $a in --full) FULL=1 ;; --kernel) KERNEL=1 ;; *) echo "unknown option $a" >&2; exit 2 ;; esac
done
case $BIN in /*) ;; *) BIN=$PWD/$BIN ;; esac
NAME=$(basename "$BIN")
OS=$(uname -s)
PASS=0 FAIL=0 SKIP=0
# Private directory: no fixed or guessable file names in a shared /tmp, even when run as root.
TMPD=$(mktemp -d -t pidbump-test.XXXXXX) || exit 2
OUT=$TMPD/out LDIR="" ORIG=""
cleanup() {
    [ -n "$ORIG" ] && echo "$ORIG" >/proc/sys/kernel/pid_max   # --kernel test interrupted mid-way
    rm -rf "$TMPD" ${LDIR:+"$LDIR"}
}
trap cleanup EXIT

if [ "$OS" = Darwin ]; then MIN=100 MAX=99998; else MIN=300 MAX=$(( $(cat /proc/sys/kernel/pid_max) - 1 )); fi

cur() { : & local p=$!; wait $p; echo $p; }          # last allocated pid (costs one fork)
# ps, not kill -0: kill fails with EPERM on other users' processes, which made root-owned pids look free on macOS.
# /proc/N also catches Linux thread ids, which ps -A does not list.
in_use() { ps -A -o pid= -o pgid= | awk -v p="$1" '$1 == p || $2 == p { f = 1 } END { exit !f }' || [ -d "/proc/$1" ]; }
free_from() { local t=$1; while in_use "$t"; do t=$((t + 1)); [ "$t" -gt "$MAX" ] && t=$MIN; done; echo "$t"; }
ahead() { # free pid N steps ahead, wrapping like the kernel
    local t=$(( $(cur) + $1 ))
    [ "$t" -gt "$MAX" ] && t=$(( MIN + t - MAX - 1 ))
    free_from "$t"
}
count_procs() { pgrep -x "$NAME" 2>/dev/null | wc -l | tr -d ' '; }
zombies() { # zombies of ours only (pidbump and its children share the name); other tools' are not our business
    ps -axo stat=,comm= | awk -v n="$NAME" '{ c = $2; sub(".*/", "", c) } $1 ~ /^Z/ && c == n' | wc -l | tr -d ' '
}
ZBASE=$(zombies)
# where pidbump keeps its lock: std::env::temp_dir()
LOCKD=${TMPDIR:-}
[ -z "$LOCKD" ] && [ "$OS" = Darwin ] && LOCKD=$(getconf DARWIN_USER_TEMP_DIR)
LOCK=${LOCKD:-/tmp}; LOCK=${LOCK%/}/pidbump-$(id -u).lock
nolock() { [ -e "$LOCK" ] && R=98; }   # a finished run must not leave its lock file behind

settle() { # wait up to 5 s for every pidbump process to disappear
    local i=0
    while [ "$(count_procs)" -gt 0 ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
}

wait_running() { # wait until main + at least one worker exist (bulk phase), up to 5 s
    local i=0
    while [ "$(count_procs)" -lt 2 ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i + 1)); done
    [ "$(count_procs)" -ge 2 ]
}

result() { # name expected_rc actual_rc [grep_pattern]
    local name=$1 want=$2 got=$3 pat=${4:-} why=""
    settle
    [ "$got" -ge 128 ] && why="crashed (rc $got)"
    [ -z "$why" ] && [ "$got" != "$want" ] && why="rc $got, want $want"
    [ -z "$why" ] && [ -n "$pat" ] && ! grep -q -- "$pat" "$OUT" && why="output lacks '$pat'"
    [ -z "$why" ] && [ "$(count_procs)" -ne 0 ] && why="leftover $NAME processes: $(count_procs)"
    [ -z "$why" ] && [ "$(zombies)" -gt "$ZBASE" ] && why="new zombies: $(zombies) > $ZBASE"
    if [ -z "$why" ]; then
        printf 'PASS  %s\n' "$name"; PASS=$((PASS + 1))
    else
        printf 'FAIL  %s: %s\n' "$name" "$why"; sed 's/^/      | /' "$OUT"; FAIL=$((FAIL + 1))
    fi
}
skip() { printf 'SKIP  %s: %s\n' "$1" "$2"; SKIP=$((SKIP + 1)); }
run() { "$BIN" -v "$@" >"$OUT" 2>&1; }
exact() { # pick_target_cmd run_cmd: sets T and R for a run that must land exactly on $T.
    # Another process can take the target pid first (seen on busy macOS hosts): the tool then reports an
    # honest overshoot with rc 3. That is correct behaviour, so retry it; a real defect fails all 3 tries.
    local i
    for i in 1 2 3; do
        T=$(eval "$1"); : >"$OUT"; eval "$2"; R=$?
        [ $R = 3 ] || break
        echo "      (try $i: target $T missed: $(grep overshoot "$OUT" || echo "no output captured"))"
    done
}

echo "== pidbump integration tests on $OS, range $MIN..$MAX, binary $BIN"

# --- 1. argument handling: never crash, always rc 1 ---
for a in "" abc -5 +100 1e3 " 100" "100 " 99999999999999999999999 $'\xff\xfe'; do
    run "$a"; result "bad argument '$a'" 1 $?
done
run; result "no argument" 1 $? usage
run 100 200 300; result "three arguments" 1 $? usage
for a in 0 -1 x ""; do run $((MIN + 50)) "$a"; result "bad NTH '$a'" 1 $? usage; done
run $((MIN - 1)); result "target below range" 1 $? "target must be"
run $((MAX + 1)); result "target above range" 1 $? "target must be"

# --- 2. target already taken ---
run $$; result "target = live pid" 1 $? "in use"
if command -v perl >/dev/null; then
    # leader exits, its process group lives on: pid is free but the kernel still skips it
    # perl reaps the leader itself so the scenario does not depend on init reaping orphans
    PG=$(perl -MPOSIX -e '$|=1; my $c = fork;
                          if (!$c) { POSIX::setsid(); if (fork) { POSIX::_exit(0) } close STDOUT; sleep 20; POSIX::_exit(0) }
                          waitpid($c, 0); print "$c\n"')
    sleep 0.3
    if ! kill -0 "$PG" 2>/dev/null && kill -0 -- "-$PG" 2>/dev/null; then
        run "$PG"; result "target = orphaned process-group id" 1 $? "in use"
    else
        skip "target = orphaned process-group id" "could not build the scenario"
    fi
    kill -- "-$PG" 2>/dev/null
else
    skip "target = orphaned process-group id" "perl not found"
fi

VER=$(sed -n 's/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml")
"$BIN" --version >"$OUT" 2>&1; result "--version prints the version" 0 $? "^pidbump $VER\$"
"$BIN" -V >"$OUT" 2>&1; result "-V does too" 0 $? "^pidbump $VER\$"

# --- 3. normal runs ---
# A session outlives its leader while a member in another process group is alive. No process and no
# group has that number then, yet the kernel still skips it.
set -- $(perl -MPOSIX -e 'pipe(R, W); if (!fork) { setsid(); my $s = $$; if (!fork) { setpgid(0, 0); close R;
    print W "$s $$"; close W; close STDIN; close STDOUT; close STDERR; sleep 60; exit } exit }
    close W; print scalar <R>; wait')
if in_use "$1"; then skip "target held only as a session ID" "pid $1 was taken again"
else run "$1"; result "target held only as a session ID: refused" 1 $? "session ID"; fi
kill "$2" 2>/dev/null

exact 'ahead 300' '"$BIN" "$T" >"$OUT" 2>&1'
[ -s "$OUT" ] && R=97   # one byte on the terminal is enough to set off whatever redraws it
result "a run that lands prints nothing without -v" 0 $R
exact 'ahead 300'  'run "$T"'; result "short jump (serial only) to $T" 0 $R "ok: last pid=$T"
exact 'ahead 6000' 'run "$T"'; result "bulk jump to $T" 0 $R "ok: last pid=$T"
if [ $FULL = 1 ] || { [ "$OS" != Darwin ] && [ "$MAX" -le 99999 ]; }; then
    exact 'free_from $((MIN + 50))' 'run "$T"'; result "full wrap-around to $T" 0 $R "ok: last pid=$T"
else
    skip "full wrap-around" "pass --full (burns a whole lap of PIDs; needs pid_max <= ~100000 to finish in time)"
fi
if [ $FULL = 1 ]; then
    # worst case: the target is just behind the counter, so the run is a whole lap. Timed, not asserted:
    # shared CI hosts vary too much for a hard limit.
    behind() { local t=$(( $(cur) - 300 )); [ "$t" -lt "$MIN" ] && t=$((MAX - 300)); free_from "$t"; }
    clock() { perl -MTime::HiRes=time -e 'printf "%.2f", time'; }
    S=$(clock); exact behind 'run "$T"'; E=$(clock)
    result "worst-case full lap to $T in $(echo "$E $S" | awk '{ printf "%.1f", $1 - $2 }') s" 0 $R "ok: last pid=$T"
fi

# --- 3b. footprint: never more than main + its child + n workers + n worker children ---
if [ "$OS" = Darwin ]; then CORES=$(sysctl -n hw.perflevel0.physicalcpu 2>/dev/null || sysctl -n hw.ncpu); else CORES=$(nproc); fi
[ "$CORES" -gt 16 ] && CORES=16
T=$(ahead 20000)
"$BIN" -v "$T" >"$OUT" 2>&1 &
M=$! PEAK=0
while kill -0 $M 2>/dev/null; do c=$(count_procs); [ "$c" -gt "$PEAK" ] && PEAK=$c; done
wait $M; R=$?
# the sampling loop itself spawns pgrep and can steal the target PID: an honest overshoot report is correct here
[ $R = 3 ] && grep -q "overshoot" "$OUT" && R=0
[ "$PEAK" -le $((2 * CORES + 2)) ] || { echo "peak $PEAK > $((2 * CORES + 2))" >>"$OUT"; R=98; }
result "peak footprint $PEAK <= 2*$CORES+2 processes" 0 $R "last pid="

# --- 4. signals mid-run: clean abort, everything reaped ---
sigtest() { # name signal target-scope(main|all)
    local T; T=$(ahead 30000)
    "$BIN" -v "$T" >"$OUT" 2>&1 &
    local m=$!
    if ! wait_running; then wait $m; skip "$1" "run finished before workers were seen"; return; fi
    if [ "$3" = all ]; then pkill "-$2" -x "$NAME"; else kill "-$2" $m; fi
    wait $m; result "$1" 2 $? "aborted"
}
sigtest "SIGINT to every process (Ctrl-C)" INT all
sigtest "SIGTERM to main" TERM main
R=0; nolock; : >"$OUT"; result "lock file removed after SIGTERM" 0 $R
sigtest "SIGHUP to main (terminal closed)" HUP main
sigtest "SIGALRM to main (timeout path)" ALRM main

# SIGKILL can't be caught: orphaned workers must notice the dead parent and vanish
T=$(ahead 30000)
"$BIN" -v "$T" >"$OUT" 2>&1 &
M=$!
if wait_running; then
    kill -KILL $M; wait $M 2>/dev/null
    : >"$OUT"
    result "SIGKILL to main: orphaned workers exit by themselves" 0 0
    R=0; [ -f "$LOCK" ] || R=97; : >"$OUT"; result "SIGKILL leaves the lock file (nothing could clean up)" 0 $R
    exact 'ahead 300' 'run "$T"'; nolock; result "leftover lock file is reused, then removed" 0 $R "ok"
    echo 999999999 >"$LOCK"   # stale content from a run that no longer exists
    exact 'ahead 300' 'run "$T"'; nolock; result "stale pid in an unlocked file is ignored" 0 $R "ok"
else
    wait $M; skip "SIGKILL to main" "run finished before workers were seen"
fi

# --- NTH: stop early so that the NTH process started afterwards gets the target ---
# Other processes on the host can take a pid in between; that is not a defect, so try up to 3 times.
for i in 1 2 3; do
    T=$(ahead 400)
    "$BIN" -v "$T" 5 >"$OUT" 2>&1; R=$?
    # no command substitution from here to the fifth fork: each `: &` is exactly one pid
    : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & G=$!; wait $G
    [ $R = 0 ] && [ "$G" = "$T" ] && break
    echo "      (try $i: wanted the 5th pid to be $T, got $G, rc $R: $(grep -E 'stopping|again|cannot|in use' "$OUT" | tr '\n' ' '))"
done
[ "$G" = "$T" ] || R=95
result "NTH=5: the fifth process afterwards gets the target" 0 $R "stopping at"

# The same with pids taken in between: the stop must move back by one for each of them.
# Needs a lap (the stop lies behind the counter once the sleepers exist), so only where a lap is affordable.
if [ $FULL = 1 ] || { [ "$OS" != Darwin ] && [ "$MAX" -le 99999 ]; }; then
    for i in 1 2 3; do
        T=$(ahead 400); : >"$OUT"
        "$BIN" -v "$((T - 6))" >/dev/null 2>&1                    # sleepers get T-5..T-3; our own pid lands at T-2
        sleep 30 & S1=$!; sleep 30 & S2=$!; sleep 30 & S3=$!     # three live pids just below the target
        "$BIN" -v "$T" 8 >"$OUT" 2>&1; R=$?
        : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & G=$!; wait $G
        kill $S1 $S2 $S3 2>/dev/null; wait $S1 $S2 $S3 2>/dev/null
        [ $R = 0 ] && [ "$G" = "$T" ] && grep -q "([3-9] in between are in use)" "$OUT" && break
        echo "      (try $i: wanted the 8th pid to be $T, got $G, rc $R: $(grep -E 'stopping|again|cannot|in use' "$OUT" | tr '\n' ' '))"
    done
    { [ "$G" = "$T" ] && grep -q "([3-9] in between are in use)" "$OUT"; } || R=94
    result "NTH=8 across three live pids: still lands, and says so" 0 $R "stopping at"
    # Short-lived processes in between when the sum is done, gone when the lap ends: the first count is
    # too low by three, and only counting again after the lap gets it right.
    for i in 1 2 3; do
        T=$(ahead 400); : >"$OUT"
        "$BIN" -v "$((T - 6))" >/dev/null 2>&1
        sleep 30 & S1=$!; sleep 30 & S2=$!; sleep 30 & S3=$!
        "$BIN" -v "$T" 8 >"$OUT" 2>&1 &
        PB=$!
        # Builtins only, even if it spins for a moment: a forked grep or sleep here gets the next PIDs,
        # T among them, and pidbump then finds its target in use and refuses.
        seen() { local l; while IFS= read -r l; do case $l in "stopping at"*) return 0 ;; esac; done <"$OUT"; return 1; }
        until seen || ! kill -0 $PB 2>/dev/null; do :; done   # the sum is done...
        kill $S1 $S2 $S3 2>/dev/null; wait $S1 $S2 $S3 2>/dev/null                    # ...now they leave
        wait $PB; R=$?
        : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & G=$!; wait $G
        [ $R = 0 ] && [ "$G" = "$T" ] && break
        echo "      (try $i: wanted the 8th pid to be $T, got $G, rc $R: $(grep -E 'stopping|again|cannot|in use' "$OUT" | tr '\n' ' '))"
    done
    [ "$G" = "$T" ] || R=92
    result "NTH=8 while three passers-by sit in between: counted again after the lap" 0 $R "counted again"

    # A target just after the wrap point: the stop lies at the top of the range, on the other side.
    for i in 1 2 3; do
        T=$(free_from $((MIN + 1))); : >"$OUT"
        "$BIN" -v "$T" 8 >"$OUT" 2>&1; R=$?
        : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & wait $!; : & G=$!; wait $G
        ST=$(sed -n 's/^stopping at \([0-9]*\):.*/\1/p' "$OUT")
        [ $R = 0 ] && [ "$G" = "$T" ] && break
        echo "      (try $i: wanted the 8th pid to be $T, got $G, rc $R: $(grep -E 'stopping|again|cannot|in use' "$OUT" | tr '\n' ' '))"
    done
    { [ "$G" = "$T" ] && [ "${ST:-0}" -gt "$T" ]; } || R=93   # the stop must be above the target: it wrapped
    result "NTH=8 to $T, just after the wrap: stops at ${ST:-?} near the top" 0 $R "stopping at"
else
    skip "NTH across live pids" "needs a lap: pass --full"
    skip "NTH across the wrap" "needs up to a lap: pass --full"
fi

# --- 5. hostile stdio: no crash ---
exact 'ahead 300' '"$BIN" -v "$T" >&- 2>/dev/null'; : >"$OUT"; result "stdout closed" 0 $R
exact 'ahead 300' '"$BIN" -v "$T" 2>&- >/dev/null'; : >"$OUT"; result "stderr closed" 0 $R
exact 'ahead 300' '"$BIN" -v "$T" >&- 2>&- <&-'; : >"$OUT"; result "all stdio closed" 0 $R
exact 'ahead 300' '"$BIN" -v "$T" 2>&1 | true; (exit ${PIPESTATUS[0]})'; : >"$OUT"; result "stdout is a broken pipe" 0 $R

# --- 6. concurrent run is refused, first run unharmed ---
T=$(ahead 30000)
"$BIN" -v "$T" >"$OUT.a" 2>&1 &
A=$!
if wait_running; then
    T2=$(ahead 300); run "$T2"; R=$?
    [ -f "$LOCK" ] || R=97   # the refused run must not remove the holder's lock file
    kill -TERM $A; wait $A
    grep -q "another pidbump (pid $A) is already running" "$OUT" || R=99
    result "second concurrent run refused at once, names the holder" 1 $R
    R=0; nolock; : >"$OUT"; result "lock file removed when the holder ends" 0 $R
    # if the holder's file is replaced mid-run, the name is no longer the holder's to remove
    "$BIN" -v "$(ahead 30000)" >"$OUT.a" 2>&1 &
    A=$!
    if wait_running; then
        rm -f "$LOCK"; echo other >"$LOCK"
        kill -TERM $A; wait $A
        R=0; grep -q other "$LOCK" 2>/dev/null || R=96
        rm -f "$LOCK"; : >"$OUT"; result "a lock file that is no longer ours is left alone" 0 $R
    else
        wait $A; rm -f "$LOCK"; skip "replaced lock file" "run finished too early"
    fi
else
    wait $A; skip "concurrent run" "first run finished too early"
fi
rm -f "$OUT.a"

# --- 7. process-table limits: refuse or shrink, never exhaust ---
if [ "$(id -u)" = 0 ]; then
    if [ "$OS" = Darwin ] || ! command -v runuser >/dev/null; then
        skip "ulimit tests" "run as a normal user"
        LIM=""
    else
        # its own directory, readable by nobody; same file name so leftover checks still see it
        LDIR=$(mktemp -d -t pidbump-test.XXXXXX) && chmod 755 "$LDIR" && cp "$BIN" -v "$LDIR/$NAME" && chmod 755 "$LDIR/$NAME"
        LIM="runuser -u nobody -- bash -c" LBIN=$LDIR/$NAME LMINE=0
    fi
else
    PSALL=-ax; [ "$OS" = Linux ] && PSALL=-eL   # RLIMIT_NPROC counts threads on Linux
    LIM="bash -c" LBIN=$BIN LMINE=$(ps $PSALL -o ruid= | awk -v u="$(id -u)" '$1 == u' | wc -l | tr -d ' ')
fi
if [ -n "$LIM" ]; then
    # exec: no extra fork after the limit is applied
    T=$(ahead 300); $LIM "ulimit -u $((LMINE + 10)); exec $LBIN -v $T" >"$OUT" 2>&1
    result "ulimit leaves < reserve: refused" 1 $? "nearly full"
    exact 'ahead 4000' '$LIM "ulimit -u $((LMINE + 64 + 30)); exec $LBIN -v $T" >"$OUT" 2>&1'
    result "ulimit tight: fewer workers, still exact" 0 $R "ok: last pid=$T"
fi

# --- 8. kernel range changes mid-run (Linux, root, --kernel) ---
if [ $KERNEL = 1 ] && [ "$OS" = Linux ] && [ -w /proc/sys/kernel/pid_max ]; then
    ORIG=$(cat /proc/sys/kernel/pid_max)
    T=$(ahead $((MAX - MIN - 2000)))   # nearly a full lap: still running when pid_max changes, wherever the counter is
    "$BIN" -v "$T" >"$OUT" 2>&1 & M=$!
    # a lap takes well under a second now: freeze the run so the change lands mid-run, not after it
    wait_running; pkill -STOP -x "$NAME"; echo $((ORIG + 8000)) >/proc/sys/kernel/pid_max; pkill -CONT -x "$NAME"
    wait $M; R=$?; echo "$ORIG" >/proc/sys/kernel/pid_max
    if [ $R = 0 ]; then skip "pid_max raised mid-run" "run finished before the change"
    else result "pid_max raised mid-run: abort" 2 $R "outside detected range"; fi

    echo $((ORIG + 8000)) >/proc/sys/kernel/pid_max
    MAX=$((ORIG + 7999)); T=$(free_from $((ORIG + 4000))); MAX=$((ORIG - 1))
    "$BIN" -v "$T" >"$OUT" 2>&1 & M=$!
    wait_running; pkill -STOP -x "$NAME"; echo "$ORIG" >/proc/sys/kernel/pid_max; pkill -CONT -x "$NAME"
    wait $M; R=$?
    if [ $R = 0 ]; then skip "pid_max lowered mid-run" "run finished before the change"
    else result "pid_max lowered mid-run: abort" 2 $R "wrapped after pid"; fi
    [ "$(cat /proc/sys/kernel/pid_max)" = "$ORIG" ] || echo "WARNING: pid_max not restored"
    ORIG=""
else
    skip "kernel range change" "Linux + root + --kernel only"
fi

# --- 9. starved CPU still exact ---
if command -v taskset >/dev/null; then
    exact 'ahead 6000' 'taskset -c 0 nice -n 19 "$BIN" -v "$T" >"$OUT" 2>&1'
    result "single core, nice 19" 0 $R "ok: last pid=$T"
else
    skip "single core, nice 19" "taskset not available"
fi

echo "== $PASS passed, $FAIL failed, $SKIP skipped"
[ $FAIL = 0 ]
