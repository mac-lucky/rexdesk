//! Which device a scroll in the pane came from. Rex reports a trackpad and a
//! mouse wheel alike (SGR buttons 64-67), but agent hosts need them apart:
//! scrolls posted there come out reversed against this Mac's natural
//! scrolling, which suits a wheel and not a trackpad. A listen-only event tap
//! on scroll events (mouse events need no permission) sees each event's
//! continuous flag, normally before Rex's report reaches us through its server
//! and the pty. Nothing is kept but two timestamps.
//!
//! Hand-written bindings like video/vt.rs.

use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

type MachPort = *mut c_void;
type Event = *mut c_void;
type Callback = unsafe extern "C" fn(proxy: *mut c_void, kind: u32, event: Event, user: *mut c_void) -> Event;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(tap: u32, place: u32, options: u32, events: u64, callback: Callback, user: *mut c_void) -> MachPort;
    fn CGEventTapEnable(tap: MachPort, enable: bool);
    fn CGEventGetIntegerValueField(event: Event, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFMachPortCreateRunLoopSource(alloc: *const c_void, port: MachPort, order: isize) -> *mut c_void;
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
}

const SESSION_TAP: u32 = 1;
const HEAD_INSERT: u32 = 0;
const LISTEN_ONLY: u32 = 1;
const SCROLL_WHEEL: u32 = 22;
const DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
const IS_CONTINUOUS: u32 = 88;
const POINT_DELTA_1: u32 = 96;
const POINT_DELTA_2: u32 = 97;

/// A wheel turned this recently wins: a trackpad's momentum runs on for a
/// second or two after the fingers lift, and the wheel is what moves now.
const WHEEL_WINDOW: Duration = Duration::from_millis(80);
/// A trackpad event this recent makes a report the trackpad's.
const TRACKPAD_WINDOW: Duration = Duration::from_millis(300);
/// How long a report waits for the tap when it has seen nothing recent yet.
const WAIT: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Trackpad,
    Wheel,
}

#[derive(Clone, Copy, Default)]
struct Seen {
    wheel: Option<Instant>,
    trackpad: Option<Instant>,
}

static SEEN: Mutex<Seen> = Mutex::new(Seen { wheel: None, trackpad: None });
static TAP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static START: Once = Once::new();

unsafe extern "C" fn on_event(_: *mut c_void, kind: u32, event: Event, _: *mut c_void) -> Event {
    if kind == DISABLED_BY_TIMEOUT || kind == DISABLED_BY_USER_INPUT {
        let tap = TAP.load(Ordering::Acquire);
        if !tap.is_null() {
            unsafe { CGEventTapEnable(tap, true) };
        }
    } else if kind == SCROLL_WHEEL {
        // Phase-only events (a touch beginning or ending) move nothing.
        let moved =
            unsafe { CGEventGetIntegerValueField(event, POINT_DELTA_1) != 0 || CGEventGetIntegerValueField(event, POINT_DELTA_2) != 0 };
        if moved {
            let continuous = unsafe { CGEventGetIntegerValueField(event, IS_CONTINUOUS) } != 0;
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            let now = Some(Instant::now());
            if continuous {
                seen.trackpad = now;
            } else {
                seen.wheel = now;
            }
        }
    }
    event
}

/// Starts the tap once per process, on a thread of its own. Without it (the
/// system refused the tap) every scroll is a wheel's, as before.
pub fn start() {
    START.call_once(|| {
        let spawned = std::thread::Builder::new().name("scroll-source".into()).spawn(|| unsafe {
            let tap = CGEventTapCreate(SESSION_TAP, HEAD_INSERT, LISTEN_ONLY, 1 << SCROLL_WHEEL, on_event, std::ptr::null_mut());
            if tap.is_null() {
                crate::moonlight::session::log("scroll source: no event tap, a trackpad scrolls like a wheel");
                return;
            }
            TAP.store(tap, Ordering::Release);
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
            CFRunLoopRun();
        });
        if spawned.is_err() {
            crate::moonlight::session::log("scroll source: no thread, a trackpad scrolls like a wheel");
        }
    });
}

fn decide(seen: Seen, now: Instant) -> Option<Device> {
    let within = |t: Option<Instant>, w: Duration| t.is_some_and(|t| now.saturating_duration_since(t) <= w);
    if within(seen.wheel, WHEEL_WINDOW) {
        Some(Device::Wheel)
    } else if within(seen.trackpad, TRACKPAD_WINDOW) {
        Some(Device::Trackpad)
    } else {
        None
    }
}

/// The device behind a scroll report that just arrived; None without a tap or
/// when the tap saw no recent scroll even after a short wait.
pub fn device() -> Option<Device> {
    if TAP.load(Ordering::Acquire).is_null() {
        return None;
    }
    let until = Instant::now() + WAIT;
    loop {
        let now = Instant::now();
        let seen = *SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = decide(seen, now) {
            return Some(d);
        }
        if now >= until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turning_wheel_wins_over_trackpad_momentum() {
        let now = Instant::now() + Duration::from_secs(10);
        let ago = |ms| Some(now - Duration::from_millis(ms));
        // Momentum still flowing while the wheel turns.
        assert_eq!(decide(Seen { wheel: ago(30), trackpad: ago(5) }, now), Some(Device::Wheel));
        // The trackpad alone.
        assert_eq!(decide(Seen { wheel: ago(2000), trackpad: ago(10) }, now), Some(Device::Trackpad));
        assert_eq!(decide(Seen { wheel: None, trackpad: ago(250) }, now), Some(Device::Trackpad));
        // The wheel alone, or a notch right after the trackpad stopped.
        assert_eq!(decide(Seen { wheel: ago(5), trackpad: None }, now), Some(Device::Wheel));
        assert_eq!(decide(Seen { wheel: ago(5), trackpad: ago(200) }, now), Some(Device::Wheel));
        // Nothing recent.
        assert_eq!(decide(Seen { wheel: ago(500), trackpad: ago(400) }, now), None);
        assert_eq!(decide(Seen::default(), now), None);
    }
}
