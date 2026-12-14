//! The submit path's zones in the profiler (builds that are its client,
//! `larp_tracy::ON`; nothing otherwise): the title's queue calls and
//! present, the frame event wait, the layer's places around a submission
//! ([`enter`]), the stages of a submission one after another inside it
//! ([`submission`], [`to`]), and the waits and host calls inside those
//! ([`within`], [`host`]).
//!
//! A place entered is a zone until its guard goes; a stage is a zone from
//! its [`to`] until the next one or the end of the place it is in. A place
//! entered inside a stage is a zone inside the stage's, its own stages end
//! with it, and the stage goes on after it: zones end in the order they
//! began.
//! A reader of the trace finds the frames by "the title's present".

use std::cell::RefCell;
use larp_tracy::Zone;

/// A place or stage that has a zone.
#[derive(Clone, Copy)]
pub(crate) enum Place {
    // `Host::submit`, stage by stage.
    /// Waiting for the submission lock.
    Lock,
    /// `plan_card_order`.
    Plan,
    /// `late_blocked` and the settle or wait it asks for.
    Blocked,
    /// The sweep, with the settle made for it.
    Sweep,
    /// `make_waiting`, `shadow::preparing`.
    Begin,
    /// The one write-watch asking, its rechecks and the settles they ask for.
    AskOnce,
    /// `run_deferred` of each list (with its planned fills' wait).
    Steps,
    /// `prelude` of each list.
    Preludes,
    /// `Batch::flush`.
    Flush,
    /// `ask_once_end`, `take_snapshots`, the settle for card results.
    Snapshots,
    PiecesSend,
    TextureSend,
    SmallSend,
    CardBefore,
    /// The host's `ExecuteCommandLists` of the lists, its `Signal`, the
    /// card clock's signal.
    Execute,
    /// After the send: the ranges the flight declares, until the return.
    After,
    /// A submission that is waited for: from its execute to the return.
    Sync,
    // Outside `Host::submit`.
    /// The title's `ExecuteCommandLists`, outside what is below.
    Queue,
    /// `execute_late` around its submission: joining the line of flights.
    Join,
    /// `execute_late` after the join: the settle or wait it asks for
    /// (fewer than 256 lists in the air; bottom-of-pipe writes).
    Most,
    /// `land`: landed flights' lists reset and kept.
    Land,
    /// `queue::release_held`, outside the submissions it makes.
    Release,
    /// The title's present, outside the above.
    Present,
    /// The title's queue `Signal`.
    Signal,
    /// The title's queue `Wait`.
    Wait,
    /// The frame event wait (`frame::wait`, sleeping to the tick).
    FrameWait,
}

/// A wait or host call inside a place ([`within`]).
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// Waiting for flights to land, or for the card.
    Landings,
    /// Waiting for the submission lock outside a submission.
    Lock,
    /// A host call of the layer's own: list resets and closes,
    /// `ExecuteCommandLists`, `UpdateTileMappings`, signals.
    Host,
}

thread_local! {
    /// The zone of the stage this thread is in.
    static STAGE: RefCell<Option<Zone>> = const { RefCell::new(None) };
}

fn of(place: Place) -> Zone {
    use larp_tracy::location as at;
    if !larp_tracy::connected() {
        return Zone::off();
    }
    Zone::at(match place {
        Place::Lock => at!("submit: the submission lock"),
        Place::Plan => at!("submit: plan_card_order"),
        Place::Blocked => at!("submit: late_blocked"),
        Place::Sweep => at!("submit: sweep"),
        Place::Begin => at!("submit: make_waiting"),
        Place::AskOnce => at!("submit: the write-watch asking"),
        Place::Steps => at!("submit: steps (copies, refreshes, fills)"),
        Place::Preludes => at!("submit: preludes"),
        Place::Flush => at!("submit: flushes"),
        Place::Snapshots => at!("submit: snapshots"),
        Place::PiecesSend => at!("submit: pieces_send"),
        Place::TextureSend => at!("submit: texture_send"),
        Place::SmallSend => at!("submit: small_send"),
        Place::CardBefore => at!("submit: card_before"),
        Place::Execute => at!("submit: execute and signal"),
        Place::After => at!("submit: after the send"),
        Place::Sync => at!("submit: waited-for submission"),
        Place::Queue => at!("the title's ExecuteCommandLists"),
        Place::Join => at!("execute_late: join the line"),
        Place::Most => at!("execute_late: the wait under 256 lists"),
        Place::Land => at!("land: lists reset"),
        Place::Release => at!("release_held"),
        Place::Present => at!("the title's present"),
        Place::Signal => at!("the title's queue Signal"),
        Place::Wait => at!("the title's queue Wait"),
        Place::FrameWait => at!("frame event wait"),
    })
}

/// A place's zone and the stage it interrupts, until the guard goes.
#[must_use]
pub(crate) struct Opened {
    zone: Option<Zone>,
    outer: Option<Zone>,
    /// Fork: a submission whose stages are timed ([`times`]).
    timed: bool,
}

/// In `place` until the guard goes.
pub(crate) fn enter(place: Place) -> Opened {
    if !larp_tracy::ON {
        return Opened { zone: None, outer: None, timed: false };
    }
    let zone = of(place);
    let outer = STAGE.with(|s| s.take());
    Opened { zone: Some(zone), outer, timed: false }
}

/// `Host::submit` until the guard goes: its first stage is the lock.
pub(crate) fn submission() -> Opened {
    let timed = times::begin();
    if !larp_tracy::ON {
        return Opened { zone: None, outer: None, timed };
    }
    let zone = larp_tracy::zone!("submission");
    let outer = STAGE.with(|s| s.replace(Some(of(Place::Lock))));
    Opened { zone: Some(zone), outer, timed }
}

impl Drop for Opened {
    fn drop(&mut self) {
        if self.timed {
            times::end();
        }
        if !larp_tracy::ON {
            return;
        }
        // Its last stage, then itself, then the stage it interrupted
        // goes on: zones end in the order they began.
        drop(STAGE.with(|s| s.take()));
        drop(self.zone.take());
        let outer = self.outer.take();
        STAGE.with(|s| *s.borrow_mut() = outer);
    }
}

/// The next stage of a submission (or the next part of a place).
pub(crate) fn to(place: Place) {
    times::to(place);
    if !larp_tracy::ON {
        return;
    }
    drop(STAGE.with(|s| s.take()));
    let next = of(place);
    STAGE.with(|s| *s.borrow_mut() = Some(next));
}

/// A wait or host call, a zone until it goes. Fork: with the stages timed
/// ([`times`]) its time is also kept apart from the stage's own work.
pub(crate) fn within(kind: Kind) -> Within {
    use larp_tracy::location as at;
    let timed = times::within_begin(&kind);
    if !larp_tracy::connected() {
        return Within { _zone: Zone::off(), timed };
    }
    let zone = Zone::at(match kind {
        Kind::Landings => at!("wait: landings or the card"),
        Kind::Lock => at!("wait: the submission lock"),
        Kind::Host => at!("host call"),
    });
    Within { _zone: zone, timed }
}

/// The guard of [`within`].
#[must_use]
pub(crate) struct Within {
    _zone: Zone,
    timed: Option<(std::time::Instant, usize)>,
}

impl Drop for Within {
    fn drop(&mut self) {
        if let Some((since, column)) = self.timed.take() {
            times::within_end(since, column);
        }
    }
}

/// `f`, a host call of the layer's own ([`Kind::Host`]).
pub(crate) fn host<R>(f: impl FnOnce() -> R) -> R {
    let _host = within(Kind::Host);
    f()
}

/// Fork: the time of a submission by stage, summed on the submitting thread
/// and said with the frame-rate line (`LARP_SUBMIT_TIMES=1`; off otherwise,
/// at the cost of one load a stage). A place entered inside a stage counts
/// with that stage.
pub(crate) use times::{frame_take, report};

mod times {
    use super::Place;
    use std::cell::Cell;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::Instant;

    const NAMES: [&str; 26] = [
        "lock", "plan", "blocked", "sweep", "begin", "ask_once", "steps", "preludes", "flush", "snapshots",
        "pieces_send", "texture_send", "small_send", "card_before", "execute", "after", "sync", "queue",
        "join", "most", "land", "release", "present", "signal", "wait", "frame_wait",
    ];
    static NS: [AtomicU64; 26] = [const { AtomicU64::new(0) }; 26];
    static SUBMISSIONS: AtomicU64 = AtomicU64::new(0);
    /// Since the last present, by stage: all of its time, the waits inside
    /// it (landings, the card, the lock) and the host calls inside it.
    static FRAME: [[AtomicU64; 3]; 26] = [const { [const { AtomicU64::new(0) }; 3] }; 26];
    /// The same since the last line, for the sums.
    static INSIDE: [[AtomicU64; 2]; 26] = [const { [const { AtomicU64::new(0) }; 2] }; 26];

    thread_local! {
        /// The stage this thread's submission is in, and since when.
        static AT: Cell<Option<(Instant, usize)>> = const { Cell::new(None) };
    }

    fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("LARP_SUBMIT_TIMES").is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0"))
    }

    fn close(now: Instant) {
        if let Some((since, stage)) = AT.get() {
            let ns = (now - since).as_nanos() as u64;
            NS[stage].fetch_add(ns, Relaxed);
            FRAME[stage][0].fetch_add(ns, Relaxed);
        }
    }

    /// A wait or host call begins inside a timed stage: since when, and its
    /// column (1: a wait, 2: a host call).
    pub(super) fn within_begin(kind: &super::Kind) -> Option<(Instant, usize)> {
        if !on() || AT.get().is_none() {
            return None;
        }
        let column = if matches!(kind, super::Kind::Host) { 2 } else { 1 };
        Some((Instant::now(), column))
    }

    pub(super) fn within_end(since: Instant, column: usize) {
        if let Some((_, stage)) = AT.get() {
            let ns = since.elapsed().as_nanos() as u64;
            FRAME[stage][column].fetch_add(ns, Relaxed);
            INSIDE[stage][column - 1].fetch_add(ns, Relaxed);
        }
    }

    /// At a present: the stages of the frame that ends, as text for the
    /// hitch line (the longest first: all, of it waits, of it host calls,
    /// in ms), and the counts begin again. `None` with the timing off.
    pub(crate) fn frame_take(say: bool) -> Option<String> {
        if !on() {
            return None;
        }
        let mut stages: Vec<(f64, f64, f64, &str)> = Vec::new();
        for (cells, name) in FRAME.iter().zip(NAMES) {
            let [all, wait, host] = [0, 1, 2].map(|i| cells[i].swap(0, Relaxed) as f64 / 1e6);
            if say && all >= 0.5 {
                stages.push((all, wait, host, name));
            }
        }
        if !say {
            return None;
        }
        stages.sort_by(|a, b| b.0.total_cmp(&a.0));
        let text: Vec<String> = stages
            .iter()
            .take(8)
            .map(|(all, wait, host, name)| format!("{name} {all:.1} (wait {wait:.1}, host {host:.1})"))
            .collect();
        Some(text.join(", "))
    }

    /// A submission begins (its first stage is the lock); whether it is timed.
    pub(super) fn begin() -> bool {
        if !on() {
            return false;
        }
        AT.set(Some((Instant::now(), Place::Lock as usize)));
        true
    }

    pub(super) fn to(place: Place) {
        if !on() || AT.get().is_none() {
            return;
        }
        let now = Instant::now();
        close(now);
        AT.set(Some((now, (place as usize).min(NAMES.len() - 1))));
    }

    pub(super) fn end() {
        close(Instant::now());
        AT.set(None);
        SUBMISSIONS.fetch_add(1, Relaxed);
    }

    /// The stages' time a frame since the last line, the longest first.
    pub(crate) fn report(frames: f64) {
        if !on() || frames <= 0.0 {
            return;
        }
        let submissions = SUBMISSIONS.swap(0, Relaxed) as f64 / frames;
        let mut stages: Vec<(f64, f64, f64, &str)> = NS
            .iter()
            .zip(INSIDE.iter())
            .zip(NAMES)
            .map(|((ns, inside), name)| {
                let [wait, host] = [0, 1].map(|i| inside[i].swap(0, Relaxed) as f64 / 1e6 / frames);
                (ns.swap(0, Relaxed) as f64 / 1e6 / frames, wait, host, name)
            })
            .filter(|s| s.0 >= 0.05)
            .collect();
        stages.sort_by(|a, b| b.0.total_cmp(&a.0));
        let total: f64 = stages.iter().map(|s| s.0).sum();
        let waits: f64 = stages.iter().map(|s| s.1).sum();
        let text: Vec<String> = stages
            .iter()
            .map(|(ms, wait, host, name)| format!("{name} {ms:.2} (wait {wait:.2}, host {host:.2})"))
            .collect();
        tracing::info!(
            "submission stages (fork), ms a frame: total {total:.2} of it waits {waits:.2}, over {submissions:.1} submissions: {}",
            text.join(", ")
        );
    }
}
