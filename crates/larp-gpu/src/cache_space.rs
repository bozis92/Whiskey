//! Leave space for saves and logs. All rendering still runs while writes pause.
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FLOOR: u64 = 4 << 30;
const HYSTERESIS: u64 = 512 << 20;

#[derive(Default)]
struct State {
    at: Option<Instant>,
    free: Option<u64>,
    charged: u64,
    paused: bool,
}

fn space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    // SAFETY: live zero-terminated path and an output for this user's quota.
    let ok = unsafe {
        GetDiskFreeSpaceExW(dir.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}

impl State {
    fn admit(&mut self, len: usize) -> bool {
        let requested = self.charged.saturating_add((len as u64).saturating_add(4095) & !4095);
        let floor = FLOOR + if self.paused { HYSTERESIS } else { 0 };
        let pause = self.free.is_some_and(|f| f.saturating_sub(requested) < floor);
        if self.paused != pause {
            tracing::warn!(pause, available = ?self.free, "disk cache reserve changed, rendering continues");
            self.paused = pause;
        }
        if !pause {
            self.charged = requested;
        }
        !pause
    }
}

pub(crate) fn admit(dir: &Path, len: usize) -> bool {
    // Shader and PSO directories are siblings under the application cache.
    static CACHE: Mutex<State> = Mutex::new(State { at: None, free: None, charged: 0, paused: false });
    let mut s = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if s.at.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) || s.charged >= 64 << 20 {
        s.at = Some(Instant::now());
        s.free = space(dir);
        s.charged = 0;
    }
    s.admit(len)
}

#[test]
fn leave_room_for_saves_and_resume_after_recovery() {
    let mut s = State { free: Some(FLOOR + 8192), ..Default::default() };
    assert!(s.admit(4097));
    assert!(!s.admit(1));
    s.charged = 0;
    assert!(!s.admit(1));
    s.free = Some(FLOOR + HYSTERESIS + 4096);
    assert!(s.admit(1));
    s.free = Some(0);
    assert!(!s.admit(0));
}
