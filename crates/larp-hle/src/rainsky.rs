//! Fork (bozis92/Whiskey): ported from larpcity/larp PR #5618 (draft, by
//! zorde23, head 76898aeb, GPL-3.0-or-later) for build 1.0.2.1. There it is
//! `larp_hle::weather::rain`, under LarpCity's weather fix; here it stands
//! alone and `apps/larp` installs it before the weather fix of
//! `apps/larp/src/weather.rs`, which hooks the same weather update entry
//! (`update_dynamic`) whose first bytes the rain sky compares.
//!
//! Two opt-in fixes for rain from the title's weather calendar, independent
//! of the `weather_fix` option of the parent module (either, both or none
//! can be on). The sites are in `larp_game::hooks::WeatherRain`; every
//! site's bytes are compared first, and [`super::install`] places these
//! before the parent's hook at the weather update's entry, whose first
//! bytes the rain sky compares.
//!
//! The manager picks the weather from a fixed calendar (cycle set, variant,
//! list of days, slots of hour and type) indexed by the game clock, in the
//! weather update (`+0x2370f50`). The calendar's rain types get a non-zero
//! rain value, but they draw the sky of a type without rain, whose cloud
//! gives the rain map almost no density: the rain effect is never made (or
//! barely), while a mission's rain (type 36) rains.
//!
//! - `LARP_WEATHER_RAIN_SKY=1|N` (`rain/sky.rs`): the season's types
//!   named for rain that draw a sky some type without rain draws get the
//!   sky preset (+0x28 only) of the base type of their name (`1`), or of
//!   type N (2-167). Memory only; nothing is saved; a type shown waits up
//!   to 120 s.
//! - `LARP_WEATHER_RAIN_LINEAR=1` (`rain/linear.rs`,
//!   `LARP_WEATHER_RAIN_LINEAR_EXP` in [0.25, 1), default 0.5): the rain
//!   map's coverage value `K` (+0x82C of the density pass's constant block)
//!   is sent to the card as `K^EXP` inside (0, 1): at the downpour's 0.6
//!   the map's `2K - 1` term goes from 0.2 to 0.55; 0 and 1 unchanged. A
//!   per-thread copy of the block is sent; the title's block is not
//!   written.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use larp_game::hooks::{Code, RipUse, WeatherRain};
use larp_loader::callhook::{self, Regs};

mod linear;
mod sky;

/// The build's sites (`larp_game::hooks::WeatherRain`), set before a switch
/// is placed; a hook that finds none does nothing.
static TABLE: OnceLock<&'static WeatherRain> = OnceLock::new();

/// The image's base once the rain sky is placed, 0 before. Release when
/// placed, Acquire in the frame hook: the hook sees `TABLE` and `SKY_MODE`
/// set.
static SKY_BASE: AtomicUsize = AtomicUsize::new(0);
/// The rain sky's mode, as placed.
static SKY_MODE: OnceLock<sky::Mode> = OnceLock::new();

/// How a switch stands after [`verdicts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// The switch is off: nothing read.
    NotAsked,
    /// No sites for this build: nothing read.
    OtherBuild,
    /// The code at this offset is not what the table names: nothing placed.
    Differs(usize),
    /// The weather update's entry is already a jump (another hook placed
    /// first): nothing placed.
    AlreadyHooked,
    /// Every site as the table names it.
    Ready,
}

/// Copies `out.len()` bytes at `addr` of our own process, through the
/// kernel: false, with no fault, where they are not all readable (LarpCity's
/// `weather::copy`).
#[cfg(windows)]
fn copy(addr: usize, out: &mut [u8]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if addr == 0 || out.is_empty() || addr.checked_add(out.len()).is_none() {
        return false;
    }
    let mut done = 0;
    // SAFETY: the destination is `out`; the kernel checks the source.
    let ok = unsafe {
        ReadProcessMemory(GetCurrentProcess(), addr as _, out.as_mut_ptr().cast(), out.len(), &mut done)
    };
    ok != 0 && done == out.len()
}

#[cfg(not(windows))]
fn copy(_addr: usize, _out: &mut [u8]) -> bool {
    false
}

/// Whether `image` has `bytes` at `rva`; false past its end.
fn has(image: &[u8], rva: usize, bytes: &[u8]) -> bool {
    rva.checked_add(bytes.len())
        .and_then(|end| image.get(rva..end))
        == Some(bytes)
}

/// Where a rip-relative instruction of `image` (its first bytes as named,
/// then a 32-bit displacement, then nothing) reaches, as an image offset.
fn reaches(image: &[u8], op: RipUse) -> Option<usize> {
    let end = op.rva.checked_add(op.opcode.len() + 4)?;
    let insn = image.get(op.rva..end)?;
    if !insn.starts_with(op.opcode) {
        return None;
    }
    let at = op.opcode.len();
    let disp = i32::from_le_bytes(insn[at..at + 4].try_into().ok()?);
    end.checked_add_signed(disp as isize)
}

/// The first of `codes` that `image` does not have.
fn first_mismatch(image: &[u8], codes: &[Code]) -> Option<usize> {
    codes
        .iter()
        .find(|c| !has(image, c.rva, c.bytes))
        .map(|c| c.rva)
}

/// The rain sky's sites: the script lock's two functions, the frame's call
/// of the weather update, and the update's first bytes. An update whose
/// entry is a `jmp` with the rest as named was hooked before this ran.
fn sky_verdict(t: &WeatherRain, image: &[u8]) -> Verdict {
    if let Some(rva) = first_mismatch(image, &[t.script_lock, t.script_unlock]) {
        return Verdict::Differs(rva);
    }
    if !has(image, t.update_call.rva, &t.update_call.bytes) {
        return Verdict::Differs(t.update_call.rva);
    }
    for (op, target) in [
        (t.script_mutex_use, t.script_mutex),
        (t.types_use, t.manager.types),
    ] {
        if reaches(image, op) != Some(target) {
            return Verdict::Differs(op.rva);
        }
    }
    // The native hands that address to the lock: `mov rcx, rdi; call lock`.
    let call = t.script_mutex_call;
    let lock_call = RipUse {
        rva: call.rva + 3,
        opcode: &[0xE8],
    };
    if !has(image, call.rva, call.bytes) || reaches(image, lock_call) != Some(t.script_lock.rva) {
        return Verdict::Differs(call.rva);
    }
    let u = t.update;
    if has(image, u.rva, u.bytes) {
        return Verdict::Ready;
    }
    let jumped = image.get(u.rva) == Some(&0xE9)
        && u.bytes.len() > 5
        && has(image, u.rva + 5, &u.bytes[5..]);
    if jumped {
        Verdict::AlreadyHooked
    } else {
        Verdict::Differs(u.rva)
    }
}

/// The rain linear's sites: the block's send (which ends with the call
/// redirected), the upload, its copy, `K`'s store and its function.
fn linear_verdict(t: &WeatherRain, image: &[u8]) -> Verdict {
    let c = t.coverage;
    match first_mismatch(image, &[c.send, c.upload, c.copy, c.store, c.owner]) {
        Some(rva) => Verdict::Differs(rva),
        None if !has(image, c.upload_call.rva, &c.upload_call.bytes) => {
            Verdict::Differs(c.upload_call.rva)
        }
        None => Verdict::Ready,
    }
}

/// The verdicts of the rain sky and the rain linear, each on its own: a
/// switch not asked for reads nothing, and no table reads nothing.
fn verdicts(
    sky: bool,
    linear: bool,
    table: Option<&WeatherRain>,
    image: &[u8],
) -> (Verdict, Verdict) {
    let judge = |asked: bool, f: fn(&WeatherRain, &[u8]) -> Verdict| match (asked, table) {
        (false, _) => Verdict::NotAsked,
        (true, None) => Verdict::OtherBuild,
        (true, Some(t)) => f(t, image),
    };
    (judge(sky, sky_verdict), judge(linear, linear_verdict))
}

/// The title's recursive script mutex as its lock (`+0x4b40`) and unlock
/// (`+0x4d9dab0`) use it: a lock word at +0 (the owner's thread id in the
/// high half, `u32::MAX` while free; the holders, owner and waiters, in
/// the low half), the waiters' semaphore at +8 (which the title changes
/// with `lock cmpxchg`; not touched here) and the recursion count at
/// +0x10. Every field is atomic: the title writes them all.
#[repr(C)]
struct ScriptMutex {
    word: AtomicU64,
    _waiters: AtomicU64,
    recursion: AtomicU32,
}

/// The lock word of a free mutex: no owner, no holders.
const MUTEX_FREE: u64 = 0xFFFF_FFFF_0000_0000;

/// How [`try_take`] went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Taken {
    /// Taken free: owner this thread, one holder, recursion 1.
    Fresh,
    /// Already this thread's: recursion one more.
    Again,
    /// Held by another thread: nothing changed.
    No,
}

/// Takes the script mutex without waiting, as the title's lock's first
/// attempt does (`lock cmpxchg` of the word from free to this thread with
/// one holder, then recursion 1), or again on this thread (recursion + 1).
/// Taken, it is let go through the title's unlock.
fn try_take(m: &ScriptMutex, me: u32) -> Taken {
    // Acquire: what the last owner wrote before its unlock's release is seen.
    let word = m.word.load(Ordering::Acquire);
    if (word >> 32) as u32 == me {
        // Only the owner writes the recursion count.
        m.recursion.fetch_add(1, Ordering::Relaxed);
        return Taken::Again;
    }
    // Acquire on success, as the lock's own `lock cmpxchg`; on failure nothing is read through it.
    match m.word.compare_exchange(
        MUTEX_FREE,
        u64::from(me) << 32 | 1,
        Ordering::Acquire,
        Ordering::Relaxed,
    ) {
        Ok(_) => {
            m.recursion.store(1, Ordering::Relaxed);
            Taken::Fresh
        }
        Err(_) => Taken::No,
    }
}

/// Runs `f` with the title's script mutex held, if it can be taken without
/// waiting; `None` (and `f` not run) while another thread holds it.
///
/// # Safety
/// The checked image at `base` (its mutex an 8-byte aligned global), in the
/// weather task before the weather update.
unsafe fn with_script_lock<R>(t: &WeatherRain, base: usize, f: impl FnOnce() -> R) -> Option<R> {
    let at = base + t.script_mutex;
    if !at.is_multiple_of(8) {
        return None;
    }
    // SAFETY: the caller's promise: the title's mutex, which its threads change only
    // through atomic instructions (the word) or as its owner (the count).
    let m = unsafe { &*(at as *const ScriptMutex) };
    if try_take(m, sky::this_thread()) == Taken::No {
        return None;
    }
    let out = f();
    // SAFETY: `place` compared the unlock's first bytes; this thread holds the mutex, taken
    // as the title's lock takes it.
    unsafe {
        let unlock: unsafe extern "system" fn(usize) =
            std::mem::transmute(base + t.script_unlock.rva);
        unlock(at);
    }
    Some(out)
}

/// # Safety
/// `base` is the mapped, checked image.
unsafe fn read<T: Copy>(base: usize, rva: usize) -> T {
    // SAFETY: an image global of the checked build.
    unsafe { std::ptr::read_volatile((base + rva) as *const T) }
}

/// Before the frame's call of the weather update, in the weather task (on
/// whichever of the title's job workers runs it).
///
/// # Safety
/// Called by the thunk `place` set at the frame's call, with its saved
/// registers (not used).
unsafe extern "C" fn frame(_regs: *mut Regs) {
    let base = SKY_BASE.load(Ordering::Acquire);
    let (Some(&t), Some(&mode)) = (TABLE.get(), SKY_MODE.get()) else {
        return;
    };
    if base == 0 {
        return;
    }
    // SAFETY: `place` checked the build, the script lock and the update; the title's
    // thread before the weather update.
    unsafe { sky::step(t, base, mode) };
}

/// Places what `LARP_WEATHER_RAIN_SKY` and `LARP_WEATHER_RAIN_LINEAR` ask
/// for in the image (BLAKE3 `blake3_hex`, `size` bytes at `base`), each
/// where its sites are as the build's table names them. With neither set,
/// or on a build with no table, nothing is read or written.
///
/// # Safety
/// `base` is the mapped title image of that hash and size; no title thread
/// runs yet; no hook is placed yet at the weather update's entry.
pub unsafe fn install(blake3_hex: &str, base: usize, size: usize) {
    let sky_raw = std::env::var("LARP_WEATHER_RAIN_SKY").ok();
    let sky = sky::mode(sky_raw.as_deref());
    if let Some(v) = sky_raw.as_deref().map(str::trim)
        && sky == sky::Mode::Off
        && !v.is_empty()
        && v != "0"
    {
        tracing::warn!(
            "weather rain sky: LARP_WEATHER_RAIN_SKY={v:?} is not 1 or a type 2-167: off"
        );
    }
    let linear = larp_core::switch::on("LARP_WEATHER_RAIN_LINEAR").then(|| {
        let raw = std::env::var("LARP_WEATHER_RAIN_LINEAR_EXP").ok();
        linear::exponent(raw.as_deref()).unwrap_or_else(|v| {
            tracing::warn!(
                "weather rain linear: LARP_WEATHER_RAIN_LINEAR_EXP={v:?} is not a number in [{}, {}): {} instead",
                linear::EXP_MIN,
                linear::EXP_MAX,
                linear::EXP_DEFAULT
            );
            linear::EXP_DEFAULT
        })
    });
    // SAFETY: the caller's promise.
    unsafe { place(sky, linear, blake3_hex, base, size) };
}

/// [`install`] with the switches given; the verdicts.
///
/// # Safety
/// As [`install`].
unsafe fn place(
    sky: sky::Mode,
    linear: Option<f32>,
    blake3_hex: &str,
    base: usize,
    size: usize,
) -> (Verdict, Verdict) {
    let want_sky = sky != sky::Mode::Off;
    if !want_sky && linear.is_none() {
        return (Verdict::NotAsked, Verdict::NotAsked);
    }
    let found = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.weather_rain.as_ref());
    let image: &[u8] = match found {
        // SAFETY: the caller's promise: `size` mapped bytes at `base`.
        Some(_) => unsafe { std::slice::from_raw_parts(base as *const u8, size) },
        None => &[],
    };
    let (mut sky_v, mut linear_v) = verdicts(want_sky, linear.is_some(), found, image);
    if let Some(t) = found {
        // SAFETY: the caller's promise; the verdicts compared the sites.
        unsafe { place_ready(t, sky, linear, base, &mut sky_v, &mut linear_v) };
    }
    log_verdicts(sky_v, linear_v);
    (sky_v, linear_v)
}

/// Places the switches whose verdict is [`Verdict::Ready`]; a placement that
/// fails turns its verdict into [`Verdict::Differs`].
///
/// # Safety
/// As [`install`]; the verdicts are of `t` on this image.
unsafe fn place_ready(
    t: &'static WeatherRain,
    sky: sky::Mode,
    linear: Option<f32>,
    base: usize,
    sky_v: &mut Verdict,
    linear_v: &mut Verdict,
) {
    if *sky_v == Verdict::Ready || *linear_v == Verdict::Ready {
        let _ = TABLE.set(t);
    }
    if let (Verdict::Ready, Some(exp)) = (*linear_v, linear) {
        // SAFETY: the caller's promise; the sites were just compared.
        if !unsafe { linear::place(t, base, exp) } {
            *linear_v = Verdict::Differs(t.coverage.upload_call.rva);
        }
    }
    if *sky_v == Verdict::Ready {
        let _ = SKY_MODE.set(sky);
        SKY_BASE.store(base, Ordering::Release);
        // SAFETY: the caller's promise; the call was just compared, and `redirect_call` checks
        // its target again.
        match unsafe {
            callhook::redirect_call(base + t.update_call.rva, base + t.update.rva, frame)
        } {
            Ok(()) => tracing::info!("weather rain sky: {sky:?}, once the type table is loaded"),
            Err(e) => {
                SKY_BASE.store(0, Ordering::Release);
                *sky_v = Verdict::Differs(t.update_call.rva);
                tracing::warn!(error = %e, "weather rain sky: the frame's hook not placed: off");
            }
        }
    }
}

/// One line per switch left off, with why.
fn log_verdicts(sky_v: Verdict, linear_v: Verdict) {
    for (name, v) in [("sky", sky_v), ("linear", linear_v)] {
        match v {
            Verdict::NotAsked | Verdict::Ready => {}
            Verdict::OtherBuild => {
                tracing::warn!("weather rain {name}: no sites for this game build: off")
            }
            Verdict::Differs(rva) => {
                tracing::warn!(
                    "weather rain {name}: title+{rva:#x} is not the code the table names: off"
                )
            }
            Verdict::AlreadyHooked => tracing::warn!(
                "weather rain {name}: the weather update is already hooked (install order): off"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETAIL: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    fn retail() -> &'static WeatherRain {
        larp_game::hooks::hooks(RETAIL)
            .and_then(|h| h.weather_rain.as_ref())
            .expect("build 1.0.2.1 has the rain sites")
    }

    /// A rip-relative instruction's bytes that reach `target` from `op.rva`.
    fn rip_bytes(op: RipUse, target: usize) -> &'static [u8] {
        let end = op.rva + op.opcode.len() + 4;
        let disp = i32::try_from(target as i64 - end as i64).unwrap();
        let mut b = op.opcode.to_vec();
        b.extend_from_slice(&disp.to_le_bytes());
        Box::leak(b.into_boxed_slice())
    }

    fn sky_codes(t: &WeatherRain) -> Vec<(usize, &'static [u8])> {
        let call: &'static [u8] = Box::leak(Box::new(t.update_call.bytes));
        vec![
            (t.script_lock.rva, t.script_lock.bytes),
            (t.script_unlock.rva, t.script_unlock.bytes),
            (t.update_call.rva, call),
            (
                t.script_mutex_use.rva,
                rip_bytes(t.script_mutex_use, t.script_mutex),
            ),
            (t.types_use.rva, rip_bytes(t.types_use, t.manager.types)),
            (t.script_mutex_call.rva, t.script_mutex_call.bytes),
            (t.update.rva, t.update.bytes),
        ]
    }

    fn linear_codes(t: &WeatherRain) -> Vec<(usize, &'static [u8])> {
        let c = t.coverage;
        vec![
            (c.send.rva, c.send.bytes),
            (c.upload.rva, c.upload.bytes),
            (c.copy.rva, c.copy.bytes),
            (c.store.rva, c.store.bytes),
            (c.owner.rva, c.owner.bytes),
        ]
    }

    /// A zeroed image with every site's bytes where the table names them.
    fn image(t: &WeatherRain) -> Vec<u8> {
        let codes: Vec<_> = sky_codes(t).into_iter().chain(linear_codes(t)).collect();
        let end = codes.iter().map(|(rva, b)| rva + b.len()).max().unwrap();
        let mut img = vec![0u8; end];
        for (rva, b) in codes {
            img[rva..rva + b.len()].copy_from_slice(b);
        }
        img
    }

    #[test]
    fn nothing_asked_reads_nothing() {
        // SAFETY: with both switches off nothing is read (a base of 0 would fault).
        let v = unsafe { place(sky::Mode::Off, None, RETAIL, 0, 0) };
        assert_eq!(v, (Verdict::NotAsked, Verdict::NotAsked));
        assert_eq!(SKY_BASE.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn an_unknown_build_places_nothing() {
        // SAFETY: another build's hash has no table, so nothing is read (a base of 0 would fault).
        let v = unsafe { place(sky::Mode::Base, Some(0.5), "00", 0, 0) };
        assert_eq!(v, (Verdict::OtherBuild, Verdict::OtherBuild));
        assert_eq!(SKY_BASE.load(Ordering::Relaxed), 0);
        assert!(TABLE.get().is_none());
    }

    #[test]
    fn the_retail_sites_are_ready() {
        let t = retail();
        let img = image(t);
        assert_eq!(
            verdicts(true, true, Some(t), &img),
            (Verdict::Ready, Verdict::Ready)
        );
    }

    #[test]
    fn a_sky_site_that_differs_places_nothing() {
        let t = retail();
        let good = image(t);
        for (rva, bytes) in sky_codes(t) {
            for i in 0..bytes.len() {
                let mut img = good.clone();
                img[rva + i] ^= 0x5A;
                let (s, l) = verdicts(true, true, Some(t), &img);
                assert_eq!(s, Verdict::Differs(rva), "byte {i} of title+{rva:#x}");
                assert_eq!(l, Verdict::Ready);
            }
        }
    }

    #[test]
    fn a_linear_site_that_differs_places_nothing() {
        let t = retail();
        let good = image(t);
        for (rva, bytes) in linear_codes(t) {
            for i in [0, bytes.len() / 2, bytes.len() - 1] {
                let mut img = good.clone();
                img[rva + i] ^= 0x5A;
                let (s, l) = verdicts(true, true, Some(t), &img);
                assert!(
                    matches!(l, Verdict::Differs(_)),
                    "byte {i} of title+{rva:#x}: {l:?}"
                );
                assert_eq!(s, Verdict::Ready);
            }
        }
    }

    #[test]
    fn a_short_image_is_not_read_past_its_end() {
        let t = retail();
        let (s, l) = verdicts(true, true, Some(t), &[0u8; 16]);
        assert!(matches!(s, Verdict::Differs(_)));
        assert!(matches!(l, Verdict::Differs(_)));
    }

    #[test]
    fn an_update_already_hooked_is_refused() {
        let t = retail();
        let mut img = image(t);
        // What `callhook::hook_entry` leaves over a five-byte prologue: `jmp rel32`.
        img[t.update.rva..t.update.rva + 5].copy_from_slice(&[0xE9, 0x11, 0x22, 0x33, 0x44]);
        let (s, l) = verdicts(true, true, Some(t), &img);
        assert_eq!(s, Verdict::AlreadyHooked);
        assert_eq!(l, Verdict::Ready);
    }

    #[test]
    fn the_switches_are_judged_apart() {
        let t = retail();
        let img = image(t);
        assert_eq!(
            verdicts(true, false, Some(t), &img),
            (Verdict::Ready, Verdict::NotAsked)
        );
        assert_eq!(
            verdicts(false, true, Some(t), &img),
            (Verdict::NotAsked, Verdict::Ready)
        );
    }

    /// The rain sky compares the first bytes of the weather update that this
    /// fork's weather fix hooks (`update_dynamic`): the same function.
    #[test]
    fn rain_and_the_fix_name_the_same_update() {
        let t = retail();
        let w = larp_game::hooks::hooks(RETAIL).and_then(|h| h.weather).expect("weather sites");
        assert_eq!(t.update.rva, w.update_dynamic.rva);
        assert!(t.update.bytes.starts_with(w.update_dynamic.entry));
    }

    fn mutex(word: u64, recursion: u32) -> ScriptMutex {
        ScriptMutex {
            word: AtomicU64::new(word),
            _waiters: AtomicU64::new(0),
            recursion: AtomicU32::new(recursion),
        }
    }

    #[test]
    fn the_mutex_layout_is_the_titles() {
        // The lock word at +0 and the recursion count at +0x10 (`inc dword [rsi+0x10]`).
        assert_eq!(std::mem::offset_of!(ScriptMutex, word), 0);
        assert_eq!(std::mem::offset_of!(ScriptMutex, recursion), 0x10);
    }

    #[test]
    fn a_free_mutex_is_taken_as_the_title_takes_it() {
        let m = mutex(MUTEX_FREE, 0);
        assert_eq!(try_take(&m, 5), Taken::Fresh);
        assert_eq!(m.word.load(Ordering::Relaxed), 5 << 32 | 1);
        assert_eq!(m.recursion.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_mutex_held_elsewhere_is_left_as_it_is() {
        // Owner 77, itself and one waiter.
        let m = mutex(77 << 32 | 2, 3);
        assert_eq!(try_take(&m, 5), Taken::No);
        assert_eq!(m.word.load(Ordering::Relaxed), 77 << 32 | 2);
        assert_eq!(m.recursion.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_mutex_this_thread_holds_is_taken_again() {
        let m = mutex(5 << 32 | 1, 1);
        assert_eq!(try_take(&m, 5), Taken::Again);
        assert_eq!(m.word.load(Ordering::Relaxed), 5 << 32 | 1);
        assert_eq!(m.recursion.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn an_instruction_that_names_another_global_differs() {
        let t = retail();
        let mut img = image(t);
        let op = t.script_mutex_use;
        let wrong = rip_bytes(op, t.script_mutex + 8);
        img[op.rva..op.rva + wrong.len()].copy_from_slice(wrong);
        assert_eq!(
            verdicts(true, false, Some(t), &img).0,
            Verdict::Differs(op.rva)
        );
    }
}
