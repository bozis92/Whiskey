//! Versions for event textures whose only writer is this drain. A version
//! owns every byte used to produce the resident subresources. The Arc is a
//! generation token, never an address supplied by the guest.

use super::{Arc, AtomicU64, Cut, Late, MIP_HANDLE, OnceLock, Relaxed, Shape};

const LIMIT: u64 = 64 << 20;
static HELD: AtomicU64 = AtomicU64::new(0);
static SAVED: AtomicU64 = AtomicU64::new(0);
static HITS: AtomicU64 = AtomicU64::new(0);
static REPAIRED: AtomicU64 = AtomicU64::new(0);

pub(super) struct Version {
    address: u64,
    shape: Arc<Shape>,
    tiled: Box<[u8]>,
}

impl Drop for Version {
    fn drop(&mut self) {
        HELD.fetch_sub(self.tiled.len() as u64, Relaxed);
    }
}

pub(super) struct Prepared {
    pub(super) cut: Cut,
    version: Option<Arc<Version>>,
    deferred: bool,
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_EXACT_REFILLS").is_ok_and(|v| v == "1"))
}

impl Prepared {
    pub(super) fn new(late: &Late, cut: Cut, tiled: &[u8]) -> Option<Self> {
        let mut next = Self { cut, version: None, deferred: false };
        let len = tiled.len() as u64;
        // Admit repeated placements only. Mip handles can be written by
        // other GPU copies. Never assume holes in the thread scratch are zero.
        if enabled() && late.hosted.kind != MIP_HANDLE && late.hosted.ready()
            && !crate::cardmem::under_pressure() && (4096..=(8 << 20)).contains(&len)
            && late.shape.runs.as_slice() == [(0, len)]
        {
            let previous = late.hosted.version.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(old) = previous
                && old.address == late.address && Arc::ptr_eq(&old.shape, &late.shape)
                && old.tiled.as_ref() == tiled
            {
                next.version = Some(old);
                next.deferred = true;
                return Some(next);
            }
            if HELD.fetch_update(Relaxed, Relaxed, |n| (n + len <= LIMIT).then_some(n + len)).is_ok() {
                next.version = Some(Arc::new(Version {
                    shape: late.shape.clone(), address: late.address, tiled: tiled.into(),
                }));
            }
        }
        let f = late.shape.footprints.get()?.as_ref()?;
        crate::texture::detile_into(&late.shape.layout, tiled, next.cut.2, &f.parts).then_some(next)
    }

    // Called under host submission ordering, never worker completion
    // ordering. A pending A -> B -> A must still restore A. The reserved
    // upload cut remains mapped and exclusively ours until this decision.
    pub(super) fn submit(self, late: &Late) -> Option<(Cut, usize)> {
        if !enabled() { return Some((self.cut, 0)); }
        let mut resident = late.hosted.version.lock().unwrap_or_else(|e| e.into_inner());
        if self.deferred {
            let old = self.version.as_ref().expect("deferred texture version");
            let f = late.shape.footprints.get().and_then(Option::as_ref).expect("prepared footprints");
            if resident.as_ref().is_some_and(|v| Arc::ptr_eq(v, old)) && late.hosted.ready() {
                SAVED.fetch_add(f.total, Relaxed);
                HITS.fetch_add(1, Relaxed);
                return None;
            }
            // This shape and byte sequence already detiled successfully.
            // An intervening event changed the destination, so replay it.
            if !crate::texture::detile_into(&late.shape.layout, &old.tiled, self.cut.2, &f.parts) {
                crate::host::fail(format_args!("failed to restore an earlier placed texture version"));
            }
            REPAIRED.fetch_add(1, Relaxed);
        }
        // A single-slice layout places the coarser mip chain at
        // the beginning. bytes_from includes the entire shared tail tile.
        // For other layouts it returns the whole allocation.
        let mut prefix = 0;
        static DIRTY: OnceLock<bool> = OnceLock::new();
        if *DIRTY.get_or_init(|| crate::optimization("LARP_DIRTY_MIPS"))
            && let (Some(before), Some(after)) = (&*resident, &self.version)
            && before.address == after.address && Arc::ptr_eq(&before.shape, &after.shape)
            && after.shape.levels > 1
        {
            for (a, b) in before.tiled.chunks(4096).zip(after.tiled.chunks(4096)) {
                if a != b { break; }
                prefix += a.len();
            }
        }
        *resident = self.version;
        Some((self.cut, prefix))
    }
}

pub(crate) fn counters() -> [u64; 4] {
    [HELD.load(Relaxed), HITS.load(Relaxed), SAVED.load(Relaxed), REPAIRED.load(Relaxed)]
}
