use std::{env, fs, path::PathBuf};

fn emit_shipped_shaders() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let shaders_dir = manifest_dir.join("../../shaders/replace");
    println!("cargo:rerun-if-changed={}", shaders_dir.display());

    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(&shaders_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let shipped = match ext.to_ascii_lowercase().as_str() {
                "hlsl" => path.with_extension("dxil"),
                "views" | "interface" | "cbvs" | "srvs" | "tsrvs" | "tuavs" => path,
                _ => continue,
            };
            if let Some(name) = shipped.file_name().and_then(|n| n.to_str()) {
                names.push(name.to_ascii_lowercase());
            }
        }
    }
    names.sort();
    names.dedup();

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let mut code = String::from("pub(crate) const SHIPPED_SHADERS: &[&str] = &[\n");
    for name in &names {
        code.push_str(&format!("    {name:?},\n"));
    }
    code.push_str("];\n");
    fs::write(out_dir.join("shipped_shaders.rs"), code).unwrap();
}

fn main() {
    println!("cargo:rerun-if-changed=icons/icon.ico");
    // Release identity checked by scripts/build-release.ps1 (see apps/larp/build.rs).
    println!("cargo:rerun-if-env-changed=WHISKEY_BUILD_ID");
    let id = env::var("WHISKEY_BUILD_ID").ok().filter(|v| !v.is_empty());
    println!("cargo:rustc-env=WHISKEY_BUILD_ID={}", id.as_deref().unwrap_or("dev"));
    println!("cargo:rerun-if-env-changed=WHISKEY_UPDATE_REPO");
    println!("cargo:rerun-if-env-changed=GITHUB_REPOSITORY");
    let repo = ["WHISKEY_UPDATE_REPO", "GITHUB_REPOSITORY"]
        .into_iter()
        .filter_map(|key| env::var(key).ok())
        .find(|v| !v.is_empty())
        .unwrap_or_else(|| "nerofrizzy/Whiskey".to_owned());
    if !repo.is_empty() {
        let (owner, project) = repo.split_once('/').expect("Expected GitHub owner/repo");
        for part in [owner, project] {
            assert!(!matches!(part, "" | "." | "..")
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
                "Invalid Whiskey update repository");
        }
        assert!(!repo.eq_ignore_ascii_case("skuza-oss/vodka"), "Use your Whiskey fork");
    }
    println!("cargo:rustc-env=WHISKEY_UPDATE_REPO={repo}");
    emit_shipped_shaders();
    tauri_build::build();
}
