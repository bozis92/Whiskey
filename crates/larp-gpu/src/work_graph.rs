//! Optional SM 6.8 executables. Never change the pass boundary, descriptor
//! lifetime or queue. Every rejection happens before recording SetProgram.
use crate::host::{HostList, host};
use std::sync::{Once, OnceLock};
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{Interface, w};

// The host has one physical compute and one physical direct submission
// queue. Re-initialize on each use, regardless of list recording order.
// Ada's three-dimensional router reports ~65.8 MiB even for one
// input. Bound the TOTAL per queue, not the number of graph PSOs.
const ARENA_BYTES: u64 = 72 * 1024 * 1024;
static ARENAS: [OnceLock<Option<ID3D12Resource>>; 2] = [const { OnceLock::new() }; 2];

pub(crate) struct Graph {
    state: ID3D12StateObject,
    program: D3D12_PROGRAM_IDENTIFIER,
    entry: u32,
    bytes: u64,
    name: String,
    first: Once,
    indirect: bool,
}

fn library<'a>(pair: &'a [u8], cs: &[u8]) -> Option<&'a [u8]> {
    let n = u32::from_le_bytes(pair.get(..4)?.try_into().ok()?) as usize;
    let (reference, node) = pair[4..].split_at_checked(n)?;
    (!cs.is_empty() && reference == cs && node.starts_with(b"DXBC")).then_some(node)
}

fn supported(grid: [u32; 3]) -> bool {
    matches!(grid, [1..=4096, 1..=4095, 1])
}

fn folder() -> Option<&'static std::path::Path> {
    static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| std::env::var_os("LARP_GRAPH_DIR").map(Into::into))
        .as_deref()
}

impl Graph {
    pub(crate) fn compute(root: &ID3D12RootSignature, hash: &str, cs: &[u8]) -> Option<Self> {
        let dir = folder()?;
        static KEYS: OnceLock<Vec<String>> = OnceLock::new();
        let keys = KEYS.get_or_init(|| {
            std::env::var("LARP_GRAPH_SHADERS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .collect()
        });
        if !keys.iter().any(|k| k == hash) {
            return None;
        }
        let pair = std::fs::read(dir.join(format!("{hash}.pair"))).ok()?;
        let indirect = match pair.get(..4)? {
            b"WGI1" => true,
            b"WGD1" => false,
            _ => return None,
        };
        let Some(node) = library(&pair[4..], cs) else {
            tracing::warn!(
                hash,
                "graph companion differs from compute PSO, using Dispatch"
            );
            return None;
        };
        let mut graph = Self::make(root, hash, node, false)?;
        graph.indirect = indirect;
        Some(graph)
    }

    pub(crate) fn rect(root: &ID3D12RootSignature) -> Option<Self> {
        if !std::env::var("LARP_RECT_GRAPH").is_ok_and(|v| v == "1") {
            return None;
        }
        Self::make(
            root,
            "rect",
            &std::fs::read(folder()?.join("rect.lib")).ok()?,
            true,
        )
    }

    fn make(root: &ID3D12RootSignature, name: &str, node: &[u8], rect: bool) -> Option<Self> {
        let device = &host()?.device;
        let mut caps = D3D12_FEATURE_DATA_D3D12_OPTIONS21::default();
        let mut sm = D3D12_FEATURE_DATA_SHADER_MODEL {
            HighestShaderModel: D3D_SHADER_MODEL_6_8,
        };
        // SAFETY: Feature data matches each selector. The state object borrows the
        // library and root only for creation. Neither subobject moves during the call.
        unsafe {
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS21,
                    (&raw mut caps).cast(),
                    size_of_val(&caps) as u32,
                )
                .ok()?;
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE_SHADER_MODEL,
                    (&raw mut sm).cast(),
                    size_of_val(&sm) as u32,
                )
                .ok()?;
            if caps.WorkGraphsTier.0 < D3D12_WORK_GRAPHS_TIER_1_0.0
                || sm.HighestShaderModel.0 < D3D_SHADER_MODEL_6_8.0
            {
                return None;
            }
            let lib = D3D12_DXIL_LIBRARY_DESC {
                DXILLibrary: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: node.as_ptr().cast(),
                    BytecodeLength: node.len(),
                },
                ..Default::default()
            };
            let global = D3D12_GLOBAL_ROOT_SIGNATURE {
                pGlobalRootSignature: std::mem::transmute_copy(root),
            };
            let graph = D3D12_WORK_GRAPH_DESC {
                ProgramName: w!("Whiskey"),
                Flags: D3D12_WORK_GRAPH_FLAG_INCLUDE_ALL_AVAILABLE_NODES,
                ..Default::default()
            };
            let objects = [
                D3D12_STATE_SUBOBJECT {
                    Type: D3D12_STATE_SUBOBJECT_TYPE_DXIL_LIBRARY,
                    pDesc: (&raw const lib).cast(),
                },
                D3D12_STATE_SUBOBJECT {
                    Type: D3D12_STATE_SUBOBJECT_TYPE_GLOBAL_ROOT_SIGNATURE,
                    pDesc: (&raw const global).cast(),
                },
                D3D12_STATE_SUBOBJECT {
                    Type: D3D12_STATE_SUBOBJECT_TYPE_WORK_GRAPH,
                    pDesc: (&raw const graph).cast(),
                },
            ];
            let desc = D3D12_STATE_OBJECT_DESC {
                Type: D3D12_STATE_OBJECT_TYPE_EXECUTABLE,
                NumSubobjects: objects.len() as u32,
                pSubobjects: objects.as_ptr(),
            };
            let state: ID3D12StateObject = device
                .cast::<ID3D12Device5>()
                .ok()?
                .CreateStateObject(&desc)
                .inspect_err(
                    |e| tracing::warn!(name,error=%e,"graph unavailable, keeping compute PSO"),
                )
                .ok()?;
            let props = state.cast::<ID3D12WorkGraphProperties>().ok()?;
            let index = props.GetWorkGraphIndex(graph.ProgramName);
            if index == u32::MAX {
                return None;
            }
            let id = D3D12_NODE_ID {
                Name: if rect {
                    w!("Classify")
                } else {
                    w!("WhiskeyMain")
                },
                ArrayIndex: 0,
            };
            let entry = props.GetEntrypointIndex(index, id);
            if entry == u32::MAX
                || props.GetEntrypointRecordSizeInBytes(index, entry) != if rect { 0 } else { 12 }
            {
                return None;
            }
            let mut req = D3D12_WORK_GRAPH_MEMORY_REQUIREMENTS::default();
            props.GetWorkGraphMemoryRequirements(index, &mut req);
            // Exactly one input record. Never reserve the driver's worst-case
            // arena for a single invocation.
            let bytes = req.MinSizeInBytes;
            tracing::info!(name, bytes, "work graph compiled");
            if bytes > ARENA_BYTES {
                tracing::warn!(name, bytes, limit=ARENA_BYTES, "work graph too large, keeping compute PSO");
                return None;
            }
            let program = state
                .cast::<ID3D12StateObjectProperties1>()
                .ok()?
                .GetProgramIdentifier(graph.ProgramName);
            Some(Self {
                state,
                program,
                entry,
                bytes,
                name: name.into(),
                first: Once::new(),
                indirect: false,
            })
        }
    }

    pub(crate) fn dispatch(&self, list: &HostList, grid: [u32; 3]) -> bool {
        let routed = self.indirect && grid.iter().all(|&n| (1..=65535).contains(&n));
        (routed || supported(grid)) && self.record(list, &grid, None, || {}).is_some()
    }

    pub(crate) fn classify(&self, list: &HostList, bind: impl FnOnce()) -> bool {
        self.record(list, &[], None, bind).is_some()
    }

    /// One record, no count buffer. The input address comes from the same
    /// refreshed or clamped buffer as ExecuteIndirect, never a CPU mirror.
    pub(crate) fn indirect(&self, list: &HostList, args: &ID3D12Resource, offset: u64) -> bool {
        if !self.indirect || !offset.is_multiple_of(4) {
            return false;
        }
        // SAFETY: the caller retains this buffer and validates its extent.
        let Some(address) = (unsafe { args.GetGPUVirtualAddress() }).checked_add(offset) else {
            return false;
        };
        let record = D3D12_NODE_GPU_INPUT {
            EntrypointIndex: self.entry,
            NumRecords: 1,
            Records: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                StartAddress: address,
                StrideInBytes: 12,
            },
        };
        let Some((gpu, ptr)) = list.scratch(size_of_val(&record) as u64) else {
            return false;
        };
        // SAFETY: fresh mapped list storage with 256-byte alignment.
        unsafe { ptr.cast::<D3D12_NODE_GPU_INPUT>().write_unaligned(record) };
        if self
            .record(list, &[], Some(gpu), || {
                crate::barriers::graph_arguments(list, args, true)
            })
            .is_none()
        {
            return false;
        }
        crate::barriers::graph_arguments(list, args, false);
        true
    }

    fn record(
        &self,
        list: &HostList,
        words: &[u32],
        gpu: Option<u64>,
        bind: impl FnOnce(),
    ) -> Option<()> {
        let commands = list.list.cast::<ID3D12GraphicsCommandList10>().ok()?;
        let mut backing = D3D12_GPU_VIRTUAL_ADDRESS_RANGE::default();
        if self.bytes != 0 {
            let arena = &ARENAS[usize::from(list.compute)];
            if arena.get().is_none() && crate::cardmem::under_pressure() {
                return None;
            }
            let resource = arena
                .get_or_init(|| host()?.uav_buffer(crate::hostmem::Pool::Bind, ARENA_BYTES))
                .as_ref()?;
            // SAFETY: committed, process-lifetime UAV, ordered on this queue.
            backing.StartAddress = unsafe { resource.GetGPUVirtualAddress() };
            backing.SizeInBytes = self.bytes;
            crate::barriers::graph_reuse(list, resource);
        }
        list.keep(&self.state);
        bind();
        // SAFETY: the caller bound our global root. The CPU record is copied
        // by DispatchGraph, and the executable and backing outlive execution.
        unsafe {
            commands.SetProgram(&D3D12_SET_PROGRAM_DESC {
                Type: D3D12_PROGRAM_TYPE_WORK_GRAPH,
                Anonymous: D3D12_SET_PROGRAM_DESC_0 {
                    WorkGraph: D3D12_SET_WORK_GRAPH_DESC {
                        ProgramIdentifier: self.program,
                        Flags: D3D12_SET_WORK_GRAPH_FLAG_INITIALIZE,
                        BackingMemory: backing,
                        ..Default::default()
                    },
                },
            });
            if let Some(address) = gpu {
                commands.DispatchGraph(&D3D12_DISPATCH_GRAPH_DESC {
                    Mode: D3D12_DISPATCH_MODE_NODE_GPU_INPUT,
                    Anonymous: D3D12_DISPATCH_GRAPH_DESC_0 {
                        NodeGPUInput: address,
                    },
                });
            } else {
                commands.DispatchGraph(&D3D12_DISPATCH_GRAPH_DESC {
                    Mode: D3D12_DISPATCH_MODE_NODE_CPU_INPUT,
                    Anonymous: D3D12_DISPATCH_GRAPH_DESC_0 {
                        NodeCPUInput: D3D12_NODE_CPU_INPUT {
                            EntrypointIndex: self.entry,
                            NumRecords: 1,
                            pRecords: if words.is_empty() {
                                std::ptr::null()
                            } else {
                                words.as_ptr().cast()
                            },
                            RecordStrideInBytes: size_of_val(words) as u64,
                        },
                    },
                });
            }
        }
        self.first
            .call_once(|| tracing::info!(shader=%self.name,indirect=gpu.is_some(),?words,"recorded DispatchGraph"));
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_companion() {
        let pair = b"\x02\0\0\0csDXBCnode";
        assert_eq!(library(pair, b"cs"), Some(&b"DXBCnode"[..]));
        assert!(library(pair, b"ct").is_none());
        assert!(library(&pair[..5], b"cs").is_none());
        assert!(library(&[255; 8], b"cs").is_none());
    }
    #[test]
    fn grid_limit_matches_broadcast() {
        assert!(supported([4096, 4095, 1]));
        for grid in [[4097, 1, 1], [1, 4096, 1], [0, 1, 1], [1, 1, 2]] {
            assert!(!supported(grid));
        }
    }
}
