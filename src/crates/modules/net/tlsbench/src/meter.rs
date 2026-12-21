//! Attribute a bounded interval to task classes without logging from
//! the network path. The transfer and the observer use separate shells.
use alloc::string::String;
use alloc::vec;
use core::fmt::Write;
use kcore::cmd::Output;
use kcore::system::{tasks, name_of, TASK_IDLE};
use kcore::time::boot_time_ns;
use kcore::{cpu, task};

const LIMIT: usize = 1024;

// Snapshot all tasks, including idle threads. Report only fixed classes
// and per-CPU idle deltas. A short table must never look like idle CPUs.
pub(super) fn run(value: &str, out: &mut Output) -> Result<(), String> {
    let ms = value.parse::<u64>().ok().filter(|n| (100..=30_000).contains(n)).ok_or("meter is 100 to 30000 ms")?;
    let count = cpu::count() as usize;
    let mut idle = vec![u64::MAX; count];
    let a = tasks(LIMIT).ok_or("snapshot failed")?;
    let start = boot_time_ns();
    task::sleep_ms(ms);
    let b = tasks(LIMIT).ok_or("snapshot failed")?;
    let end = boot_time_ns();
    if a.len() >= LIMIT || b.len() >= LIMIT { return Err(String::from("truncated task table")); }
    let mut times = [0u64; 8];
    let mut workers = 0;
    for t in &b {
        let Some(old) = a.iter().find(|f| f.pid == t.pid && f.name == t.name) else { continue };
        let ns = t.runtime_ns.saturating_sub(old.runtime_ns);
        let name = name_of(&t.name);
        if t.flags & TASK_IDLE != 0 {
            let id = name.strip_prefix("idle").and_then(|v| v.parse::<usize>().ok()).ok_or("idle task name")?;
            *idle.get_mut(id).ok_or("idle CPU missing")? = ns;
            continue;
        }
        let key = match name {
            "tlsbench/io" => 0,
            "mlx5/local" => 1,
            "mlx5/poll" => 2,
            "tcp/timer" => 3,
            _ if name.starts_with("mlx5/rss") => 4,
            _ if name.starts_with("softirq/") => 5,
            _ if name.starts_with("sshd") => 6,
            _ => 7,
        };
        times[key] += ns;
        if key == 0 { workers += 1; }
    }
    if idle.contains(&u64::MAX) { return Err(String::from("missing idle tasks")); }
    let _ = writeln!(out, "meter start={} end={} cpus={} tasks={} workers={}", start, end, count, b.len(), workers);
    let _ = writeln!(out, "app={} local={} poll={} timer={} rss={} softirq={} ssh={} other={}",
        times[0], times[1], times[2], times[3], times[4], times[5], times[6], times[7]);
    for chunk in idle.chunks(16) {
        let _ = write!(out, "idle");
        for ns in chunk { let _ = write!(out, " {ns}"); }
        let _ = writeln!(out);
    }
    Ok(())
}
