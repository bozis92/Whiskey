//! Deterministic GPU Replay Laboratory (`WHISKEY_REPLAY_V1` / `WRP1`).
//!
//! Captures compute dispatch inputs, root constants, shader bytecode, and
//! bounded CPU-visible snapshots into a BLAKE3-verified `.wrp1`
//! bundle. Incomplete live captures are inspection-only. Enable with (`LARP_REPLAY_CAPTURE=<dir>`), and replays them offline on an isolated
//! D3D12 device (`whiskey replay <bundle.wrp1>`) with GPU timestamp statistics,
//! optional `--override-dxil` paired A/B timing, and exact/ULP output validation.
//!
//! Zero hot-path overhead when `LARP_REPLAY_CAPTURE` is unset (one `OnceLock`
//! bool load).

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

use crate::pipeline::host::HostPipeline;

const MAGIC: [u8; 4] = *b"WRP1";
const VERSION: u32 = 1;
/// Hard per-buffer snapshot ceiling (8 MiB) so captures stay compact and safe.
pub const MAX_SNAPSHOT_BYTES: usize = 8 << 20;

/// Kind of root/buffer binding captured inside a `.wrp1` replay bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BindingKind {
    RootCbv = 1,
    RootSrv = 2,
    RootUav = 3,
    PromotedCbv = 4,
    PromotedSrv = 5,
    TableSrv = 6,
    TableUav = 7,
}

impl BindingKind {
    fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::RootCbv),
            2 => Ok(Self::RootSrv),
            3 => Ok(Self::RootUav),
            4 => Ok(Self::PromotedCbv),
            5 => Ok(Self::PromotedSrv),
            6 => Ok(Self::TableSrv),
            7 => Ok(Self::TableUav),
            other => bail!("WRP1: unknown binding kind {other}"),
        }
    }

    pub fn is_uav(self) -> bool {
        matches!(self, Self::RootUav | Self::TableUav)
    }

    pub fn is_cbv(self) -> bool {
        matches!(self, Self::RootCbv | Self::PromotedCbv)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RootCbv => "root-cbv",
            Self::RootSrv => "root-srv",
            Self::RootUav => "root-uav",
            Self::PromotedCbv => "promoted-cbv",
            Self::PromotedSrv => "promoted-srv",
            Self::TableSrv => "table-srv",
            Self::TableUav => "table-uav",
        }
    }
}

/// Snapshot of one captured buffer/resource binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedBinding {
    pub kind: BindingKind,
    pub register: u32,
    pub space: u32,
    pub byte_offset: u64,
    pub byte_len: u64,
    pub initial_bytes: Vec<u8>,
    pub expected_bytes: Option<Vec<u8>>,
    pub expected_blake3: [u8; 32],
}

/// Self-contained deterministic compute dispatch capture (`WRP1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureBundle {
    pub shader_hash: String,
    pub pipeline_name: String,
    pub frame: u64,
    pub dispatch: [u32; 3],
    pub dxil: Vec<u8>,
    pub user_data_dwords: Vec<u32>,
    pub bindings: Vec<CapturedBinding>,
    pub meta: Vec<(String, String)>,
}

impl CaptureBundle {
    /// Serializes the bundle into `WRP1` binary format with trailing BLAKE3 checksum.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.dxil.len() + 1024);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved flags
        write_str(&mut out, &self.shader_hash);
        write_str(&mut out, &self.pipeline_name);
        out.extend_from_slice(&self.frame.to_le_bytes());
        for d in self.dispatch {
            out.extend_from_slice(&d.to_le_bytes());
        }
        write_bytes(&mut out, &self.dxil);
        out.extend_from_slice(&(self.user_data_dwords.len() as u32).to_le_bytes());
        for &w in &self.user_data_dwords {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out.extend_from_slice(&(self.bindings.len() as u32).to_le_bytes());
        for b in &self.bindings {
            out.push(b.kind as u8);
            out.extend_from_slice(&b.register.to_le_bytes());
            out.extend_from_slice(&b.space.to_le_bytes());
            out.extend_from_slice(&b.byte_offset.to_le_bytes());
            out.extend_from_slice(&b.byte_len.to_le_bytes());
            write_bytes(&mut out, &b.initial_bytes);
            match &b.expected_bytes {
                Some(bytes) => {
                    out.push(1);
                    write_bytes(&mut out, bytes);
                }
                None => out.push(0),
            }
            out.extend_from_slice(&b.expected_blake3);
        }
        out.extend_from_slice(&(self.meta.len() as u32).to_le_bytes());
        for (k, v) in &self.meta {
            write_str(&mut out, k);
            write_str(&mut out, v);
        }
        let digest = blake3::hash(&out);
        out.extend_from_slice(digest.as_bytes());
        out
    }

    /// Parses and checksum-verifies a `WRP1` binary bundle.
    pub fn decode(data: &[u8]) -> Result<Self> {
        if data.len() < 4 + 4 + 4 + 32 {
            bail!("WRP1: bundle too short ({} bytes)", data.len());
        }
        let (payload, trailer) = data.split_at(data.len() - 32);
        let expected = blake3::hash(payload);
        if expected.as_bytes() != trailer {
            bail!("WRP1: BLAKE3 integrity check failed");
        }
        let mut r = Reader(payload);
        let magic = r.take(4)?;
        if magic != MAGIC {
            bail!("WRP1: bad magic {:?}", magic);
        }
        let version = r.u32()?;
        if version != VERSION {
            bail!("WRP1: unsupported version {version} (expected {VERSION})");
        }
        let _flags = r.u32()?;
        let shader_hash = r.string()?;
        let pipeline_name = r.string()?;
        let frame = r.u64()?;
        let dispatch = [r.u32()?, r.u32()?, r.u32()?];
        let dxil = r.bytes()?;
        let ud_len = r.u32()? as usize;
        if ud_len > 4096 {
            bail!("WRP1: excessive user data length {ud_len}");
        }
        let mut user_data_dwords = Vec::with_capacity(ud_len);
        for _ in 0..ud_len {
            user_data_dwords.push(r.u32()?);
        }
        let bind_len = r.u32()? as usize;
        if bind_len > 1024 {
            bail!("WRP1: excessive binding count {bind_len}");
        }
        let mut bindings = Vec::with_capacity(bind_len);
        for _ in 0..bind_len {
            let kind = BindingKind::from_u8(r.u8()?)?;
            let register = r.u32()?;
            let space = r.u32()?;
            let byte_offset = r.u64()?;
            let byte_len = r.u64()?;
            let initial_bytes = r.bytes()?;
            let has_expected = r.u8()?;
            let expected_bytes = match has_expected {
                0 => None,
                1 => Some(r.bytes()?),
                other => bail!("WRP1: invalid expected_bytes tag {other}"),
            };
            let mut expected_blake3 = [0u8; 32];
            expected_blake3.copy_from_slice(r.take(32)?);
            bindings.push(CapturedBinding {
                kind,
                register,
                space,
                byte_offset,
                byte_len,
                initial_bytes,
                expected_bytes,
                expected_blake3,
            });
        }
        let meta_len = r.u32()? as usize;
        if meta_len > 4096 {
            bail!("WRP1: excessive metadata count {meta_len}");
        }
        let mut meta = Vec::with_capacity(meta_len);
        for _ in 0..meta_len {
            meta.push((r.string()?, r.string()?));
        }
        if !r.0.is_empty() {
            bail!("WRP1: {} trailing unread payload bytes", r.0.len());
        }
        Ok(Self {
            shader_hash,
            pipeline_name,
            frame,
            dispatch,
            dxil,
            user_data_dwords,
            bindings,
            meta,
        })
    }

    pub fn write_to_file(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = self.encode();
        let tmp = path.with_extension("wrp1.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.flush()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn read_from_file(path: &Path) -> Result<Self> {
        let data = std::fs::read(path).with_context(|| format!("read replay bundle {}", path.display()))?;
        Self::decode(&data).with_context(|| format!("decode replay bundle {}", path.display()))
    }
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_bytes(out, s.as_bytes());
}

fn write_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.0.len() < n {
            bail!("WRP1: unexpected EOF (need {n}, have {})", self.0.len());
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(arr))
    }

    fn u64(&mut self) -> Result<u64> {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(arr))
    }

    fn bytes(&mut self) -> Result<Vec<u8>> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn string(&mut self) -> Result<String> {
        let bytes = self.bytes()?;
        String::from_utf8(bytes).map_err(|e| anyhow::anyhow!("WRP1: invalid UTF-8 string: {e}"))
    }
}

// ----------------------------------------------------------------------------
// Runtime capture hook (zero cost when LARP_REPLAY_CAPTURE is unset)

struct CaptureConfig {
    dir: PathBuf,
    prefixes: Vec<String>,
    min_frame: u64,
    max_captures: u32,
}

fn parse_hash_prefixes(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else { return Vec::new() };
    raw.split(',')
        .map(|s| s.trim().trim_start_matches("0x").to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s.len() <= 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect()
}

fn hash_matches(hash: &str, prefixes: &[String]) -> bool {
    if prefixes.is_empty() {
        return true;
    }
    prefixes
        .iter()
        .any(|p| hash.len() >= p.len() && hash[..p.len()].eq_ignore_ascii_case(p))
}

fn capture_config() -> Option<&'static CaptureConfig> {
    static CFG: OnceLock<Option<CaptureConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let dir = std::env::var_os("LARP_REPLAY_CAPTURE").filter(|v| !v.is_empty())?;
        let prefixes = parse_hash_prefixes(std::env::var("LARP_REPLAY_HASH").ok().as_deref());
        let min_frame = std::env::var("LARP_REPLAY_FRAME")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let max_captures = std::env::var("LARP_REPLAY_MAX")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(8)
            .max(1);
        tracing::info!(
            dir = %PathBuf::from(&dir).display(),
            ?prefixes,
            min_frame,
            max_captures,
            "replay lab: capture enabled (LARP_REPLAY_CAPTURE)"
        );
        Some(CaptureConfig {
            dir: PathBuf::from(dir),
            prefixes,
            min_frame,
            max_captures,
        })
    })
    .as_ref()
}

/// Fast single-check gate for `draw.rs`.
#[inline(always)]
pub(crate) fn capture_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    if let Some(&on) = ON.get() {
        return on;
    }
    *ON.get_or_init(|| capture_config().is_some())
}

static CAPTURED_COUNT: AtomicU32 = AtomicU32::new(0);
static CAPTURED_HASHES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static WRITER_TX: OnceLock<mpsc::Sender<(PathBuf, CaptureBundle)>> = OnceLock::new();

fn enqueue_write(path: PathBuf, bundle: CaptureBundle) {
    let tx = WRITER_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(PathBuf, CaptureBundle)>();
        let _ = std::thread::Builder::new()
            .name("whiskey-replay-writer".to_owned())
            .spawn(move || {
                while let Ok((path, bundle)) = rx.recv() {
                    match bundle.write_to_file(&path) {
                        Ok(()) => tracing::info!(
                            hash = %bundle.shader_hash,
                            path = %path.display(),
                            dispatch = ?bundle.dispatch,
                            bindings = bundle.bindings.len(),
                            "replay lab: wrote WRP1 capture bundle"
                        ),
                        Err(e) => tracing::warn!(
                            hash = %bundle.shader_hash,
                            path = %path.display(),
                            error = %e,
                            "replay lab: failed to write WRP1 capture bundle"
                        ),
                    }
                }
            });
        tx
    });
    let _ = tx.send((path, bundle));
}

/// Captures one matching compute dispatch into a `.wrp1` bundle when
/// `LARP_REPLAY_CAPTURE` is configured.
pub(crate) fn maybe_capture_dispatch(
    p: &HostPipeline,
    dispatch: [u32; 3],
    collect_user_data: impl FnOnce() -> Vec<u32>,
    collect_bindings: impl FnOnce() -> Vec<CapturedBinding>,
) {
    let Some(cfg) = capture_config() else {
        return;
    };
    if CAPTURED_COUNT.load(Ordering::Relaxed) >= cfg.max_captures {
        return;
    }
    let frame = crate::queue::presented();
    if frame < cfg.min_frame {
        return;
    }
    let Some(stage) = p.stages.first() else {
        return;
    };
    let hash = stage.shader.hash.as_str();
    if !hash_matches(hash, &cfg.prefixes) {
        return;
    }
    {
        let mut seen = CAPTURED_HASHES
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !seen.insert(hash.to_owned()) {
            return;
        }
    }
    let seq = CAPTURED_COUNT.fetch_add(1, Ordering::Relaxed);
    if seq >= cfg.max_captures {
        return;
    }
    let Some(dxil) = stage.shader.dxil_bytes_for(stage.quad, stage.fallback, stage.lean) else {
        tracing::warn!(hash, "replay lab: skipping capture, DXIL bytes unavailable");
        return;
    };
    let translated = stage.translated();
    let mut meta = Vec::new();
    // The live collector currently observes CPU-side constants and raw
    // ranges. Never pass them off as GPU-produced textures or UAV results.
    meta.push(("capture_scope".into(), "cpu-inputs".into()));
    meta.push(("replaced".to_owned(), translated.replaced.to_string()));
    meta.push(("promoted_cbvs".to_owned(), translated.host.promoted_cbvs.len().to_string()));
    meta.push(("promoted_srvs".to_owned(), translated.host.promoted_srvs.len().to_string()));
    meta.push(("promoted_table_srvs".to_owned(), translated.host.promoted_table_srvs.len().to_string()));
    meta.push(("promoted_table_uavs".to_owned(), translated.host.promoted_table_uavs.len().to_string()));
    let bundle = CaptureBundle {
        shader_hash: hash.to_owned(),
        pipeline_name: p.name.to_string(),
        frame,
        dispatch,
        dxil: dxil.to_vec(),
        user_data_dwords: collect_user_data(),
        bindings: collect_bindings(),
        meta,
    };
    let filename = format!("{hash}_f{frame}_{seq}.wrp1");
    enqueue_write(cfg.dir.join(filename), bundle);
}

// ----------------------------------------------------------------------------
// Validation & Timing Analysis

/// Exact byte / BLAKE3 / IEEE-754 f32 ULP comparison between two output buffers.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationReport {
    pub exact_match: bool,
    pub within_ulp: bool,
    pub bytes_compared: usize,
    pub mismatch_dwords: usize,
    pub first_mismatch_dword: Option<usize>,
    pub max_ulp: u32,
    pub max_abs_diff: f32,
    pub nan_mismatches: usize,
    pub inf_mismatches: usize,
    pub baseline_blake3: [u8; 32],
    pub candidate_blake3: [u8; 32],
}

/// Maps IEEE-754 `f32` onto a monotonic signed integer space where adjacent
/// representable finite floats differ by 1 ULP and `-0.0` maps equal to `+0.0`.
#[inline]
pub fn f32_to_ordered_i32(x: f32) -> i32 {
    if x == 0.0 {
        return 0;
    }
    let bits = x.to_bits() as i32;
    if bits < 0 {
        i32::MIN.wrapping_sub(bits)
    } else {
        bits
    }
}

/// Exact ULP distance between two finite `f32` values (`+0.0` and `-0.0` have distance 0).
#[inline]
pub fn f32_ulp_distance(a: f32, b: f32) -> u32 {
    let oa = f32_to_ordered_i32(a) as i64;
    let ob = f32_to_ordered_i32(b) as i64;
    (oa - ob).unsigned_abs().min(u32::MAX as u64) as u32
}

/// Compares `baseline` and `candidate` output buffers with `ulp_tol` tolerance.
pub fn compare_buffers(baseline: &[u8], candidate: &[u8], ulp_tol: u32) -> ValidationReport {
    let baseline_blake3 = *blake3::hash(baseline).as_bytes();
    let candidate_blake3 = *blake3::hash(candidate).as_bytes();
    if baseline == candidate {
        return ValidationReport {
            exact_match: true,
            within_ulp: true,
            bytes_compared: baseline.len(),
            mismatch_dwords: 0,
            first_mismatch_dword: None,
            max_ulp: 0,
            max_abs_diff: 0.0,
            nan_mismatches: 0,
            inf_mismatches: 0,
            baseline_blake3,
            candidate_blake3,
        };
    }
    if baseline.len() != candidate.len() {
        return ValidationReport {
            exact_match: false,
            within_ulp: false,
            bytes_compared: baseline.len().min(candidate.len()),
            mismatch_dwords: baseline.len().abs_diff(candidate.len()).div_ceil(4),
            first_mismatch_dword: Some(baseline.len().min(candidate.len()) / 4),
            max_ulp: u32::MAX,
            max_abs_diff: f32::INFINITY,
            nan_mismatches: 0,
            inf_mismatches: 0,
            baseline_blake3,
            candidate_blake3,
        };
    }
    let mut mismatch_dwords = 0usize;
    let mut first_mismatch_dword = None;
    let mut max_ulp = 0u32;
    let mut max_abs_diff = 0.0f32;
    let mut nan_mismatches = 0usize;
    let mut inf_mismatches = 0usize;
    let mut all_within = true;

    for (idx, (ba, bb)) in baseline.chunks_exact(4).zip(candidate.chunks_exact(4)).enumerate() {
        let ua = u32::from_le_bytes([ba[0], ba[1], ba[2], ba[3]]);
        let ub = u32::from_le_bytes([bb[0], bb[1], bb[2], bb[3]]);
        if ua == ub {
            continue;
        }
        let fa = f32::from_bits(ua);
        let fb = f32::from_bits(ub);
        if fa.is_nan() && fb.is_nan() {
            continue;
        }
        if fa.is_nan() || fb.is_nan() {
            nan_mismatches += 1;
            mismatch_dwords += 1;
            first_mismatch_dword.get_or_insert(idx);
            all_within = false;
            max_ulp = u32::MAX;
            continue;
        }
        if fa.is_infinite() || fb.is_infinite() {
            if fa != fb {
                inf_mismatches += 1;
                mismatch_dwords += 1;
                first_mismatch_dword.get_or_insert(idx);
                all_within = false;
                max_ulp = u32::MAX;
            }
            continue;
        }
        let ulp = f32_ulp_distance(fa, fb);
        let diff = (fa - fb).abs();
        max_ulp = max_ulp.max(ulp);
        max_abs_diff = max_abs_diff.max(diff);
        if ulp > ulp_tol {
            mismatch_dwords += 1;
            first_mismatch_dword.get_or_insert(idx);
            all_within = false;
        }
    }
    // Check any trailing sub-dword bytes strictly.
    let rem = baseline.len() % 4;
    if rem != 0 && baseline[baseline.len() - rem..] != candidate[candidate.len() - rem..] {
        mismatch_dwords += 1;
        first_mismatch_dword.get_or_insert(baseline.len() / 4);
        all_within = false;
    }

    ValidationReport {
        exact_match: false,
        within_ulp: all_within,
        bytes_compared: baseline.len(),
        mismatch_dwords,
        first_mismatch_dword,
        max_ulp,
        max_abs_diff,
        nan_mismatches,
        inf_mismatches,
        baseline_blake3,
        candidate_blake3,
    }
}

/// Summary statistics for GPU timestamp samples (in microseconds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimingStats {
    pub iters: usize,
    pub min_us: f64,
    pub p10_us: f64,
    pub median_us: f64,
    pub mean_us: f64,
    pub p90_us: f64,
    pub max_us: f64,
}

impl TimingStats {
    pub fn from_us_samples(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        let pct = |p: f64| -> f64 {
            let idx = ((n - 1) as f64 * p).round() as usize;
            sorted[idx.min(n - 1)]
        };
        let sum: f64 = sorted.iter().sum();
        Some(Self {
            iters: n,
            min_us: sorted[0],
            p10_us: pct(0.10),
            median_us: pct(0.50),
            mean_us: sum / n as f64,
            p90_us: pct(0.90),
            max_us: sorted[n - 1],
        })
    }
}

/// Paired A/B delta summary between baseline and candidate GPU timings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PairedDelta {
    pub baseline_median_us: f64,
    pub candidate_median_us: f64,
    /// Negative means candidate is faster.
    pub delta_us: f64,
    /// Positive means candidate is faster (% time saved).
    pub saved_pct: f64,
}

impl PairedDelta {
    pub fn compute(baseline: TimingStats, candidate: TimingStats) -> Self {
        let delta_us = candidate.median_us - baseline.median_us;
        let saved_pct = if baseline.median_us > 0.0 {
            (-delta_us / baseline.median_us) * 100.0
        } else {
            0.0
        };
        Self {
            baseline_median_us: baseline.median_us,
            candidate_median_us: candidate.median_us,
            delta_us,
            saved_pct,
        }
    }
}

// ----------------------------------------------------------------------------
// Standalone Offline D3D12 Replay Runner

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayQueue {
    Direct,
    Compute,
}

#[derive(Debug, Clone)]
pub struct ReplayOptions {
    pub bundle_path: PathBuf,
    pub override_dxil: Option<PathBuf>,
    pub iters: u32,
    pub warmup: u32,
    pub ulp_tol: u32,
    pub queue: ReplayQueue,
    pub paired: bool,
    pub inspect_only: bool,
    pub json_out: Option<PathBuf>,
}

/// Human-readable CPU-only inspection summary of a `.wrp1` bundle (no GPU needed).
pub fn inspect_summary(bundle: &CaptureBundle) -> String {
    let mut s = String::new();
    let dxil_hash = blake3::hash(&bundle.dxil);
    s.push_str(&format!("WRP1 bundle: shader={}\n", bundle.shader_hash));
    s.push_str(&format!("  pipeline : {}\n", bundle.pipeline_name));
    s.push_str(&format!("  frame    : {}\n", bundle.frame));
    s.push_str(&format!(
        "  dispatch : {}x{}x{}\n",
        bundle.dispatch[0], bundle.dispatch[1], bundle.dispatch[2]
    ));
    s.push_str(&format!(
        "  dxil     : {} bytes (blake3={})\n",
        bundle.dxil.len(),
        dxil_hash.to_hex()
    ));
    s.push_str(&format!("  user_data: {} dwords\n", bundle.user_data_dwords.len()));
    s.push_str(&format!("  bindings : {}\n", bundle.bindings.len()));
    for (i, b) in bundle.bindings.iter().enumerate() {
        s.push_str(&format!(
            "    [{i}] {} reg={} space={} off={} len={} init={}B exp={}\n",
            b.kind.as_str(),
            b.register,
            b.space,
            b.byte_offset,
            b.byte_len,
            b.initial_bytes.len(),
            b.expected_bytes.as_ref().map_or(0, Vec::len),
        ));
    }
    for (k, v) in &bundle.meta {
        s.push_str(&format!("  meta.{k} = {v}\n"));
    }
    s
}

// Root-only replay uses one root descriptor per resource. A descriptor
// table cannot be rebound as a root VA without losing its format and bounds.
fn executable(bundle: &CaptureBundle) -> Result<()> {
    if bundle.meta.iter().any(|(k, v)| k == "capture_scope" && v != "complete") {
        bail!("WRP1 contains CPU inputs only. Missing GPU descriptors/outputs. Use --inspect");
    }
    if !bundle.bindings.iter().any(|b| b.kind.is_uav()) {
        bail!("WRP1 has no output bindings to compare");
    }
    if bundle.dispatch.iter().any(|&n| !(1..=65535).contains(&n))
        || bundle.user_data_dwords.len() + 2 * bundle.bindings.len() > 64 {
        bail!("invalid replay grid or root budget");
    }
    for b in &bundle.bindings {
        if matches!(b.kind, BindingKind::TableSrv | BindingKind::TableUav) {
            bail!("WRP1 lacks typed descriptor-table view information");
        }
        if b.byte_offset != 0 || b.byte_len == 0 || b.byte_len > MAX_SNAPSHOT_BYTES as u64
            || b.byte_len != b.initial_bytes.len() as u64 {
            bail!("incomplete or offset WRP1 binding at register {}", b.register);
        }
        if let Some(expected) = &b.expected_bytes
            && (expected.len() != b.initial_bytes.len()
                || blake3::hash(expected).as_bytes() != &b.expected_blake3) {
            bail!("WRP1 expected output length or digest mismatch");
        }
    }
    Ok(())
}

// Without a positive format declaration, UAV payloads can contain
// integers, packed flags, NaNs and counters. These always require all bits.
fn output_tolerance(bundle: &CaptureBundle, idx: usize, requested: u32) -> u32 {
    let key = format!("output_f32_{idx}");
    if bundle.meta.iter().any(|(k, v)| k == &key && v == "1") { requested.min(2) } else { 0 }
}

/// CLI entrypoint for `whiskey replay`.
pub fn cli_run(opts: &ReplayOptions) -> Result<()> {
    let bundle = CaptureBundle::read_from_file(&opts.bundle_path)?;
    if opts.inspect_only {
        print!("{}", inspect_summary(&bundle));
        return Ok(());
    }
    executable(&bundle)?;
    if opts.paired && opts.override_dxil.is_none() {
        bail!("--paired requires --override-dxil");
    }
    if !(1..=10000).contains(&opts.iters) || opts.warmup > 10000 {
        bail!("invalid iteration count");
    }
    let override_bytes = match &opts.override_dxil {
        Some(path) => Some(std::fs::read(path).with_context(|| format!("read override DXIL {}", path.display()))?),
        None => None,
    };
    let report = run_d3d12_replay(&bundle, override_bytes.as_deref(), opts)?;
    println!("{report}");
    if let Some(json_path) = &opts.json_out {
        std::fs::write(json_path, report.as_bytes())
            .with_context(|| format!("write replay report {}", json_path.display()))?;
    }
    Ok(())
}

fn create_buffer(
    device: &ID3D12Device,
    heap_type: D3D12_HEAP_TYPE,
    bytes: u64,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource> {
    let props = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: bytes.max(256).next_multiple_of(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: plain D3D12 committed buffer creation with valid descriptors.
    unsafe {
        device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, initial_state, None, &mut res)?;
    }
    res.context("CreateCommittedResource returned null")
}

fn build_replay_root_signature(device: &ID3D12Device, bundle: &CaptureBundle) -> Result<ID3D12RootSignature> {
    let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
    if !bundle.user_data_dwords.is_empty() {
        params.push(D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: bundle.user_data_dwords.len() as u32,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
    }
    for b in &bundle.bindings {
        let param_type = match b.kind {
            BindingKind::RootCbv | BindingKind::PromotedCbv => D3D12_ROOT_PARAMETER_TYPE_CBV,
            BindingKind::RootSrv | BindingKind::PromotedSrv | BindingKind::TableSrv => D3D12_ROOT_PARAMETER_TYPE_SRV,
            BindingKind::RootUav | BindingKind::TableUav => D3D12_ROOT_PARAMETER_TYPE_UAV,
        };
        params.push(D3D12_ROOT_PARAMETER1 {
            ParameterType: param_type,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: b.register,
                    RegisterSpace: b.space,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
    }
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: if params.is_empty() {
                    std::ptr::null()
                } else {
                    params.as_ptr()
                },
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
            },
        },
    };
    let mut blob: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    // SAFETY: valid versioned root signature descriptor.
    unsafe {
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut err)) {
            let msg = err
                .map(|b| {
                    let s = std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize());
                    String::from_utf8_lossy(s).into_owned()
                })
                .unwrap_or_default();
            bail!("D3D12SerializeVersionedRootSignature failed ({e}): {msg}");
        }
        let blob = blob.context("root signature blob was null")?;
        let slice = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        let rs: ID3D12RootSignature = device.CreateRootSignature(0, slice)?;
        Ok(rs)
    }
}

fn create_compute_pso(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    dxil: &[u8],
) -> Result<ID3D12PipelineState> {
    let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: dxil.as_ptr().cast(),
            BytecodeLength: dxil.len(),
        },
        NodeMask: 0,
        CachedPSO: D3D12_CACHED_PIPELINE_STATE::default(),
        Flags: D3D12_PIPELINE_STATE_FLAG_NONE,
    };
    // SAFETY: valid compute pipeline state description; root signature dropped cleanly after call.
    let res = unsafe { device.CreateComputePipelineState(&desc) };
    let mut desc = desc;
    // SAFETY: release our ManuallyDrop clone of `root`.
    unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
    res.context("CreateComputePipelineState failed")
}

fn run_d3d12_replay(
    bundle: &CaptureBundle,
    override_dxil: Option<&[u8]>,
    opts: &ReplayOptions,
) -> Result<String> {
    // SAFETY: isolated standalone D3D12 device initialization for offline replay.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let mut chosen_adapter = None;
        let mut adapter_name = String::from("default");
        for idx in 0..16 {
            let Ok(adapter) = factory.EnumAdapters1(idx) else { break };
            let desc = adapter.GetDesc1()?;
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
            adapter_name = String::from_utf16_lossy(&desc.Description[..end]);
            chosen_adapter = Some(adapter);
            break;
        }
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(
            chosen_adapter.as_ref().map(|a| a.cast::<windows::core::IUnknown>().unwrap()).as_ref(),
            windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0,
            &mut device,
        )?;
        let device = device.context("D3D12CreateDevice returned null")?;
        let list_type = match opts.queue {
            ReplayQueue::Direct => D3D12_COMMAND_LIST_TYPE_DIRECT,
            ReplayQueue::Compute => D3D12_COMMAND_LIST_TYPE_COMPUTE,
        };
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: list_type,
            ..Default::default()
        })?;
        let freq = queue.GetTimestampFrequency()?;
        let root = build_replay_root_signature(&device, bundle)?;
        let base_pso = create_compute_pso(&device, &root, &bundle.dxil)?;
        let cand_pso = match override_dxil {
            Some(bytes) => Some(create_compute_pso(&device, &root, bytes)?),
            None => None,
        };

        // Upload & default buffers for every captured binding.
        let mut uploads = Vec::with_capacity(bundle.bindings.len());
        let mut gpu_bufs = Vec::with_capacity(bundle.bindings.len());
        let mut readbacks = Vec::new();
        for (i, b) in bundle.bindings.iter().enumerate() {
            let size = b.initial_bytes.len().max(b.byte_len as usize).max(256) as u64;
            let up = create_buffer(
                &device,
                D3D12_HEAP_TYPE_UPLOAD,
                size,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            if !b.initial_bytes.is_empty() {
                let mut ptr = std::ptr::null_mut();
                up.Map(0, None, Some(&mut ptr))?;
                std::ptr::write_bytes(ptr.cast::<u8>(), 0, size as usize);
                std::ptr::copy_nonoverlapping(b.initial_bytes.as_ptr(), ptr.cast::<u8>(), b.initial_bytes.len());
                up.Unmap(0, None);
            }
            let flags = if b.kind.is_uav() {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            };
            let gpu = create_buffer(
                &device,
                D3D12_HEAP_TYPE_DEFAULT,
                size,
                flags,
                D3D12_RESOURCE_STATE_COMMON,
            )?;
            if b.kind.is_uav() {
                let rb = create_buffer(
                    &device,
                    D3D12_HEAP_TYPE_READBACK,
                    size,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )?;
                readbacks.push((i, rb, b.initial_bytes.len().max(b.byte_len as usize)));
            }
            uploads.push(up);
            gpu_bufs.push(gpu);
        }

        let total_iters = opts.iters.max(1);
        let query_count = total_iters * 2;
        let mut qheap: Option<ID3D12QueryHeap> = None;
        device.CreateQueryHeap(
            &D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: query_count,
                NodeMask: 0,
            },
            &mut qheap,
        )?;
        let qheap = qheap.context("CreateQueryHeap returned null")?;
        let qbuf = create_buffer(
            &device,
            D3D12_HEAP_TYPE_READBACK,
            u64::from(query_count) * 8,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;

        let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(list_type)?;
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, list_type, &alloc, None)?;
        list.Close()?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let mut fence_val = 0u64;

        let mut run_pass = |pso: &ID3D12PipelineState| -> Result<(TimingStats, Vec<Vec<u8>>)> {
            alloc.Reset()?;
            list.Reset(&alloc, Some(pso))?;
            // Buffers start in COMMON and decay back to it at completion
            // of each ExecuteCommandLists. Within this one list every write
            // needs an explicit transition, including the reset between runs.
            for ((gpu, up), b) in gpu_bufs.iter().zip(&uploads).zip(&bundle.bindings) {
                if !b.kind.is_uav() {
                    list.CopyResource(gpu, up);
                    let read = if b.kind.is_cbv() { D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER }
                               else { D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE };
                    list.ResourceBarrier(&[crate::host::transition(gpu, D3D12_RESOURCE_STATE_COPY_DEST, read)]);
                }
            }

            list.SetComputeRootSignature(&root);
            let mut param_idx = 0u32;
            if !bundle.user_data_dwords.is_empty() {
                list.SetComputeRoot32BitConstants(
                    param_idx,
                    bundle.user_data_dwords.len() as u32,
                    bundle.user_data_dwords.as_ptr().cast(),
                    0,
                );
                param_idx += 1;
            }
            for (b, gpu) in bundle.bindings.iter().zip(&gpu_bufs) {
                let va = gpu.GetGPUVirtualAddress();
                match b.kind {
                    BindingKind::RootCbv | BindingKind::PromotedCbv => {
                        list.SetComputeRootConstantBufferView(param_idx, va);
                    }
                    BindingKind::RootSrv | BindingKind::PromotedSrv | BindingKind::TableSrv => {
                        list.SetComputeRootShaderResourceView(param_idx, va);
                    }
                    BindingKind::RootUav | BindingKind::TableUav => {
                        list.SetComputeRootUnorderedAccessView(param_idx, va);
                    }
                }
                param_idx += 1;
            }

            let [gx, gy, gz] = bundle.dispatch;
            for iteration in 0..opts.warmup + total_iters {
                for (idx, _, _) in &readbacks {
                    let gpu = &gpu_bufs[*idx];
                    if iteration != 0 {
                        list.ResourceBarrier(&[crate::host::transition(gpu,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST)]);
                    }
                    list.CopyResource(gpu, &uploads[*idx]);
                    list.ResourceBarrier(&[crate::host::transition(gpu,
                        D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                }
                let timed = iteration.checked_sub(opts.warmup);
                if let Some(i) = timed { list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, i * 2); }
                list.Dispatch(gx, gy, gz);
                if let Some(i) = timed { list.EndQuery(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, i * 2 + 1); }
            }
            list.ResolveQueryData(&qheap, D3D12_QUERY_TYPE_TIMESTAMP, 0, query_count, &qbuf, 0);
            for (idx, rb, _) in &readbacks {
                list.ResourceBarrier(&[crate::host::transition(&gpu_bufs[*idx],
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.CopyResource(rb, &gpu_bufs[*idx]);
            }
            list.Close()?;
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>()?)]);
            fence_val += 1;
            queue.Signal(&fence, fence_val)?;
            if fence.GetCompletedValue() < fence_val {
                fence.SetEventOnCompletion(fence_val, event)?;
                WaitForSingleObject(event, INFINITE);
            }
            device.GetDeviceRemovedReason()?;
            let mut ptr = std::ptr::null_mut();
            qbuf.Map(0, None, Some(&mut ptr))?;
            let stamps = std::slice::from_raw_parts(ptr.cast::<u64>(), query_count as usize);
            let mut samples = Vec::with_capacity(total_iters as usize);
            for pair in stamps.chunks_exact(2) {
                let ticks = pair[1].saturating_sub(pair[0]);
                samples.push((ticks as f64) * 1_000_000.0 / (freq as f64));
            }
            qbuf.Unmap(0, None);

            let mut outputs = Vec::with_capacity(readbacks.len());
            for (_, rb, len) in &readbacks {
                let mut rptr = std::ptr::null_mut();
                rb.Map(0, None, Some(&mut rptr))?;
                let bytes = std::slice::from_raw_parts(rptr.cast::<u8>(), *len).to_vec();
                rb.Unmap(0, None);
                outputs.push(bytes);
            }
            let stats = TimingStats::from_us_samples(&samples).context("no timing samples collected")?;
            Ok((stats, outputs))
        };

        let (base_stats, base_outs) = run_pass(&base_pso)?;
        for ((idx, _, _), output) in readbacks.iter().zip(&base_outs) {
            let b = &bundle.bindings[*idx];
            if (b.expected_bytes.is_some() || b.expected_blake3 != [0; 32])
                && blake3::hash(output).as_bytes() != &b.expected_blake3 {
                bail!("baseline output at register {} differs from captured digest", b.register);
            }
        }
        let mut json = format!(
            "{{\n  \"shader_hash\": \"{}\",\n  \"adapter\": \"{}\",\n  \"dispatch\": [{}, {}, {}],\n  \"freq_hz\": {},\n  \"baseline\": {{\"iters\": {}, \"min_us\": {:.3}, \"p10_us\": {:.3}, \"median_us\": {:.3}, \"mean_us\": {:.3}, \"p90_us\": {:.3}, \"max_us\": {:.3}}}",
            bundle.shader_hash,
            adapter_name.replace('"', "'"),
            bundle.dispatch[0],
            bundle.dispatch[1],
            bundle.dispatch[2],
            freq,
            base_stats.iters,
            base_stats.min_us,
            base_stats.p10_us,
            base_stats.median_us,
            base_stats.mean_us,
            base_stats.p90_us,
            base_stats.max_us,
        );

        if let Some(c_pso) = &cand_pso {
            let (cand_stats, cand_outs) = run_pass(c_pso)?;
            let mut all_valid = true;
            let mut max_ulp = 0u32;
            let mut mismatch_dwords = 0usize;
            for ((idx, _, _), (b_out, c_out)) in readbacks.iter().zip(base_outs.iter().zip(&cand_outs)) {
                let tol = output_tolerance(bundle, *idx, opts.ulp_tol);
                let v = compare_buffers(b_out, c_out, tol);
                all_valid &= if tol == 0 { v.exact_match } else { v.within_ulp };
                max_ulp = max_ulp.max(v.max_ulp);
                mismatch_dwords += v.mismatch_dwords;
            }
            let delta = PairedDelta::compute(base_stats, cand_stats);
            json.push_str(&format!(
                ",\n  \"candidate\": {{\"iters\": {}, \"min_us\": {:.3}, \"p10_us\": {:.3}, \"median_us\": {:.3}, \"mean_us\": {:.3}, \"p90_us\": {:.3}, \"max_us\": {:.3}}}",
                cand_stats.iters,
                cand_stats.min_us,
                cand_stats.p10_us,
                cand_stats.median_us,
                cand_stats.mean_us,
                cand_stats.p90_us,
                cand_stats.max_us,
            ));
            json.push_str(&format!(
                ",\n  \"validation\": {{\"valid\": {}, \"ulp_tol\": {}, \"max_ulp\": {}, \"mismatch_dwords\": {}}}",
                all_valid, opts.ulp_tol, max_ulp, mismatch_dwords
            ));
            json.push_str(&format!(
                ",\n  \"delta\": {{\"delta_us\": {:.3}, \"saved_pct\": {:.2}}}",
                delta.delta_us, delta.saved_pct
            ));
            if !all_valid {
                bail!("replay validation failed: mismatch_dwords={mismatch_dwords}, max_ulp={max_ulp}, requested_float_tolerance={} (untyped data must match exactly)", opts.ulp_tol);
            }
        }
        json.push_str("\n}");
        let _ = windows::Win32::Foundation::CloseHandle(event);
        Ok(json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bundle() -> CaptureBundle {
        let init = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        let exp = vec![9u8, 10, 11, 12, 13, 14, 15, 16];
        let hash = *blake3::hash(&exp).as_bytes();
        CaptureBundle {
            shader_hash: "5cf00dc39042edaf".to_owned(),
            pipeline_name: "compute 5cf00dc39042edaf".to_owned(),
            frame: 120,
            dispatch: [240, 135, 1],
            dxil: b"DXBC\x00\x01\x02\x03test-dxil".to_vec(),
            user_data_dwords: vec![0x11223344, 0x55667788, 0, 1],
            bindings: vec![
                CapturedBinding {
                    kind: BindingKind::PromotedCbv,
                    register: 128,
                    space: 1,
                    byte_offset: 0,
                    byte_len: 8,
                    initial_bytes: init.clone(),
                    expected_bytes: None,
                    expected_blake3: [0u8; 32],
                },
                CapturedBinding {
                    kind: BindingKind::RootUav,
                    register: 0,
                    space: 2,
                    byte_offset: 64,
                    byte_len: 8,
                    initial_bytes: init,
                    expected_bytes: Some(exp),
                    expected_blake3: hash,
                },
            ],
            meta: vec![("replaced".to_owned(), "false".to_owned())],
        }
    }

    #[test]
    fn incomplete_replays_cannot_report_equivalence() {
        let mut bundle = sample_bundle();
        assert_eq!(output_tolerance(&bundle, 1, 2), 0);
        bundle.meta.push(("output_f32_1".into(), "1".into()));
        assert_eq!(output_tolerance(&bundle, 1, 99), 2);
        assert!(executable(&bundle).is_err());
        bundle.bindings[1].byte_offset = 0;
        executable(&bundle).unwrap();
        bundle.bindings[1].expected_blake3[0] ^= 1;
        assert!(executable(&bundle).is_err());
        bundle.bindings.retain(|b| !b.kind.is_uav());
        assert!(executable(&bundle).is_err());
        let mut bundle = sample_bundle();
        bundle.meta.push(("capture_scope".into(), "cpu-inputs".into()));
        assert!(executable(&bundle).is_err());
    }

    #[test]
    fn wrp1_roundtrip_and_corruption_detection() {
        let bundle = sample_bundle();
        let encoded = bundle.encode();
        let decoded = CaptureBundle::decode(&encoded).expect("valid WRP1 decodes cleanly");
        assert_eq!(bundle, decoded);

        let mut corrupted = encoded.clone();
        corrupted[20] ^= 0xFF;
        assert!(CaptureBundle::decode(&corrupted).is_err());

        let truncated = &encoded[..encoded.len() - 5];
        assert!(CaptureBundle::decode(truncated).is_err());
    }

    #[test]
    fn ulp_comparator_handles_signed_zero_tolerance_and_nans() {
        let a: Vec<u8> = [0.0f32, 1.0f32, f32::NAN, 2.0f32]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let b: Vec<u8> = [
            -0.0f32,
            f32::from_bits(1.0f32.to_bits() + 2),
            f32::from_bits(0x7fc0_1234),
            2.0f32,
        ]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
        let strict = compare_buffers(&a, &b, 0);
        assert!(!strict.exact_match);
        assert!(!strict.within_ulp);
        assert_eq!(strict.max_ulp, 2);
        assert_eq!(strict.mismatch_dwords, 1);
        assert_eq!(strict.first_mismatch_dword, Some(1));

        let tol2 = compare_buffers(&a, &b, 2);
        assert!(tol2.within_ulp);
        assert_eq!(tol2.mismatch_dwords, 0);
        assert_eq!(tol2.nan_mismatches, 0);

        let c: Vec<u8> = [0.0f32, 1.0f32, 0.5f32, 2.0f32]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let nan_diff = compare_buffers(&a, &c, 4);
        assert!(!nan_diff.within_ulp);
        assert_eq!(nan_diff.nan_mismatches, 1);
    }

    #[test]
    fn timing_stats_and_paired_delta_math() {
        let base = TimingStats::from_us_samples(&[820.0, 800.0, 810.0, 805.0, 850.0]).unwrap();
        let cand = TimingStats::from_us_samples(&[650.0, 640.0, 645.0, 660.0, 635.0]).unwrap();
        assert_eq!(base.median_us, 810.0);
        assert_eq!(cand.median_us, 645.0);
        let d = PairedDelta::compute(base, cand);
        assert!((d.delta_us - (-165.0)).abs() < 1e-6);
        assert!((d.saved_pct - (165.0 / 810.0 * 100.0)).abs() < 1e-6);
    }

    #[test]
    fn hash_prefix_parsing_and_matching() {
        let prefixes = parse_hash_prefixes(Some("0x5cf00dc3, 922E1D0E , invalid!hash, "));
        assert_eq!(prefixes, vec!["5cf00dc3", "922e1d0e"]);
        assert!(hash_matches("5cf00dc39042edaf", &prefixes));
        assert!(hash_matches("922e1d0ee1e19a85", &prefixes));
        assert!(!hash_matches("34fb51b8a0312e82", &prefixes));
        assert!(hash_matches("34fb51b8a0312e82", &[]));
    }

    #[test]
    fn inspect_summary_includes_key_fields_without_gpu() {
        let summary = inspect_summary(&sample_bundle());
        assert!(summary.contains("5cf00dc39042edaf"));
        assert!(summary.contains("240x135x1"));
        assert!(summary.contains("promoted-cbv"));
        assert!(summary.contains("root-uav"));
    }
}
