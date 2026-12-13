cmake_minimum_required(VERSION 3.24)
project(VodkaIncrementalReplay LANGUAGES CXX)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(AGILITY_ROOT "" CACHE PATH "Extracted Microsoft.Direct3D.D3D12 NuGet package")
set(AGILITY_VERSION "" CACHE STRING "D3D12SDKVersion matching that package")
find_program(DXC NAMES dxc REQUIRED)
if(NOT WIN32 OR NOT AGILITY_VERSION MATCHES "^[0-9]+$" OR NOT EXISTS "${AGILITY_ROOT}/build/native/include/d3d12.h")
    message(FATAL_ERROR "Specify x64 Windows, AGILITY_ROOT and its matching AGILITY_VERSION")
endif()
add_executable(rect-d3d d3d.cpp)
target_compile_definitions(rect-d3d PRIVATE AGILITY_VERSION=${AGILITY_VERSION})
target_include_directories(rect-d3d BEFORE PRIVATE "${AGILITY_ROOT}/build/native/include")
target_link_libraries(rect-d3d PRIVATE d3d12 dxgi d3dcompiler)
add_custom_command(TARGET rect-d3d POST_BUILD
    COMMAND ${CMAKE_COMMAND} -E make_directory "$<TARGET_FILE_DIR:rect-d3d>/D3D12"
    COMMAND ${CMAKE_COMMAND} -E copy_if_different "${AGILITY_ROOT}/build/native/bin/x64/D3D12Core.dll" "$<TARGET_FILE_DIR:rect-d3d>/D3D12"
    VERBATIM)
function(shader target out)
    add_custom_command(OUTPUT "${out}"
        COMMAND "${DXC}" -HV 2021 -O3 ${ARGN} -Fo "${out}" "${CMAKE_CURRENT_SOURCE_DIR}/rect.hlsl"
        DEPENDS rect.hlsl VERBATIM)
    add_custom_target(${target} DEPENDS "${out}")
endfunction()
shader(native rect.dxil -T cs_6_6 -E main)
shader(graph rect-graph.dxil -T lib_6_8 -DGRAPH=1)
add_dependencies(rect-d3d native graph)

option(REPLAY_SPIRV "Include the standalone Vulkan comparison" OFF)
if(REPLAY_SPIRV)
    find_package(Vulkan REQUIRED)
    add_executable(rect-vk vulkan.cpp)
    target_link_libraries(rect-vk PRIVATE Vulkan::Vulkan)
    shader(spirv rect.spv -spirv -fspv-target-env=vulkan1.1 -DSPIRV_REPLAY=1
           -fvk-t-shift 0 0 -fvk-u-shift 2 0 -T cs_6_6 -E main)
    add_dependencies(rect-vk spirv)
endif()
