//! Writes to the log when the window stops answering, with how long it lasted and the memory the
//! app held, so that a freeze leaves evidence.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::App;
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::data;

const BEAT: Duration = Duration::from_millis(500);
const STALLED: Duration = Duration::from_secs(3);

/// Milliseconds after start at which the UI thread was last seen.
static SEEN: AtomicU64 = AtomicU64::new(0);

pub fn start(cx: &mut App) {
    let started = Instant::now();
    let now = move || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    // The timer resumes on the UI thread, so a busy UI thread stops the beat.
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(BEAT).await;
            SEEN.store(now(), Ordering::Relaxed);
        }
    })
    .detach();
    std::thread::spawn(move || {
        let mut since = None;
        loop {
            std::thread::sleep(BEAT);
            let seen = SEEN.load(Ordering::Relaxed);
            let silent = Duration::from_millis(now().saturating_sub(seen));
            match since {
                None if silent >= STALLED => {
                    since = Some(seen);
                    data::log(&format!("window not responding, {} MB in use", memory_mb()));
                }
                Some(from) if silent < STALLED => {
                    since = None;
                    let lasted = seen.saturating_sub(from) / 1000;
                    data::log(&format!(
                        "window answered again after {lasted} s (or the computer slept), {} MB in use",
                        memory_mb()
                    ));
                }
                _ => {}
            }
        }
    });
}

/// Committed memory of this process.
pub fn memory_mb() -> usize {
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the pseudo handle of this process needs no closing, and `counters` is as large as
    // `size` says for the duration of the call.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    if ok == 0 { 0 } else { counters.PagefileUsage / (1024 * 1024) }
}
