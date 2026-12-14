// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Kouni

//! pidbump: advance the PID counter until the last allocated PID == TARGET.
//! With a second argument NTH it stops early instead, so that the NTH PID handed out afterwards is TARGET.
//!
//! Parallel bulk phase that burns PIDs blind with failing posix_spawn calls, then a serial phase for
//! the last MARGIN PIDs. Position is only ever read from real forks, so it lands exactly.
//! The PID range is detected per OS and then verified against what the kernel actually hands out;
//! any mismatch aborts instead of guessing.
//!
//! Exit: 0 = landed on target, 1 = refused before starting, 2 = aborted (signal, timeout, fork
//! failure, or kernel PID behaviour did not match the detected range), 3 = overshoot (the counter
//! moved, but another process took the target first).
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)
)]
#![deny(clippy::undocumented_unsafe_blocks)] // every unsafe block must say why it is sound

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("unsupported OS: PID allocation rules are only known for macOS (XNU) and Linux");

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

const MARGIN: i64 = 2000; // bulk phase stops this far before target; must be >> MAX_WORKERS
const RESERVE: i64 = 64; // process slots always left free for the user's other programs
const MAX_WORKERS: i64 = 16;
const PROBE: i64 = 8; // serial forks used to confirm PIDs are handed out sequentially
const PROBE_SPAN: i64 = 512; // more PIDs than this consumed by PROBE forks = not sequential
const TIMEOUT_SECS: u32 = 60; // hard stop for any runaway
const FORK_RETRIES: u32 = 200; // EAGAIN retries, 5 ms apart
const FINE: i64 = 64; // the last PIDs before the target, and before the wrap, are always walked one real fork at a time
const SKIP_MAIN: i64 = 1024; // most PIDs the main process burns blind between two real forks
const CAL: i64 = 32; // blind burns used to confirm that they really consume PIDs
const SLACK: i64 = 16; // allowance for IDs the kernel skips that are not live PIDs (orphaned process groups, sessions)

// Write errors (closed stdout/stderr, broken pipe) are ignored: a message is never worth a crash.
macro_rules! err { ($($a:tt)*) => {{ let _ = writeln!(std::io::stderr(), $($a)*); }} }
macro_rules! out { ($($a:tt)*) => {{ let _ = writeln!(std::io::stdout(), $($a)*); }} }

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst); // lock-free atomic store: async-signal-safe
}

/// PIDs live in [min, max); after a wrap the kernel allocates from `min` again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range {
    min: i64,
    max: i64,
}

#[derive(Debug, PartialEq, Eq)]
enum Abort {
    Signal,
    Fork(i32),
    OutOfRange { pid: i64 },
    WrappedEarly { at: i64 },
    NotSequential { span: i64 },
    Budget,
}

fn describe(e: &Abort, r: Range, t: i64) -> String {
    match e {
        Abort::Signal => "interrupted by signal or timeout".into(),
        Abort::Fork(errno) => format!("fork failed: {}", std::io::Error::from_raw_os_error(*errno)),
        Abort::OutOfRange { pid } => format!(
            "kernel allocated pid {pid}, outside detected range {}..{}: range assumption is wrong",
            r.min,
            r.max - 1
        ),
        Abort::WrappedEarly { at } => {
            format!("kernel wrapped after pid {at}, before reaching {t}: range assumption is wrong")
        }
        Abort::NotSequential { span } => format!(
            "{PROBE} forks consumed {span} PIDs: allocation is randomized or the system is spawning heavily"
        ),
        Abort::Budget => "no progress after a full lap of forks: kernel behaviour unexpected".into(),
    }
}

/// Anything that hands out PIDs one at a time. The real one forks; tests use a simulated kernel.
trait Alloc {
    fn burn(&mut self) -> Result<i64, Abort>;
    /// Burn up to `n` PIDs without learning their values; may burn fewer, or none. Purely a speed-up:
    /// position is only ever taken from `burn`.
    fn skip(&mut self, _n: i64) {}
    /// How many PIDs in `lo+1..=hi` are known to be in use: the kernel jumps over those for free, so a
    /// blind burn there moves the counter further than one.
    fn occupied(&self, _lo: i64, _hi: i64) -> i64 {
        0
    }
}

/// A posix_spawn that fails at exec still allocates (and frees) one PID, at a fraction of the cost of
/// fork: about 4x the throughput on XNU. `calibrate` confirms it on the running kernel before use.
fn burn_blind() {
    const PATH: &[u8] = b"/dev/null/x\0"; // can never exist, so nothing is ever executed
    let argv = [PATH.as_ptr() as *mut libc::c_char, std::ptr::null_mut()];
    let envp = [std::ptr::null_mut::<libc::c_char>()];
    // SAFETY: all pointers are valid NUL-terminated arrays that outlive the call. The result is
    // ignored on purpose: whether a PID was consumed is measured by the next real fork.
    unsafe {
        libc::posix_spawn(std::ptr::null_mut(), PATH.as_ptr().cast(), std::ptr::null(), std::ptr::null(), argv.as_ptr(), envp.as_ptr());
    }
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn reap(pid: libc::pid_t) {
    loop {
        // SAFETY: plain syscall on our own child.
        let r = unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        if r == pid || errno() != libc::EINTR {
            return; // reaped, or not ours to wait for any more
        }
    }
}

struct Fork<'a> {
    stop: &'a AtomicBool,
    /// Workers set this to the main process: if it dies (SIGKILL), stop instead of burning on unsupervised.
    parent: Option<libc::pid_t>,
    /// Most blind burns per `skip`; 0 until `calibrate` has shown they work.
    skip_max: i64,
    /// Sorted live PIDs, taken once at start. PIDs born later sit at the counter, never ahead of it.
    live: &'a [i64],
}

impl Alloc for Fork<'_> {
    fn skip(&mut self, n: i64) {
        for _ in 0..n.min(self.skip_max) {
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            burn_blind();
        }
    }

    fn occupied(&self, lo: i64, hi: i64) -> i64 {
        (self.live.partition_point(|&x| x <= hi) - self.live.partition_point(|&x| x <= lo)) as i64
    }

    /// Allocate exactly one PID and reap it.
    fn burn(&mut self) -> Result<i64, Abort> {
        let mut tries = 0;
        loop {
            // SAFETY: getppid is a trivial getter.
            if self.stop.load(Ordering::SeqCst) || self.parent.is_some_and(|m| unsafe { libc::getppid() } != m) {
                return Err(Abort::Signal);
            }
            // SAFETY: this process never starts threads, and the child only calls _exit,
            // which is async-signal-safe. Not vfork: current XNU has no shared-address-space vfork.
            let p = unsafe { libc::fork() };
            if p == 0 {
                // SAFETY: we are the forked child. _exit ends it at once without running destructors
                // or flushing buffers the parent still owns, and never returns.
                unsafe { libc::_exit(0) }
            }
            if p > 0 {
                reap(p); // always reap: never leave zombies
                return Ok(i64::from(p));
            }
            let e = errno();
            if e != libc::EAGAIN || tries >= FORK_RETRIES {
                return Err(Abort::Fork(e));
            }
            tries += 1;
            // Hit RLIMIT_NPROC / kern.maxproc: back off instead of hammering the proc table.
            // SAFETY: a plain sleep; it takes no pointers and touches no memory.
            unsafe { libc::usleep(5000) };
        }
    }
}

fn remaining(r: Range, p: i64, t: i64, need_wrap: bool) -> i64 {
    if need_wrap {
        (r.max - p) + (t - r.min)
    } else {
        t - p
    }
}

fn check_range(r: Range, n: i64, wrapped: bool) -> Result<(), Abort> {
    if n < 1 || n >= r.max || (wrapped && n < r.min) {
        Err(Abort::OutOfRange { pid: n })
    } else {
        Ok(())
    }
}

/// Burn PIDs until within `stop_at` of target. Returns the last PID allocated.
fn run(a: &mut impl Alloc, r: Range, stop: &AtomicBool, mut p: i64, t: i64, stop_at: i64) -> Result<i64, Abort> {
    let mut need_wrap = p > t;
    let mut wrapped = false;
    // One full lap is the most any run can need; past that something is wrong, whatever the timer says.
    let mut budget = (r.max - r.min) + 2 * MARGIN;
    while remaining(r, p, t, need_wrap) > stop_at {
        if stop.load(Ordering::SeqCst) {
            return Err(Abort::Signal);
        }
        budget -= 1;
        if budget < 0 {
            return Err(Abort::Budget);
        }
        // Go at most half-way blind, then look. The landmarks are the stopping point and, before it,
        // the wrap: both are approached serially, so the wrap is still observed PID by PID.
        let mut gap = remaining(r, p, t, need_wrap) - stop_at;
        if need_wrap {
            gap = gap.min(r.max - 1 - p);
        }
        // Count only the free PIDs in that stretch, and doubly distrust the count: a dense block of
        // daemons (PIDs 100.. after boot) would otherwise carry a blind burst straight past the target.
        let free = gap - 2 * a.occupied(p, p + gap) - SLACK;
        if free > FINE {
            a.skip(free / 2);
        }
        let n = a.burn()?;
        if n < p {
            // One process's own PIDs only ever go down on a wrap.
            if !need_wrap {
                return Err(Abort::WrappedEarly { at: p });
            }
            need_wrap = false;
            wrapped = true;
        }
        check_range(r, n, wrapped)?;
        p = n;
    }
    Ok(p)
}

/// Confirm the kernel hands out PIDs sequentially (not randomized, no fork storm).
fn probe(a: &mut impl Alloc, r: Range, stop: &AtomicBool, mut p: i64) -> Result<i64, Abort> {
    let mut span = 0;
    for _ in 0..PROBE {
        if stop.load(Ordering::SeqCst) {
            return Err(Abort::Signal);
        }
        let n = a.burn()?;
        check_range(r, n, false)?;
        span += if n > p { n - p } else { (r.max - p) + (n - r.min) };
        p = n;
    }
    if span > PROBE_SPAN {
        Err(Abort::NotSequential { span })
    } else {
        Ok(p)
    }
}

/// Do blind burns consume PIDs on this kernel? Costs about CAL PIDs. Returns the new position.
fn calibrate(a: &mut impl Alloc, r: Range, p: i64) -> Result<(i64, bool), Abort> {
    a.skip(CAL);
    let q = a.burn()?;
    check_range(r, q, q < p)?;
    let used = if q > p { q - p } else { (r.max - p) + (q - r.min) };
    Ok((q, used > CAL))
}

/// Worker count that never pushes the process table into the reserve.
/// Peak footprint: main + its child + n workers + n worker children.
fn plan_workers(cores: i64, room: i64) -> Option<i64> {
    let usable = room - RESERVE;
    if usable < 2 {
        return None;
    }
    Some(cores.clamp(0, MAX_WORKERS).min((usable - 2) / 2))
}

// ---------------------------------------------------------------------------------------------
// Platform layer
// ---------------------------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod sys {
    pub use libc::{proc_listpids, sysctlbyname};
}

/// Test doubles with the exact signatures of libc's apple bindings, so the macOS code path
/// type-checks and its buffer handling runs under `cargo test` on Linux.
#[cfg(all(not(target_os = "macos"), pidbump_fake_macos))]
mod sys {
    use libc::{c_char, c_int, c_void, size_t};
    use std::cell::RefCell;

    thread_local! {
        pub static ALL: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };
        pub static RUID: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };
        /// PIDs that appear between the size query and the fetch.
        pub static GROW: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };
        pub static SYSCTL: RefCell<Vec<(&'static str, i32)>> = const { RefCell::new(Vec::new()) };
    }

    /// # Safety
    /// `buf` must be NULL or point to at least `size` writable bytes, as for the real call.
    pub unsafe fn proc_listpids(t: u32, _info: u32, buf: *mut c_void, size: c_int) -> c_int {
        let list = if t == super::plat::PROC_ALL_PIDS { &ALL } else { &RUID };
        if buf.is_null() {
            return list.with(|l| (l.borrow().len() * 4) as c_int);
        }
        GROW.with(|g| list.with(|l| l.borrow_mut().extend(g.borrow_mut().drain(..))));
        list.with(|l| {
            let l = l.borrow();
            let n = l.len().min(size as usize / 4);
            std::ptr::copy_nonoverlapping(l.as_ptr(), buf as *mut i32, n);
            (n * 4) as c_int
        })
    }

    /// # Safety
    /// The pointers must be valid for the sizes given, as for the real call.
    pub unsafe fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut size_t,
        _newp: *mut c_void,
        _newlen: size_t,
    ) -> c_int {
        let name = std::ffi::CStr::from_ptr(name).to_str().unwrap_or("");
        match SYSCTL.with(|s| s.borrow().iter().find(|(k, _)| *k == name).map(|(_, v)| *v)) {
            Some(v) if *oldlenp >= 4 => {
                *(oldp as *mut i32) = v;
                *oldlenp = 4;
                0
            }
            _ => -1,
        }
    }
}

#[cfg(any(target_os = "macos", pidbump_fake_macos))]
mod plat {
    use super::{sys, Range};
    use libc::{c_int, c_void};
    use std::ffi::CStr;
    use std::mem::size_of;

    // bsd/sys/proc_info.h; libc does not export these
    pub const PROC_ALL_PIDS: u32 = 1;
    pub const PROC_RUID_ONLY: u32 = 5;

    pub fn detect_range() -> Result<(Range, &'static str), String> {
        // XNU PID_MAX (99999) is a compile-time constant in bsd/sys/proc_internal.h that no sysctl
        // exposes, and forkproc() wraps with `if (++pid >= PID_MAX) pid = 100`. Assume it, verify at runtime.
        Ok((Range { min: 100, max: 99999 }, "XNU PID_MAX constant, verified at runtime"))
    }

    fn sysctl_int(name: &CStr) -> Option<i64> {
        let mut v: c_int = 0;
        let mut len = size_of::<c_int>();
        // SAFETY: v/len describe a valid c_int buffer; read-only query.
        let rc = unsafe {
            sys::sysctlbyname(name.as_ptr(), &mut v as *mut c_int as *mut c_void, &mut len, std::ptr::null_mut(), 0)
        };
        (rc == 0 && len == size_of::<c_int>()).then_some(i64::from(v))
    }

    pub fn list_pids(kind: u32, info: u32) -> Option<Vec<i32>> {
        // SAFETY: NULL buffer asks only for the byte size.
        let bytes = unsafe { sys::proc_listpids(kind, info, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return None;
        }
        // Slack: the process table can grow between the size query and the fetch.
        let cap = bytes as usize / size_of::<i32>() + 256;
        let mut buf = vec![0i32; cap];
        let size = c_int::try_from(cap * size_of::<i32>()).ok()?;
        // SAFETY: buf holds exactly `size` bytes.
        let got = unsafe { sys::proc_listpids(kind, info, buf.as_mut_ptr() as *mut c_void, size) };
        if got <= 0 {
            return None;
        }
        buf.truncate((got as usize / size_of::<i32>()).min(cap));
        Some(buf)
    }

    /// Every live PID, sorted.
    pub fn live_ids() -> Option<Vec<i64>> {
        let mut v: Vec<i64> = list_pids(PROC_ALL_PIDS, 0)?.into_iter().map(i64::from).collect();
        v.sort_unstable();
        Some(v)
    }

    pub fn live_pids_fit(r: Range) -> Result<(), String> {
        let pids = list_pids(PROC_ALL_PIDS, 0).ok_or("cannot list processes")?;
        match pids.iter().copied().max() {
            Some(mx) if i64::from(mx) >= r.max => Err(format!(
                "live pid {mx} >= assumed PID_MAX {}: this macOS uses a different range, refusing",
                r.max
            )),
            Some(_) => Ok(()),
            None => Err("process list is empty".into()),
        }
    }

    pub fn cores() -> i64 {
        // P-cores only: E-cores fork slower, and every fork serializes on proc_list_lock anyway.
        sysctl_int(c"hw.perflevel0.physicalcpu")
            .filter(|n| *n > 0)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get() as i64))
    }

    /// Free process slots before fork() would start failing for this user.
    pub fn free_slots() -> Option<i64> {
        let maxproc = sysctl_int(c"kern.maxproc")?;
        let all = list_pids(PROC_ALL_PIDS, 0)?.len() as i64;
        // SAFETY: trivial getters.
        let uid = unsafe { libc::getuid() };
        if uid == 0 {
            return Some(maxproc - all);
        }
        let mut room = maxproc - 1 - all; // XNU: non-root may not take the last global slot
        let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: rl is a valid out-pointer.
        if unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut rl) } == 0 && rl.rlim_cur != libc::RLIM_INFINITY {
            let mine = list_pids(PROC_RUID_ONLY, uid)?.len() as i64; // kernel counts per real uid
            room = room.min(i64::try_from(rl.rlim_cur).unwrap_or(i64::MAX) - mine);
        }
        Some(room)
    }
}

#[cfg(all(target_os = "linux", not(pidbump_fake_macos)))]
mod plat {
    use super::Range;

    fn read_i64(path: &str) -> Option<i64> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    pub fn detect_range() -> Result<(Range, &'static str), String> {
        let max = read_i64("/proc/sys/kernel/pid_max").ok_or("cannot read /proc/sys/kernel/pid_max")?;
        // RESERVED_PIDS = 300; the kernel keeps pid_max within 301..=4194304
        if !(301..=4_194_304).contains(&max) {
            return Err(format!("implausible pid_max {max}"));
        }
        Ok((Range { min: 300, max }, "/proc/sys/kernel/pid_max"))
    }

    pub fn live_pids_fit(_: Range) -> Result<(), String> {
        Ok(()) // range is read from the kernel, not assumed
    }

    /// Every live PID and thread ID (threads take PIDs on Linux), sorted.
    pub fn live_ids() -> Option<Vec<i64>> {
        let mut v = Vec::new();
        for e in std::fs::read_dir("/proc").ok()?.flatten() {
            if e.file_name().to_str().is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())) {
                // a process that exits mid-scan just contributes nothing
                for t in std::fs::read_dir(e.path().join("task")).into_iter().flatten().flatten() {
                    v.extend(t.file_name().to_str().and_then(|s| s.parse::<i64>().ok()));
                }
            }
        }
        v.sort_unstable();
        Some(v)
    }

    pub fn cores() -> i64 {
        std::thread::available_parallelism().map_or(1, |n| n.get() as i64)
    }

    /// Free task slots before fork() would start failing (threads count on Linux).
    pub fn free_slots() -> Option<i64> {
        // SAFETY: trivial getter.
        let uid = unsafe { libc::getuid() };
        let (mut total, mut mine) = (0i64, 0i64);
        for e in std::fs::read_dir("/proc").ok()?.flatten() {
            let name = e.file_name();
            if !name.to_str().is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit())) {
                continue;
            }
            let tasks = std::fs::read_dir(e.path().join("task")).map_or(0, |d| d.count() as i64);
            total += tasks;
            let ruid = std::fs::read_to_string(e.path().join("status")).ok().and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("Uid:"))
                    .and_then(|v| v.split_whitespace().next())
                    .and_then(|v| v.parse::<u32>().ok())
            });
            if ruid == Some(uid) {
                mine += tasks;
            }
        }
        let mut room = read_i64("/proc/sys/kernel/threads-max")? - total;
        let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: rl is a valid out-pointer.
        if uid != 0 && unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut rl) } == 0 && rl.rlim_cur != libc::RLIM_INFINITY {
            room = room.min(i64::try_from(rl.rlim_cur).unwrap_or(i64::MAX) - mine);
        }
        Some(room)
    }
}

// ---------------------------------------------------------------------------------------------
// Process plumbing
// ---------------------------------------------------------------------------------------------

fn install_signals() -> Result<(), String> {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGALRM] {
        // SAFETY: zeroed sigaction is a valid starting value; handler only does an atomic store.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0; // no SA_RESTART: a blocked waitpid returns EINTR so the stop flag is seen
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(format!("sigaction({sig}) failed"));
            }
        }
    }
    Ok(())
}

fn in_use(t: i64) -> bool {
    let pid = t as libc::pid_t; // t already validated against the range
    // XNU also skips PIDs still used as a process-group ID, so check both
    [pid, -pid].iter().any(|&x| {
        // SAFETY: signal 0 only checks existence/permission.
        let rc = unsafe { libc::kill(x, 0) };
        rc == 0 || errno() == libc::EPERM
    })
}

/// `in_use`, plus PIDs still in use as a session ID: the kernel skips those too, and `kill` cannot
/// see a session whose leader has exited and whose members all sit in other process groups.
/// The sessions are listed once, when this is called.
fn taken() -> impl Fn(i64) -> bool {
    let sids: Vec<i64> = plat::live_ids()
        .unwrap_or_default()
        .iter()
        // SAFETY: trivial getter; fails with -1 for a process that is already gone.
        .map(|&p| i64::from(unsafe { libc::getsid(p as libc::pid_t) }))
        .collect();
    move |t| in_use(t) || sids.contains(&t)
}

/// The lock on one run per user. Dropping it removes the lock file while the lock is still held.
/// Only the main process may drop it: every forked child leaves through `_exit`, which runs no
/// destructors, so a child can never remove the file its parent is still using.
struct Lock {
    _f: std::fs::File,
    path: std::path::PathBuf,
}

impl Drop for Lock {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        // Only remove the name if it still leads to the file we hold: if something deleted ours
        // mid-run, the name may now belong to another run. (FreeBSD pidfile_remove checks the same.)
        let ours = self._f.metadata().ok().map(|m| (m.dev(), m.ino()));
        let named = std::fs::symlink_metadata(&self.path).ok().map(|m| (m.dev(), m.ino()));
        if ours.is_some() && ours == named {
            // Unlink first, close (and so unlock) after: `_f` is dropped when this returns.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// How often to retry when the previous holder removed the file between our open and our lock.
const LOCK_TRIES: u32 = 8;

/// One run per user at a time: two runs would fight over the same counter.
///
/// The lock is a kernel `flock`, not the file's existence: it dies with its holder, so a file left
/// behind by a killed run is not stale, it is just an unlocked file that the next run reuses. There
/// is nothing to time out and nothing to break. A second run never waits: it is refused at once and
/// told who holds the lock. A running holder gives it up within `TIMEOUT_SECS`; only a suspended one
/// (SIGSTOP) can keep it longer, and the message names the pid to look at.
fn take_lock() -> Result<Lock, String> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // SAFETY: trivial getter.
    let uid = unsafe { libc::getuid() };
    // One fixed place per user. Choosing between directories by environment would let two runs of
    // the same user (say a login shell and a cron job) lock different files and both start.
    let path = std::env::temp_dir().join(format!("pidbump-{uid}.lock"));
    for _ in 0..LOCK_TRIES {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("cannot open lock file {}: {e}", path.display()))?;
        // In a shared directory another user could have planted the file to hold the lock against us.
        let Some(mine) = f.metadata().ok().filter(|m| m.is_file() && m.uid() == uid) else {
            return Err(format!("lock file {} is not a regular file owned by this user, refusing", path.display()));
        };
        // SAFETY: valid fd; released by the kernel on exit or crash.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            // The holder wrote its pid into the file; it is only shown, never acted on.
            let mut who = String::new();
            let _ = (&f).take(16).read_to_string(&mut who);
            let who = who.trim();
            return Err(if !who.is_empty() && who.bytes().all(|b| b.is_ascii_digit()) {
                format!("another pidbump (pid {who}) is already running for this user")
            } else {
                "another pidbump is already running for this user".into()
            });
        }
        // The previous holder removes the file just before it unlocks. If we had it open by then, we
        // now hold a lock on a file that no longer has a name, and a third run could create and lock
        // a new one. So the name must still lead to the file we locked; otherwise start over.
        // (Same check as FreeBSD's flopen(3).)
        let same = std::fs::symlink_metadata(&path).is_ok_and(|m| m.dev() == mine.dev() && m.ino() == mine.ino());
        if !same {
            continue;
        }
        // SAFETY: trivial getter.
        let pid = unsafe { libc::getpid() };
        let _ = f.set_len(0).and_then(|()| f.write_all(pid.to_string().as_bytes()));
        return Ok(Lock { _f: f, path });
    }
    Err(format!("lock file {} keeps changing, refusing", path.display()))
}

/// Owns the bulk-phase workers. Dropping it always stops and reaps every one of them.
struct Workers {
    pids: Vec<libc::pid_t>, // only workers not yet reaped: an unreaped child still owns its PID, so kill() is safe
}

impl Workers {
    /// Reap all workers; on stop, SIGTERM the rest. Returns true if every worker exited 0.
    fn wait_all(&mut self) -> bool {
        let mut ok = true;
        while let Some(&w) = self.pids.first() {
            if STOP.load(Ordering::SeqCst) {
                for &x in &self.pids {
                    // SAFETY: x is our unreaped child.
                    unsafe { libc::kill(x, libc::SIGTERM) };
                }
            }
            let mut st: libc::c_int = 0;
            // SAFETY: plain syscall on our own child.
            let r = unsafe { libc::waitpid(w, &mut st, 0) };
            if r < 0 && errno() == libc::EINTR {
                continue;
            }
            self.pids.remove(0);
            if r != w || !libc::WIFEXITED(st) || libc::WEXITSTATUS(st) != 0 {
                ok = false;
                STOP.store(true, Ordering::SeqCst); // one worker hit a problem: stop the rest too
            }
        }
        ok
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        if !self.pids.is_empty() {
            STOP.store(true, Ordering::SeqCst);
            self.wait_all();
        }
    }
}

fn worker(r: Range, t: i64, main: libc::pid_t, skip_max: i64, live: &[i64]) -> i32 {
    let mut a = Fork { stop: &STOP, parent: Some(main), skip_max, live };
    let res = a.burn().and_then(|q| {
        check_range(r, q, false)?;
        run(&mut a, r, &STOP, q, t, MARGIN)
    });
    match res {
        Ok(_) => 0,
        Err(Abort::Signal) => 2,
        Err(e) => {
            err!("worker: {}", describe(&e, r, t));
            2
        }
    }
}

/// `TARGET_PID [NTH]`: digits only, at most two arguments. NTH must be at least 1.
fn parse_args() -> Option<(bool, i64, Option<i64>)> {
    let num = |a: std::ffi::OsString| -> Option<i64> {
        let s = a.to_str()?;
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    };
    let mut args = std::env::args_os().skip(1).peekable(); // args_os: non-UTF-8 input must not panic
    let v = args.next_if(|a| a == "-v").is_some();
    let t = num(args.next()?)?;
    let nth = match args.next() {
        Some(a) => Some(num(a).filter(|&k| k >= 1)?),
        None => None,
    };
    if args.next().is_some() {
        return None;
    }
    Some((v, t, nth))
}

/// Where the counter must stop so that the `k`-th PID handed out afterwards is `d`.
///
/// The kernel hands out free PIDs in order and jumps over busy ones, so exactly `k - 1` free PIDs
/// must lie between the stop and `d`. Walks back from `d`, wrapping like the kernel. `me` is busy
/// now but free once this process has exited, so it counts as free in between; it can never be the
/// stop itself. Returns the stop and how many busy PIDs lie in between, or None if there is no
/// such stop.
fn stop_for(r: Range, d: i64, k: i64, me: i64, busy: impl Fn(i64) -> bool) -> Option<(i64, i64)> {
    let (mut p, mut left, mut skipped) = (d, k - 1, 0);
    for _ in r.min..r.max {
        p = if p <= r.min { r.max - 1 } else { p - 1 };
        if p == d {
            return None; // went all the way round
        }
        let b = busy(p);
        if left == 0 {
            if !b {
                return Some((p, skipped));
            }
            if p == me {
                return None; // stopping below it would put one free PID too many in between
            }
            skipped += 1;
        } else if !b || p == me {
            left -= 1;
        } else {
            skipped += 1;
        }
    }
    None
}

fn real_main() -> i32 {
    let mut args = std::env::args_os().skip(1);
    if let (Some(a), None) = (args.next(), args.next()) {
        if a == "--version" || a == "-V" {
            out!("pidbump {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
    }
    let Some((v, mut t, nth_arg)) = parse_args() else {
        err!("usage: pidbump [-v] TARGET_PID [NTH]");
        err!("  TARGET_PID      stop when the last PID handed out is TARGET_PID");
        err!("  TARGET_PID NTH  stop early, so that the NTH process started afterwards gets TARGET_PID");
        err!("  -v              say what it does; without it a run that lands prints nothing");
        err!("  -V, --version   print the version");
        return 1;
    };
    let (r, src) = match plat::detect_range() {
        Ok(v) => v,
        Err(e) => {
            err!("cannot detect pid range: {e}");
            return 1;
        }
    };
    // Quiet unless asked: a line on the terminal can itself make something start a process (a status
    // bar that runs a script on every redraw), and that process takes the PID we just aimed at.
    if v {
        err!("pid range {}..{} ({src})", r.min, r.max - 1);
    }
    if let Err(e) = plat::live_pids_fit(r) {
        err!("{e}");
        return 1;
    }
    if t < r.min || t >= r.max {
        err!("target must be {}..{}", r.min, r.max - 1);
        return 1;
    }
    let busy = taken();
    if busy(t) {
        err!("pid {t} is in use (as a process, group or session ID), kernel will skip it");
        return 1;
    }
    let mut nth = None;
    if let Some(k) = nth_arg {
        // SAFETY: trivial getter.
        let me = i64::from(unsafe { libc::getpid() });
        let Some((stop, skipped)) = stop_for(r, t, k, me, busy) else {
            err!("cannot find a stop that makes process number {k} get pid {t}; try again or pick another pid");
            return 1;
        };
        if v {
            err!("stopping at {stop}: process number {k} started after that gets pid {t} ({skipped} in between are in use)");
        }
        nth = Some((t, k, me));
        t = stop;
    }
    let _lock = match take_lock() {
        Ok(f) => f,
        Err(e) => {
            err!("{e}");
            return 1;
        }
    };
    if let Err(e) = install_signals() {
        err!("{e}");
        return 1;
    }
    // SAFETY: plain syscall; SIGALRM handler is installed above.
    unsafe { libc::alarm(TIMEOUT_SECS) };

    let Some(room) = plat::free_slots() else {
        err!("cannot read process limits");
        return 1;
    };
    let Some(n) = plan_workers(plat::cores(), room) else {
        err!("process table nearly full ({room} free), refusing");
        return 1;
    };

    // Short-lived processes that sit between the stop and the target while we do the sum are counted
    // as taken, then exit and leave holes: the count comes out too low by that many. They cluster
    // right at the counter, so this bites exactly when the counter starts out near the target. After
    // the lap they are gone, so count again then.
    let again = |(d, k, me): (i64, i64, i64)| stop_for(r, d, k, me, taken()).map(|(s, _)| s);
    let recount = nth.map(|a| move || again(a));
    let first = t;
    let done = drive(r, t, n, recount.as_ref().map(|f| f as &dyn Fn() -> Option<i64>));
    if let Ok((_, t2)) = done {
        if v && t2 != first {
            err!("counted again after the lap: stopping at {t2} instead of {first}");
        }
        t = t2;
    }
    match done.map(|(p, _)| p) {
        Ok(p) if p == t => {
            if v {
                out!("ok: last pid={p}");
            }
            0
        }
        Ok(p) => {
            out!("overshoot: last pid={p}");
            3
        }
        Err(e) => {
            err!("aborted: {}; all children reaped", describe(&e, r, t));
            2
        }
    }
}

/// Probe, bulk phase with `n` workers, serial phase. Returns the last PID allocated.
/// `recount`, if given, is asked once for a fresh target after the bulk phase (see `real_main`).
/// Returns the last PID allocated and the target that was finally aimed at.
fn drive(r: Range, mut t: i64, n: i64, recount: Option<&dyn Fn() -> Option<i64>>) -> Result<(i64, i64), Abort> {
    // Without the list of live PIDs there is no safe blind burning: stay on forks.
    let live = plat::live_ids();
    let mut a = Fork { stop: &STOP, parent: None, skip_max: 0, live: live.as_deref().unwrap_or(&[]) };
    // SAFETY: trivial getter. Taken before forking so a worker can't miss an early death.
    let me = unsafe { libc::getpid() };
    let mut p = a.burn()?;
    check_range(r, p, false)?;
    // Probe only with room to spare: a passing probe advances at most PROBE_SPAN, so it can't pass t.
    if remaining(r, p, t, p > t) > PROBE_SPAN {
        p = probe(&mut a, r, &STOP, p)?;
    }
    // Same rule for calibration, which costs about CAL PIDs. Short jumps don't need the speed.
    let mut fast = false;
    if live.is_some() && remaining(r, p, t, p > t) > 4 * CAL {
        a.skip_max = CAL;
        (p, fast) = calibrate(&mut a, r, p)?;
    }
    a.skip_max = if fast { SKIP_MAIN } else { 0 };

    if n > 0 && remaining(r, p, t, p > t) > MARGIN {
        let mut workers = Workers { pids: Vec::with_capacity(n as usize) };
        for _ in 0..n {
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            // SAFETY: single-threaded process; the child never returns into this frame (it _exits),
            // so the parent's Workers guard is never dropped in the child.
            let c = unsafe { libc::fork() };
            if c == 0 {
                // All workers' blind batches together stay inside half of MARGIN, so the bulk phase
                // cannot run past the target even if every worker is mid-batch at the stopping point.
                let code = worker(r, t, me, if fast { MARGIN / (2 * n) } else { 0 }, a.live);
                // SAFETY: we are the forked worker. _exit ends it without unwinding into the parent's
                // frames or running its destructors (which would reap the parent's children), and never returns.
                unsafe { libc::_exit(code) }
            }
            if c < 0 {
                break; // fewer workers is fine
            }
            workers.pids.push(c);
        }
        if !workers.wait_all() || STOP.load(Ordering::SeqCst) {
            return Err(Abort::Signal);
        }
        drop(workers);
        p = a.burn()?;
        check_range(r, p, false)?;
        if remaining(r, p, t, p > t) > MARGIN {
            return Ok((p, t)); // something else ate MARGIN PIDs during the bulk phase: report overshoot
        }
        // The workers are reaped and the lap is nearly done: whatever was only passing through the
        // target area when we started has had time to leave. Take the new stop only if it is still
        // ahead of us and inside the serial phase's reach.
        if let Some(t2) = recount.and_then(|f| f()) {
            if remaining(r, p, t2, p > t2) <= MARGIN {
                t = t2;
            }
        }
    }
    run(&mut a, r, &STOP, p, t, 0).map(|p| (p, t))
}

fn main() {
    std::process::exit(real_main());
}

// ---------------------------------------------------------------------------------------------
// Tests: simulated kernel
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const XNU: Range = Range { min: 100, max: 99999 };
    const LINUX: Range = Range { min: 300, max: 32768 };

    /// Sequential PID allocator with wrap and skip-in-use, like XNU forkproc() / Linux idr_alloc_cyclic.
    struct Sim {
        k: Range, // the kernel's real range (may differ from the assumed one)
        last: i64,
        used: HashSet<i64>,
        burns: u64,
        skipped: i64,
        blind_works: bool, // false: a kernel where the blind burn consumes no PID
        fail_at: Option<u64>,
        change_max_at: Option<(u64, i64)>,
        random: Option<u64>, // LCG state: randomized allocation
        steal_every: Option<(u64, i64)>, // every k burns another process takes j PIDs
        stuck: bool,     // broken kernel: same PID forever
    }

    impl Sim {
        fn new(k: Range, last: i64) -> Self {
            Sim { k, last, used: HashSet::new(), burns: 0, skipped: 0, blind_works: true, fail_at: None, change_max_at: None, random: None, steal_every: None, stuck: false }
        }
        fn step(&mut self) -> i64 {
            for _ in 0..=(self.k.max - self.k.min) {
                let mut c = self.last + 1;
                if c >= self.k.max {
                    c = self.k.min;
                }
                self.last = c;
                if !self.used.contains(&c) {
                    return c;
                }
            }
            panic!("sim: pid space exhausted");
        }
    }

    impl Alloc for Sim {
        fn skip(&mut self, n: i64) {
            if self.blind_works && !self.stuck && self.random.is_none() {
                for _ in 0..n {
                    self.step();
                }
                self.skipped += n;
            }
        }

        fn occupied(&self, lo: i64, hi: i64) -> i64 {
            self.used.iter().filter(|&&x| x > lo && x <= hi).count() as i64
        }

        fn burn(&mut self) -> Result<i64, Abort> {
            self.burns += 1;
            assert!(self.burns < 10_000_000, "sim: runaway loop");
            if self.fail_at == Some(self.burns) {
                return Err(Abort::Fork(libc::EAGAIN));
            }
            if let Some((at, m)) = self.change_max_at {
                if self.burns == at {
                    self.k.max = m;
                }
            }
            if self.stuck {
                return Ok(self.last);
            }
            if let Some(s) = self.random.as_mut() {
                *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                self.last = self.k.min + ((*s >> 33) as i64 % (self.k.max - self.k.min));
                return Ok(self.last);
            }
            if let Some((every, j)) = self.steal_every {
                if self.burns % every == 0 {
                    for _ in 0..j {
                        self.step();
                    }
                }
            }
            Ok(self.step())
        }
    }

    fn go(sim: &mut Sim, assumed: Range, t: i64) -> Result<i64, Abort> {
        let stop = AtomicBool::new(false);
        let p = sim.burn()?;
        check_range(assumed, p, false)?;
        let mut p = if remaining(assumed, p, t, p > t) > PROBE_SPAN { probe(sim, assumed, &stop, p)? } else { p };
        if remaining(assumed, p, t, p > t) > 4 * CAL {
            let fast;
            (p, fast) = calibrate(sim, assumed, p)?;
            sim.blind_works &= fast;
        }
        run(sim, assumed, &stop, p, t, 0)
    }

    #[test]
    fn forward_lands_exactly() {
        assert_eq!(go(&mut Sim::new(XNU, 3987), XNU, 98500), Ok(98500));
    }

    #[test]
    fn wrap_lands_exactly_on_first_pid_after_wrap() {
        // the user's case: at 39999, target 100 = first PID XNU hands out after wrapping
        let mut s = Sim::new(XNU, 39999);
        assert_eq!(go(&mut s, XNU, 100), Ok(100));
        assert!(s.burns as i64 <= 99999 - 39999 + 1);
    }

    #[test]
    fn wrap_skips_occupied_low_pids() {
        let mut s = Sim::new(XNU, 50000);
        s.used.extend(100..400); // launchd daemons at boot
        assert_eq!(go(&mut s, XNU, 400), Ok(400));
    }

    #[test]
    fn target_taken_mid_run_is_an_overshoot_not_another_lap() {
        // The in-use precheck runs once at start. If another process takes the target afterwards,
        // the kernel skips it: we must stop on the very next pid and report it, not lap again.
        let mut s = Sim::new(XNU, 4000);
        s.used.insert(5000);
        assert_eq!(go(&mut s, XNU, 5000), Ok(5001));
        assert!(s.burns < 1100, "burns {}", s.burns);

        // same right after the wrap, where the target is the first pid of the range
        let mut s = Sim::new(XNU, 99_000);
        s.used.insert(100);
        assert_eq!(go(&mut s, XNU, 100), Ok(101));
        assert!(s.burns < 1100, "burns {}", s.burns);
    }

    #[test]
    fn dense_block_before_target_is_not_jumped() {
        // Seen on macOS runners: daemons hold almost every PID from 100 up, the target is the first
        // free one. A blind burst sized by PID distance alone lands far beyond it.
        let mut s = Sim::new(XNU, 60_000);
        s.used.extend((100..166).filter(|p| p % 20 != 1)); // 101, 121, 141, 161 are free
        assert_eq!(go(&mut s, XNU, 166), Ok(166));
        // and in the middle of the range, approached without a wrap
        let mut s = Sim::new(XNU, 20_000);
        s.used.extend(30_000..31_000);
        assert_eq!(go(&mut s, XNU, 31_000), Ok(31_000));
    }

    #[test]
    fn blind_burns_that_consume_nothing_fall_back_to_forks() {
        let mut s = Sim::new(XNU, 1000);
        s.blind_works = false;
        assert_eq!(go(&mut s, XNU, 9000), Ok(9000));
        assert_eq!(s.skipped, 0);
        assert!(s.burns >= 8000);
    }

    #[test]
    fn target_equal_to_next_pid() {
        // last=499, first burn gives 500 == target: no lap
        assert_eq!(go(&mut Sim::new(LINUX, 499), LINUX, 500), Ok(500));
    }

    #[test]
    fn target_just_behind_current_needs_full_lap() {
        let mut s = Sim::new(LINUX, 1000);
        assert_eq!(go(&mut s, LINUX, 1000), Ok(1000));
        assert!(s.burns as i64 + s.skipped > LINUX.max - LINUX.min - 1000);
        assert!(s.burns < 2000, "blind burns should do most of the lap, forks {}", s.burns);
    }

    #[test]
    fn kernel_max_larger_than_assumed_aborts() {
        let mut s = Sim::new(Range { min: 100, max: 120_000 }, 90_000);
        assert!(matches!(go(&mut s, XNU, 500), Err(Abort::OutOfRange { pid: 99999 })));
    }

    #[test]
    fn kernel_max_smaller_than_assumed_aborts() {
        let mut s = Sim::new(Range { min: 100, max: 50_000 }, 40_000);
        assert!(matches!(go(&mut s, XNU, 60_000), Err(Abort::WrappedEarly { .. })));
        s = Sim::new(Range { min: 100, max: 50_000 }, 40_000);
        s.blind_works = false; // fork-only fallback still pinpoints the wrap
        assert_eq!(go(&mut s, XNU, 60_000), Err(Abort::WrappedEarly { at: 49_999 }));
    }

    #[test]
    fn kernel_wrap_floor_below_assumed_aborts() {
        let mut s = Sim::new(Range { min: 50, max: 99999 }, 99_000);
        assert_eq!(go(&mut s, XNU, 500), Err(Abort::OutOfRange { pid: 50 }));
    }

    #[test]
    fn range_change_mid_run_aborts() {
        let mut s = Sim::new(LINUX, 20_000);
        s.change_max_at = Some((12, 40_000)); // early: blind burns make a lap only a few dozen forks long
        assert!(matches!(go(&mut s, LINUX, 500), Err(Abort::OutOfRange { pid: 32768 })));
        let mut s = Sim::new(Range { min: 300, max: 40_000 }, 1000);
        s.change_max_at = Some((12, 33_000));
        assert!(matches!(go(&mut s, Range { min: 300, max: 40_000 }, 36_000), Err(Abort::WrappedEarly { .. })));
    }

    #[test]
    fn randomized_allocation_is_refused() {
        let mut s = Sim::new(XNU, 5000);
        s.random = Some(42);
        assert!(matches!(go(&mut s, XNU, 90_000), Err(Abort::NotSequential { .. }) | Err(Abort::WrappedEarly { .. })));
    }

    #[test]
    fn fork_failure_propagates() {
        let mut s = Sim::new(XNU, 1000);
        s.fail_at = Some(50);
        assert_eq!(go(&mut s, XNU, 90_000), Err(Abort::Fork(libc::EAGAIN)));
    }

    #[test]
    fn stuck_kernel_hits_budget_not_infinite_loop() {
        let mut s = Sim::new(LINUX, 1000);
        s.stuck = true;
        let stop = AtomicBool::new(false);
        assert_eq!(run(&mut s, LINUX, &stop, 1000, 5000, 0), Err(Abort::Budget));
    }

    #[test]
    fn stop_flag_aborts_immediately() {
        let mut s = Sim::new(XNU, 1000);
        let stop = AtomicBool::new(true);
        assert_eq!(run(&mut s, XNU, &stop, 1000, 90_000, 0), Err(Abort::Signal));
        assert_eq!(probe(&mut s, XNU, &stop, 1000), Err(Abort::Signal));
        assert_eq!(s.burns, 0);
    }

    #[test]
    fn heavy_interference_reports_overshoot_not_error() {
        let mut s = Sim::new(LINUX, 1000);
        s.steal_every = Some((1, 3)); // other processes take 3 PIDs per fork of ours
        let stop = AtomicBool::new(false);
        let p = run(&mut s, LINUX, &stop, 1000, 5000, 0).unwrap();
        assert!((5000..5004).contains(&p));
    }

    #[test]
    fn bulk_margin_then_serial_lands() {
        // bulk stops within MARGIN, serial finishes: same as the real two-phase flow
        let stop = AtomicBool::new(false);
        let mut s = Sim::new(XNU, 39_999);
        let p = run(&mut s, XNU, &stop, 39_999, 100, MARGIN).unwrap();
        assert!(remaining(XNU, p, 100, p > 100) <= MARGIN);
        assert_eq!(run(&mut s, XNU, &stop, p, 100, 0), Ok(100));
    }

    #[test]
    fn remaining_math() {
        assert_eq!(remaining(XNU, 39_999, 100, true), 99_999 - 39_999); // target 100 == pid_min: no extra after the wrap
        assert_eq!(remaining(XNU, 100, 500, false), 400);
        assert_eq!(remaining(LINUX, 32_767, 300, true), 1);
    }

    #[test]
    fn check_range_rules() {
        assert!(check_range(XNU, 99_998, false).is_ok());
        assert!(check_range(XNU, 99_999, false).is_err());
        assert!(check_range(XNU, 50, false).is_ok()); // early boot, before any wrap
        assert!(check_range(XNU, 50, true).is_err());
        assert!(check_range(XNU, 0, false).is_err());
        assert!(check_range(XNU, -1, false).is_err());
    }

    #[test]
    fn plan_workers_never_crowds_the_table() {
        assert_eq!(plan_workers(8, 10_000), Some(8));
        assert_eq!(plan_workers(64, 10_000), Some(MAX_WORKERS));
        assert_eq!(plan_workers(8, RESERVE + 8), Some(3));
        assert_eq!(plan_workers(8, RESERVE + 2), Some(0)); // serial only
        assert_eq!(plan_workers(8, RESERVE + 1), None);
        assert_eq!(plan_workers(8, -5), None);
        assert_eq!(plan_workers(0, 10_000), Some(0));
        for room in -10..200 {
            if let Some(n) = plan_workers(12, room) {
                assert!(2 * n + 2 <= room - RESERVE, "room {room} n {n}");
            }
        }
    }

    /// Randomized sweep on a small range: every free target is reached exactly, nothing loops,
    /// nothing leaves the range. Deterministic LCG, no extra crates.
    #[test]
    fn property_sweep() {
        let r = Range { min: 100, max: 1100 };
        let mut seed: u64 = 7;
        let mut next = |m: i64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as i64 % m
        };
        for _ in 0..5000 {
            let mut s = Sim::new(r, r.min + next(r.max - r.min));
            for _ in 0..next(80) {
                s.used.insert(r.min + next(r.max - r.min));
            }
            let mut t = r.min + next(r.max - r.min);
            while s.used.contains(&t) {
                t = r.min + next(r.max - r.min);
            }
            let res = go(&mut s, r, t);
            assert_eq!(res, Ok(t), "start {} target {t}", s.last);
            assert!(s.burns as i64 <= (r.max - r.min) + PROBE + 2);
        }
    }

    // --- macOS platform code, run against libc-signature test doubles ---
    #[cfg(pidbump_fake_macos)]
    mod fake_macos {
        use super::super::{plat, sys};

        fn set(all: &[i32], ruid: &[i32], sysctl: &[(&'static str, i32)]) {
            sys::ALL.with(|v| *v.borrow_mut() = all.to_vec());
            sys::RUID.with(|v| *v.borrow_mut() = ruid.to_vec());
            sys::SYSCTL.with(|v| *v.borrow_mut() = sysctl.to_vec());
        }

        #[test]
        fn live_scan_accepts_normal_and_rejects_pid_above_assumed_max() {
            let (r, _) = plat::detect_range().unwrap();
            set(&[0, 1, 345, 99_998], &[], &[]);
            assert!(plat::live_pids_fit(r).is_ok());
            set(&[0, 1, 345, 120_000], &[], &[]);
            assert!(plat::live_pids_fit(r).is_err());
            set(&[], &[], &[]);
            assert!(plat::live_pids_fit(r).is_err());
        }

        #[test]
        fn list_pids_survives_table_growth_between_calls() {
            set(&[1, 2, 3], &[], &[]);
            sys::GROW.with(|g| *g.borrow_mut() = (1000..1300).collect());
            let l = plat::list_pids(plat::PROC_ALL_PIDS, 0).unwrap();
            assert_eq!(l.len(), 3 + 256); // capped at buffer capacity, never overflows
        }

        #[test]
        fn cores_prefers_p_cores_and_falls_back() {
            set(&[1], &[], &[("hw.perflevel0.physicalcpu", 10)]);
            assert_eq!(plat::cores(), 10);
            set(&[1], &[], &[]);
            assert!(plat::cores() >= 1);
            set(&[1], &[], &[("hw.perflevel0.physicalcpu", 0)]);
            assert!(plat::cores() >= 1);
        }

        #[test]
        fn free_slots_uses_maxproc_and_live_count() {
            set(&(1..=500).collect::<Vec<_>>(), &(1..=100).collect::<Vec<_>>(), &[("kern.maxproc", 4000)]);
            let room = plat::free_slots().unwrap();
            // root: maxproc - all; non-root: also bounded by RLIMIT_NPROC - own processes
            assert!(room <= 4000 - 500);
            set(&[1], &[], &[]);
            assert_eq!(plat::free_slots(), None); // kern.maxproc unreadable: refuse rather than guess
        }
    }
    const R: Range = Range { min: 100, max: 99999 };

    #[test]
    fn nth_with_nothing_in_the_way_is_plain_subtraction() {
        assert_eq!(stop_for(R, 200, 61, 5000, |_| false), Some((139, 0)));
        assert_eq!(stop_for(R, 200, 1, 5000, |_| false), Some((199, 0)));
    }

    #[test]
    fn nth_stops_earlier_by_one_for_every_busy_pid_in_between() {
        let busy = |p| [150, 151, 180].contains(&p);
        assert_eq!(stop_for(R, 200, 61, 5000, busy), Some((136, 3)));
    }

    #[test]
    fn nth_never_stops_on_a_busy_pid() {
        // 139 would be the stop, but it is taken: the kernel cannot land there
        let busy = |p| p == 139 || p == 138;
        assert_eq!(stop_for(R, 200, 61, 5000, busy), Some((137, 2)));
    }

    #[test]
    fn nth_counts_our_own_pid_as_free_because_we_will_be_gone() {
        assert_eq!(stop_for(R, 200, 61, 170, |p| p == 170), Some((139, 0)));
        // but we cannot stop on ourselves, and stopping lower would be one off
        assert_eq!(stop_for(R, 200, 61, 139, |p| p == 139), None);
    }

    #[test]
    fn nth_wraps_backwards_like_the_kernel_wraps_forwards() {
        assert_eq!(stop_for(R, 103, 5, 5000, |_| false), Some((99997, 0)));
        assert_eq!(stop_for(R, 100, 1, 5000, |_| false), Some((99998, 0)));
    }

    #[test]
    fn nth_wrap_skips_busy_pids_on_both_sides_of_the_wrap() {
        // target 101 on macOS: 100 is taken (low pids usually are), and so is the very top
        let busy = |p| p == 100 || p == 99998;
        assert_eq!(stop_for(R, 101, 61, 5000, busy), Some((99937, 2)));
    }

    #[test]
    fn nth_larger_than_the_range_has_no_answer() {
        assert_eq!(stop_for(R, 200, 200_000, 5000, |_| false), None);
        assert_eq!(stop_for(R, 200, 61, 5000, |p| p != 200), None);
    }

}
