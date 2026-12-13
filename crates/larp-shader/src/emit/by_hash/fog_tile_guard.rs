// From larpcity/larp PR #2998 (GPL-3.0-or-later).
&[
    0x7DA8_000C, // v_cmpx_gt_u32 s12, v0 (x < width)
    0x7DA8_0A0D, // v_cmpx_gt_u32 s13, v5 (y < height)
    0xBF88_0016, // s_cbranch_execz 0x7b4 (exit before the atomic and store)
]
