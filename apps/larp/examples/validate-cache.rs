//! Read-only VSH5 corpus validation. Each worker owns its validator and
//! validates a private copy because dxil.dll signs containers in place.
use larp_shader::emit::validator::Validator;
use std::{fs, path::{Path, PathBuf}, sync::atomic::{AtomicUsize, Ordering::Relaxed}};

fn files(dir: &Path, paths: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files(&entry.path(), paths)?;
        } else if kind.is_file() {
            paths.push(entry.path());
        }
    }
    Ok(())
}

fn validate(path: &Path, validator: &mut Validator) -> Result<(), String> {
    let mut data = fs::read(path).map_err(|e| e.to_string())?;
    if data.len() < 12 || &data[..4] != b"VSH5" {
        return Err("not a VSH5 record".into());
    }
    let size = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    let blob = data[12..].get_mut(..size).ok_or("truncated DXIL")?;
    if blob.len() < 32 || &blob[..4] != b"DXBC" {
        return Err("missing DXBC container".into());
    }
    validator.validate(blob)
}

fn main() -> Result<(), String> {
    let path = std::env::args_os().nth(1).ok_or("expected a shaders directory")?;
    let mut paths = Vec::new();
    files(Path::new(&path), &mut paths).map_err(|e| e.to_string())?;
    if paths.is_empty() { return Err("empty corpus".into()); }
    let dll = Validator::default_path().ok_or("set LARP_DXIL to an SDK dxil.dll")?;
    let workers = std::thread::available_parallelism().map_or(1, usize::from).min(12);
    let next = AtomicUsize::new(0);
    let bad = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let mut threads = Vec::new();
        for _ in 0..workers {
            threads.push(scope.spawn(|| -> Result<(), String> {
                let mut validator = Validator::load(Some(&dll))?;
                while let Some(path) = paths.get(next.fetch_add(1, Relaxed)) {
                    if let Err(e) = validate(path, &mut validator) {
                        bad.fetch_add(1, Relaxed);
                        eprintln!("{} {e}", path.display());
                    }
                }
                Ok(())
            }));
        }
        for thread in threads {
            thread.join().map_err(|_| "validator worker panicked")??;
        }
        Ok::<(), String>(())
    })?;
    let invalid = bad.load(Relaxed);
    println!("checked={} invalid={invalid} validator={}", paths.len(), dll.display());
    if invalid != 0 { return Err("invalid shader cache entries".into()); }
    Ok(())
}
