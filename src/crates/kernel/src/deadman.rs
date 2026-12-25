//! `deadman=N`: a boot on trial. N seconds into the boot the kernel panics --
//! its report saying why -- unless the shell's `deadman off` came first, and
//! with `panic=M` the machine resets M seconds after that. For a server
//! whose only console is its network, booted into nos once to try something
//! (nos-install's one-shot boot, docs/install.md): a nos that never reaches
//! the network, or wedges where no watchdog looks -- its disks gone, its
//! `/etc/rc` stuck -- is back on the server's own system by itself, and what
//! became of it is in netconsole's collector and the disk log. `deadman N`
//! sets the deadline N seconds from now, whether one was set or not;
//! `deadman` says where it stands.
//!
//! The deadline is looked at once a second, in the boot CPU's tick, by a
//! timer started the first time a deadline is set: a boot that never asks
//! for one runs nothing for it.

use alloc::boxed::Box;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};

use kcore::cmd::{Command, Output};
use kcore::klog;
use kcore::once::OnceBox;
use kcore::time::{self, Duration};
use kcore::timer::Timer;

/// How often the deadline is looked at.
const PERIOD: Duration = Duration::from_secs(1);
/// The seconds `deadman N` takes: what kernel/parameters.h's
/// DEADMAN_SECS_MIN and DEADMAN_SECS_MAX hold `deadman=N` to.
const SECS_MIN: u64 = 10;
const SECS_MAX: u64 = 86_400;
const NS_PER_SEC: u64 = 1_000_000_000;

const USAGE: &str = "usage: deadman [off|<secs>]";

/// Once the tick commits to the panic no command can cancel it.
const FIRING: u64 = u64::MAX;

/// Nanoseconds since boot, zero when off, FIRING once the tick wins.
struct Deadman {
    deadline_ns: AtomicU64,
}

impl Deadman {
    fn replace(&self, at: u64) -> Result<u64, &'static str> {
        self.deadline_ns.try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            (old != FIRING).then_some(at.min(FIRING - 1))
        }).map_err(|_| "deadline already expired")
    }

    fn expire(&self, at: u64, now: u64) -> bool {
        /* Cancel and rearm can both run on another CPU between the
         * tick's first look and the clock read. Claim only what we saw. */
        at != 0 && at != FIRING && now >= at &&
            self.deadline_ns.compare_exchange(at, FIRING, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }
}

static DEADMAN: Deadman = Deadman { deadline_ns: AtomicU64::new(0) };

#[cfg(target_arch = "x86_64")]
pub fn trial_armed() -> bool {
    DEADMAN.deadline_ns.load(Ordering::Acquire) == 120 * NS_PER_SEC
}

/// Claim an unexpired trial after verification. Keep the watchdog running
/// during the two selector writes, with a bounded grace period. A concurrent
/// manual change to the deadline always takes precedence.
#[cfg(target_arch = "x86_64")]
pub fn confirm_boot(publish: impl FnOnce() -> Result<(), &'static str>) -> Result<(), &'static str> {
    let timer = &DEADMAN.deadline_ns;
    let old = timer.load(Ordering::Acquire);
    let now = time::boot_time_ns();
    if old == FIRING || old <= now {
        return Err("trial deadline expired or disarmed");
    }
    let held = old.max(now.saturating_add(30 * NS_PER_SEC).min(FIRING - 1));
    timer.compare_exchange(old, held, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| "trial deadline changed")?;
    let result = publish();
    let target = if result.is_ok() { 0 } else { old };
    timer.compare_exchange(held, target, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| "deadline changed during publication, check bootctl status and deadman")?;
    result
}

/// The timer that looks at it, once a deadline was first set: it runs for
/// as long as the kernel does.
static TIMER: OnceBox<Timer> = OnceBox::new();

/// Called from `rust_init`, before anything else there: `deadman=N`'s
/// deadline set, counted from the start of the boot, and the command put
/// in front of whoever runs one.
pub fn init() {
    let registered = match Command::register("deadman", "deadman [off|<secs>] - the boot's deadline: a panic past it", deadman) {
        /* The command is the kernel's own and stays for good. */
        Ok(cmd) => {
            core::mem::forget(cmd);
            true
        }
        Err(_) => false,
    };
    let secs = kcore::system::deadman_secs();
    if secs == 0 {
        if !registered {
            klog!(0, "deadman: cannot register the command");
        }
        return;
    }
    /* Asked for, it is set whether or not it can be called off: a machine
       reset is the side this fails to. */
    if let Err(why) = set(secs.saturating_mul(NS_PER_SEC)) {
        klog!(0, "deadman: {}, deadman={} not set", why, secs);
    } else if registered {
        klog!(0, "deadman: a panic {} s into the boot, unless `deadman off`", secs);
    } else {
        klog!(0, "deadman: a panic {} s into the boot -- the command could not be registered, nothing can call it off",
            secs);
    }
}

/// Set the deadline after securing a timer to check it.
fn set(at_ns: u64) -> Result<(), &'static str> {
    TIMER.get_or_try_init(|| Timer::start_for(PERIOD, &DEADMAN, look).map(Box::new))
        .ok_or("no timer to be had")?;
    DEADMAN.replace(at_ns).map(|_| ())
}

/// The tick's look: past a deadline, the panic.
fn look(deadman: &'static Deadman) {
    let at = deadman.deadline_ns.load(Ordering::Acquire);
    let now = time::boot_time_ns();
    if deadman.expire(at, now) {
        panic!("deadman: {} s into the boot, past its deadline, and nothing called it off", now / NS_PER_SEC);
    }
}

/// Stop or extend the deadline between a tick's two observations.
/// Use a private deadline so a boot on trial keeps its own timer.
pub fn selftest() {
    let d = Deadman { deadline_ns: AtomicU64::new(10) };
    let seen = d.deadline_ns.load(Ordering::Acquire);
    assert_eq!(d.replace(0), Ok(seen));
    assert!(!d.expire(seen, 10));
    assert!(!d.expire(0, 10));
    assert_eq!(d.replace(20), Ok(0));
    let seen = d.deadline_ns.load(Ordering::Acquire);
    assert_eq!(d.replace(30), Ok(seen));
    assert!(!d.expire(seen, 20));
    assert!(!d.expire(30, 29));
    assert!(d.expire(30, 30));
    assert!(d.replace(0).is_err());
    assert!(d.replace(40).is_err());
}

fn deadman(args: &str, out: &mut Output) {
    let mut words = args.split_whitespace();
    match (words.next(), words.next()) {
        (None, _) => {}
        (Some("off"), None) => {
            if matches!(DEADMAN.replace(0), Ok(old) if old != 0) {
                klog!(0, "deadman: called off");
            }
        }
        (Some(word), None) => {
            let Some(secs) = word.parse::<u64>().ok().filter(|s| (SECS_MIN..=SECS_MAX).contains(s)) else {
                out.set_status(2);
                let _ = writeln!(out, "{}: seconds, {} to {}", USAGE, SECS_MIN, SECS_MAX);
                return;
            };
            if let Err(why) = set(time::boot_time_ns().saturating_add(secs * NS_PER_SEC)) {
                out.set_status(1);
                let _ = writeln!(out, "deadman: {}, not set", why);
                return;
            }
            klog!(0, "deadman: a panic in {} s, unless `deadman off`", secs);
        }
        _ => {
            out.set_status(2);
            let _ = writeln!(out, "{}", USAGE);
            return;
        }
    }
    match DEADMAN.deadline_ns.load(Ordering::Acquire) {
        0 => {
            let _ = writeln!(out, "deadman: off");
        }
        FIRING => {
            let _ = writeln!(out, "deadman: deadline already expired");
        }
        at => {
            let left = at.saturating_sub(time::boot_time_ns()).div_ceil(NS_PER_SEC);
            let _ = writeln!(out, "deadman: a panic in {} s, {} s into the boot", left, at / NS_PER_SEC);
        }
    }
}
