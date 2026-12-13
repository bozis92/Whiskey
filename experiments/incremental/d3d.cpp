// Standalone replay only. Nothing here is linked into the title.
#define NOMINMAX
#include <windows.h>
#include <iterator>
#include <climits>
#include <d3d12.h>
#include <d3dcompiler.h>
#include <dxgi1_6.h>
#include <wrl/client.h>
#include "capture.hpp"

using Microsoft::WRL::ComPtr;
using Resource = ComPtr<ID3D12Resource>;
extern "C" {
__declspec(dllexport) extern const UINT D3D12SDKVersion = AGILITY_VERSION;
__declspec(dllexport) const char* D3D12SDKPath = ".\\D3D12\\";
}

static void check(HRESULT hr) {
    if (FAILED(hr)) {
        std::cerr << "HRESULT 0x" << std::hex << unsigned(hr) << '\n';
        throw std::runtime_error("D3D12 replay failed");
    }
}

static Resource buffer(ID3D12Device* device, UINT64 bytes, D3D12_HEAP_TYPE heap,
                       D3D12_RESOURCE_STATES state, bool uav = false) {
    D3D12_HEAP_PROPERTIES p{};
    p.Type = heap;
    p.CreationNodeMask = p.VisibleNodeMask = 1;
    D3D12_RESOURCE_DESC d{};
    d.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    d.Width = bytes;
    d.Height = d.DepthOrArraySize = d.MipLevels = d.SampleDesc.Count = 1;
    d.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    if (uav) d.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    Resource r;
    check(device->CreateCommittedResource(&p, D3D12_HEAP_FLAG_NONE, &d, state, nullptr, IID_PPV_ARGS(&r)));
    return r;
}

static ComPtr<ID3D12RootSignature> signature(ID3D12Device* dev) {
    D3D12_ROOT_PARAMETER params[5]{};
    params[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    params[0].Constants.Num32BitValues = 6;
    for (UINT i = 0; i < 4; ++i) {
        params[i+1].ParameterType = i < 2 ? D3D12_ROOT_PARAMETER_TYPE_SRV : D3D12_ROOT_PARAMETER_TYPE_UAV;
        params[i+1].Descriptor.ShaderRegister = i % 2;
    }
    D3D12_ROOT_SIGNATURE_DESC d{};
    d.NumParameters = 5;
    d.pParameters = params;
    ComPtr<ID3DBlob> bytes;
    check(D3D12SerializeRootSignature(&d, D3D_ROOT_SIGNATURE_VERSION_1, &bytes, nullptr));
    ComPtr<ID3D12RootSignature> root;
    check(dev->CreateRootSignature(0, bytes->GetBufferPointer(), bytes->GetBufferSize(), IID_PPV_ARGS(&root)));
    return root;
}

struct Graph {
    ComPtr<ID3D12StateObject> state;
    ComPtr<ID3D12GraphicsCommandList10> list;
    Resource backing;
    D3D12_SET_PROGRAM_DESC program{};
    D3D12_DISPATCH_GRAPH_DESC dispatch{};

    void create(ID3D12Device* dev, ID3D12GraphicsCommandList* commands, ID3D12RootSignature* root,
                const Words& library) {
        D3D12_FEATURE_DATA_D3D12_OPTIONS21 caps{};
        check(dev->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS21, &caps, sizeof(caps)));
        require(caps.WorkGraphsTier >= D3D12_WORK_GRAPHS_TIER_1_0, "no work graph support");
        ComPtr<ID3D12Device5> d;
        check(dev->QueryInterface(IID_PPV_ARGS(&d)));
        check(commands->QueryInterface(IID_PPV_ARGS(&list)));
        D3D12_DXIL_LIBRARY_DESC lib{};
        lib.DXILLibrary = {library.data(), library.size() * 4};
        D3D12_WORK_GRAPH_DESC graph{};
        graph.ProgramName = L"Rectangles";
        graph.Flags = D3D12_WORK_GRAPH_FLAG_INCLUDE_ALL_AVAILABLE_NODES;
        D3D12_GLOBAL_ROOT_SIGNATURE global{root};
        D3D12_STATE_SUBOBJECT parts[] = {
            {D3D12_STATE_SUBOBJECT_TYPE_DXIL_LIBRARY, &lib},
            {D3D12_STATE_SUBOBJECT_TYPE_GLOBAL_ROOT_SIGNATURE, &global},
            {D3D12_STATE_SUBOBJECT_TYPE_WORK_GRAPH, &graph}
        };
        D3D12_STATE_OBJECT_DESC desc{D3D12_STATE_OBJECT_TYPE_EXECUTABLE, 3, parts};
        check(d->CreateStateObject(&desc, IID_PPV_ARGS(&state)));
        ComPtr<ID3D12StateObjectProperties1> props;
        ComPtr<ID3D12WorkGraphProperties> wg;
        check(state.As(&props));
        check(state.As(&wg));
        UINT index = wg->GetWorkGraphIndex(graph.ProgramName);
        require(index != UINT_MAX, "no graph program");
        UINT entry = wg->GetEntrypointIndex(index, {L"Classify", 0});
        require(entry != UINT_MAX && wg->GetEntrypointRecordSizeInBytes(index, entry) == 0, "bad entry");
        D3D12_WORK_GRAPH_MEMORY_REQUIREMENTS req{};
        wg->GetWorkGraphMemoryRequirements(index, &req);
        program.Type = D3D12_PROGRAM_TYPE_WORK_GRAPH;
        program.WorkGraph.ProgramIdentifier = props->GetProgramIdentifier(graph.ProgramName);
        program.WorkGraph.Flags = D3D12_SET_WORK_GRAPH_FLAG_INITIALIZE;
        if (req.MinSizeInBytes) {
            backing = buffer(dev, req.MinSizeInBytes, D3D12_HEAP_TYPE_DEFAULT,
                             D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
            program.WorkGraph.BackingMemory = {backing->GetGPUVirtualAddress(), req.MinSizeInBytes};
        }
        dispatch.Mode = D3D12_DISPATCH_MODE_NODE_CPU_INPUT;
        dispatch.NodeCPUInput = {entry, 1, nullptr, 0};
        std::cout << "backing_bytes=" << req.MinSizeInBytes << '\n';
    }
};

static ComPtr<ID3DBlob> original(const char* path) {
    std::ifstream input(path);
    std::string text((std::istreambuf_iterator<char>(input)), {});
    const std::string marker = "const SOURCE: &str = r#\"";
    auto pos = text.find(marker);
    require(pos != std::string::npos, "missing embedded argument shader");
    pos += marker.size();
    auto end = text.find("\"#;", pos);
    require(end != std::string::npos, "unterminated embedded shader");
    ComPtr<ID3DBlob> code, errors;
    auto result = D3DCompile(text.data()+pos, end-pos, "clamp", nullptr, nullptr,
                             "main", "cs_5_1", 0, 0, &code, &errors);
    if (errors) std::cerr << static_cast<const char*>(errors->GetBufferPointer());
    check(result);
    return code;
}

int main(int argc, char** argv) try {
    require(argc == 5, "rect-d3d original|native|graph input.rect indirect.rs|shader.dxil rounds");
    std::string mode(argv[1]);
    require(mode == "original" || mode == "native" || mode == "graph", "invalid mode");
    Capture cap(argv[2]);
    const U n = rounds(argv[4]);
    ComPtr<IDXGIFactory6> factory;
    check(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)));
    ComPtr<IDXGIAdapter1> adapter;
    check(factory->EnumAdapterByGpuPreference(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IID_PPV_ARGS(&adapter)));
    DXGI_ADAPTER_DESC1 ad{};
    check(adapter->GetDesc1(&ad));
    std::wcerr << ad.Description << L'\n';
    std::cout << "adapter=" << ad.VendorId << '/' << ad.DeviceId << '\n';
    ComPtr<ID3D12Device> dev;
    check(D3D12CreateDevice(adapter.Get(), D3D_FEATURE_LEVEL_12_0, IID_PPV_ARGS(&dev)));
    D3D12_COMMAND_QUEUE_DESC qd{};
    ComPtr<ID3D12CommandQueue> queue;
    ComPtr<ID3D12CommandAllocator> allocator;
    ComPtr<ID3D12GraphicsCommandList> list;
    check(dev->CreateCommandQueue(&qd, IID_PPV_ARGS(&queue)));
    check(dev->CreateCommandAllocator(qd.Type, IID_PPV_ARGS(&allocator)));
    check(dev->CreateCommandList(0, qd.Type, allocator.Get(), nullptr, IID_PPV_ARGS(&list)));
    auto root = signature(dev.Get());
    Graph graph;
    ComPtr<ID3D12PipelineState> pso;
    if (mode == "graph") graph.create(dev.Get(), list.Get(), root.Get(), binary(argv[3]));
    else {
        Words dxil;
        ComPtr<ID3DBlob> old;
        D3D12_COMPUTE_PIPELINE_STATE_DESC p{};
        p.pRootSignature = root.Get();
        if (mode == "original") {
            old = original(argv[3]);
            p.CS = {old->GetBufferPointer(), old->GetBufferSize()};
        } else {
            dxil = binary(argv[3]);
            p.CS = {dxil.data(), dxil.size() * 4};
        }
        check(dev->CreateComputePipelineState(&p, IID_PPV_ARGS(&pso)));
    }
    const auto in = cap.src.size() * 4, out = cap.expected.size() * 4;
    auto stage = buffer(dev.Get(), in + out, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
    auto src = buffer(dev.Get(), in, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COPY_DEST);
    auto dst = buffer(dev.Get(), out, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COPY_DEST, true);
    auto budget = buffer(dev.Get(), 256, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
    auto result = buffer(dev.Get(), out + 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
    void* mapped = nullptr;
    D3D12_RANGE none{};
    check(stage->Map(0, &none, &mapped));
    std::memcpy(mapped, cap.src.data(), in);
    std::fill_n(static_cast<U*>(mapped) + cap.src.size(), out / 4, Capture::untouched);
    stage->Unmap(0, nullptr);
    list->CopyBufferRegion(src.Get(), 0, stage.Get(), 0, in);
    list->CopyBufferRegion(dst.Get(), 0, stage.Get(), in, out);
    auto transition = [&](ID3D12Resource* r, D3D12_RESOURCE_STATES a, D3D12_RESOURCE_STATES b) {
        D3D12_RESOURCE_BARRIER barrier{};
        barrier.Transition = {r, 0, a, b};
        list->ResourceBarrier(1, &barrier);
    };
    transition(src.Get(), D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    transition(dst.Get(), D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    D3D12_QUERY_HEAP_DESC query{D3D12_QUERY_HEAP_TYPE_TIMESTAMP, 2, 0};
    ComPtr<ID3D12QueryHeap> times;
    check(dev->CreateQueryHeap(&query, IID_PPV_ARGS(&times)));
    list->SetComputeRootSignature(root.Get());
    if (pso) list->SetPipelineState(pso.Get());
    else graph.list->SetProgram(&graph.program);
    list->SetComputeRoot32BitConstants(0, 6, cap.root.data(), 0);
    list->SetComputeRootShaderResourceView(1, src->GetGPUVirtualAddress());
    list->SetComputeRootShaderResourceView(2, src->GetGPUVirtualAddress());
    list->SetComputeRootUnorderedAccessView(3, dst->GetGPUVirtualAddress());
    list->SetComputeRootUnorderedAccessView(4, budget->GetGPUVirtualAddress());
    auto dispatch = [&] {
        if (pso) list->Dispatch((cap.root[2]+63)/64, 1, 1);
        else graph.list->DispatchGraph(&graph.dispatch);
        D3D12_RESOURCE_BARRIER barrier{};
        barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
        barrier.UAV.pResource = nullptr;
        list->ResourceBarrier(1, &barrier);
    };
    dispatch();
    transition(dst.Get(), D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
    list->CopyBufferRegion(dst.Get(), 0, stage.Get(), in, out);
    transition(dst.Get(), D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    list->EndQuery(times.Get(), D3D12_QUERY_TYPE_TIMESTAMP, 0);
    for (U i = 0; i < n; ++i) dispatch();
    list->EndQuery(times.Get(), D3D12_QUERY_TYPE_TIMESTAMP, 1);
    list->ResolveQueryData(times.Get(), D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, result.Get(), 0);
    transition(dst.Get(), D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(result.Get(), 16, dst.Get(), 0, out);
    check(list->Close());
    ID3D12CommandList* batch[] = {list.Get()};
    ComPtr<ID3D12Fence> fence;
    check(dev->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)));
    queue->ExecuteCommandLists(1, batch);
    check(queue->Signal(fence.Get(), 1));
    check(fence->SetEventOnCompletion(1, nullptr));
    check(dev->GetDeviceRemovedReason());
    UINT64 freq, ticks[2];
    check(queue->GetTimestampFrequency(&freq));
    check(result->Map(0, nullptr, &mapped));
    std::memcpy(ticks, mapped, 16);
    try { cap.compare(static_cast<const char*>(mapped)+16); }
    catch (...) { result->Unmap(0, &none); throw; }
    result->Unmap(0, &none);
    require(freq && ticks[1] > ticks[0], "invalid timestamps");
    std::cout << "mode=" << mode << " records=" << cap.root[2] << " iterations=" << n
              << " gpu_us=" << double(ticks[1]-ticks[0]) * 1e6 / freq / n << '\n';
    return 0;
} catch (const std::exception& e) { std::cerr << e.what() << '\n'; return 1; }
