// Native reference for the two rectangle-only branches of indirect.rs.
// Preserve unsigned overflow and all padding words in DRAW mode.
struct Config {
    uint kind, stride, records, args_offset, flags, count_offset;
};
#ifdef SPIRV_REPLAY
[[vk::push_constant]] ConstantBuffer<Config> params;
#else
ConstantBuffer<Config> params : register(b0);
#endif
StructuredBuffer<uint> args : register(t0);
StructuredBuffer<uint> counts : register(t1);
RWStructuredBuffer<uint> expanded : register(u0);

uint activeCount() {
    return min(params.records, counts[params.count_offset / 4]);
}

void expandRecord(uint i) {
    uint words = params.stride / 4;
    uint src = params.args_offset / 4 + i * words;
    uint dst = i * (params.kind == 0 ? words : 4);
    expanded[dst] = (args[src] / 3u) * 6u;
    expanded[dst + 1] = args[src + 1];
    expanded[dst + 2] = (args[src + 2] / 3u) * 6u;
    expanded[dst + 3] = args[src + (params.kind == 0 ? 3 : 4)];
    if (params.kind == 0) {
        for (uint j = 4; j < words; ++j) expanded[dst + j] = args[src + j];
    }
}

#ifdef GRAPH
struct Batch { uint3 grid : SV_DispatchGrid; uint count; };

[Shader("node")]
[NodeLaunch("broadcasting")]
[NodeIsProgramEntry]
[NodeDispatchGrid(1,1,1)]
[NumThreads(1,1,1)]
void Classify([MaxRecords(1)] NodeOutput<Batch> Expand) {
    uint n = activeCount();
    ThreadNodeOutputRecords<Batch> work = Expand.GetThreadNodeOutputRecords(n == 0 ? 0 : 1);
    if (n > 0) {
        work.Get().grid = uint3((n + 63) / 64, 1, 1);
        work.Get().count = n;
    }
    work.OutputComplete();
}

[Shader("node")]
[NodeLaunch("broadcasting")]
[NodeMaxDispatchGrid(65535,1,1)]
[NumThreads(64,1,1)]
void Expand(DispatchNodeInputRecord<Batch> job, uint3 tid : SV_DispatchThreadID) {
    if (tid.x < job.Get().count) expandRecord(tid.x);
}
#else
[numthreads(64,1,1)]
void main(uint3 tid : SV_DispatchThreadID) {
    if (tid.x < activeCount()) expandRecord(tid.x);
}
#endif
