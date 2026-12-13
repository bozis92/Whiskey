//! Everything specific to the title: its container formats, build
//! identities, and the hooks we place in its code (located by per-build
//! offsets or byte-pattern signatures).

pub mod hooks;
pub mod mips;
pub mod prompts;
pub mod settings;
pub mod sgd5;
pub mod subrender;

/// A single machine-code patch within a known build image.
#[derive(Debug, Clone, Copy)]
pub struct CodePatch {
    pub name: &'static str,
    pub rva: usize,
    pub expect: &'static [u8],
    pub write: &'static [u8],
}

/// A specific build of the title executable we know how to run.
#[derive(Debug, Clone, Copy)]
pub struct KnownBuild {
    /// Our own label, e.g. "1.0.0 retail".
    pub label: &'static str,
    /// BLAKE3 of the original executable, hex.
    pub blake3: &'static str,
    /// Checked offsets for the button prompt hook.
    pub key_prompts: prompts::HookOffsets,
    /// Spatial reflection and shadow denoisers replaced by DLSS Ray Reconstruction.
    pub denoiser_filters: &'static [CodePatch],
    /// Temporal reflection and GI history, disabled only by LARP_TITLE_DENOISERS=0.
    pub denoiser_histories: &'static [CodePatch],
}

/// Builds for which we have checked denoiser offsets.
pub const KNOWN_BUILDS: &[KnownBuild] = &[KnownBuild {
    label: "Series X 1.0.2.1",
    blake3: "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
    key_prompts: prompts::HookOffsets {
        movie_address_builder: prompts::PointerOffset(0x62f_3388),
        string_assign: prompts::CodeOffset(0xeb_ba60),
        class_lookup: prompts::CodeOffset(0x58f_2b90),
        // push rsi; push rdi; push rbx; sub rsp, 0x60
        class_lookup_entry: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x60],
    },
    denoiser_filters: &[
        CodePatch {
            name: "reflections: spatial filter off",
            rva: 0x15e_b674,
            expect: &[0x0f, 0x97, 0x05, 0xdd, 0x28, 0x56, 0x05],
            write: &[0xc6, 0x05, 0xdd, 0x28, 0x56, 0x05, 0x00],
        },
        CodePatch {
            name: "reflections: blur count 0",
            rva: 0x1ee_d726,
            expect: &[0x8b, 0x8d, 0x38, 0x01, 0x00, 0x00],
            write: &[0x31, 0xc9, 0x0f, 0x1f, 0x40, 0x00],
        },
    ],
    denoiser_histories: &[
        CodePatch {
            name: "reflections: history length 1",
            rva: 0x358_e470,
            expect: &[0x8b, 0x0d, 0xd6, 0xfa, 0x5b, 0x03],
            write: &[0xb9, 0x01, 0x00, 0x00, 0x00, 0x90],
        },
        CodePatch {
            name: "reflections: history length 1 (second)",
            rva: 0x358_e486,
            expect: &[0x8b, 0x35, 0xc4, 0xfa, 0x5b, 0x03],
            write: &[0xbe, 0x01, 0x00, 0x00, 0x00, 0x90],
        },
        CodePatch {
            name: "reflections: camera cut each frame",
            rva: 0x22_af09,
            expect: &[0x0f, 0x84, 0x03, 0x01, 0x00, 0x00],
            write: &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
        },
        CodePatch {
            name: "GI: camera cut each frame",
            rva: 0x22_a3e9,
            expect: &[0x0f, 0x44, 0xd1],
            write: &[0x0f, 0x1f, 0x00],
        },
    ],
}];

/// Looks up a build by the BLAKE3 hash of its executable.
pub fn identify(blake3_hex: &str) -> Option<&'static KnownBuild> {
    KNOWN_BUILDS
        .iter()
        .find(|b| b.blake3.eq_ignore_ascii_case(blake3_hex))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denoiser_patches_match_lengths() {
        for build in KNOWN_BUILDS {
            for patch in build.denoiser_filters.iter().chain(build.denoiser_histories) {
                assert!(!patch.write.is_empty(), "{}", patch.name);
                assert_eq!(patch.expect.len(), patch.write.len(), "{}", patch.name);
            }
        }
    }
}
