//! Bounded, non-overlapping title-present windows. No clock polls or
//! readbacks with measurement off. Never used for pacing or admission.

use std::sync::{Mutex, OnceLock, atomic::{AtomicU64, Ordering::Relaxed}};
use std::time::{Duration, Instant};

const N: usize = 4096;
static PSO_US: AtomicU64 = AtomicU64::new(0);
static PSO_LONGEST: AtomicU64 = AtomicU64::new(0);
static FREE: AtomicU64 = AtomicU64::new(u64::MAX);

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_SUSTAINED").is_ok_and(|v| v == "1"))
}

pub(crate) fn budget(budget: u64, used: u64) {
    if enabled() && budget != 0 { FREE.fetch_min(budget.saturating_sub(used), Relaxed); }
}

pub(crate) fn pso(d: Duration) {
    if enabled() {
        let us = d.as_micros() as u64;
        PSO_US.fetch_add(us, Relaxed);
        PSO_LONGEST.fetch_max(us, Relaxed);
    }
}

#[derive(Default)]
struct Window {
    last: Option<Instant>,
    us: Vec<u64>,
    total: u64,
    cuts: u64,
}

pub(crate) fn present() {
    if !enabled() { return; }
    static WINDOW: OnceLock<Mutex<Window>> = OnceLock::new();
    let mut w = WINDOW.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let Some(last) = w.last.replace(now) else { return };
    let us = now.duration_since(last).as_micros().max(1) as u64;
    w.us.push(us);
    w.total += 1;
    w.cuts += u64::from(us >= 100_000);
    if w.us.len() < N { return; }
    let (total, cuts) = (w.total, w.cuts);
    let mut samples = std::mem::replace(&mut w.us, Vec::with_capacity(N));
    let free = FREE.swap(u64::MAX, Relaxed);
    let wait = PSO_US.swap(0, Relaxed);
    let longest = PSO_LONGEST.swap(0, Relaxed);
    drop(w);
    samples.sort_unstable();
    let low = |n: usize| 1e6 * n as f64 / samples[N - n..].iter().sum::<u64>() as f64;
    let [held, hits, bytes, repaired] = crate::texevents::versions::counters();
    let (table_hits, table_misses) = crate::resident_words::counters();
    tracing::info!(total, cuts, table_hits, table_misses, window = N, mean_fps = low(N),
        median_fps = 2e6 / (samples[N / 2] + samples[N / 2 - 1]) as f64,
        low1 = low(N.div_ceil(100)), low01 = low(N.div_ceil(1000)),
        p99_us = samples[(99 * N).div_ceil(100) - 1], worst_us = samples[N - 1],
        min_free_mib = ?(free != u64::MAX).then_some(free >> 20),
        pso_thread_us = wait, pso_max_us = longest, held, hits, bytes, repaired,
        "sustained title presents");
}
