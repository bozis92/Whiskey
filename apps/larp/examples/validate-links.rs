//! Validate actual mesh/pixel pairs from a private warm-up manifest.
//! Invoke with LARP_CACHE_DIR pointing at the candidate, never a reference.
use anyhow::{Context, Result, ensure};
use larp_hle::modules::d3d12x::{prepare_host_for_cache, use_shader_cache, warm_container};
use larp_shader::emit::{HostShader, link_mesh, link_pixel, validator::Validator};
use std::{collections::{BTreeSet, HashMap}, fs, path::PathBuf};

fn records<'a>(data: &'a [u8], tag: &[u8]) -> Result<Vec<&'a [u8]>> {
    let mut at = data.strip_prefix(tag).context("manifest version")?;
    let mut out = Vec::new();
    while !at.is_empty() {
        let len = u32::from_le_bytes(at.get(..4).context("short length")?.try_into()?) as usize;
        out.push(at.get(4..4 + len).context("truncated record")?);
        at = &at[4 + len..];
    }
    Ok(out)
}

fn main() -> Result<()> {
    let root = PathBuf::from(std::env::var_os("LARP_CACHE_DIR").context("explicit cache required")?);
    let dir = root.join("pipelines");
    let shaders = fs::read(dir.join("created-shaders.bin"))?;
    let mut containers = HashMap::new();
    for container in records(&shaders, b"VICPSHD1")? {
        let hash = u64::from_be_bytes(blake3::hash(container).as_bytes()[..8].try_into()?);
        containers.insert(hash, container);
    }
    let mut pairs = BTreeSet::new();
    for rec in records(&fs::read(dir.join("created-pipelines.bin"))?, b"VICPSOS1")? {
        let n = *rec.first().context("missing stage count")? as usize;
        let (mut mesh, mut pixel) = (None, None);
        for stage in rec.get(1..1 + n * 9).context("short stage")?.chunks_exact(9) {
            let key = u64::from_le_bytes(stage[1..].try_into()?);
            match stage[0] {
                7 => mesh = Some(key),
                1 => pixel = Some(key),
                _ => {}
            }
        }
        if let (Some(ms), Some(ps)) = (mesh, pixel) {
            pairs.insert((ms, ps));
        }
    }
    ensure!(!pairs.is_empty(), "no mesh/pixel pairs");
    use_shader_cache(root.join("shaders"));
    prepare_host_for_cache();
    let dll = Validator::default_path().context("set LARP_DXIL to an SDK dxil.dll")?;
    let mut validator = Validator::load(Some(&dll)).map_err(anyhow::Error::msg)?;
    let mut translated = HashMap::<u64, HostShader>::new();
    let mut linked = 0;
    let mut invalid = 0;
    for &(ms, ps) in &pairs {
        let mut validate = || -> Result<bool> {
            for key in [ms, ps] {
                if let std::collections::hash_map::Entry::Vacant(entry) = translated.entry(key) {
                    let bytes = containers.get(&key).context("shader absent from manifest")?;
                    entry.insert(warm_container(bytes).map_err(anyhow::Error::msg)?);
                }
            }
            let cached = &translated[&ms];
            let Some(mut variant) = link_mesh(containers[&ms], &cached.dxil, &translated[&ps].dxil, false)?
                else { return Ok(false) };
            let mut dxil = std::mem::take(&mut variant.dxil);
            variant.dxil.clone_from(&cached.dxil);
            ensure!(&variant == cached, "binding plan changed");
            validator.validate(&mut dxil).map_err(anyhow::Error::msg)?;
            let mut pixel = link_pixel(containers[&ps], false, false)?;
            let mut pixel_dxil = std::mem::take(&mut pixel.dxil);
            pixel.dxil.clone_from(&translated[&ps].dxil);
            ensure!(pixel == translated[&ps], "pixel binding plan changed");
            validator.validate(&mut pixel_dxil).map_err(anyhow::Error::msg)?;
            Ok(true)
        };
        match validate() {
            Ok(true) => linked += 1,
            Ok(false) => {}
            Err(e) => {
                eprintln!("{ms:016x}/{ps:016x} {e:#}");
                invalid += 1;
            }
        }
    }
    println!("pairs={} linked={linked} invalid={invalid}", pairs.len());
    ensure!(invalid == 0, "invalid mesh/pixel links");
    Ok(())
}
