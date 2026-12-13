// The GPU input is exactly one validated D3D12_DISPATCH_ARGUMENTS. Preserve
// even 3D grids without a product overflow or oversized NodeMaxDispatchGrid.
// Tile-list work (Y=Z=1) routes straight to the original shader.
struct WhiskeyArgs { uint3 dims; };
struct WhiskeyWork { uint grid : SV_DispatchGrid; uint2 yz; };
struct WhiskeyRows { uint grid : SV_DispatchGrid; uint width; uint z; };
struct WhiskeySlices { uint grid : SV_DispatchGrid; uint2 xy; };

[Shader("node")]
[NodeLaunch("thread")]
[NodeIsProgramEntry]
void WhiskeyMain(ThreadNodeInputRecord<WhiskeyArgs> args,
                 [MaxRecords(1)] NodeOutput<WhiskeyWork> WhiskeyKernel,
                 [MaxRecords(1)] NodeOutput<WhiskeySlices> WhiskeyPlanes)
{
    uint3 d = args.Get().dims;
    if (any(d == 0)) return;
    if (d.y == 1 && d.z == 1) {
        ThreadNodeOutputRecords<WhiskeyWork> work = WhiskeyKernel.GetThreadNodeOutputRecords(1);
        work.Get().grid = d.x;
        work.Get().yz = 0;
        work.OutputComplete();
    } else {
        ThreadNodeOutputRecords<WhiskeySlices> slices = WhiskeyPlanes.GetThreadNodeOutputRecords(1);
        slices.Get().grid = d.z;
        slices.Get().xy = d.xy;
        slices.OutputComplete();
    }
}

[Shader("node")]
[NodeLaunch("broadcasting")]
[NodeMaxDispatchGrid(65535,1,1)]
[numthreads(1,1,1)]
void WhiskeyPlanes(DispatchNodeInputRecord<WhiskeySlices> input,
                   [MaxRecords(1)] NodeOutput<WhiskeyRows> WhiskeyLines,
                   uint3 id : SV_GroupID)
{
    ThreadNodeOutputRecords<WhiskeyRows> row = WhiskeyLines.GetThreadNodeOutputRecords(1);
    row.Get().grid = input.Get().xy.y;
    row.Get().width = input.Get().xy.x;
    row.Get().z = id.x;
    row.OutputComplete();
}

[Shader("node")]
[NodeLaunch("broadcasting")]
[NodeMaxDispatchGrid(65535,1,1)]
[numthreads(1,1,1)]
void WhiskeyLines(DispatchNodeInputRecord<WhiskeyRows> input,
                  [MaxRecords(1)] NodeOutput<WhiskeyWork> WhiskeyKernel,
                  uint3 id : SV_GroupID)
{
    ThreadNodeOutputRecords<WhiskeyWork> work = WhiskeyKernel.GetThreadNodeOutputRecords(1);
    work.Get().grid = input.Get().width;
    work.Get().yz = uint2(id.x, input.Get().z);
    work.OutputComplete();
}
