//! `LARP_WEATHER_RAIN_SKY=1|N`: the seasons' rain types get a sky with rain
//! clouds (the checked build).
//!
//! Each weather type's entry (0x38 bytes) points at +0x28 to its sky preset
//! (what the frame draws: clouds, their textures, the rain the preset
//! carries) and at +0x30 to its info (whose hash is the type's name, which
//! the phone's app shows). No type of the seasons named for rain (DRIZZLE,
//! SHOWER, RAIN, ...) points at a preset with rain: the winter's drizzle
//! (60) and shower (61) draw the sky of "scattered clouds" (59), whose cloud
//! cover leaves the rain map empty over the player.
//!
//! With `1`, each such type's +0x28 points at the preset of the base type
//! (0-15) of its name; with `N`, at type N's (36: the mission's rain, whose
//! dense clouds were seen to rain). Only those pointers change, in memory:
//! the calendar, the types' components, the info and the save stay as they
//! are, and nothing of it outlives the process: opening the game without
//! the switch is the way back. A table loaded anew is changed again; a
//! table the checks refuse is left as it is.
//!
//! The table is read with no lock by the weather task's readers, in the
//! task this runs in (the title's job workers run it, a different one
//! almost every frame). Its only writer is the reallocation at
//! `+0x5bac890`, from the type loader of the session's start
//! (`+0x15ddcb0`), which takes no lock and runs once, before the first
//! weather frame (traced on a session's load: no frame ran while it did).
//! The change is written under the script mutex (which the weather natives
//! hold while they set a transition) only after the table was seen steady
//! for two frames and read and planned again under it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use larp_game::hooks::WeatherRain;

use super::with_script_lock;

/// A type entry's size, its preset pointer and its info pointer.
const ENTRY: usize = 0x38;
const PRESET: usize = 0x28;
const INFO: usize = 0x30;
/// The checked build's counts: types, presets, infos.
const TYPES: u32 = 168;
const PRESETS: u32 = 25;
const INFOS: u32 = 26;
/// The base types, whose hash is their name's and their preset's.
const BASE_TYPES: usize = 16;
/// How often a change already made is checked for a table loaded anew in place.
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// How long a change waits for a rain type to leave the weather shown.
const HOLD_AT_MOST: Duration = Duration::from_secs(120);

/// The title's name hash (`joaat`, lower case).
pub(super) const fn joaat(name: &str) -> u32 {
    let bytes = name.as_bytes();
    let mut h: u32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        h = h.wrapping_add(bytes[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// Rain names of the seasons' types, and the base type whose preset each gets.
const RAIN: [(&str, &str); 7] = [
    ("DRIZZLE", "DRIZZLE"),
    ("SHOWER", "SHOWER"),
    ("RAIN", "RAIN"),
    ("THUNDER", "THUNDER"),
    ("THUNDERSTORM", "THUNDERSTORM"),
    // No base type of these names: the nearest.
    ("HEAVYRAIN", "RAIN"),
    ("TROPICALSTORM", "THUNDERSTORM"),
];
/// Base types checked by hash before anything is written (with the ones `RAIN` names).
const SENTINELS: [&str; 3] = ["SUNNY", "CLOUDS", "OVERCAST"];

/// What the switch asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    /// Each rain type gets the preset of the base type of its name.
    Base,
    /// Every rain type gets type N's preset.
    Type(u32),
}

pub(super) fn mode(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("1") => Mode::Base,
        Some(v) => match v.parse::<u32>() {
            Ok(n) if (2..TYPES).contains(&n) => Mode::Type(n),
            _ => Mode::Off,
        },
        None => Mode::Off,
    }
}

/// The title's memory as this module sees it (a fake one in the tests).
pub(super) trait Mem {
    /// Fills `out` from an address; false where it is not all readable.
    fn read(&self, at: usize, out: &mut [u8]) -> bool;
    /// Whether 8 bytes at `at` can be written.
    fn writable(&self, at: usize) -> bool;
    /// Writes 8 bytes; false where it would not.
    ///
    /// # Safety
    /// `at` is an entry's preset pointer of a table [`plan`] read and
    /// checked, and [`Mem::writable`] said yes.
    unsafe fn write_ptr(&mut self, at: usize, value: usize) -> bool;
}

fn read_u32(mem: &impl Mem, at: usize) -> Option<u32> {
    let mut b = [0; 4];
    mem.read(at, &mut b).then(|| u32::from_le_bytes(b))
}

fn read_usize(mem: &impl Mem, at: usize) -> Option<usize> {
    let mut b = [0; 8];
    mem.read(at, &mut b).then(|| u64::from_le_bytes(b) as usize)
}

/// The table as the image globals give it: where, how many types, the presets' table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Print {
    pub table: usize,
    pub count: u32,
    pub presets: usize,
    pub preset_count: u32,
    pub info_count: u32,
}

/// One type's entry, as read.
#[derive(Clone, Copy, Debug, Default)]
struct Entry {
    hash: u32,
    preset: usize,
    info: usize,
}

/// One change: the type, its original preset, ours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Change {
    pub index: usize,
    pub original: usize,
    pub ours: usize,
}

/// Why nothing was written.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    Counts(u32, u32, u32),
    Unreadable(usize),
    NullPreset(usize),
    BaseHash(&'static str),
    Source(u32),
}

fn entries(mem: &impl Mem, print: &Print) -> Result<Vec<Entry>, Refusal> {
    let mut bytes = vec![0u8; print.count as usize * ENTRY];
    if print.table == 0 || !mem.read(print.table, &mut bytes) {
        return Err(Refusal::Unreadable(print.table));
    }
    let out = bytes
        .chunks_exact(ENTRY)
        .map(|e| Entry {
            hash: u32::from_le_bytes(e[..4].try_into().unwrap_or_default()),
            preset: u64::from_le_bytes(e[PRESET..PRESET + 8].try_into().unwrap_or_default())
                as usize,
            info: u64::from_le_bytes(e[INFO..INFO + 8].try_into().unwrap_or_default()) as usize,
        })
        .collect::<Vec<_>>();
    if let Some(i) = out.iter().position(|e| e.preset == 0) {
        return Err(Refusal::NullPreset(i));
    }
    Ok(out)
}

/// The base type of a name, if its hash and its preset's are the name's.
fn base_of(mem: &impl Mem, types: &[Entry], name: &'static str) -> Result<usize, Refusal> {
    let hash = joaat(name);
    let i = types
        .get(..BASE_TYPES)
        .ok_or(Refusal::BaseHash(name))?
        .iter()
        .position(|e| e.hash == hash)
        .ok_or(Refusal::BaseHash(name))?;
    match read_u32(mem, types[i].preset) {
        Some(h) if h == hash => Ok(i),
        Some(_) => Err(Refusal::BaseHash(name)),
        None => Err(Refusal::Unreadable(types[i].preset)),
    }
}

/// The changes `mode` asks of the table, or why none.
pub(super) fn plan(mem: &impl Mem, print: &Print, mode: Mode) -> Result<Vec<Change>, Refusal> {
    if (print.count, print.preset_count, print.info_count) != (TYPES, PRESETS, INFOS) {
        return Err(Refusal::Counts(
            print.count,
            print.preset_count,
            print.info_count,
        ));
    }
    let types = entries(mem, print)?;
    for name in SENTINELS {
        base_of(mem, &types, name)?;
    }
    let mut sources = Vec::new();
    for (info_name, base_name) in RAIN {
        let source = match mode {
            Mode::Off => return Ok(Vec::new()),
            Mode::Base => types[base_of(mem, &types, base_name)?].preset,
            Mode::Type(n) => types.get(n as usize).ok_or(Refusal::Source(n))?.preset,
        };
        sources.push((joaat(info_name), source));
    }
    // Each type's name: its info's hash, or the type's own hash where it has no info (the base).
    let mut names = Vec::with_capacity(types.len());
    for e in &types {
        names.push(if e.info == 0 {
            e.hash
        } else {
            read_u32(mem, e.info).ok_or(Refusal::Unreadable(e.info))?
        });
    }
    let rainy = |h: u32| RAIN.iter().any(|(n, _)| joaat(n) == h);
    // The skies some type without rain draws. A rain type on one of them is the defect; a rain
    // type with a sky of its own (the mission's 36, say) already draws rain and is left alone.
    let plain: Vec<usize> = types
        .iter()
        .zip(&names)
        .filter(|&(_, &h)| !rainy(h))
        .map(|(e, _)| e.preset)
        .collect();
    let mut changes = Vec::new();
    for (index, e) in types.iter().enumerate().skip(BASE_TYPES) {
        if e.info == 0 || !plain.contains(&e.preset) {
            continue;
        }
        if let Some(&(_, ours)) = sources.iter().find(|&&(h, _)| h == names[index])
            && ours != e.preset
        {
            changes.push(Change {
                index,
                original: e.preset,
                ours,
            });
        }
    }
    Ok(changes)
}

/// Writes the changes, all or none: none where one of their entries is not
/// writable. Returns the ones written.
pub(super) fn apply(mem: &mut impl Mem, print: &Print, changes: &[Change]) -> Vec<Change> {
    let at = |c: &Change| print.table + c.index * ENTRY + PRESET;
    if !changes.iter().all(|c| mem.writable(at(c))) {
        return Vec::new();
    }
    changes
        .iter()
        .copied()
        // SAFETY: the entries of the table `plan` checked, each said writable just above.
        .filter(|c| unsafe { mem.write_ptr(at(c), c.ours) })
        .collect()
}

/// What [`write_locked`] did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Locked {
    /// The table's print moved, or the plan differs: looked at again.
    Changed,
    /// A type to change has come to be shown: looked at again.
    Shown,
    /// An entry is not writable: nothing written.
    Unwritable,
    Written(Vec<Change>),
}

/// Under the script mutex, after a [`Look::Write`] of `planned` looked at
/// with `print` and `shown`: the table read again (`again`, `shown_now`) and
/// planned again, then written, all or none.
pub(super) fn write_locked(
    mem: &mut impl Mem,
    print: Print,
    planned: &[Change],
    shown: [i64; 6],
    again: Print,
    shown_now: [i64; 6],
    mode: Mode,
) -> Locked {
    if again != print {
        return Locked::Changed;
    }
    let Ok(changes) = plan(mem, &again, mode) else {
        return Locked::Changed;
    };
    if changes != planned {
        return Locked::Changed;
    }
    let showing = |s: &[i64; 6]| changes.iter().any(|c| s.contains(&(c.index as i64)));
    if showing(&shown_now) && !showing(&shown) {
        return Locked::Shown;
    }
    match apply(mem, &again, &changes) {
        w if w.is_empty() => Locked::Unwritable,
        w => Locked::Written(w),
    }
}

/// The title's own memory: reads through `ReadProcessMemory`, which fails
/// instead of faulting on memory that went away.
struct Title;

impl Mem for Title {
    fn read(&self, at: usize, out: &mut [u8]) -> bool {
        super::copy(at, out)
    }

    fn writable(&self, at: usize) -> bool {
        writable(at)
    }

    unsafe fn write_ptr(&mut self, at: usize, value: usize) -> bool {
        // SAFETY: the caller's promise: an entry's preset pointer of a table `plan` read and
        // checked, in committed writable memory, 8 bytes, aligned (entries are 0x38 apart from
        // an aligned table): one store for its readers.
        unsafe { std::ptr::write_volatile(at as *mut usize, value) };
        true
    }
}

/// Whether 8 bytes at `at` are aligned and in committed read-write memory.
fn writable(at: usize) -> bool {
    if !at.is_multiple_of(8) {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
            VirtualQuery,
        };
        // SAFETY: plain data, filled by the call.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a query; `info` is writable for its size.
        let got = unsafe { VirtualQuery(at as *const _, &mut info, std::mem::size_of_val(&info)) };
        got != 0
            && info.State == MEM_COMMIT
            && matches!(info.Protect, PAGE_READWRITE | PAGE_EXECUTE_READWRITE)
            && at + 8 <= info.BaseAddress as usize + info.RegionSize
    }
    #[cfg(not(windows))]
    false
}

/// What a look remembers between frames.
#[derive(Debug, Default)]
pub(super) struct State {
    /// The table's print when it was changed, and the changes.
    done: Option<(Print, Vec<Change>)>,
    /// The print of the last frame, and whether it held for two frames.
    last: Option<Print>,
    checked: Option<Instant>,
    /// A refusal or a wait was said for this print (said once; looked at
    /// again once a [`CHECK_EVERY`]).
    refused: Option<Print>,
    /// Since when a change waits for its type to leave the weather shown.
    held: Option<Instant>,
    /// A table with an entry that would not take a write: left alone until
    /// its print changes.
    unwritable: Option<Print>,
}

impl State {
    const fn new() -> Self {
        Self {
            done: None,
            last: None,
            checked: None,
            refused: None,
            held: None,
            unwritable: None,
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

/// Who holds the title's script mutex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Free,
    /// This thread (the mutex is recursive).
    Mine,
    Other,
}

/// The owner the script mutex's lock word holds while free.
const NO_OWNER: u32 = u32::MAX;

/// The script mutex's holder from its lock word (the owner's thread id in
/// the high half) and this thread's id.
pub(super) fn owner_of(word: u64, me: u32) -> Owner {
    match (word >> 32) as u32 {
        NO_OWNER => Owner::Free,
        owner if owner == me => Owner::Mine,
        _ => Owner::Other,
    }
}

/// Why a change waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wait {
    /// Another thread holds the script mutex: no deadline.
    Mutex,
    /// The weather shown is one of the types to change: up to [`HOLD_AT_MOST`].
    Shown,
}

/// What a frame's look decides.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Look {
    /// No table yet (or being replaced): look again next frame.
    NotLoaded,
    /// The table's print moved since the last frame.
    Unsteady,
    /// The change made still stands.
    Kept,
    /// Nothing to do now (refused, nothing to change, or looked at lately).
    Quiet,
    Wait(Wait),
    /// Write these, under the script mutex, then [`record`] what was written.
    Write(Vec<Change>),
}

/// One frame's look at the table, from what `step` read of the title: the
/// table's `print`, the six types `shown` (the blend's two, the
/// transition's target, the pin, the script's pair; -1 none), the script
/// mutex's holder and the time. Writes nothing.
pub(super) fn advance(
    mem: &impl Mem,
    state: &mut State,
    print: Print,
    shown: [i64; 6],
    mutex: Owner,
    now: Instant,
    mode: Mode,
) -> Look {
    if mode == Mode::Off {
        return Look::Quiet;
    }
    if print.table == 0 || print.count == 0 || print.presets == 0 {
        state.last = Some(print);
        return Look::NotLoaded;
    }
    if let Some((was, changes)) = &state.done {
        if *was != print {
            // Loaded anew elsewhere: the old table is not ours to write.
            tracing::info!("weather rain sky: the type table was loaded anew; changing it again");
            state.done = None;
        } else {
            if state
                .checked
                .is_some_and(|t| now.duration_since(t) < CHECK_EVERY)
            {
                return Look::Kept;
            }
            state.checked = Some(now);
            let stands = changes
                .iter()
                .all(|c| read_usize(mem, print.table + c.index * ENTRY + PRESET) == Some(c.ours));
            if stands {
                return Look::Kept;
            }
            tracing::info!(
                "weather rain sky: the type table was written anew in place; changing it again"
            );
            state.done = None;
        }
    }
    // The same print two frames running: not a table being built.
    let steady = state.last == Some(print);
    state.last = Some(print);
    if !steady {
        // Another table: a wait for a type shown starts again with it.
        state.held = None;
        return Look::Unsteady;
    }
    if state.unwritable == Some(print) {
        return Look::Quiet;
    }
    // A table refused (or with nothing to change, or waiting) is looked at again once a while.
    if state.refused == Some(print)
        && state
            .checked
            .is_some_and(|t| now.duration_since(t) < CHECK_EVERY)
    {
        return Look::Quiet;
    }
    state.checked = Some(now);
    let said = state.refused == Some(print);
    match plan(mem, &print, mode) {
        Ok(changes) if changes.is_empty() => {
            if !said {
                tracing::info!("weather rain sky: nothing to change ({mode:?})");
            }
            state.refused = Some(print);
            Look::Quiet
        }
        Ok(changes) => {
            if mutex == Owner::Other {
                if !said {
                    tracing::debug!(
                        "weather rain sky: the script mutex is held elsewhere; waiting"
                    );
                }
                state.refused = Some(print);
                // The wait for a type shown counts only while the mutex is free.
                state.held = None;
                return Look::Wait(Wait::Mutex);
            }
            // A sky changed under the weather shown cuts at once, and its textures may wait
            // for the next transition: wait for it to go, up to HOLD_AT_MOST, then change.
            if changes.iter().any(|c| shown.contains(&(c.index as i64))) {
                let since = *state.held.get_or_insert_with(|| {
                    tracing::info!(
                        "weather rain sky: the weather shown is a rain type; waiting for it to go"
                    );
                    now
                });
                if now.duration_since(since) < HOLD_AT_MOST {
                    state.refused = Some(print);
                    return Look::Wait(Wait::Shown);
                }
            }
            Look::Write(changes)
        }
        Err(why) => {
            if !said {
                tracing::warn!(
                    "weather rain sky: not the checked build's table, nothing changed: {why:?}"
                );
            }
            state.refused = Some(print);
            Look::Quiet
        }
    }
}

/// After a [`Look::Write`]: what was written becomes the change made.
pub(super) fn record(state: &mut State, print: Print, written: Vec<Change>, now: Instant) {
    if written.is_empty() {
        state.refused = Some(print);
        return;
    }
    state.held = None;
    state.done = Some((print, written));
    state.checked = Some(now);
}

/// # Safety
/// The checked image at `base`.
unsafe fn print(t: &WeatherRain, base: usize) -> Print {
    let m = &t.manager;
    // SAFETY: the caller's promise; image globals.
    unsafe {
        Print {
            table: super::read(base, m.types),
            count: super::read(base, m.type_count),
            presets: super::read(base, m.presets),
            preset_count: super::read(base, m.preset_count),
            info_count: super::read(base, m.info_count),
        }
    }
}

/// # Safety
/// The checked image at `base`.
unsafe fn shown(t: &WeatherRain, base: usize) -> [i64; 6] {
    let m = &t.manager;
    // SAFETY: the caller's promise; image globals.
    unsafe {
        [
            super::read::<u32>(base, m.prev).into(),
            super::read::<u32>(base, m.next).into(),
            super::read::<i32>(base, m.transition_target).into(),
            super::read::<i32>(base, m.pinned).into(),
            super::read::<i32>(base, m.script_from).into(),
            super::read::<i32>(base, m.script_to).into(),
        ]
    }
}

/// # Safety
/// The checked image at `base`.
unsafe fn script_mutex(t: &WeatherRain, base: usize) -> Owner {
    // SAFETY: the caller's promise; the mutex is an image global of the checked build, its
    // lock word 8 bytes aligned (read in one load).
    let word = unsafe { super::read::<u64>(base, t.script_mutex) };
    owner_of(word, this_thread())
}

#[cfg(windows)]
pub(super) fn this_thread() -> u32 {
    // SAFETY: no arguments, no state.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

#[cfg(not(windows))]
pub(super) fn this_thread() -> u32 {
    0
}

fn name_of(hash: u32) -> &'static str {
    RAIN.iter()
        .find(|(n, _)| joaat(n) == hash)
        .map_or("?", |(n, _)| n)
}

/// The step for this frame, before the weather update.
///
/// # Safety
/// The checked image at `base` (the sites of `t`), in the weather task before the weather
/// update.
pub(super) unsafe fn step(t: &WeatherRain, base: usize, mode: Mode) {
    let Ok(mut guard) = STATE.try_lock() else {
        return;
    };
    let state = &mut *guard;
    // SAFETY: the caller's promise.
    let (now, shown_then, mutex) =
        unsafe { (print(t, base), shown(t, base), script_mutex(t, base)) };
    let mut mem = Title;
    let Look::Write(changes) = advance(&mem, state, now, shown_then, mutex, Instant::now(), mode)
    else {
        return;
    };
    // The table is read again and written under the script mutex, which the weather natives
    // hold while they set a transition; taken without waiting.
    let under_lock = || {
        // SAFETY: the caller's promise; the script mutex is held.
        let (again, shown_now) = unsafe { (print(t, base), shown(t, base)) };
        write_locked(&mut mem, now, &changes, shown_then, again, shown_now, mode)
    };
    // SAFETY: the caller's promise.
    let locked = unsafe { with_script_lock(t, base, under_lock) };
    let written = match locked {
        Some(Locked::Written(w)) => w,
        // Taken by another thread since the look, or the table moved: look again in a while.
        None | Some(Locked::Changed | Locked::Shown) => {
            state.refused = Some(now);
            return;
        }
        Some(Locked::Unwritable) => {
            tracing::warn!(
                "weather rain sky: a type entry is not writable; nothing changed, this table is left alone"
            );
            state.unwritable = Some(now);
            return;
        }
    };
    let waited = written
        .iter()
        .any(|c| shown_then.contains(&(c.index as i64)));
    for c in &written {
        let entry = now.table + c.index * ENTRY;
        let info = read_usize(&mem, entry + INFO)
            .and_then(|i| read_u32(&mem, i))
            .unwrap_or(0);
        let from = read_u32(&mem, c.original).unwrap_or(0);
        let to = read_u32(&mem, c.ours).unwrap_or(0);
        tracing::debug!(
            "weather rain sky: type {} {} preset {from:#010x} -> {to:#010x}",
            c.index,
            name_of(info)
        );
    }
    tracing::info!(
        "weather rain sky: {} rain types now draw a sky with rain ({mode:?}){}",
        written.len(),
        if waited {
            "; the weather shown is one of them (waited the most)"
        } else {
            ""
        }
    );
    record(state, now, written, Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A fake title: a type table, presets and infos at made-up addresses.
    struct Fake {
        bytes: BTreeMap<usize, u8>,
        /// Addresses that refuse a write.
        locked: Vec<usize>,
    }

    impl Fake {
        fn put(&mut self, at: usize, data: &[u8]) {
            for (i, b) in data.iter().enumerate() {
                self.bytes.insert(at + i, *b);
            }
        }
    }

    impl Mem for Fake {
        fn read(&self, at: usize, out: &mut [u8]) -> bool {
            for (i, o) in out.iter_mut().enumerate() {
                match self.bytes.get(&(at + i)) {
                    Some(b) => *o = *b,
                    None => return false,
                }
            }
            true
        }
        fn writable(&self, at: usize) -> bool {
            !self.locked.contains(&at)
        }
        unsafe fn write_ptr(&mut self, at: usize, value: usize) -> bool {
            if !self.writable(at) {
                return false;
            }
            self.put(at, &(value as u64).to_le_bytes());
            true
        }
    }

    const TABLE: usize = 0x10_0000;
    const PRESET_AT: usize = 0x20_0000;
    const INFO_AT: usize = 0x30_0000;
    const BASE_NAMES: [&str; 16] = [
        "HIGHPRESSURE",
        "SUNNY",
        "B2",
        "B3",
        "CLOUDS",
        "OVERCAST",
        "B6",
        "DRIZZLE",
        "RAIN",
        "THUNDER",
        "THUNDERSTORM",
        "HURRICANE",
        "SHOWER",
        "B13",
        "B14",
        "B15",
    ];
    const SPARSE: u32 = 0x6c98_f28e;

    /// 168 types: the base with own presets; 59, 60 (DRIZZLE), 61 (SHOWER) on the sparse preset;
    /// 36 (RAIN) on a dense one; 45 (HURRICANE); the rest SUNNY by name on the sparse preset.
    fn fake() -> (Fake, Print) {
        let mut f = Fake {
            bytes: BTreeMap::new(),
            locked: Vec::new(),
        };
        let preset = |k: usize| PRESET_AT + k * 0x200;
        let info = |k: usize| INFO_AT + k * 0x40;
        // Presets 0-15: the base's; 16: sparse; 17: dense.
        for (k, n) in BASE_NAMES.iter().enumerate() {
            f.put(preset(k), &joaat(n).to_le_bytes());
        }
        f.put(preset(16), &SPARSE.to_le_bytes());
        f.put(preset(17), &0xd117_1f87u32.to_le_bytes());
        let names = ["SUNNY", "DRIZZLE", "SHOWER", "RAIN", "HURRICANE", "CLOUDS"];
        for (k, n) in names.iter().enumerate() {
            f.put(info(k), &joaat(n).to_le_bytes());
        }
        for i in 0..TYPES as usize {
            let mut e = [0u8; ENTRY];
            let (hash, p, inf) = if i < 16 {
                (joaat(BASE_NAMES[i]), preset(i), 0)
            } else {
                let (p, inf) = match i {
                    60 => (preset(16), info(1)),
                    61 => (preset(16), info(2)),
                    36 => (preset(17), info(3)),
                    45 => (preset(11), info(4)),
                    58 => (preset(5), info(5)),
                    _ => (preset(16), info(0)),
                };
                (0x1000_0000 + i as u32, p, inf)
            };
            e[..4].copy_from_slice(&hash.to_le_bytes());
            e[PRESET..PRESET + 8].copy_from_slice(&(p as u64).to_le_bytes());
            e[INFO..INFO + 8].copy_from_slice(&(inf as u64).to_le_bytes());
            f.put(TABLE + i * ENTRY, &e);
        }
        (
            f,
            Print {
                table: TABLE,
                count: TYPES,
                presets: 0x40_0000,
                preset_count: PRESETS,
                info_count: INFOS,
            },
        )
    }

    fn preset_of(f: &Fake, i: usize) -> usize {
        read_usize(f, TABLE + i * ENTRY + PRESET).unwrap()
    }

    #[test]
    fn names_hash_as_the_title_hashes_them() {
        assert_eq!(joaat("DRIZZLE"), 0x995c_7f44);
        assert_eq!(joaat("SHOWER"), 0xe726_79d5);
        assert_eq!(joaat("SUNNY"), 0x614a_1f91);
        assert_eq!(joaat("OVERCAST"), 0xbb89_8d2d);
    }

    #[test]
    fn the_switch_reads_one_a_type_or_nothing() {
        assert_eq!(mode(Some("1")), Mode::Base);
        assert_eq!(mode(Some(" 36 ")), Mode::Type(36));
        assert_eq!(mode(Some("0")), Mode::Off);
        assert_eq!(mode(Some("168")), Mode::Off);
        assert_eq!(mode(Some("x")), Mode::Off);
        assert_eq!(mode(None), Mode::Off);
    }

    #[test]
    fn only_the_seasons_rain_types_change() {
        let (mut f, p) = fake();
        let before: Vec<usize> = (0..TYPES as usize).map(|i| preset_of(&f, i)).collect();
        let changes = plan(&f, &p, Mode::Base).unwrap();
        apply(&mut f, &p, &changes);
        let changed: Vec<usize> = changes.iter().map(|c| c.index).collect();
        // 36 draws a sky of its own (rain): left alone.
        assert_eq!(changed, vec![60, 61]);
        assert_eq!(preset_of(&f, 60), before[7]);
        assert_eq!(preset_of(&f, 61), before[12]);
        for i in (0..TYPES as usize).filter(|i| !changed.contains(i)) {
            assert_eq!(preset_of(&f, i), before[i], "type {i}");
        }
    }

    #[test]
    fn a_type_number_gives_its_preset_to_every_rain_type() {
        let (mut f, p) = fake();
        let dense = preset_of(&f, 36);
        let changes = plan(&f, &p, Mode::Type(36)).unwrap();
        apply(&mut f, &p, &changes);
        assert_eq!(
            changes.iter().map(|c| c.index).collect::<Vec<_>>(),
            vec![60, 61]
        );
        assert_eq!(preset_of(&f, 60), dense);
        assert_eq!(preset_of(&f, 61), dense);
    }

    #[test]
    fn another_build_is_left_alone() {
        let (f, mut p) = fake();
        p.count = 167;
        assert!(matches!(plan(&f, &p, Mode::Base), Err(Refusal::Counts(..))));
        let (mut f, p) = fake();
        f.put(PRESET_AT + 7 * 0x200, &0u32.to_le_bytes());
        assert_eq!(plan(&f, &p, Mode::Base), Err(Refusal::BaseHash("DRIZZLE")));
        let (mut f, p) = fake();
        f.put(TABLE + 70 * ENTRY + PRESET, &0u64.to_le_bytes());
        assert_eq!(plan(&f, &p, Mode::Base), Err(Refusal::NullPreset(70)));
        let (mut f, p) = fake();
        f.bytes.remove(&(TABLE + 100 * ENTRY));
        assert_eq!(plan(&f, &p, Mode::Base), Err(Refusal::Unreadable(TABLE)));
    }

    #[test]
    fn a_second_plan_after_the_change_is_empty() {
        let (mut f, p) = fake();
        let changes = plan(&f, &p, Mode::Base).unwrap();
        apply(&mut f, &p, &changes);
        assert!(plan(&f, &p, Mode::Base).unwrap().is_empty());
    }

    const NONE: [i64; 6] = [59, 59, -1, -1, -1, -1];

    /// One frame as `step` runs it, with the lock's work counted: the look, and the
    /// writes made.
    fn frame(
        f: &mut Fake,
        state: &mut State,
        print: Print,
        shown: [i64; 6],
        mutex: Owner,
        at: Instant,
    ) -> (Look, usize) {
        let look = advance(f, state, print, shown, mutex, at, Mode::Base);
        let mut wrote = 0;
        if let Look::Write(changes) = &look {
            let written = apply(f, &print, changes);
            wrote = written.len();
            record(state, print, written, at);
        }
        (look, wrote)
    }

    #[test]
    fn the_mutex_owner_is_read_from_count_and_owner() {
        // Free: owner -1, no holders (what the lock's `cmpxchg` expects).
        assert_eq!(owner_of(0xFFFF_FFFF_0000_0000, 5), Owner::Free);
        // Held by this thread, one waiter besides.
        assert_eq!(owner_of(5 << 32 | 2, 5), Owner::Mine);
        assert_eq!(owner_of(77 << 32 | 1, 5), Owner::Other);
    }

    #[test]
    fn a_table_not_loaded_is_waited_for_then_changed() {
        let (mut f, p) = fake();
        let t0 = Instant::now();
        for missing in [
            Print { table: 0, ..p },
            Print { count: 0, ..p },
            Print { presets: 0, ..p },
        ] {
            let mut state = State::new();
            let before = f.bytes.clone();
            for k in 0..5 {
                let (look, wrote) = frame(
                    &mut f,
                    &mut state,
                    missing,
                    NONE,
                    Owner::Free,
                    t0 + Duration::from_secs(k),
                );
                assert_eq!((look, wrote), (Look::NotLoaded, 0));
            }
            assert_eq!(f.bytes, before);
        }
        let mut state = State::new();
        assert_eq!(
            frame(
                &mut f,
                &mut state,
                Print { table: 0, ..p },
                NONE,
                Owner::Free,
                t0
            )
            .0,
            Look::NotLoaded
        );
        // Loaded: one frame to see it hold still, then the change.
        assert_eq!(
            frame(&mut f, &mut state, p, NONE, Owner::Free, t0).0,
            Look::Unsteady
        );
        let (look, wrote) = frame(&mut f, &mut state, p, NONE, Owner::Free, t0);
        assert!(matches!(look, Look::Write(_)));
        assert_eq!(wrote, 2);
        assert_eq!(
            frame(
                &mut f,
                &mut state,
                p,
                NONE,
                Owner::Free,
                t0 + Duration::from_secs(5)
            )
            .0,
            Look::Kept
        );
    }

    #[test]
    fn a_refused_table_is_never_written() {
        let (mut f, mut p) = fake();
        p.count = 167;
        let before = f.bytes.clone();
        let mut state = State::new();
        let t0 = Instant::now();
        for k in 0..300 {
            let (look, wrote) = frame(
                &mut f,
                &mut state,
                p,
                NONE,
                Owner::Free,
                t0 + Duration::from_millis(500 * k),
            );
            assert!(!matches!(look, Look::Write(_)));
            assert_eq!(wrote, 0);
        }
        assert_eq!(f.bytes, before);
    }

    #[test]
    fn a_transition_while_the_mutex_is_held_writes_nothing() {
        let (mut f, p) = fake();
        let before = f.bytes.clone();
        // A scripted transition heading for 60 (DRIZZLE), one of the types to change.
        let shown = [59, 59, 60, -1, -1, -1];
        let mut state = State::new();
        let t0 = Instant::now();
        frame(&mut f, &mut state, p, shown, Owner::Other, t0);
        let s = |k: u64| t0 + Duration::from_secs(k);
        // Held elsewhere: no deadline, past the 120 s of a type shown too.
        for k in [1, 2, 60, 121, 300] {
            let (look, wrote) = frame(&mut f, &mut state, p, shown, Owner::Other, s(k));
            assert_eq!((look, wrote), (Look::Wait(Wait::Mutex), 0), "at {k} s");
        }
        assert_eq!(f.bytes, before);
        // Free: the type shown waits its 120 s from then, then the change is made.
        assert_eq!(
            frame(&mut f, &mut state, p, shown, Owner::Free, s(302)).0,
            Look::Wait(Wait::Shown)
        );
        assert_eq!(
            frame(&mut f, &mut state, p, shown, Owner::Free, s(400)).0,
            Look::Wait(Wait::Shown)
        );
        assert_eq!(f.bytes, before);
        let (look, wrote) = frame(&mut f, &mut state, p, shown, Owner::Free, s(423));
        assert!(matches!(look, Look::Write(_)));
        assert_eq!(wrote, 2);
    }

    #[test]
    fn the_wait_for_a_type_shown_counts_only_while_the_mutex_is_free() {
        let (mut f, p) = fake();
        let shown = [59, 59, 60, -1, -1, -1];
        let mut state = State::new();
        let t0 = Instant::now();
        let s = |k: u64| t0 + Duration::from_secs(k);
        frame(&mut f, &mut state, p, shown, Owner::Free, s(0));
        assert_eq!(
            frame(&mut f, &mut state, p, shown, Owner::Free, s(1)).0,
            Look::Wait(Wait::Shown)
        );
        assert_eq!(
            frame(&mut f, &mut state, p, shown, Owner::Other, s(100)).0,
            Look::Wait(Wait::Mutex)
        );
        // Free again at 130 s: the 120 s start over, so nothing is written yet.
        assert_eq!(
            frame(&mut f, &mut state, p, shown, Owner::Free, s(130)).0,
            Look::Wait(Wait::Shown)
        );
        assert_eq!(
            frame(&mut f, &mut state, p, shown, Owner::Free, s(200)).0,
            Look::Wait(Wait::Shown)
        );
        assert!(matches!(
            frame(&mut f, &mut state, p, shown, Owner::Free, s(251)).0,
            Look::Write(_)
        ));
    }

    #[test]
    fn the_mutex_held_by_this_thread_does_not_wait() {
        let (mut f, p) = fake();
        let mut state = State::new();
        let t0 = Instant::now();
        frame(&mut f, &mut state, p, NONE, Owner::Mine, t0);
        let (look, wrote) = frame(&mut f, &mut state, p, NONE, Owner::Mine, t0);
        assert!(matches!(look, Look::Write(_)));
        assert_eq!(wrote, 2);
    }

    #[test]
    fn under_the_lock_an_unwritable_entry_is_said_so() {
        let (mut f, p) = fake();
        let planned = plan(&f, &p, Mode::Base).unwrap();
        f.locked.push(TABLE + 60 * ENTRY + PRESET);
        let before = f.bytes.clone();
        assert_eq!(
            write_locked(&mut f, p, &planned, NONE, p, NONE, Mode::Base),
            Locked::Unwritable
        );
        assert_eq!(f.bytes, before);
    }

    #[test]
    fn one_unwritable_entry_writes_none() {
        let (mut f, p) = fake();
        f.locked.push(TABLE + 61 * ENTRY + PRESET);
        let before = f.bytes.clone();
        let changes = plan(&f, &p, Mode::Base).unwrap();
        assert_eq!(changes.len(), 2);
        assert!(apply(&mut f, &p, &changes).is_empty());
        assert_eq!(f.bytes, before);
    }

    #[test]
    fn under_the_lock_a_moved_table_or_a_new_plan_writes_nothing() {
        let (mut f, p) = fake();
        let planned = plan(&f, &p, Mode::Base).unwrap();
        let before = f.bytes.clone();
        // The table pointer moved since the look.
        let moved = Print {
            table: p.table + 0x1000,
            ..p
        };
        assert_eq!(
            write_locked(&mut f, p, &planned, NONE, moved, NONE, Mode::Base),
            Locked::Changed
        );
        // Same print, but the table's contents changed: another plan.
        f.put(TABLE + 61 * ENTRY + INFO, &0u64.to_le_bytes());
        assert_eq!(
            write_locked(&mut f, p, &planned, NONE, p, NONE, Mode::Base),
            Locked::Changed
        );
        assert_eq!(f.bytes.len(), before.len());
        assert_eq!(
            preset_of(&f, 60),
            read_usize(&FakeView(&before), TABLE + 60 * ENTRY + PRESET).unwrap()
        );
    }

    #[test]
    fn under_the_lock_a_type_newly_shown_writes_nothing() {
        let (mut f, p) = fake();
        let planned = plan(&f, &p, Mode::Base).unwrap();
        let before = f.bytes.clone();
        let now_shown = [59, 59, 61, -1, -1, -1];
        assert_eq!(
            write_locked(&mut f, p, &planned, NONE, p, now_shown, Mode::Base),
            Locked::Shown
        );
        assert_eq!(f.bytes, before);
        // Shown at the look too (waited its most): written.
        let w = write_locked(&mut f, p, &planned, now_shown, p, now_shown, Mode::Base);
        assert!(matches!(w, Locked::Written(ref c) if c.len() == 2), "{w:?}");
    }

    /// Reads a snapshot of a fake's bytes.
    struct FakeView<'a>(&'a BTreeMap<usize, u8>);

    impl Mem for FakeView<'_> {
        fn read(&self, at: usize, out: &mut [u8]) -> bool {
            for (i, o) in out.iter_mut().enumerate() {
                match self.0.get(&(at + i)) {
                    Some(b) => *o = *b,
                    None => return false,
                }
            }
            true
        }
        fn writable(&self, _at: usize) -> bool {
            false
        }
        unsafe fn write_ptr(&mut self, _at: usize, _value: usize) -> bool {
            false
        }
    }
}
