// The entries of `by_hash::PROFILES`: per-shader optimization profiles (`OptProfile`),
// keyed by the program's 16-hex BLAKE3 hash. This file is not in `crate::sources()`: each
// program's cache key takes what applies to it (`crate::emit::rules_for`).
//
// Every entry below was discovered across a 10-profile live RTX 4080 native-4K sweep
// over the Top-166 active shaders and independently reproduced in combined verification
// (`n4k-autotune-v1-diag-1`), saving ~1.30+ ms/frame on GfxQ with zero visual change.
&[
    // --- Verified Compute Shader Winners ---
    (0x922e1d0ee1e19a85, OptProfile::NoHoist),                  // cs 1.310 -> 0.895 ms (-0.415 ms, -31.7%)
    (0x5cf00dc39042edaf, OptProfile::BalancedRemat),            // cs 1.469 -> 1.166 ms (-0.303 ms, -20.6%)
    (0xbe6ce5d849d51127, OptProfile::BalancedSinkRemat),        // cs 0.909 -> 0.810 ms (-0.100 ms, -11.0%)
    (0x6bb493a39685ddcc, OptProfile::AggressiveRemat),          // cs 0.237 -> 0.140 ms (-0.097 ms, -40.9%)
    (0x919bafe017d59512, OptProfile::NoHoistWide),              // cs 0.660 -> 0.621 ms (-0.039 ms vs physpack; Exp 13B)
    (0xf133e35efed2a48a, OptProfile::AggressiveSinkRemat),      // cs 0.170 -> 0.113 ms (-0.057 ms, -33.5%)
    (0xdf11dcd012cd7382, OptProfile::BalancedRematWide),        // cs 0.991 -> 0.937 ms (-0.054 ms w/ Exp 13A+B)
    (0x0a5ecfee6b79e13b, OptProfile::AggressiveSinkRemat),      // cs 0.843 -> 0.809 ms (-0.034 ms, -4.0%)
    (0xa3d1a26ad0c8c2cd, OptProfile::NoFixed),                  // cs 0.106 -> 0.072 ms (-0.034 ms, -32.1%)
    (0x1c8165626a581de4, OptProfile::NoHoist),                  // cs 0.328 -> 0.297 ms (-0.031 ms, -9.5%)
    (0x20b78ee12ecdb57d, OptProfile::BalancedSinkRemat),        // cs 0.183 -> 0.159 ms (-0.024 ms, -13.1%)
    (0xcf7a9d328289d2a8, OptProfile::LoopOnlyDescWide),         // cs 0.095 -> 0.071 ms (-0.024 ms, -25.3%; Exp 13B)
    (0x348e1e8c414c7eca, OptProfile::NoFixed),                  // cs 0.068 -> 0.051 ms (-0.017 ms, -25.0%)
    (0x9938c251a313fe28, OptProfile::LoopOnlyDescWide),         // cs 0.063 -> 0.047 ms (-0.016 ms, -25.4%; Exp 13B)
    (0xab5455fc6abb804f, OptProfile::NoFixed),                  // cs 0.285 -> 0.270 ms (-0.015 ms, -5.3%)
    (0x9c15f00bc28065f6, OptProfile::AggressiveSinkRematWide),  // cs 0.082 -> 0.068 ms (-0.014 ms, -17.5%; Exp 13B)
    (0x5a51983c7d66607b, OptProfile::WideLoads),                // cs 0.160 -> 0.146 ms (-0.014 ms, -8.7%; Exp 13B)
    (0xd6dba265fd10bc2b, OptProfile::AggressiveSinkRematWide),  // cs 0.079 -> 0.066 ms (-0.013 ms, -16.2%; Exp 13B)
    (0x7a071f906f98311b, OptProfile::WideLoads),                // cs 0.458 -> 0.445 ms (-0.013 ms, -2.8%; Exp 13B)
    (0x407e2119439e40e1, OptProfile::WideLoads),                // cs* 0.310 -> 0.156 ms (-0.154 ms, -50%; Sweep 2 verified)
    (0x9be0368502fe75a0, OptProfile::WideLoads),                // cs* 0.123 -> 0.068 ms (-0.055 ms, -45%; Sweep 2 verified)
    (0xb6df66af105d8b2d, OptProfile::LoopOnlyDescWide),         // cs* 0.135 -> 0.097 ms (-0.038 ms, -28%; Sweep 2 verified)
    (0xbba90b2f0ff2eada, OptProfile::LoopOnlyDescWide),         // cs 0.756 -> 0.727 ms (-0.029 ms, -3.8%; Sweep 2 verified)
    (0x5b6eed17c131f881, OptProfile::NoHoistWide),              // cs* 0.196 -> 0.170 ms (-0.026 ms, -13.3%; Sweep 2 verified)
    (0x231d2daa66789312, OptProfile::LoopOnlyDescWide),         // cs 0.137 -> 0.128 ms (-0.009 ms, -6.6%; Sweep 2 verified)
    (0xd9978c76c746d809, OptProfile::WideLoads),                // cs 0.129 -> 0.120 ms (-0.009 ms, -7.0%; Sweep 2 verified)
    (0x9a6eb0b35e956927, OptProfile::LoopOnlyDescWide),         // cs 0.091 -> 0.084 ms (-0.007 ms, -7.7%; Sweep 2 verified)

    // --- Verified Pixel & Paired Mesh Shader Winners ---
    (0x48e74d16cbfa45e3, OptProfile::BalancedRematWide),        // ps 1.490 -> 1.357 ms (-0.016 ms vs Balanced; Exp 13B)
    (0xa944b2f732760372, OptProfile::BalancedRematWide),        // ps sibling of 48e74d16 (0.222 ms, identical CFG/ABI)
    (0xe5a6ec7657990b89, OptProfile::NoHoistWide),              // ps 0.350 -> 0.338 ms (-0.012 ms, -3.4%; Sweep 2 verified)
    (0x21e71a8255a23fba, OptProfile::NoHoist),                  // ps 0.595 -> 0.545 ms (-0.050 ms, -8.4%)
    (0x94d281151ca58b4f, OptProfile::LoopOnlyDescWide),         // ps 0.518 -> 0.481 ms (-0.037 ms, -7.1%; Exp 13B)
    (0xef5409053e14aa82, OptProfile::LoopOnlyDescWide),         // ms paired with 94d281151ca58b4f
    (0x6695d7f5e3f6d351, OptProfile::WideLoads),                // ps 0.394 -> 0.362 ms (-0.032 ms, -8.1%; 370 scalar loads)
    (0x818a9a0ec6a53abb, OptProfile::AggressiveSinkRemat),      // ps 0.120 -> 0.110 ms (-0.010 ms, -8.3%)
    (0x093c64546c55554e, OptProfile::AggressiveSinkRemat),      // ms paired with 818a9a0ec6a53abb
    (0x78a7a69c077ecfdc, OptProfile::BalancedSinkRemat),        // ps 0.234 -> 0.211 ms (-0.023 ms, -9.8%)
    (0xb36c288fccc767b0, OptProfile::BalancedSinkRemat),        // ps 0.071 -> 0.053 ms (-0.018 ms, -25.4%)
    (0x3488a0567a9d10df, OptProfile::WideLoads),                // ps 0.043 -> 0.027 ms (-0.016 ms, -38.3%; Exp 13B)
    (0x8fc72d8fa74c12f0, OptProfile::WideLoads),                // ms paired with 3488a0567a9d10df
    (0xa0f0a3c97bd2074d, OptProfile::NoHoistWide),              // ps 0.038 -> 0.022 ms (-0.016 ms, -41.4%; Exp 13B)
    (0x4ee6e34d8e008c63, OptProfile::NoHoistWide),              // ms paired with a0f0a3c97bd2074d
    (0x398971d1222d8f95, OptProfile::Aggressive),               // ps 0.120 -> 0.108 ms (-0.012 ms, -10.0%)
    (0x1cd9bc634417a981, OptProfile::BalancedRemat),            // ps 0.375 -> 0.345 ms (-0.030 ms)
    (0x3711fdad456538a1, OptProfile::RematOnly),                // ps 0.134 -> 0.121 ms (-0.013 ms, -9.7%)
    (0xea2eadde55090b27, OptProfile::RematOnly),                // ms paired with 3711fdad456538a1

    // --- Explicit Standard Pins (prevent Auto Balanced heuristic from hurting hot-loop shaders) ---
    (0xbad01f53f53248e5, OptProfile::Standard),                 // cs keep Standard over Balanced (0.264 vs 0.296 ms)
    (0x117143a278e9a631, OptProfile::Standard),                 // cs keep Standard over Balanced (0.318 vs 0.351 ms)
    (0x6318f669e4f17d65, OptProfile::Standard),                 // ps keep Standard over Balanced (1.082 vs 1.619 ms)
    (0x1af4a50c7fb40c97, OptProfile::Standard),                 // ps keep Standard over Balanced (1.072 vs 1.145 ms)
    (0x8cb27ccf2d50c606, OptProfile::Standard),                 // cs keep Standard
    (0x982f3cccd5c04294, OptProfile::Standard),                 // cs keep Standard
    (0x488b12f581b37bfc, OptProfile::Standard),                 // cs keep Standard
]
