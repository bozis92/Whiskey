//! PIX on Windows (`LARP_PIX=1`): Microsoft's capture libraries loaded
//! before the host device is made.
//!
//! PIX takes a GPU capture (a frame's D3D12 calls, each timed when it is
//! replayed) or a timing capture of a program it launched, or of one that
//! loaded `WinPixGpuCapturer.dll` and `WinPixTimingCapturer.dll` itself
//! before its first D3D12 call: PIX then attaches to the running process.
//! They are loaded from the newest version folder of PIX's installation
//! (`%ProgramFiles%\Microsoft PIX\<version>`), as Microsoft's
//! `PIXLoadLatestWinPixGpuCapturerLibrary` does. Nothing is loaded without
//! the switch: the capturer hooks the device's calls.

use std::cell::RefCell;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList;

/// D3D12 / WinPIX `BeginEvent` metadata value for a NUL-terminated UTF-16LE string
/// (`PIX_EVENT_UNICODE_VERSION = 0` in Microsoft `pix3.h`). Natively decoded by
/// NVIDIA Nsight Graphics, Microsoft PIX, RenderDoc, and D3D12 Debug.
pub(crate) const PIX_EVENT_UNICODE_VERSION: u32 = 0;

/// Maximum UTF-16 code units (excluding NUL) written to one command-list event label.
const MAX_MARKER_UNITS: usize = 255;

/// Whether the GPU capture library is in this process. The host then takes
/// only compiled pipelines that were made with it there, and without it
/// only those made without (`crate::pipeline`, the blobs' folder).
static CAPTURING: AtomicBool = AtomicBool::new(false);

/// Whether PIX's GPU capture library was loaded ([`load`]).
pub(crate) fn capturing() -> bool {
    CAPTURING.load(Ordering::Relaxed)
}

/// Evaluates `LARP_PIX_MARKERS` from a raw environment value (default off).
pub(crate) fn markers_of(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        Some(v) if !v.is_empty() => {
            !(v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false"))
        }
        _ => false,
    }
}

/// Whether `LARP_PIX_MARKERS=1` is enabled: emits D3D12 `BeginEvent`/`EndEvent`
/// UTF-16 labels on draws, compute dispatches, and layer work for NVIDIA Nsight
/// Graphics and PIX captures without requiring `LARP_CARD_TIMES=1`.
#[inline(always)]
pub(crate) fn markers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    if let Some(&on) = ON.get() {
        return on;
    }
    markers_init(&ON)
}

#[cold]
#[inline(never)]
fn markers_init(on: &OnceLock<bool>) -> bool {
    *on.get_or_init(|| {
        let enabled = markers_of(std::env::var("LARP_PIX_MARKERS").ok().as_deref());
        if enabled {
            tracing::info!("PIX/Nsight markers enabled (LARP_PIX_MARKERS=1)");
        }
        enabled
    })
}

/// Encodes `label` as a NUL-terminated UTF-16LE buffer (truncated safely on a
/// UTF-16 code-unit boundary at [`MAX_MARKER_UNITS`]).
pub(crate) fn encode_unicode_marker(label: &str, out: &mut Vec<u16>) {
    out.clear();
    for unit in label.encode_utf16().take(MAX_MARKER_UNITS) {
        out.push(if unit == 0 { b' ' as u16 } else { unit });
    }
    out.push(0);
}

thread_local! {
    static MARKER_BUF: RefCell<Vec<u16>> = RefCell::new(Vec::with_capacity(128));
}

/// Emits a D3D12 `BeginEvent` marker on `list` using [`PIX_EVENT_UNICODE_VERSION`].
pub(crate) fn begin_event(list: &ID3D12GraphicsCommandList, label: &str) {
    MARKER_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        encode_unicode_marker(label, &mut buf);
        let bytes = (buf.len() * size_of::<u16>()) as u32;
        // SAFETY: `list` is an open host command list and `buf` is a live NUL-terminated UTF-16 slice.
        unsafe {
            list.BeginEvent(PIX_EVENT_UNICODE_VERSION, Some(buf.as_ptr().cast()), bytes);
        }
    });
}

/// Emits a matching D3D12 `EndEvent` marker on `list`.
pub(crate) fn end_event(list: &ID3D12GraphicsCommandList) {
    // SAFETY: caller pairs each `begin_event` on an open host command list with `end_event`.
    unsafe {
        list.EndEvent();
    }
}

use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

/// The newest version folder of PIX's installation.
fn installed() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("ProgramFiles")?).join("Microsoft PIX");
    std::fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.join("WinPixGpuCapturer.dll").is_file())
        .max()
}

/// Loads the capture libraries if the switch is set; says which, or why not.
pub(crate) fn load() {
    if std::env::var_os("LARP_PIX").is_none() {
        return;
    }
    let Some(folder) = installed() else {
        tracing::warn!("PIX (LARP_PIX): no WinPixGpuCapturer.dll under %ProgramFiles%\\Microsoft PIX; not loaded");
        return;
    };
    for name in ["WinPixGpuCapturer.dll", "WinPixTimingCapturer.dll"] {
        let path = folder.join(name);
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: a null-terminated path.
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            let error = std::io::Error::last_os_error();
            tracing::warn!(path = %path.display(), %error, "PIX (LARP_PIX): a capture library did not load");
        } else {
            if name == "WinPixGpuCapturer.dll" {
                CAPTURING.store(true, Ordering::Relaxed);
            }
            tracing::debug!(path = %path.display(), "PIX (LARP_PIX): capture library loaded; PIX can attach to the process");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_switch_defaults_off_and_honors_values() {
        assert!(!markers_of(None));
        assert!(!markers_of(Some("")));
        assert!(!markers_of(Some("0")));
        assert!(!markers_of(Some("off")));
        assert!(!markers_of(Some("FALSE")));
        assert!(markers_of(Some("1")));
        assert!(markers_of(Some("on")));
        assert!(markers_of(Some("true")));
    }

    #[test]
    fn unicode_marker_is_nul_terminated_and_bounded() {
        let mut buf = Vec::new();
        encode_unicode_marker("compute 5cf00dc39042edaf", &mut buf);
        assert_eq!(buf.last(), Some(&0));
        assert_eq!(String::from_utf16_lossy(&buf[..buf.len() - 1]), "compute 5cf00dc39042edaf");

        let long = "x".repeat(500);
        encode_unicode_marker(&long, &mut buf);
        assert_eq!(buf.len(), MAX_MARKER_UNITS + 1);
        assert_eq!(buf.last(), Some(&0));
    }
}
