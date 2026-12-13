//! `LARP_SHADER_SPECIALIZE` (off unless set): a compute program whose
//! branches are decided by root constants of the title's that hold one
//! value for the whole run of a pipeline (a mode or a feature flag of a
//! shader that serves several) gets one more host pipeline, translated
//! with those constants taken as known
//! (`larp_shader::emit::translate_assuming`): what the values decide is
//! folded and what they turn off is left out of the code the card runs.
//!
//! The values:
//! - unset, `0`, anything else: nothing here runs; a dispatch pays one
//!   load of a flag.
//! - `report`: the programs that would get a variant are logged, with the
//!   constants that decide their branches and the values seen; no pipeline
//!   is made. Programs translated in this run (not read from the shader
//!   cache) are logged for every stage, pixel programs included.
//! - `1` / `on`: the variants are made and dispatched with.
//!
//! It is bounded on every side, so that no run compiles more than a few
//! pipelines for it and none on a thread that draws:
//! - compute pipelines only, whose one program is the plain translation
//!   (no replacement, no fallback, no stock-interface form);
//! - one variant per pipeline, for the first values that stayed the same
//!   over [`STABLE`] dispatches; a pipeline whose constants change while
//!   they are watched never gets one (they are data, not a mode);
//! - only for constants that guard at least [`MIN_GUARDED`] instructions on
//!   one side of their branches, at most `larp_shader::emit::MOST_ASSUMED`
//!   of them;
//! - at most `LARP_SHADER_SPECIALIZE_MAX` variants in a run (32 unless
//!   set);
//! - translated and compiled by one thread of its own, one at a time; the
//!   pipeline dispatches as before until its variant is there.
//!
//! What keeps it right: the variant's interface is the plain translation's
//! (compared field by field before the pipeline is made, [`same_interface`]),
//! so it runs with the same root signature and the same arguments; and a
//! dispatch runs it only when the constants it is about to send hold the
//! assumed values ([`Spec::choose`], from the same state the bind sends its
//! constants from, in the same call). Any other dispatch runs the plain
//! pipeline. The translation is not kept in the shader cache.

use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc};

use larp_shader::RootType;
use larp_shader::emit::{FlagGate, HostShader, UserData};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_SHADER_BYTECODE, ID3D12PipelineState, ID3D12RootSignature,
};
use windows::core::{IUnknown, Interface};

use super::Shader;
use super::host::HostPipeline;

/// What `LARP_SHADER_SPECIALIZE` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    Report,
    On,
}

/// [`mode`] of the variable's value (`None`: not set).
pub(crate) fn mode_of(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some(s) if s == "1" || s.eq_ignore_ascii_case("on") => Mode::On,
        Some(s) if s.eq_ignore_ascii_case("report") => Mode::Report,
        _ => Mode::Off,
    }
}

/// `LARP_SHADER_SPECIALIZE`, read once.
#[inline]
pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = mode_of(std::env::var("LARP_SHADER_SPECIALIZE").ok().as_deref());
        if mode != Mode::Off {
            tracing::info!(?mode, most = most(), "shader variants: LARP_SHADER_SPECIALIZE is set");
        }
        mode
    })
}

/// Most variants made in a run: `LARP_SHADER_SPECIALIZE_MAX`, 32 unless set.
fn most() -> u32 {
    static MOST: OnceLock<u32> = OnceLock::new();
    *MOST.get_or_init(|| most_of(std::env::var("LARP_SHADER_SPECIALIZE_MAX").ok().as_deref()))
}

/// [`most`] of the variable's value.
fn most_of(value: Option<&str>) -> u32 {
    value.and_then(|s| s.trim().parse().ok()).unwrap_or(32)
}

/// Max distinct stable mode tuples specialized per compute pipeline
/// (`LARP_SHADER_SPECIALIZE_VARIANTS`, clamped 1..=4, default 2).
fn max_variants() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        max_variants_of(std::env::var("LARP_SHADER_SPECIALIZE_VARIANTS").ok().as_deref())
    })
}

fn max_variants_of(value: Option<&str>) -> usize {
    value
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 4)
}

/// Dispatches of a pipeline before its program is looked at.
pub(crate) const WARM: u32 = 8;
/// Dispatches in a row whose constants must hold the same values before a
/// variant is made for them.
pub(crate) const STABLE: u32 = 240;
/// Fewest instructions a constant must guard on one side of its branches.
pub(crate) const MIN_GUARDED: u32 = 48;

/// A root constant of the title's that a variant takes as known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    /// Its dword of the program's user data.
    pub(crate) index: u32,
    /// The root parameter of the title's root signature, and the dword in it.
    pub(crate) slot: u8,
    pub(crate) dword: u32,
}

/// The constants a variant of a program with these gates would assume:
/// those of the title's root constants (no table offset, no word of the
/// host's own) that guard enough, heaviest first.
pub(crate) fn places_of(gates: &[FlagGate], user: &[UserData]) -> Vec<Place> {
    gates
        .iter()
        .filter(|g| g.guarded[0].max(g.guarded[1]) >= MIN_GUARDED)
        .filter_map(|g| {
            let u = user.iter().find(|u| u.index == g.index && u.root == RootType::Constants)?;
            Some(Place { index: u.index, slot: u.slot, dword: u.dword })
        })
        .take(larp_shader::emit::MOST_ASSUMED)
        .collect()
}

/// What a dispatch's values say of the watched constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Seen {
    /// The same as every dispatch before, not yet [`STABLE`] times.
    More,
    /// The same [`STABLE`] times: a variant is made for them.
    Stable,
    /// Another value than before: no variant, ever.
    Changed,
}

/// The constants watched and the values they held so far. Supports up to
/// `cap` distinct mode tuples (`LARP_SHADER_SPECIALIZE_VARIANTS`, 1..=4).
#[derive(Default)]
pub(crate) struct Watch {
    places: Vec<Place>,
    values: Vec<u32>,
    same: u32,
    cap: usize,
    /// Multi-mode entries `(values, seen_count, dispatched_build)`.
    modes: Vec<(Vec<u32>, u32, bool)>,
}

impl Watch {
    #[cfg(test)]
    pub(crate) fn of(places: Vec<Place>) -> Watch {
        Self::with_cap(places, 1)
    }

    pub(crate) fn with_cap(places: Vec<Place>, cap: usize) -> Watch {
        Watch {
            places,
            values: Vec::new(),
            same: 0,
            cap: cap.clamp(1, 4),
            modes: Vec::new(),
        }
    }

    /// One more dispatch, whose constants hold `value(slot, dword)`.
    pub(crate) fn see(&mut self, value: impl Fn(u8, u32) -> u32) -> Seen {
        if self.cap <= 1 {
            if self.same == 0 {
                self.values = self.places.iter().map(|p| value(p.slot, p.dword)).collect();
            } else if self.places.iter().zip(&self.values).any(|(p, &was)| value(p.slot, p.dword) != was) {
                return Seen::Changed;
            }
            self.same += 1;
            return if self.same >= STABLE { Seen::Stable } else { Seen::More };
        }
        let cur: Vec<u32> = self.places.iter().map(|p| value(p.slot, p.dword)).collect();
        if let Some(entry) = self.modes.iter_mut().find(|(v, _, _)| *v == cur) {
            if entry.2 {
                return Seen::More;
            }
            entry.1 += 1;
            if entry.1 >= STABLE {
                entry.2 = true;
                self.values = cur;
                return Seen::Stable;
            }
            return Seen::More;
        }
        if self.modes.len() >= self.cap {
            return Seen::Changed;
        }
        self.modes.push((cur, 1, false));
        Seen::More
    }

    /// Whether every watched mode slot up to `cap` has already been dispatched for build.
    fn all_dispatched(&self) -> bool {
        self.modes.len() >= self.cap && self.modes.iter().all(|(_, _, built)| *built)
    }
}

/// Whether two translations of one program bind alike: every field the
/// host makes a root signature and its arguments from, all but the code.
pub(crate) fn same_interface(a: &HostShader, b: &HostShader) -> bool {
    let HostShader {
        stage,
        dxil: _,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        half_views,
        half_accesses,
        lds_meetings,
        constant_reads,
        slot_views,
        promoted_cbvs,
        promoted_srvs,
        promoted_table_srvs,
        promoted_bundle,
        promoted_samplers,
        promoted_table_uavs,
        raw_uav_shift_base,
        packed_shifts,
    } = a;
    *stage == b.stage
        && *user_data == b.user_data
        && *samplers == b.samplers
        && *static_samplers == b.static_samplers
        && *root_cbvs == b.root_cbvs
        && *root_srvs == b.root_srvs
        && *root_uavs == b.root_uavs
        && *root_indexed_views == b.root_indexed_views
        && *half_views == b.half_views
        && *half_accesses == b.half_accesses
        && *lds_meetings == b.lds_meetings
        && *constant_reads == b.constant_reads
        && *slot_views == b.slot_views
        && *promoted_cbvs == b.promoted_cbvs
        && *promoted_srvs == b.promoted_srvs
        && *promoted_table_srvs == b.promoted_table_srvs
        && *promoted_bundle == b.promoted_bundle
        && *promoted_samplers == b.promoted_samplers
        && *promoted_table_uavs == b.promoted_table_uavs
        && *raw_uav_shift_base == b.raw_uav_shift_base
        && *packed_shifts == b.packed_shifts
}

/// Logs the constants that decide branches of a program, once per program
/// translation (`report` and `1`).
pub(crate) fn report(hash: &str, stage: &str, user: &[UserData], gates: &[FlagGate]) {
    if gates.is_empty() {
        return;
    }
    let text: Vec<String> = gates
        .iter()
        .take(8)
        .map(|g| {
            let from = match user.iter().find(|u| u.index == g.index) {
                Some(u) if u.root == RootType::Constants => format!("root constant {}[{}]", u.slot, u.dword),
                Some(u) => format!("{:?} {}[{}]", u.root, u.slot, u.dword),
                None => "no root argument".to_owned(),
            };
            format!("u{} ({from}): {} branches guard {}/{} instructions", g.index, g.branches, g.guarded[0], g.guarded[1])
        })
        .collect();
    tracing::info!(stage, hash, gates = ?text, "shader variants: user data that decides branches");
}

const NEW: u8 = 0;
const ANALYSING: u8 = 1;
const WATCHING: u8 = 2;
const BUILDING: u8 = 3;
const READY: u8 = 4;
const NONE: u8 = 5;

/// A pipeline's variant: the host pipeline of its program translated for
/// `values` at `places`.
pub(crate) struct Variant {
    places: Vec<Place>,
    values: Vec<u32>,
    pub(crate) pso: ID3D12PipelineState,
    pub(crate) unk: Option<IUnknown>,
}

/// Where a host pipeline stands with its variant(s).
#[derive(Default)]
pub(crate) struct Spec {
    state: AtomicU8,
    seen: AtomicU32,
    watch: Mutex<Watch>,
    ready: OnceLock<Variant>,
    /// Additional compiled variants (2nd..4th mode tuple) when
    /// `LARP_SHADER_SPECIALIZE_VARIANTS > 1`.
    extra: RwLock<Vec<&'static Variant>>,
}

// SAFETY: D3D12 objects are free-threaded; the rest is atomics and locks.
unsafe impl Send for Spec {}
// SAFETY: as above.
unsafe impl Sync for Spec {}

/// Variants made (or being made) in this run, against [`most`].
static MADE: AtomicU32 = AtomicU32::new(0);

impl Spec {
    /// The variant a dispatch with compute pipeline `p` runs, whose root
    /// constants hold `value(slot, dword)`: `None` for the pipeline itself
    /// (no variant, not yet, or other values than it assumes). Counts the
    /// dispatch towards one. Only called with [`mode`] not off.
    pub(crate) fn choose<'p>(p: &'p HostPipeline, value: impl Fn(u8, u32) -> u32) -> Option<&'p Variant> {
        let spec = &p.spec;
        let matches = |v: &Variant| {
            v.places
                .iter()
                .zip(&v.values)
                .all(|(at, &want)| value(at.slot, at.dword) == want)
        };
        if let Some(v) = spec.ready.get() {
            if matches(v) {
                return Some(v);
            }
            if max_variants() > 1
                && let Ok(extra) = spec.extra.try_read()
                && let Some(&ev) = extra.iter().find(|ev| matches(ev))
            {
                return Some(ev);
            }
        }
        match spec.state.load(Ordering::Acquire) {
            READY => None,
            NEW => {
                if spec.seen.fetch_add(1, Ordering::Relaxed) + 1 >= WARM
                    && spec.state.compare_exchange(NEW, ANALYSING, Ordering::AcqRel, Ordering::Acquire).is_ok()
                {
                    let plain = matches!(&p.stages[..], [s] if !s.quad && !s.lean && !s.fallback);
                    let queued = plain
                        && queue(Job {
                            spec: Arc::clone(spec),
                            shader: Arc::clone(&p.stages[0].shader),
                            root: p.root.clone(),
                            values: None,
                        });
                    if !queued {
                        spec.state.store(NONE, Ordering::Release);
                    }
                }
                None
            }
            WATCHING => {
                // Another thread's dispatch is counting: this one is not counted.
                let Ok(mut watch) = spec.watch.try_lock() else { return None };
                match watch.see(&value) {
                    Seen::More => {}
                    Seen::Changed => {
                        let next_state = if spec.ready.get().is_some() { READY } else { NONE };
                        if spec.state.compare_exchange(WATCHING, next_state, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                            tracing::debug!(
                                pipeline = %p.name,
                                "shader variants: stopped watching, mode tuple count exceeded cap"
                            );
                        }
                    }
                    Seen::Stable => {
                        let values = watch.values.clone();
                        let done_watching = watch.cap <= 1 || watch.all_dispatched();
                        let target_state = if done_watching { BUILDING } else { WATCHING };
                        if target_state == WATCHING
                            || spec.state.compare_exchange(WATCHING, BUILDING, Ordering::AcqRel, Ordering::Acquire).is_ok()
                        {
                            drop(watch);
                            let queued = queue(Job {
                                spec: Arc::clone(spec),
                                shader: Arc::clone(&p.stages[0].shader),
                                root: p.root.clone(),
                                values: Some(values),
                            });
                            if !queued && done_watching {
                                let fallback = if spec.ready.get().is_some() { READY } else { NONE };
                                spec.state.store(fallback, Ordering::Release);
                            }
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }
}

/// A step of a pipeline's variant for the worker: with no values, look at
/// its program; with values, make the variant for them.
struct Job {
    spec: Arc<Spec>,
    shader: Arc<Shader>,
    root: ID3D12RootSignature,
    values: Option<Vec<u32>>,
}

// SAFETY: D3D12 objects are free-threaded, and a shader is shared as it is
// between the pipeline workers.
unsafe impl Send for Job {}

/// Hands `job` to the worker (started with the first one); false if there
/// is none.
fn queue(job: Job) -> bool {
    static QUEUE: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    let tx = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new().name("larp shader variants".to_owned()).spawn(move || {
            for job in rx {
                job.run();
            }
        });
        if let Err(e) = spawned {
            // (the receiver is dropped with the closure: every send fails)
            tracing::warn!(error = %e, "shader variants: no worker thread, none are made");
        }
        Mutex::new(tx)
    });
    tx.lock().unwrap_or_else(|e| e.into_inner()).send(job).is_ok()
}

impl Job {
    fn run(self) {
        let _zone = larp_tracy::zone!("shader variant", "{} {}", self.shader.stage, self.shader.hash);
        match &self.values {
            None => match self.analyse() {
                Some(places) => {
                    *self.spec.watch.lock().unwrap_or_else(|e| e.into_inner()) =
                        Watch::with_cap(places, max_variants());
                    self.spec.state.store(WATCHING, Ordering::Release);
                }
                None => self.spec.state.store(NONE, Ordering::Release),
            },
            Some(values) => match self.build(values) {
                Some(variant) => {
                    if let Err(extra_var) = self.spec.ready.set(variant) {
                        let leaked: &'static Variant = Box::leak(Box::new(extra_var));
                        self.spec.extra.write().unwrap_or_else(|e| e.into_inner()).push(leaked);
                    }
                    if self.spec.state.load(Ordering::Acquire) == BUILDING {
                        self.spec.state.store(READY, Ordering::Release);
                    }
                }
                None => {
                    if self.spec.state.load(Ordering::Acquire) == BUILDING {
                        let next = if self.spec.ready.get().is_some() { READY } else { NONE };
                        self.spec.state.store(next, Ordering::Release);
                    }
                }
            },
        }
    }

    /// The constants to watch: those that decide enough of the program,
    /// if the program translates here to what its pipeline runs.
    fn analyse(&self) -> Option<Vec<Place>> {
        let base = self.shader.translated()?;
        if base.replaced {
            return None;
        }
        let (fresh, _, gates) = crate::shader_cache::host_shader_assuming(&self.shader.container, &[]).ok()?;
        if fresh != base.host {
            tracing::debug!(
                hash = %self.shader.hash,
                "shader variants: none, the program does not translate again to what its pipeline runs"
            );
            return None;
        }
        report(&self.shader.hash, self.shader.stage, &base.host.user_data, &gates);
        let places = places_of(&gates, &base.host.user_data);
        (!places.is_empty()).then_some(places)
    }

    /// The variant for `values` of the watched constants.
    fn build(&self, values: &[u32]) -> Option<Variant> {
        let places = self.spec.watch.lock().unwrap_or_else(|e| e.into_inner()).places.clone();
        let assumed: Vec<(u32, u32)> = places.iter().zip(values).map(|(p, &v)| (p.index, v)).collect();
        if mode() != Mode::On {
            tracing::info!(
                hash = %self.shader.hash,
                ?places,
                ?values,
                "shader variants: these constants held over the watched dispatches (reported, no variant is made)"
            );
            return None;
        }
        if MADE.fetch_add(1, Ordering::Relaxed) >= most() {
            MADE.fetch_sub(1, Ordering::Relaxed);
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::info!(most = most(), "shader variants: as many as a run makes (LARP_SHADER_SPECIALIZE_MAX), no more");
            });
            return None;
        }
        let made = self.make(&places, values, &assumed);
        if made.is_none() {
            MADE.fetch_sub(1, Ordering::Relaxed);
        }
        made
    }

    fn make(&self, places: &[Place], values: &[u32], assumed: &[(u32, u32)]) -> Option<Variant> {
        let base = self.shader.translated()?;
        let (host, replaced, _) = match crate::shader_cache::host_shader_assuming(&self.shader.container, assumed) {
            Ok(t) => t,
            Err(e) => {
                tracing::debug!(hash = %self.shader.hash, error = %e, "shader variants: none, it does not translate");
                return None;
            }
        };
        if replaced == 0 || host.dxil == base.host.dxil {
            return None;
        }
        if !same_interface(&host, &base.host) {
            tracing::warn!(hash = %self.shader.hash, "shader variants: none, the variant would bind otherwise");
            return None;
        }
        let device = &crate::host::host()?.device;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&self.root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: host.dxil.as_ptr().cast(), BytecodeLength: host.dxil.len() },
            ..Default::default()
        };
        // SAFETY: the description points at the root signature and the code, both alive.
        let made: windows::core::Result<ID3D12PipelineState> = unsafe { device.CreateComputePipelineState(&desc) };
        match made {
            Ok(pso) => {
                tracing::info!(
                    hash = %self.shader.hash,
                    ?places,
                    ?values,
                    reads = replaced,
                    bytes = host.dxil.len(),
                    plain_bytes = base.host.dxil.len(),
                    "shader variants: made"
                );
                let unk = pso.cast::<IUnknown>().ok();
                Some(Variant { places: places.to_vec(), values: values.to_vec(), pso, unk })
            }
            Err(e) => {
                tracing::warn!(hash = %self.shader.hash, error = %e, "shader variants: the host refused one");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(index: u32, guarded: [u32; 2]) -> FlagGate {
        FlagGate { index, branches: 1, guarded }
    }

    fn user(index: u32, slot: u8, root: RootType, dword: u32) -> UserData {
        UserData { index, slot, root, dword }
    }

    #[test]
    fn the_switch_is_off_unless_asked_for() {
        assert_eq!(mode_of(None), Mode::Off);
        for off in ["", "0", "off", "false", "no", "2", "yes"] {
            assert_eq!(mode_of(Some(off)), Mode::Off, "{off}");
        }
        assert_eq!(mode_of(Some("report")), Mode::Report);
        assert_eq!(mode_of(Some(" Report ")), Mode::Report);
        assert_eq!(mode_of(Some("1")), Mode::On);
        assert_eq!(mode_of(Some("ON")), Mode::On);
        assert_eq!(most_of(None), 32);
        assert_eq!(most_of(Some("4")), 4);
        assert_eq!(most_of(Some("many")), 32);
    }

    /// Only the title's root constants that guard enough are assumed, the
    /// heaviest first and no more than a translation takes.
    #[test]
    fn only_heavy_root_constants_are_assumed() {
        let users = [
            user(0, 0, RootType::Constants, 0),
            user(1, 0, RootType::Constants, 1),
            user(4, 1, RootType::Table, 0),
            user(9, 0, RootType::Other(3), 0),
            user(2, 0, RootType::Constants, 2),
            user(3, 0, RootType::Constants, 3),
            user(5, 2, RootType::Constants, 0),
            user(6, 2, RootType::Constants, 1),
        ];
        let gates = [
            gate(4, [900, 0]),            // a table's offset
            gate(9, [0, 800]),            // a word of the host's
            gate(1, [0, 700]),
            gate(7, [600, 0]),            // nothing fills it
            gate(0, [MIN_GUARDED, 0]),
            gate(2, [MIN_GUARDED - 1, MIN_GUARDED - 1]), // light on each side
            gate(3, [100, 0]),
            gate(5, [90, 0]),
            gate(6, [80, 0]),
        ];
        let places = places_of(&gates, &users);
        assert_eq!(places.len(), larp_shader::emit::MOST_ASSUMED);
        assert_eq!(
            places,
            [
                Place { index: 1, slot: 0, dword: 1 },
                Place { index: 0, slot: 0, dword: 0 },
                Place { index: 3, slot: 0, dword: 3 },
                Place { index: 5, slot: 2, dword: 0 },
            ]
        );
        assert!(places_of(&gates[..2], &users).is_empty());
        assert!(places_of(&[], &users).is_empty());
    }

    /// A variant is made for constants that held [`STABLE`] dispatches in a
    /// row from the first, and never for ones that changed meanwhile.
    #[test]
    fn constants_are_watched_until_they_held_or_changed() {
        let places = vec![Place { index: 0, slot: 0, dword: 0 }, Place { index: 5, slot: 2, dword: 1 }];
        let held = |slot: u8, dword: u32| u32::from(slot) * 16 + dword + 7;
        let mut watch = Watch::of(places.clone());
        for _ in 0..STABLE - 1 {
            assert_eq!(watch.see(held), Seen::More);
        }
        assert_eq!(watch.see(held), Seen::Stable);
        assert_eq!(watch.values, [7, 40]);
        // The second constant changes at the last moment.
        let mut watch = Watch::of(places);
        for _ in 0..STABLE - 1 {
            assert_eq!(watch.see(held), Seen::More);
        }
        assert_eq!(watch.see(|slot, dword| held(slot, dword) + u32::from(slot == 2)), Seen::Changed);
        assert_eq!(watch.values, [7, 40]);
    }

    #[test]
    fn multi_variant_watch_specializes_multiple_stable_modes_and_rejects_overflow() {
        let places = vec![Place { index: 0, slot: 0, dword: 0 }];
        let mut watch = Watch::with_cap(places, 2);
        let mut stable_seen = Vec::new();
        // Alternate between two stable modes (10 and 20) STABLE times each.
        for _ in 0..STABLE {
            if watch.see(|_, _| 10) == Seen::Stable {
                stable_seen.push(watch.values.clone());
            }
            if watch.see(|_, _| 20) == Seen::Stable {
                stable_seen.push(watch.values.clone());
            }
        }
        assert_eq!(stable_seen, vec![vec![10], vec![20]]);
        assert!(watch.all_dispatched());
        // Already-dispatched modes stay quiet (`More`), while a 3rd distinct mode overflows (`Changed`).
        assert_eq!(watch.see(|_, _| 10), Seen::More);
        assert_eq!(watch.see(|_, _| 30), Seen::Changed);
        assert_eq!(max_variants_of(None), 2);
        assert_eq!(max_variants_of(Some("9")), 4);
        assert_eq!(max_variants_of(Some("0")), 1);
    }

    /// Two translations bind alike when all but their code is the same.
    #[test]
    fn a_variant_binds_as_the_program_it_is_of() {
        let plain = HostShader {
            stage: larp_shader::HwStage::Cs,
            dxil: vec![1, 2, 3],
            user_data: vec![user(0, 0, RootType::Constants, 0)],
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: vec![2],
            root_srvs: vec![3],
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: vec![(1, 8)],
            promoted_cbvs: Vec::new(),
            promoted_srvs: Vec::new(),
            promoted_table_srvs: vec![(0, 1, 8, 2)],
            promoted_bundle: 0,
            promoted_samplers: Vec::new(),
            promoted_table_uavs: Vec::new(),
            raw_uav_shift_base: 0,
            packed_shifts: false,
        };
        let variant = HostShader { dxil: vec![9], ..plain.clone() };
        assert!(same_interface(&variant, &plain));
        assert!(!same_interface(&HostShader { root_srvs: Vec::new(), ..variant.clone() }, &plain));
        assert!(!same_interface(&HostShader { user_data: Vec::new(), ..variant.clone() }, &plain));
        assert!(!same_interface(&HostShader { promoted_table_srvs: Vec::new(), ..variant.clone() }, &plain));
        assert!(!same_interface(&HostShader { promoted_bundle: 1, ..variant }, &plain));
    }
}
