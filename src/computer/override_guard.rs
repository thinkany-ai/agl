//! Physical user override guard (macOS).
//!
//! Runs a listen-only `CGEventTap` on a dedicated background thread when armed.
//! Synthetic events posted by `agl` carry `AGL_OWN_EVENT_USER_DATA` (plus an
//! in-process suppression window) and are ignored; real mouse clicks or a double
//! Escape press within 1 s immediately bump `OVERRIDE_EPOCH` so in-flight
//! `computer_steps` stop within milliseconds without waiting on the cloud.
//! Passive pointer movement (`kCGEventMouseMoved`) intentionally does NOT stop
//! execution so watching or resting a finger on the trackpad never aborts tasks.

#![allow(non_upper_case_globals)]

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use super::ffi::{
    kCFRunLoopCommonModes, kCGEventFlagsChanged, kCGEventKeyDown, kCGEventKeyUp,
    kCGEventLeftMouseDown, kCGEventRightMouseDown, kCGEventSourceUserData,
    kCGEventTapDisabledByTimeout, kCGEventTapDisabledByUserInput, kCGEventTapOptionDefault,
    kCGEventTapOptionListenOnly, kCGHIDEventTap, kCGHeadInsertEventTap, kCGKeyboardEventKeycode,
    CFMachPortCreateRunLoopSource, CFMachPortRef, CFRunLoopAddSource, CFRunLoopGetCurrent,
    CFRunLoopRun, CGEventGetFlags, CGEventGetIntegerValueField, CGEventRef, CGEventTapCreate,
    CGEventTapEnable, CGEventTapProxy, AGL_OWN_EVENT_USER_DATA, FLAG_ALT, FLAG_CMD, FLAG_CONTROL,
};

const RIGHT_OPTION_KEYCODE: i64 = 61;
const ESC_KEYCODE: i64 = 53;
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(1000);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OverrideEvent {
    pub epoch: u64,
    pub reason: String,
    pub at_ms: u64,
}

#[derive(Default)]
struct GuardDetector {
    last_esc: Option<Instant>,
    ptt_held: bool,
}

impl GuardDetector {
    fn reset(&mut self) {
        self.last_esc = None;
        self.ptt_held = false;
    }

    /// Processes a CGEvent and returns `(override_reason, swallow_event)`.
    /// Holding Right Option (`右 ⌥`, macOS keycode 61) activates Push-to-Talk with zero conflict
    /// against macOS input source switching (`⌃Space`) or Left Option editing shortcuts.
    fn on_event_with_flags(
        &mut self,
        ty: u32,
        user_data: i64,
        keycode: i64,
        flags: u64,
        now: Instant,
    ) -> (Option<&'static str>, bool) {
        if user_data == AGL_OWN_EVENT_USER_DATA {
            return (None, false);
        }
        match ty {
            kCGEventLeftMouseDown | kCGEventRightMouseDown => (Some("pointer_clicked"), false),
            kCGEventFlagsChanged => {
                let alt_down = (flags & FLAG_ALT) != 0;
                let other_mods = (flags & (FLAG_CMD | FLAG_CONTROL)) != 0;
                if keycode == RIGHT_OPTION_KEYCODE && alt_down && !other_mods {
                    self.ptt_held = true;
                } else if self.ptt_held && !alt_down {
                    self.ptt_held = false;
                }
                (None, false)
            }
            kCGEventKeyDown if keycode == ESC_KEYCODE => {
                if let Some(prev) = self.last_esc {
                    if now.duration_since(prev) <= DOUBLE_ESC_WINDOW {
                        self.last_esc = None;
                        return (Some("esc_double"), false);
                    }
                }
                self.last_esc = Some(now);
                (None, false)
            }
            _ => (None, false),
        }
    }

    #[cfg(test)]
    fn on_event(&mut self, ty: u32, user_data: i64, keycode: i64, now: Instant) -> Option<&'static str> {
        self.on_event_with_flags(ty, user_data, keycode, 0, now).0
    }
}

static ARMED: AtomicBool = AtomicBool::new(false);
static TAP_READY: AtomicBool = AtomicBool::new(false);
static PTT_ACTIVE: AtomicBool = AtomicBool::new(false);
static TAP_PORT: AtomicUsize = AtomicUsize::new(0);
static OVERRIDE_EPOCH: AtomicU64 = AtomicU64::new(0);
static OWN_POINTER_SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static START_ONCE: Once = Once::new();
static DETECTOR: Mutex<Option<GuardDetector>> = Mutex::new(None);
static LAST_EVENT: Mutex<Option<OverrideEvent>> = Mutex::new(None);

/// Marks an in-process synthetic pointer action by `agl` so the CGEventTap
/// never self-triggers `pointer_moved` / `pointer_clicked` even if macOS drops
/// `kCGEventSourceUserData` on `kCGHIDEventTap`.
pub fn notify_own_pointer_action() {
    let until = now_ms().saturating_add(300);
    OWN_POINTER_SUPPRESS_UNTIL_MS.fetch_max(until, Ordering::SeqCst);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

unsafe extern "C" fn tap_callback(
    _proxy: CGEventTapProxy,
    ty: u32,
    event: CGEventRef,
    _user_info: *mut std::ffi::c_void,
) -> CGEventRef {
    if ty == kCGEventTapDisabledByTimeout || ty == kCGEventTapDisabledByUserInput {
        let port = TAP_PORT.load(Ordering::Acquire) as CFMachPortRef;
        if !port.is_null() {
            unsafe { CGEventTapEnable(port, true) };
        }
        return event;
    }
    if !ARMED.load(Ordering::Acquire) || event.is_null() {
        return event;
    }
    let user_data = unsafe { CGEventGetIntegerValueField(event, kCGEventSourceUserData) };
    let is_click = matches!(ty, kCGEventLeftMouseDown | kCGEventRightMouseDown);
    let effective_user_data = if is_click && now_ms() < OWN_POINTER_SUPPRESS_UNTIL_MS.load(Ordering::Acquire) {
        AGL_OWN_EVENT_USER_DATA
    } else {
        user_data
    };
    let keycode = if ty == kCGEventKeyDown || ty == kCGEventKeyUp || ty == kCGEventFlagsChanged {
        unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) }
    } else {
        -1
    };
    let flags = unsafe { CGEventGetFlags(event) };
    let (trigger, swallow, ptt_held, ptt_changed) = {
        let mut guard = DETECTOR.lock().unwrap();
        let det = guard.get_or_insert_with(GuardDetector::default);
        let prev_ptt = det.ptt_held;
        let (tr, sw) = det.on_event_with_flags(ty, effective_user_data, keycode, flags, Instant::now());
        (tr, sw, det.ptt_held, det.ptt_held != prev_ptt)
    };
    PTT_ACTIVE.store(ptt_held, Ordering::Release);
    if ptt_changed {
        // Right Option push-to-talk must never count as competing user input in `wait_for_person`.
        super::mac::mark_own_input();
    }
    if let Some(reason) = trigger {
        let epoch = OVERRIDE_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
        *LAST_EVENT.lock().unwrap() = Some(OverrideEvent {
            epoch,
            reason: reason.to_string(),
            at_ms: now_ms(),
        });
    }
    if swallow {
        std::ptr::null_mut()
    } else {
        event
    }
}

fn ensure_tap_started() {
    START_ONCE.call_once(|| {
        std::thread::Builder::new()
            .name("agl-override-guard".into())
            .spawn(|| unsafe {
                let mask: u64 = (1u64 << kCGEventLeftMouseDown)
                    | (1u64 << kCGEventRightMouseDown)
                    | (1u64 << kCGEventKeyDown)
                    | (1u64 << kCGEventKeyUp)
                    | (1u64 << kCGEventFlagsChanged);
                // Prefer an active tap so holding ⌃Space is cleanly swallowed without typing spaces
                // or toggling macOS input sources; fall back to ListenOnly if Accessibility is absent.
                let mut tap = CGEventTapCreate(
                    kCGHIDEventTap,
                    kCGHeadInsertEventTap,
                    kCGEventTapOptionDefault,
                    mask,
                    tap_callback,
                    std::ptr::null_mut(),
                );
                if tap.is_null() {
                    tap = CGEventTapCreate(
                        kCGHIDEventTap,
                        kCGHeadInsertEventTap,
                        kCGEventTapOptionListenOnly,
                        mask,
                        tap_callback,
                        std::ptr::null_mut(),
                    );
                }
                if tap.is_null() {
                    return;
                }
                TAP_PORT.store(tap as usize, Ordering::Release);
                let src = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
                if src.is_null() {
                    return;
                }
                let rl = CFRunLoopGetCurrent();
                CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                CGEventTapEnable(tap, true);
                TAP_READY.store(true, Ordering::Release);
                CFRunLoopRun();
            })
            .ok();
    });
}

/// Arms the physical override detector and returns the current override epoch.
pub fn arm() -> u64 {
    ensure_tap_started();
    if let Ok(mut guard) = DETECTOR.lock() {
        guard.get_or_insert_with(GuardDetector::default).reset();
    }
    PTT_ACTIVE.store(false, Ordering::Release);
    ARMED.store(true, Ordering::Release);
    OVERRIDE_EPOCH.load(Ordering::Acquire)
}

/// Disarms the physical override detector.
pub fn disarm() {
    ARMED.store(false, Ordering::Release);
    PTT_ACTIVE.store(false, Ordering::Release);
    if let Ok(mut guard) = DETECTOR.lock() {
        if let Some(det) = guard.as_mut() {
            det.reset();
        }
    }
}

pub fn is_ptt_active() -> bool {
    PTT_ACTIVE.load(Ordering::Acquire)
}

pub fn current_epoch() -> u64 {
    OVERRIDE_EPOCH.load(Ordering::Acquire)
}

pub fn is_armed() -> bool {
    ARMED.load(Ordering::Acquire)
}

pub fn tap_ready() -> bool {
    TAP_READY.load(Ordering::Acquire)
}

/// Returns the latest override event if one happened after `since_epoch`.
pub fn triggered_since(since_epoch: u64) -> Option<OverrideEvent> {
    if OVERRIDE_EPOCH.load(Ordering::Acquire) <= since_epoch {
        return None;
    }
    LAST_EVENT.lock().ok().and_then(|g| g.clone()).filter(|e| e.epoch > since_epoch)
}

#[cfg(test)]
mod tests {
    use super::super::ffi::kCGEventMouseMoved;
    use super::*;

    #[test]
    fn ignores_synthetic_agl_clicks_and_passive_mouse_moves() {
        let mut d = GuardDetector::default();
        let t0 = Instant::now();
        assert_eq!(d.on_event(kCGEventLeftMouseDown, AGL_OWN_EVENT_USER_DATA, -1, t0), None);
        assert_eq!(d.on_event(kCGEventMouseMoved, 0, -1, t0), None);
        assert_eq!(d.on_event(kCGEventLeftMouseDown, 0, -1, t0), Some("pointer_clicked"));
        assert_eq!(d.on_event(kCGEventRightMouseDown, 0, -1, t0), Some("pointer_clicked"));
    }

    #[test]
    fn triggers_on_double_escape_within_window() {
        let mut d = GuardDetector::default();
        let t0 = Instant::now();
        assert_eq!(d.on_event(kCGEventKeyDown, 0, ESC_KEYCODE, t0), None);
        assert_eq!(
            d.on_event(kCGEventKeyDown, 0, ESC_KEYCODE, t0 + Duration::from_millis(400)),
            Some("esc_double")
        );
        // After firing, a single Esc starts a new window.
        assert_eq!(
            d.on_event(kCGEventKeyDown, 0, ESC_KEYCODE, t0 + Duration::from_millis(500)),
            None
        );
        assert_eq!(
            d.on_event(kCGEventKeyDown, 0, ESC_KEYCODE, t0 + Duration::from_millis(2000)),
            None
        );
    }

    #[test]
    fn ptt_right_option_hold_activates_and_releases_without_affecting_left_option() {
        let mut d = GuardDetector::default();
        let t0 = Instant::now();
        // Left Option (keycode 58) must NOT trigger PTT.
        assert_eq!(d.on_event_with_flags(kCGEventFlagsChanged, 0, 58, FLAG_ALT, t0), (None, false));
        assert!(!d.ptt_held);

        // Right Option + Cmd must NOT trigger PTT.
        assert_eq!(
            d.on_event_with_flags(kCGEventFlagsChanged, 0, RIGHT_OPTION_KEYCODE, FLAG_ALT | FLAG_CMD, t0),
            (None, false)
        );
        assert!(!d.ptt_held);

        // Holding Right Option alone activates PTT; releasing it ends PTT cleanly.
        assert_eq!(
            d.on_event_with_flags(kCGEventFlagsChanged, 0, RIGHT_OPTION_KEYCODE, FLAG_ALT, t0),
            (None, false)
        );
        assert!(d.ptt_held);
        assert_eq!(
            d.on_event_with_flags(kCGEventFlagsChanged, 0, RIGHT_OPTION_KEYCODE, 0, t0),
            (None, false)
        );
        assert!(!d.ptt_held);
    }
}
