//! Exact memoization of the final immutable table payload, after all
//! descriptor staging, ownership and visibility work. The only cached
//! result is the sequence of bytes, never any promise about the resources
//! named by those bytes. The registry is for the process's single Host.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, atomic::{AtomicU64, Ordering::Relaxed}};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

pub(crate) const SIZE: u64 = 4 << 20;
static PAGE: Mutex<Option<Page>> = Mutex::new(None);
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

struct Page {
    resource: ID3D12Resource,
    mapped: usize,
    end: usize,
    offsets: HashMap<Box<[u32]>, usize>,
}

pub(crate) fn counters() -> (u64, u64) {
    (HITS.load(Relaxed), MISSES.load(Relaxed))
}

pub(crate) fn intern(words: &[u32]) -> Option<(ID3D12Resource, u64)> {
    static ON: OnceLock<bool> = OnceLock::new();
    if !(8..=1024).contains(&words.len())
        || !*ON.get_or_init(|| std::env::var("LARP_RESIDENT_TABLES").is_ok_and(|v| v == "1"))
    {
        return None;
    }
    // Miss rather than block another recording thread. Release the page
    // on pressure. Command lists independently hold its COM object.
    let mut page = PAGE.try_lock().ok()?;
    if crate::cardmem::low_reserve() || crate::cardmem::under_pressure() {
        let old = page.take();
        drop(page);
        drop(old);
        return None;
    }
    if page.is_none() {
        drop(page);
        let device = crate::host::host()?;
        let (resource, mapped) = device.card_mapped_buffer(crate::hostmem::Pool::Bind, SIZE)?;
        page = PAGE.try_lock().ok()?;
        if page.is_none() {
            *page = Some(Page { resource, mapped: mapped as usize, end: 0, offsets: HashMap::new() });
        }
    }
    let page = page.as_mut()?;
    if let Some(&at) = page.offsets.get(words) {
        HITS.fetch_add(1, Relaxed);
        return Some((page.resource.clone(), at as u64));
    }
    MISSES.fetch_add(1, Relaxed);
    let at = page.end;
    let next = at + std::mem::size_of_val(words).next_multiple_of(16);
    if next > SIZE as usize || page.offsets.len() >= 16384 { return None; }
    // SAFETY: exclusive append to a fresh, 16-byte aligned interval in
    // this mapped GPU-upload resource. Never read back from its WC map.
    unsafe {
        std::ptr::copy_nonoverlapping(words.as_ptr(), (page.mapped + at) as *mut u32, words.len());
    }
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    page.end = next;
    page.offsets.insert(words.into(), at);
    Some((page.resource.clone(), at as u64))
}
