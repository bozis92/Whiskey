use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{
    AtomicBool,
    Ordering::{Acquire, Release},
};
use std::sync::{Mutex, OnceLock};

use super::Retired;

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| !std::env::var("LARP_SWEEP").is_ok_and(|v| matches!(v.trim(), "0" | "off")))
}

fn lag() -> u64 {
    static LAG: OnceLock<u64> = OnceLock::new();
    *LAG.get_or_init(|| {
        std::env::var("LARP_BURY_LAG")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(64)
    })
}

thread_local! {
    static SWEEP_RETIRED: RefCell<Option<Vec<Retired>>> = const { RefCell::new(None) };
}

struct Deferred {
    /// Wait for this submission, including its copy-back, to finish.
    tag: u64,
    objects: Vec<Retired>,
}
static PENDING: Mutex<VecDeque<Deferred>> = Mutex::new(VecDeque::new());
static HAS_PENDING: AtomicBool = AtomicBool::new(false);

/// Capture retirements from this thread's sweep before the normal
/// retirement path can drop them or hand them to the reaper.
pub(super) fn capture<T: 'static>(object: T) -> Option<T> {
    let mut object = Some(object);
    let _ = SWEEP_RETIRED.try_with(|retired| {
        if let Some(retired) = retired.borrow_mut().as_mut() {
            retired.push(Retired(Box::new(
                object.take().expect("the object being retired"),
            )));
        }
    });
    object
}

/// Runs under the submission lock. The sweep's own idle and reference
/// checks still apply. After unlinking the objects, keep them alive behind
/// the current flights and the extra submission lag.
pub(super) fn sweep() {
    SWEEP_RETIRED.with(|retired| *retired.borrow_mut() = Some(Vec::new()));
    super::sweep();
    let objects =
        SWEEP_RETIRED.with(|retired| retired.borrow_mut().take().expect("the sweep's objects"));
    if objects.is_empty() {
        return;
    }
    let tag = super::started().saturating_add(lag());
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    pending.push_back(Deferred { tag, objects });
    HAS_PENDING.store(true, Release);
}

/// Take fence-complete batches under the lock and release them outside it.
pub(super) fn bury(finished: u64) {
    if !HAS_PENDING.load(Acquire) {
        return;
    }
    let due = {
        let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let count = pending
            .iter()
            .take_while(|batch| batch.tag <= finished)
            .count();
        let due: Vec<_> = pending.drain(..count).collect();
        HAS_PENDING.store(!pending.is_empty(), Release);
        due
    };
    super::drop_retired(due.into_iter().flat_map(|batch| batch.objects));
}
