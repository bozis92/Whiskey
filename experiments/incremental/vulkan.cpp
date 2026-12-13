// Native Vulkan compute control for the exact same rectangle capture.
// Device-local input and output, one warmup, one barrier per dispatch.
#include <vulkan/vulkan.h>
#include <functional>
#include "capture.hpp"

static void check(VkResult r) {
    if (r != VK_SUCCESS) throw std::runtime_error("Vulkan status " + std::to_string(int(r)));
}

struct Replay {
    VkInstance instance{};
    VkPhysicalDevice gpu{};
    VkPhysicalDeviceProperties props{};
    VkDevice dev{};
    VkQueue queue{};
    U family{}, bits{};
    std::vector<std::function<void()>> cleanup;

    ~Replay() {
        if (dev) {
            vkDeviceWaitIdle(dev);
            for (auto i = cleanup.rbegin(); i != cleanup.rend(); ++i) (*i)();
            vkDestroyDevice(dev, nullptr);
        }
        if (instance) vkDestroyInstance(instance, nullptr);
    }

    void open() {
        VkApplicationInfo app{VK_STRUCTURE_TYPE_APPLICATION_INFO};
        app.apiVersion = VK_API_VERSION_1_1;
        VkInstanceCreateInfo info{VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
        info.pApplicationInfo = &app;
        check(vkCreateInstance(&info, nullptr, &instance));
        U count = 0;
        check(vkEnumeratePhysicalDevices(instance, &count, nullptr));
        std::vector<VkPhysicalDevice> gpus(count);
        check(vkEnumeratePhysicalDevices(instance, &count, gpus.data()));
        for (auto d : gpus) {
            VkPhysicalDeviceProperties p{};
            vkGetPhysicalDeviceProperties(d, &p);
            if (p.vendorID != 0x10de || p.deviceType != VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU
                || p.apiVersion < VK_API_VERSION_1_1) continue;
            U n = 0;
            vkGetPhysicalDeviceQueueFamilyProperties(d, &n, nullptr);
            std::vector<VkQueueFamilyProperties> families(n);
            vkGetPhysicalDeviceQueueFamilyProperties(d, &n, families.data());
            for (U i = 0; i < n; ++i) {
                auto q = families[i];
                if ((q.queueFlags & VK_QUEUE_COMPUTE_BIT) && (q.queueFlags & VK_QUEUE_GRAPHICS_BIT)
                    && q.timestampValidBits && p.limits.timestampComputeAndGraphics) {
                    props = p;
                    gpu = d;
                    family = i;
                    bits = q.timestampValidBits;
                    break;
                }
            }
            if (gpu) break;
        }
        require(gpu != VK_NULL_HANDLE, "no timestamp-capable graphics/compute NVIDIA device");
        std::cout << props.deviceName << " adapter=" << props.vendorID << '/' << props.deviceID << '\n';
        float priority = 1;
        VkDeviceQueueCreateInfo q{VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO};
        q.queueFamilyIndex = family;
        q.queueCount = 1;
        q.pQueuePriorities = &priority;
        VkDeviceCreateInfo create{VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO};
        create.queueCreateInfoCount = 1;
        create.pQueueCreateInfos = &q;
        check(vkCreateDevice(gpu, &create, nullptr, &dev));
        vkGetDeviceQueue(dev, family, 0, &queue);
    }

    struct Buffer { VkBuffer b{}; VkDeviceMemory m{}; };
    Buffer allocate(VkDeviceSize bytes, VkBufferUsageFlags usage, VkMemoryPropertyFlags flags) {
        VkBufferCreateInfo ci{VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO};
        ci.size = bytes;
        ci.usage = usage;
        ci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        Buffer buf;
        check(vkCreateBuffer(dev, &ci, nullptr, &buf.b));
        cleanup.emplace_back([this, b = buf.b]{ vkDestroyBuffer(dev, b, nullptr); });
        VkMemoryRequirements req;
        vkGetBufferMemoryRequirements(dev, buf.b, &req);
        VkPhysicalDeviceMemoryProperties mem;
        vkGetPhysicalDeviceMemoryProperties(gpu, &mem);
        VkMemoryAllocateInfo mi{VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO};
        mi.allocationSize = req.size;
        for (; mi.memoryTypeIndex < mem.memoryTypeCount; ++mi.memoryTypeIndex) {
            const U index = mi.memoryTypeIndex;
            if ((req.memoryTypeBits & (1u << index))
                && (mem.memoryTypes[index].propertyFlags & flags) == flags) break;
        }
        require(mi.memoryTypeIndex < mem.memoryTypeCount, "unavailable memory type");
        check(vkAllocateMemory(dev, &mi, nullptr, &buf.m));
        cleanup.insert(cleanup.end()-1, [this, m = buf.m]{ vkFreeMemory(dev, m, nullptr); });
        check(vkBindBufferMemory(dev, buf.b, buf.m, 0));
        return buf;
    }

    void run(const Capture& cap, const Words& code, U n) {
        auto in = cap.src.size()*4, out = cap.expected.size()*4;
        require(in <= props.limits.maxStorageBufferRange && out <= props.limits.maxStorageBufferRange,
                "capture exceeds storage range");
        require(code[0] == 0x07230203u, "expected SPIR-V");
        constexpr auto host = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
        constexpr auto local = VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT;
        constexpr auto readable = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT | VK_BUFFER_USAGE_TRANSFER_DST_BIT;
        auto stage = allocate(in + out, VK_BUFFER_USAGE_TRANSFER_SRC_BIT, host);
        auto result = allocate(out, VK_BUFFER_USAGE_TRANSFER_DST_BIT, host);
        auto src = allocate(in, readable, local);
        auto dst = allocate(out, readable | VK_BUFFER_USAGE_TRANSFER_SRC_BIT, local);
        void* mapped = nullptr;
        check(vkMapMemory(dev, stage.m, 0, in + out, 0, &mapped));
        std::memcpy(mapped, cap.src.data(), in);
        std::fill_n(static_cast<U*>(mapped)+cap.src.size(), out/4, Capture::untouched);
        vkUnmapMemory(dev, stage.m);

        VkDescriptorSetLayoutBinding bindings[3]{};
        for (U i = 0; i < 3; ++i)
            bindings[i] = {i, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_COMPUTE_BIT, nullptr};
        VkDescriptorSetLayoutCreateInfo dl{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
        dl.bindingCount = 3;
        dl.pBindings = bindings;
        VkDescriptorSetLayout layout;
        check(vkCreateDescriptorSetLayout(dev, &dl, nullptr, &layout));
        cleanup.emplace_back([this, layout]{ vkDestroyDescriptorSetLayout(dev, layout, nullptr); });
        VkDescriptorPoolSize poolSize{VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 3};
        VkDescriptorPoolCreateInfo pc{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
        pc.maxSets = pc.poolSizeCount = 1;
        pc.pPoolSizes = &poolSize;
        VkDescriptorPool pool;
        check(vkCreateDescriptorPool(dev, &pc, nullptr, &pool));
        cleanup.emplace_back([this, pool]{ vkDestroyDescriptorPool(dev, pool, nullptr); });
        VkDescriptorSetAllocateInfo da{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
        da.descriptorPool = pool;
        da.descriptorSetCount = 1;
        da.pSetLayouts = &layout;
        VkDescriptorSet set;
        check(vkAllocateDescriptorSets(dev, &da, &set));
        VkDescriptorBufferInfo infos[] = {{src.b, 0, in}, {src.b, 0, in}, {dst.b, 0, out}};
        VkWriteDescriptorSet writes[3]{};
        for (U i = 0; i < 3; ++i) {
            auto& w = writes[i];
            w.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
            w.dstSet = set;
            w.dstBinding = i;
            w.descriptorCount = 1;
            w.descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
            w.pBufferInfo = &infos[i];
        }
        vkUpdateDescriptorSets(dev, 3, writes, 0, nullptr);
        VkPushConstantRange root{VK_SHADER_STAGE_COMPUTE_BIT, 0, 24};
        VkPipelineLayoutCreateInfo pl{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
        pl.setLayoutCount = pl.pushConstantRangeCount = 1;
        pl.pSetLayouts = &layout;
        pl.pPushConstantRanges = &root;
        VkPipelineLayout pipelineLayout;
        check(vkCreatePipelineLayout(dev, &pl, nullptr, &pipelineLayout));
        cleanup.emplace_back([this, pipelineLayout]{ vkDestroyPipelineLayout(dev, pipelineLayout, nullptr); });
        VkShaderModuleCreateInfo sm{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
        sm.codeSize = code.size()*4;
        sm.pCode = code.data();
        VkShaderModule module;
        check(vkCreateShaderModule(dev, &sm, nullptr, &module));
        cleanup.emplace_back([this, module]{ vkDestroyShaderModule(dev, module, nullptr); });
        VkComputePipelineCreateInfo cp{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
        cp.stage.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        cp.stage.stage = VK_SHADER_STAGE_COMPUTE_BIT;
        cp.stage.module = module;
        cp.stage.pName = "main";
        cp.layout = pipelineLayout;
        VkPipeline pipeline;
        check(vkCreateComputePipelines(dev, VK_NULL_HANDLE, 1, &cp, nullptr, &pipeline));
        cleanup.emplace_back([this, pipeline]{ vkDestroyPipeline(dev, pipeline, nullptr); });

        VkQueryPoolCreateInfo qi{VK_STRUCTURE_TYPE_QUERY_POOL_CREATE_INFO};
        qi.queryType = VK_QUERY_TYPE_TIMESTAMP;
        qi.queryCount = 2;
        VkQueryPool times;
        check(vkCreateQueryPool(dev, &qi, nullptr, &times));
        cleanup.emplace_back([this, times]{ vkDestroyQueryPool(dev, times, nullptr); });
        VkCommandPoolCreateInfo pci{VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO};
        pci.queueFamilyIndex = family;
        VkCommandPool commands;
        check(vkCreateCommandPool(dev, &pci, nullptr, &commands));
        cleanup.emplace_back([this, commands]{ vkDestroyCommandPool(dev, commands, nullptr); });
        VkCommandBufferAllocateInfo ca{VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO};
        ca.commandPool = commands;
        ca.commandBufferCount = 1;
        ca.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        VkCommandBuffer cmd;
        check(vkAllocateCommandBuffers(dev, &ca, &cmd));
        VkCommandBufferBeginInfo begin{VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
        check(vkBeginCommandBuffer(cmd, &begin));
        vkCmdResetQueryPool(cmd, times, 0, 2);
        VkBufferCopy copy{0, 0, in};
        vkCmdCopyBuffer(cmd, stage.b, src.b, 1, &copy);
        copy = {in, 0, out};
        vkCmdCopyBuffer(cmd, stage.b, dst.b, 1, &copy);
        auto barrier = [&](VkPipelineStageFlags a, VkAccessFlags x, VkPipelineStageFlags b, VkAccessFlags y) {
            VkMemoryBarrier m{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
            m.srcAccessMask = x;
            m.dstAccessMask = y;
            vkCmdPipelineBarrier(cmd, a, b, 0, 1, &m, 0, nullptr, 0, nullptr);
        };
        const auto transfer = VK_PIPELINE_STAGE_TRANSFER_BIT, compute = VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT;
        barrier(transfer, VK_ACCESS_TRANSFER_WRITE_BIT, compute, VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT);
        vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pipeline);
        vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pipelineLayout, 0, 1, &set, 0, nullptr);
        vkCmdPushConstants(cmd, pipelineLayout, VK_SHADER_STAGE_COMPUTE_BIT, 0, 24, cap.root.data());
        auto dispatch = [&] {
            vkCmdDispatch(cmd, (cap.root[2] + 63)/64, 1, 1);
            barrier(compute, VK_ACCESS_SHADER_WRITE_BIT, compute, VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT);
        };
        dispatch();
        // Remove the warmup output before timing. A missing write must
        // fail the reference comparison even when the input is unchanged.
        barrier(compute, VK_ACCESS_SHADER_WRITE_BIT, transfer, VK_ACCESS_TRANSFER_WRITE_BIT);
        vkCmdCopyBuffer(cmd, stage.b, dst.b, 1, &copy);
        barrier(transfer, VK_ACCESS_TRANSFER_WRITE_BIT, compute, VK_ACCESS_SHADER_WRITE_BIT);
        vkCmdWriteTimestamp(cmd, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, times, 0);
        barrier(VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0, compute, 0);
        for (U i = 0; i < n; ++i) dispatch();
        vkCmdWriteTimestamp(cmd, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, times, 1);
        barrier(compute | transfer, VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_TRANSFER_WRITE_BIT,
                transfer, VK_ACCESS_TRANSFER_READ_BIT);
        copy = {0, 0, out};
        vkCmdCopyBuffer(cmd, dst.b, result.b, 1, &copy);
        barrier(transfer, VK_ACCESS_TRANSFER_WRITE_BIT, VK_PIPELINE_STAGE_HOST_BIT, VK_ACCESS_HOST_READ_BIT);
        check(vkEndCommandBuffer(cmd));
        VkSubmitInfo submit{VK_STRUCTURE_TYPE_SUBMIT_INFO};
        submit.commandBufferCount = 1;
        submit.pCommandBuffers = &cmd;
        check(vkQueueSubmit(queue, 1, &submit, VK_NULL_HANDLE));
        check(vkQueueWaitIdle(queue));
        uint64_t ticks[2];
        check(vkGetQueryPoolResults(dev, times, 0, 2, sizeof(ticks), ticks, 8,
                                    VK_QUERY_RESULT_64_BIT | VK_QUERY_RESULT_WAIT_BIT));
        check(vkMapMemory(dev, result.m, 0, out, 0, &mapped));
        try { cap.compare(mapped); }
        catch (...) { vkUnmapMemory(dev, result.m); throw; }
        vkUnmapMemory(dev, result.m);
        auto delta = (ticks[1] - ticks[0]) & (~uint64_t(0) >> (64 - bits));
        require(delta != 0, "invalid timestamps");
        std::cout << "mode=spirv records=" << cap.root[2] << " iterations=" << n
                  << " gpu_us=" << double(delta) * props.limits.timestampPeriod / 1000 / n << '\n';
    }
};

int main(int argc, char** argv) try {
    require(argc == 4, "rect-vk input.rect rect.spv rounds");
    Capture cap(argv[1]);
    Replay context;
    context.open();
    context.run(cap, binary(argv[2]), rounds(argv[3]));
    return 0;
} catch (const std::exception& e) { std::cerr << e.what() << '\n'; return 1; }
