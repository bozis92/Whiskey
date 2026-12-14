//! Xbox Series shaders to host shaders.
//!
//! An Xbox Series shader is a standard DXBC container ([`dxbc`]). Its `DXIL`
//! part ([`dxil`]) may carry Xbox additions around the LLVM bitcode: an
//! `XDAT` table before it indexing blobs after it, among them `xbop`
//! (compiler options) and the zlib-compressed GFX10 code. The bitcode may use
//! console-only intrinsics, so the GFX10 code is translated in general.

pub mod bvh;
pub mod dxbc;
pub mod dxil;
pub mod emit;
pub mod gfx10;
pub mod io;
pub mod ir;
pub mod native;
pub mod resource;
pub mod spill;
pub mod structure;

pub use dxbc::{Container, FourCC, Part};
pub use dxil::{DxilProgram, ShaderKind, XboxExtras};
pub use native::{
    HwStage, NativeProgram, ResourceType, RootParam, RootType, UsedResource, native_programs,
};

// Adapted from hodenbaer's #1505 (bbc4959765855a2c1938f800e5d4c37eae6aa3af).
/// Pipeline workers catch translation panics and reuse the thread. Restore
/// each temporary mode on unwind too, before another shader can inherit it.
fn with_translation_setting<T: Copy + 'static, R>(
    key: &'static std::thread::LocalKey<std::cell::Cell<T>>,
    value: T,
    f: impl FnOnce() -> R,
) -> R {
    struct Restore<'a, T: Copy>(&'a std::cell::Cell<T>, T);
    impl<T: Copy> Drop for Restore<'_, T> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }

    key.with(|cell| {
        let _restore = Restore(cell, cell.replace(value));
        f()
    })
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ShaderError {
    #[error("not a DXBC container")]
    NotDxbc,
    #[error("malformed shader: {0}")]
    Malformed(&'static str),
    #[error("GFX10 code at {offset:#x}: {reason}")]
    Isa { offset: usize, reason: &'static str },
    /// Valid code the translator cannot handle yet: an opcode name or a construct.
    #[error("GFX10 code at {offset:#x}: {what} is not supported")]
    Unsupported { offset: usize, what: &'static str },
}

/// The translator's own sources, by which translations kept on disk tell
/// whether this translator made them (`larp-gpu` `shader_cache`): a
/// rebuild that changed no file here keeps them (the fork larp-amd,
/// 4436f8f1). Every source file of the crate but the data files of the
/// rules by hash (`emit/by_hash/*.rs` and `emit/sites/table.rs`, the
/// tables read by the code of `emit::by_hash` and `emit::sites`): each
/// translation is kept by what of them applies to its program instead
/// ([`emit::rules_for`]).
pub fn sources() -> &'static [&'static str] {
    &[
        include_str!("bvh.rs"),
        include_str!("dxbc.rs"),
        include_str!("dxil.rs"),
        include_str!("emit/abi.rs"),
        include_str!("emit/alike.rs"),
        include_str!("emit/bitcode.rs"),
        include_str!("emit/bitcode/loops.rs"),
        include_str!("emit/bitcode/opt.rs"),
        include_str!("emit/bitcode/opt/guarded.rs"),
        include_str!("emit/bitcode/opt/amd_branches.rs"),
        // A single-wave compute group with a divergent loop barrier can need
        // lane pairs even without an entry in the rules by hash.
        include_str!("emit/bitcode/pairs.rs"),
        include_str!("emit/by_hash.rs"),
        include_str!("emit/container.rs"),
        include_str!("emit/counted.rs"),
        include_str!("emit/f16native.rs"),
        include_str!("emit/halves.rs"),
        include_str!("emit/host.rs"),
        include_str!("emit/interphigh.rs"),
        include_str!("emit/intersect.rs"),
        include_str!("emit/lower.rs"),
        include_str!("emit/made.rs"),
        include_str!("emit/meshcounts.rs"),
        include_str!("emit/meshexact.rs"),
        include_str!("emit/mod.rs"),
        include_str!("emit/own_bits.rs"),
        include_str!("emit/postfx.rs"),
        include_str!("emit/rect.rs"),
        include_str!("emit/rayquery.rs"),
        include_str!("emit/sampler.rs"),
        include_str!("emit/shader.rs"),
        include_str!("emit/shader/nonuniform.rs"),
        include_str!("emit/sites.rs"),
        include_str!("emit/threading.rs"),
        include_str!("emit/validator.rs"),
        include_str!("emit/wave.rs"),
        include_str!("gfx10/fields.rs"),
        include_str!("gfx10/mod.rs"),
        include_str!("gfx10/opcodes.rs"),
        include_str!("gfx10/sp3.rs"),
        include_str!("io.rs"),
        include_str!("ir.rs"),
        include_str!("lib.rs"),
        include_str!("native.rs"),
        include_str!("resource.rs"),
        include_str!("spill.rs"),
        include_str!("structure.rs"),
    ]
}

/// The switches the translation of a shader reads (`LARP_...`): part of
/// what a kept translation was made with. The screen effect options
/// (`LARP_DEPTH_OF_FIELD`, `LARP_VIGNETTE`, `LARP_DARK_EDGES` and their `F10`
/// rows) are not among them: the translator reads none of them, `larp-gpu`'s
/// `shader_cache` takes them from the settings and keys only the programs they change
/// ([`emit::with_postfx_strips`]). Both caches include the effective
/// [`emit::shader_opt`] mask directly, so `LARP_AMD_FAST_FP` changes their
/// keys only through that mask.
pub const SWITCHES: &[&str] = &[
    "LARP_ABI_WIDE_LOADS",
    "LARP_NEXTGEN_CODEGEN",
    "LARP_EXACT_VIEW_ID",
    "LARP_EARLY_DEPTH_RECOVER",
    "LARP_WAVE32_INTRINSICS",
    "LARP_INPUT_CASTS",
    "LARP_JOINED_TABLES",
    "LARP_BUNDLE_SUBRANGES",
    "LARP_POOL_COMPACT",
    "LARP_PSO_WAKE",
    "LARP_UPLOAD_TAILS",
    "LARP_SPARSE_SLICE",
    "LARP_ADA_FEEDBACK",
    "LARP_LIGHTING_GATES",
    "LARP_WAVE_FAST_SKIP",
    "LARP_LOOP_LIGHTING_GATES",
    "LARP_PIXEL_WAVE_SKIP",
    "LARP_SHADER_SPECIALIZE_VARIANTS",
    "LARP_EXEC_EDGES",
    "LARP_HALF_INDEX",
    "LARP_MESH_THREAD_BOUNDS",
    "LARP_FORWARD_RAW_LANES",
    "LARP_MATERIAL_READS",
    "LARP_TWIN_STRIPS",
    "LARP_TRANSITION_RUNS",
    "LARP_FENCE_PATHS",
    "LARP_CUT_BATCH",
    "LARP_PASS_METADATA",
    "LARP_CUT_TRACE",
    "LARP_VRAM_TRIM",
    "LARP_POOL_PACK",
    "LARP_FG_COMPACT",
    "LARP_TWIN_SCRATCH",
    "LARP_BOUNDED_ROOT_BYTES",
    "LARP_QUEUE_RANGES",
    "LARP_OBJECT_DEDUP",
    "LARP_PLANE_RANGES",
    "LARP_STAGE_WEIGHTS",
    "LARP_LOCAL_INPUTS",
    "LARP_BUNDLE_RUNS",
    "LARP_ARRAY_VIEWS",
    "LARP_EXEC_CLEANUP",
    "LARP_LOCAL_LANE_READS",
    "LARP_REMATERIALIZE",
    "LARP_SCHED_LOADS",
    "LARP_SHADOW_CS_RELIEF",
    "LARP_BINDLESS_WIDE",
    "LARP_BUNDLE_TABLE_SRVS",
    "LARP_BVH_FENCES",
    "LARP_CLASSIFIER_UINT",
    "LARP_FOG_TILE_BOUNDS",
    "LARP_SUN_TILE_PACK",
    "LARP_SHADOW_SPLIT_MATH",
    "LARP_SUN_CLASSIFIER_UINT",
    "LARP_PAIRED_SHADOWS",
    "LARP_COHERENT_VIEWS",
    "LARP_F16_NATIVE",
    "LARP_GFX_REG_OPT",
    "LARP_HEAP_FIRST_LANE",
    "LARP_HEAP_NONUNIFORM",
    "LARP_INTERP_HIGH_HALF",
    "LARP_LOOP_REPORT",
    "LARP_LOOP_SHAPE",
    "LARP_LOOP_SHAPE_DEMOTE",
    "LARP_LOOP_SHAPE_OFF",
    "LARP_MESH_EDGE_FLAGS",
    "LARP_MESH_EXACT",
    "LARP_PACKED_SHIFTS",
    "LARP_PROMOTE_CBVS",
    "LARP_PROMOTE_SAMPLERS",
    "LARP_PROMOTE_SRVS",
    "LARP_PROMOTE_TABLE_SRVS",
    "LARP_PROMOTE_TABLE_UAVS",
    "LARP_ROOT_BUDGET_GUARD",
    "LARP_NO_LIVE_QUADS",
    "LARP_PLAIN_INTS",
    "LARP_SHADER_LOOP_LIMIT",
    "LARP_SHADER_OPT",
    "LARP_UNIFIED_ABI_PLANNER",
    "LARP_WAVE_UNIFORM_OPT",
];

/// Keep the paired-code allocator and the three shadow routes independently
/// reversible from the rest of the native resource ABI.
pub(crate) fn paired_shadows() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| !std::env::var("LARP_PAIRED_SHADOWS")
        .is_ok_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off")))
}
