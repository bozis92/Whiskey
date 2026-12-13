#pragma once
#include <algorithm>
#include <array>
#include <cstdint>
#include <cstring>
#include <fstream>
#include <iostream>
#include <stdexcept>
#include <string>
#include <vector>

using U = std::uint32_t;
using Words = std::vector<U>;

inline void require(bool ok, const char* msg) {
    if (!ok) throw std::runtime_error(msg);
}

inline Words binary(const char* path) {
    std::ifstream file(path, std::ios::binary | std::ios::ate);
    const auto n = std::streamoff(file.tellg());
    require(n > 0 && n <= (256LL << 20) && n % 4 == 0, "invalid word file");
    Words data(static_cast<size_t>(n / 4));
    file.seekg(0);
    require(bool(file.read(reinterpret_cast<char*>(data.data()), n)), "short read");
    return data;
}

// Little-endian [kind, stride bytes, record capacity, active count, records...]
// Count is deliberately allowed to exceed capacity. Neither backend draws.
struct Capture {
    Words src, expected;
    std::array<U, 6> root;
    static constexpr U untouched = 0x9e3779b9u;
    explicit Capture(const char* path) : src(binary(path)) {
        require(src.size() >= 4, "missing header");
        const U kind = src[0], stride = src[1], n = src[2];
        require(kind <= 1 && stride >= (kind ? 20u : 16u) && stride % 4 == 0
            && stride <= 256 && n != 0 && n <= 65535 * 64
            && src.size() == 4 + uint64_t(n) * (stride / 4), "invalid rectangle capture");
        root = {kind, stride, n, 16, (kind ? 32u : 16u) | 1u, 12};
        const auto out = kind ? 4u : stride / 4;
        expected.resize(size_t(n) * out, untouched);
        for (U i = 0; i < std::min(n, src[3]); ++i) {
            const auto* s = src.data() + 4 + i * (stride / 4);
            auto* d = expected.data() + i * out;
            std::copy_n(s, out, d);
            d[0] = (s[0] / 3u) * 6u;
            d[2] = (s[2] / 3u) * 6u;
            if (kind) d[3] = s[4];
        }
    }

    void compare(const void* bytes) const {
        const auto* got = static_cast<const U*>(bytes);
        for (size_t i = 0; i < expected.size(); ++i) {
            if (got[i] != expected[i])
                throw std::runtime_error("output mismatch at word " + std::to_string(i));
        }
    }
};

inline U rounds(const char* s) {
    size_t end = 0;
    const auto n = std::stoul(s, &end);
    require(s[end] == '\0' && n >= 1 && n <= 4096, "rounds outside 1..4096");
    return U(n);
}
