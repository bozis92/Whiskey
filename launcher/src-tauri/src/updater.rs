use std::{
    cmp::Ordering,
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tempfile::NamedTempFile;
use zip::ZipArchive;

use crate::process;

pub const REPO: &str = env!("WHISKEY_UPDATE_REPO");
pub const ASSET_NAME: &str = "whiskey-win64.zip";
pub const CHECKSUMS_NAME: &str = "SHA256SUMS.txt";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_RELEASE_ZIP: u64 = 256 * 1024 * 1024;
const MAX_RELEASE_MEMBER: u64 = 128 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_name: String,
    pub release_url: String,
    pub notes: String,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
    pub checksums_url: Option<String>,
    pub source: String,
    #[serde(skip)]
    signed_digest: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgress {
    pub stage: String,
    pub message: String,
    pub bytes: u64,
    pub total: Option<u64>,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: String,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let (core, pre) = match stripped.split_once('-') {
        Some((c, p)) => (c, p.to_owned()),
        None => (stripped, String::new()),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

pub fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

fn parse_checksum(contents: &str, filename: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next().unwrap_or("").trim_start_matches('*');
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && (name.eq_ignore_ascii_case(filename)
                || Path::new(name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(filename)))
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

// Verify the exact bytes signed by the publisher before showing a new
// version. Bind both the repository and tag to the ZIP's digest.
fn verified_digest(text: &str, repo: &str, version: &str) -> Result<String> {
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
    let (manifest, hex) = text.rsplit_once("# RSA-SHA256 ").context("Missing publisher signature")?;
    let hex = hex.trim_end();
    ensure!(hex.len() == 768 && hex.is_ascii(), "Invalid signature format");
    let signature = (0..hex.len()).step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i+2], 16))
        .collect::<Result<Vec<_>, _>>()?;
    let public_key = include_bytes!("../update-public.der");
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, public_key.as_slice())
        .verify(manifest.as_bytes(), &signature)
        .map_err(|_| anyhow!("Whiskey publisher signature verification failed"))?;
    ensure!(manifest.starts_with(&format!("# Whiskey {repo} v{version}\n")),
        "Release source or version does not match the signed manifest");
    parse_checksum(manifest, ASSET_NAME).context("Missing signed Whiskey ZIP checksum")
}

fn signed_checksum(client: &Client, url: &str, version: &str) -> Result<String> {
    let response = client.get(url).send()?.error_for_status()?;
    let mut body = String::new();
    response.take(16385).read_to_string(&mut body)?;
    ensure!(body.len() <= 16384, "Release manifest too large");
    verified_digest(&body, REPO, version)
}

fn release_asset(repo: &str, tag: &str, name: &str, url: &str) -> bool {
    !repo.is_empty()
        && !tag.is_empty()
        && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        && url.strip_prefix("https://github.com/")
            .and_then(|path| path.strip_suffix(&format!("/releases/download/{tag}/{name}")))
            .is_some_and(|owner_project| owner_project.eq_ignore_ascii_case(repo))
}

fn http_client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() < 5 && url.scheme() == "https"
                && matches!(url.host_str(), Some("github.com" | "objects.githubusercontent.com"
                    | "release-assets.githubusercontent.com" | "api.github.com"))
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .user_agent(format!("Whiskey-Launcher/{CURRENT_VERSION}"))
        .build()
        .context("Creating HTTP client for updater")
}

/// Remove any `.old` / `.new` launcher artifact left behind by a previous self-update.
pub fn cleanup_old_launcher() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old = append_suffix(&exe, ".old");
    if old.is_file() {
        let _ = fs::remove_file(&old);
    }
    let staged = append_suffix(&exe, ".new");
    if staged.is_file() {
        let _ = fs::remove_file(&staged);
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Only the fork selected at build time can supply an update.
pub fn check() -> Result<UpdateInfo> {
    ensure!(!REPO.is_empty(), "This build has no Whiskey update repository configured.");
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let client = http_client(Duration::from_secs(20))?;
    let request = client.get(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    let name = "GitHub";
    let response = request
        .send()
        .with_context(|| format!("Checking {name} for Whiskey updates"))?;
    ensure!(
        response.status().is_success(),
        "{name} returned HTTP {}",
        response.status()
    );
    let mut body = String::new();
    response.take(2_097_153).read_to_string(&mut body)?;
    ensure!(body.len() <= 2_097_152, "Release metadata too large");
    let release: GitHubRelease = serde_json::from_str(&body)
        .with_context(|| format!("Parsing the {name} release metadata"))?;
    let latest_version = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned();
    let asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(ASSET_NAME));
    let checksums = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(CHECKSUMS_NAME));
    let update_available = is_newer(CURRENT_VERSION, &latest_version);
    if update_available {
        for (file, entry) in [(ASSET_NAME, asset), (CHECKSUMS_NAME, checksums)] {
            ensure!(entry.is_some_and(|a| release_asset(REPO, &release.tag_name, file, &a.browser_download_url)),
                "Missing or invalid Whiskey release file {file}");
        }
    }

    let signed_digest = if update_available {
        let sums = checksums.context("Missing release manifest")?;
        Some(signed_checksum(&client, &sums.browser_download_url, &latest_version)?)
    } else {
        None
    };
    Ok(UpdateInfo {
        signed_digest,
        current_version: CURRENT_VERSION.to_owned(),
        latest_version,
        update_available,
        release_name: release.name.filter(|n| !n.is_empty()).unwrap_or(release.tag_name),
        release_url: if !release.html_url.starts_with(&format!("https://github.com/{REPO}/releases/")) {
            format!("https://github.com/{REPO}/releases/latest")
        } else {
            release.html_url
        },
        notes: release.body.unwrap_or_default(),
        asset_url: asset.map(|a| a.browser_download_url.clone()),
        asset_size: asset.map(|a| a.size),
        checksums_url: checksums.map(|a| a.browser_download_url.clone()),
        source: name.to_owned(),
    })
}

fn emit_progress(app: &AppHandle, stage: &str, message: impl Into<String>, bytes: u64, total: Option<u64>) {
    let _ = app.emit(
        "update-progress",
        UpdateProgress {
            stage: stage.to_owned(),
            message: message.into(),
            bytes,
            total,
        },
    );
}

fn download_verified_zip(
    app: &AppHandle,
    client: &Client,
    info: &UpdateInfo,
    dir: &Path,
) -> Result<NamedTempFile> {
    let asset_url = info
        .asset_url
        .as_deref()
        .context("Release is missing whiskey-win64.zip")?;

    let expected_hash = info.signed_digest.as_deref().context("Missing verified publisher digest")?;

    emit_progress(
        app,
        "downloading",
        format!("Downloading Whiskey v{}…", info.latest_version),
        0,
        info.asset_size,
    );
    let mut response = client
        .get(asset_url)
        .send()
        .context("Downloading whiskey-win64.zip")?;
    ensure!(
        response.status().is_success(),
        "Update download returned HTTP {}",
        response.status()
    );
    let total = response.content_length().or(info.asset_size);
    if let Some(len) = total {
        ensure!(len <= MAX_RELEASE_ZIP, "Update archive exceeds size limit");
    }

    let mut temp = NamedTempFile::new_in(dir)
        .or_else(|_| NamedTempFile::new())
        .context("Creating temporary download file")?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    loop {
        let n = response
            .read(&mut buffer)
            .context("Reading update archive")?;
        if n == 0 {
            break;
        }
        downloaded += n as u64;
        ensure!(
            downloaded <= MAX_RELEASE_ZIP,
            "Update archive exceeded size limit"
        );
        hasher.update(&buffer[..n]);
        temp.write_all(&buffer[..n])
            .context("Writing update archive")?;
        if last_emit.elapsed() >= Duration::from_millis(100) {
            emit_progress(
                app,
                "downloading",
                format!("Downloading Whiskey v{}…", info.latest_version),
                downloaded,
                total,
            );
            last_emit = Instant::now();
        }
    }
    temp.flush().context("Flushing update archive")?;
    temp.as_file_mut().seek(SeekFrom::Start(0))?;

    emit_progress(
        app,
        "verifying",
        "Verifying SHA-256 checksum…",
        downloaded,
        total,
    );
    let actual_hash = format!("{:x}", hasher.finalize());
    ensure!(
        actual_hash.eq_ignore_ascii_case(expected_hash),
        "SHA-256 mismatch for {ASSET_NAME}: expected {expected_hash}, got {actual_hash}"
    );

    Ok(temp)
}

/// Relative path allowed to be extracted from a Whiskey release archive.
/// Never touches `data/`, `cache/`, runtime DLL folders, `launcher-config.json`, or game files.
fn allowed_release_entry(raw: &str) -> Option<PathBuf> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty() || trimmed.ends_with('/') || trimmed.contains(':') {
        return None;
    }
    let path = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) if !part.to_string_lossy().ends_with([' ', '.']) => clean.push(part),
            _ => return None,
        }
    }
    let mut iter = clean.components();
    let first = iter.next()?.as_os_str().to_str()?;
    let second = iter.next();
    match (first, second) {
        (
            "whiskey.exe" | "whiskey-launcher.exe" | "LICENSE" | "README.md"
            | "CHANGELOG.md",
            None,
        ) => Some(clean),
        ("scripts" | "licenses" | "shader-replace", Some(_)) => Some(clean),
        _ => None,
    }
}

fn write_atomic_file(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .context("Missing destination parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("Creating folder {}", parent.display()))?;
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("Creating temp file in {}", parent.display()))?;
    temp.write_all(bytes)
        .with_context(|| format!("Writing {}", dest.display()))?;
    temp.flush()?;
    match temp.persist(dest) {
        Ok(_) => Ok(()),
        Err(err) => {
            // On Windows `persist` fails if destination is read-only or locked; try explicit replace.
            let file = err.file;
            if dest.exists() {
                fs::remove_file(dest).with_context(|| {
                    format!(
                        "Could not replace {} — close Whiskey / the game before updating",
                        dest.display()
                    )
                })?;
            }
            file.persist(dest)
                .map(|_| ())
                .map_err(|e| anyhow!("Replacing {}: {}", dest.display(), e.error))
        }
    }
}

fn self_replace_executable(current_exe: &Path, new_bytes: &[u8]) -> Result<()> {
    let parent = current_exe
        .parent()
        .context("Current launcher path has no parent directory")?;
    let staged = append_suffix(current_exe, ".new");
    let backup = append_suffix(current_exe, ".old");

    {
        let mut f = File::create(&staged)
            .with_context(|| format!("Staging {}", staged.display()))?;
        f.write_all(new_bytes)
            .with_context(|| format!("Writing {}", staged.display()))?;
        f.flush()?;
    }

    if backup.exists() {
        let _ = fs::remove_file(&backup);
    }

    // Windows allows renaming a running executable on the same volume.
    fs::rename(current_exe, &backup).with_context(|| {
        format!(
            "Backing up running launcher in {} before replacement",
            parent.display()
        )
    })?;

    if let Err(err) = fs::rename(&staged, current_exe) {
        let _ = fs::rename(&backup, current_exe);
        let _ = fs::remove_file(&staged);
        return Err(err).with_context(|| format!("Installing updated {}", current_exe.display()));
    }

    Ok(())
}

/// Extract validated payload entries from `archive_file` into `install_dir`.
/// Returns the new `whiskey-launcher.exe` bytes separately so the caller can perform
/// self-replacement only after every non-launcher file (including `whiskey.exe`) succeeds.
fn apply_archive(archive_file: File, install_dir: &Path) -> Result<Vec<u8>> {
    let mut archive = ZipArchive::new(archive_file).context("Opening downloaded ZIP archive")?;
    let mut entries: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut remaining = 512 * 1024 * 1024u64;
    let mut launcher_bytes: Option<Vec<u8>> = None;
    let mut installed_whiskey_exe = false;

    for i in 0..archive.len() {
        let mut member = archive.by_index(i).context("Reading ZIP entry")?;
        if member.is_dir() {
            continue;
        }
        let Some(rel) = allowed_release_entry(member.name()) else {
            continue;
        };
        ensure!(
            member.size() <= MAX_RELEASE_MEMBER.min(remaining),
            "Archive member {} exceeds size limit",
            rel.display()
        );
        let mut bytes = Vec::with_capacity(member.size().min(MAX_RELEASE_MEMBER) as usize);
        member
            .by_ref()
            .take(MAX_RELEASE_MEMBER + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("Extracting {}", rel.display()))?;
        ensure!(
            bytes.len() as u64 <= MAX_RELEASE_MEMBER,
            "Archive member {} exceeded size limit",
            rel.display()
        );
        remaining = remaining.checked_sub(bytes.len() as u64)
            .context("Whiskey archive exceeds the unpacked size limit")?;
        if rel == Path::new("whiskey-launcher.exe") {
            ensure!(launcher_bytes.is_none(), "Duplicate Whiskey launcher");
            launcher_bytes = Some(bytes);
        } else {
            if rel == Path::new("whiskey.exe") {
                ensure!(!installed_whiskey_exe && !bytes.is_empty(), "Invalid Whiskey core");
                installed_whiskey_exe = true;
            }
            entries.push((rel, bytes));
        }
    }

    let launcher = launcher_bytes.filter(|bytes| !bytes.is_empty())
        .context("Whiskey release is missing the launcher")?;
    ensure!(installed_whiskey_exe, "Whiskey release is missing the core");

    // Replace whiskey.exe first so if an external game process holds a lock we abort cleanly
    // before touching shader-replace/ or the launcher executable.
    entries.sort_by_key(|(rel, _)| if rel == Path::new("whiskey.exe") { 0 } else { 1 });

    // Track shipped shader-replace/ files so retired .dxil/.views files left over from
    // older releases are pruned once the new release is written.
    let mut new_shader_files = std::collections::HashSet::new();
    for (rel, bytes) in entries {
        if let Ok(inner) = rel.strip_prefix("shader-replace") {
            if let Some(name) = inner.file_name() {
                new_shader_files.insert(name.to_ascii_lowercase());
            }
        }
        let dest = install_dir.join(&rel);
        write_atomic_file(&dest, &bytes)?;
    }
    if !new_shader_files.is_empty() {
        let shader_dir = install_dir.join("shader-replace");
        if let Ok(read_dir) = fs::read_dir(&shader_dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                let filename = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if path.is_file()
                    && crate::pcsetup::SHIPPED_SHADERS.binary_search(&filename.as_str()).is_ok()
                    && !new_shader_files.contains(&entry.file_name().to_ascii_lowercase())
                {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    Ok(launcher)
}

/// Download, SHA-256 verify, extract, self-replace, and relaunch Whiskey from the latest GitHub Release.
pub fn install_and_restart(app: &AppHandle, core_exe: &Path) -> Result<UpdateInfo> {
    let info = check()?;
    if !info.update_available {
        bail!("Whiskey v{} is already up to date", info.current_version);
    }

    let current_exe = std::env::current_exe().context("Locating current launcher executable")?;
    let install_dir = current_exe.parent().context("Missing Whiskey install directory")?;
    let local_core = install_dir.join("whiskey.exe");
    ensure!(current_exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case("whiskey-launcher.exe"))
        && local_core.is_file()
        && (core_exe.as_os_str().is_empty() || core_exe.canonicalize()? == local_core.canonicalize()?),
        "Keep whiskey-launcher.exe beside whiskey.exe and select that copy before updating.");

    let client = http_client(Duration::from_secs(300))?;
    let temp = download_verified_zip(app, &client, &info, install_dir)?;

    emit_progress(
        app,
        "installing",
        format!("Installing Whiskey v{}…", info.latest_version),
        0,
        None,
    );
    let archive_file = temp.reopen().context("Reopening downloaded update archive")?;
    let launcher = apply_archive(archive_file, install_dir)?;
    drop(temp);
    self_replace_executable(&current_exe, &launcher)?;

    emit_progress(
        app,
        "restarting",
        format!("Updated to v{} — restarting Whiskey…", info.latest_version),
        0,
        None,
    );

    process::command(&current_exe)
        .spawn()
        .with_context(|| format!("Relaunching {}", current_exe.display()))?;
    app.exit(0);
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    // Offline release check. Opt in against the actual signed distribution.
    #[test]
    #[ignore = "requires packaged release assets"]
    fn signed_distribution() {
        let root = PathBuf::from(std::env::var_os("WHISKEY_TEST_ASSETS").unwrap());
        let manifest = fs::read_to_string(root.join(CHECKSUMS_NAME)).unwrap();
        let digest = verified_digest(&manifest, REPO, CURRENT_VERSION).unwrap();
        let bytes = fs::read(root.join(ASSET_NAME)).unwrap();
        assert_eq!(digest, format!("{:x}", Sha256::digest(&bytes)));
        assert!(verified_digest(&manifest, REPO, "0.0.0").is_err());
        assert!(verified_digest(&manifest, "other/project", CURRENT_VERSION).is_err());
        let altered = manifest.replace("whiskey-source.zip", "different.zip");
        assert!(verified_digest(&altered, REPO, CURRENT_VERSION).is_err());
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("launcher-config.json"), "keep").unwrap();
        let launcher = apply_archive(File::open(root.join(ASSET_NAME)).unwrap(), dir.path()).unwrap();
        assert!(launcher.starts_with(b"MZ"));
        assert_eq!(fs::read_to_string(dir.path().join("launcher-config.json")).unwrap(), "keep");
        assert!(dir.path().join("whiskey.exe").is_file());
    }

    #[test]
    fn semver_ordering_handles_v_prefix_and_prereleases() {
        assert!(is_newer("0.1.1", "0.2.0"));
        assert!(is_newer("0.1.1", "v0.2.0"));
        assert!(is_newer("0.2.9", "0.2.10"));
        assert!(is_newer("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.1.9"));
        assert!(!is_newer("0.2.0", "0.2.0-rc.1"));
        assert!(!is_newer("0.2.0", "not-a-version"));
    }

    #[test]
    fn parses_sha256sums_lines() {
        let hash = "6d8e088e9e26c112fccf49f4655b974637f537947412da59fe8942ec71a720ae";
        let text = format!("# release sums\n{hash}  whiskey-win64.zip\n");
        assert_eq!(parse_checksum(&text, ASSET_NAME).as_deref(), Some(hash));
        let star = format!("{} *dist/whiskey-win64.zip\n", hash.to_uppercase());
        assert_eq!(parse_checksum(&star, ASSET_NAME).as_deref(), Some(hash));
        assert_eq!(parse_checksum("badhash  whiskey-win64.zip", ASSET_NAME), None);
    }

    #[test]
    fn archive_extraction_updates_release_files_and_preserves_user_data() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let save_file = data_dir.join("settings.ini");
        fs::write(&save_file, b"heat_haze=off\n").unwrap();

        let zip_path = dir.path().join("release.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            zw.start_file("whiskey.exe", opts).unwrap();
            zw.write_all(b"NEW-WHISKEY-CORE").unwrap();
            zw.start_file("whiskey-launcher.exe", opts).unwrap();
            zw.write_all(b"NEW-LAUNCHER").unwrap();
            zw.start_file("shader-replace/0123456789abcdef.pixel.dxil", opts)
                .unwrap();
            zw.write_all(b"SHADER").unwrap();
            // Disallowed entries (traversal and user data) must be ignored.
            zw.start_file("../escape.txt", opts).unwrap();
            zw.write_all(b"NOPE").unwrap();
            zw.start_file("data/settings.ini", opts).unwrap();
            zw.write_all(b"OVERWRITE").unwrap();
            zw.finish().unwrap();
        }

        let launcher = apply_archive(File::open(&zip_path).unwrap(), dir.path()).unwrap();
        assert_eq!(launcher.as_slice(), b"NEW-LAUNCHER");
        assert_eq!(fs::read(dir.path().join("whiskey.exe")).unwrap(), b"NEW-WHISKEY-CORE");
        assert_eq!(
            fs::read(dir.path().join("shader-replace/0123456789abcdef.pixel.dxil")).unwrap(),
            b"SHADER"
        );
        // User data untouched!
        assert_eq!(fs::read(&save_file).unwrap(), b"heat_haze=off\n");
        assert!(!dir.path().parent().unwrap().join("escape.txt").exists());
    }

    #[test]
    fn pinned_release_requires_our_repository_tag_and_asset() {
        let url = "https://github.com/example/whiskey/releases/download/v1.2.3/whiskey-win64.zip";
        assert!(release_asset("example/whiskey", "v1.2.3", ASSET_NAME, url));
        assert!(!release_asset("other/whiskey", "v1.2.3", ASSET_NAME, url));
        assert!(!release_asset("example/whiskey", "v1.2.4", ASSET_NAME, url));
        assert!(!release_asset("example/whiskey", "v1.2.3", CHECKSUMS_NAME, url));
        assert!(allowed_release_entry("vodka.exe").is_none());
        assert!(allowed_release_entry("larp.exe").is_none());
        assert!(allowed_release_entry("scripts/.. /settings.ini").is_none());
        assert!(allowed_release_entry("scripts/asset:stream").is_none());
    }
}
