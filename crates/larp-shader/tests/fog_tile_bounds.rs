// From larpcity/larp PR #2998 (GPL-3.0-or-later).
use larp_shader::gfx10::{self, Fields, Operand};

const GUARD: &[u32] = include!("../src/emit/by_hash/fog_tile_guard.rs");

fn bounds_compares() -> [(usize, usize); 2] {
    let end = 0x7b4 - 0x750;
    let mut code = vec![0xbf81_0000_u32; end / 4 + 1];
    code[..GUARD.len()].copy_from_slice(GUARD);
    let bytes: Vec<_> = code.into_iter().flat_map(u32::to_le_bytes).collect();
    let ins = gfx10::decode(&bytes).unwrap();
    assert_eq!(ins.len(), 5);
    assert_eq!(ins[2].name(), Some("s_cbranch_execz"));
    assert_eq!(ins[3].offset, GUARD.len() * 4);
    assert_eq!(ins[4].offset, end);

    std::array::from_fn(|i| {
        assert_eq!(ins[i].name(), Some("v_cmpx_gt_u32"));
        let Fields::Valu(operands) = ins[i].fields(false) else {
            panic!("expected a vector compare");
        };
        let [Operand::Scalar { code, .. }, Operand::Vector { reg, .. }] = operands.src[..] else {
            panic!("expected a scalar dimension and a vector coordinate");
        };
        let dimension = match code {
            12 => 0, // width
            13 => 1, // height
            _ => panic!("unexpected dimension register s{code}"),
        };
        let coordinate = match reg {
            0 => 0, // x
            5 => 1, // y
            _ => panic!("unexpected coordinate register v{reg}"),
        };
        (dimension, coordinate)
    })
}

fn append_lanes(
    compares: [(usize, usize); 2],
    size: [u32; 2],
    tiles: [[u32; 2]; 4],
) -> Option<[bool; 4]> {
    let mut exec = [true; 4];
    for (dimension, coordinate) in compares {
        for (active, tile) in exec.iter_mut().zip(tiles) {
            *active &= size[dimension] > tile[coordinate];
        }
    }
    exec.contains(&true).then_some(exec)
}

#[test]
fn partial_fog_groups_only_reserve_visible_tiles() {
    const SIZES: [u32; 5] = [1, 2, 159, 160, 161];
    let compares = bounds_compares();
    for width in SIZES {
        for height in SIZES {
            let size = [width, height];
            for axis in 0..2 {
                let n = size[axis];
                for split in [0, 1, 2, n.saturating_sub(1), n, n + 1] {
                    let mut lists = [Vec::new(), Vec::new()];
                    for y in (0..height + 2).step_by(2) {
                        for x in (0..width + 2).step_by(2) {
                            let tiles = [[x, y], [x + 1, y], [x, y + 1], [x + 1, y + 1]];
                            let Some(exec) = append_lanes(compares, size, tiles) else {
                                continue;
                            };
                            for (active, tile) in exec.into_iter().zip(tiles) {
                                if active {
                                    let class = usize::from(tile[axis] < split);
                                    lists[class].push(tile);
                                }
                            }
                        }
                    }
                    assert_eq!(lists[1].len(), (split.min(n) * size[1 - axis]) as usize);
                    let mut seen = vec![false; (width * height) as usize];
                    for [x, y] in lists.into_iter().flatten() {
                        assert!(
                            x < width && y < height,
                            "tile ({x},{y}) outside {width}x{height}"
                        );
                        let slot = &mut seen[(y * width + x) as usize];
                        assert!(!*slot, "duplicate tile ({x},{y}) in {width}x{height}");
                        *slot = true;
                    }
                    assert!(
                        seen.iter().all(|&present| present),
                        "missing tile in {width}x{height}"
                    );
                }
            }
        }
    }
}

#[test]
fn fog_guard_checks_unsigned_coordinates_before_append() {
    let compares = bounds_compares();
    for axis in 0..2 {
        let tiles_at = |values: [u32; 4]| {
            values.map(|value| {
                let mut tile = [0, 0];
                tile[axis] = value;
                tile
            })
        };
        assert_eq!(
            append_lanes(
                compares,
                [160, 160],
                tiles_at([159, 160, u32::MAX, 1 << 31])
            ),
            Some([true, false, false, false])
        );

        for (bound, coords, expected) in [
            (0, [0, 1, 1 << 31, u32::MAX], None),
            (
                1 << 31,
                [i32::MAX as u32, 1 << 31, u32::MAX - 1, u32::MAX],
                Some([true, false, false, false]),
            ),
            (
                u32::MAX,
                [i32::MAX as u32, 1 << 31, u32::MAX - 1, u32::MAX],
                Some([true, true, true, false]),
            ),
        ] {
            let mut size = [1, 1];
            size[axis] = bound;
            assert_eq!(append_lanes(compares, size, tiles_at(coords)), expected);
        }
    }
}

#[test]
fn largest_fog_grid_keeps_both_lists_addressable() {
    const D3D12_TEXTURE_AXIS: u32 = 16_384;
    let axis = D3D12_TEXTURE_AXIS.div_ceil(8);
    let last = axis - 1;
    let tiles = [[last, last], [axis, last], [last, axis], [u32::MAX, last]];
    assert_eq!(
        append_lanes(bounds_compares(), [axis, axis], tiles),
        Some([true, false, false, false])
    );

    let axis = i32::try_from(axis).unwrap();
    let stride = axis.checked_mul(axis).unwrap();
    assert_eq!(stride, 4_194_304);
    assert_eq!(stride.checked_add(stride - 1), Some(8_388_607));
}

/// Runs only with `LARP_CREATED_SHADERS` set to a local `created-shaders.bin`.
#[test]
fn fog_early_exits_skip_no_barrier() {
    const LEN: usize = 2240;
    const FNV: u64 = 0x344d_95a2_00f6_26b7;
    let Some(path) = std::env::var_os("LARP_CREATED_SHADERS") else {
        return;
    };
    let file = std::fs::read(path).unwrap();
    assert_eq!(&file[..8], b"VICPSHD1");
    let fnv = |b: &[u8]| b.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    let mut at = 8;
    let mut code = None;
    while code.is_none() && at + 4 <= file.len() {
        let len = u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        let Some(container) = file.get(at + 4..at + 4 + len) else { break };
        at += 4 + len;
        let Some(dxil) = larp_shader::Container::parse(container).ok().and_then(|c| c.part(larp_shader::FourCC::DXIL).map(|p| p.data.to_vec()))
        else {
            continue;
        };
        code = larp_shader::native_programs(&dxil)
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.code)
            .find(|c| c.len() == LEN && fnv(c) == FNV);
    }
    let Some(code) = code else {
        eprintln!("fog tile bounds: the program is not in that file, not checked");
        return;
    };
    let skipped = |i: &&gfx10::Instruction| (0x708..0x7b4).contains(&i.offset);
    let ins = gfx10::decode(&code).unwrap();
    for i in ins.iter().filter(skipped) {
        eprintln!("{:#05x} {}", i.offset, i.text(false));
    }
    assert!(ins.iter().filter(skipped).all(|i| !i.name().is_some_and(|n| n.contains("barrier"))));
    assert!(code[0x708..0x7b4].chunks(4).all(|w| u32::from_le_bytes(w.try_into().unwrap()) >> 16 != 0xbf8a));
    assert!(GUARD.iter().all(|w| w >> 16 != 0xbf8a));
}
