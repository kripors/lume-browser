//! Opt-in trusted (CGEvent) input (D-05..D-09, spike Q6).
//!
//! Every core-graphics / objc2-application-services item lives in this
//! module behind `cfg(target_os = "macos")`; other platforms get a stub
//! whose entry points return `TrustedInputUnavailable` (typed, never a
//! synthetic fallback). Events are posted only to Lume's own pid.

use super::DriverError;

/// Convert a page client point (CSS px, top-left origin) to a CGEvent
/// point. CGEvent locations are global display coordinates with a
/// TOP-LEFT origin (verified by standalone probe: an event at
/// (300,100) reports location (300,100), unflipped (300,800) on a
/// 900-pt primary) — so there is NO Y flip. `bounds`/`origin` are
/// physical px; dividing by the current scale gives global points
/// (correct on mixed-scale multi-monitor setups: tao's physical
/// outer_position is in the current display's pixels). One CSS px is
/// `zoom` points (at pageZoom 1.25 a 1000-pt view reports
/// innerWidth 800), so client offsets MULTIPLY by zoom. `origin` may
/// be negative (secondary display left of/above the primary). Pure
/// and table-tested below.
pub fn client_to_screen(
    client_x: f64,
    client_y: f64,
    bounds: (f64, f64),
    origin: (f64, f64),
    scale_factor: f64,
    zoom: f64,
) -> (f64, f64) {
    let scale = if scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let zoom = if zoom > 0.0 { zoom } else { 1.0 };
    (
        (origin.0 + bounds.0) / scale + client_x * zoom,
        (origin.1 + bounds.1) / scale + client_y * zoom,
    )
}

#[cfg(target_os = "macos")]
pub fn is_accessibility_trusted() -> bool {
    // SAFETY: plain C predicate, no arguments.
    unsafe { objc2_application_services::AXIsProcessTrusted() }
}

#[cfg(not(target_os = "macos"))]
pub fn is_accessibility_trusted() -> bool {
    false
}

/// D-07: check AX trust; on first denial in this process, fire the
/// system prompt once (`AXIsProcessTrustedWithOptions` with prompt on),
/// re-check, and fail typed when still untrusted. Never prompts at
/// launch/import — only when a trusted action asks.
pub fn ensure_accessibility_trusted() -> Result<(), DriverError> {
    if is_accessibility_trusted() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    macos::prompt_once();
    if is_accessibility_trusted() {
        Ok(())
    } else {
        Err(DriverError::TrustedInputUnavailable)
    }
}

/// Post a left click (moved -> down -> up) at a CGEvent point to our
/// own pid only.
pub fn trusted_click(point: (f64, f64)) -> Result<(), DriverError> {
    #[cfg(target_os = "macos")]
    {
        macos::click(point)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = point;
        Err(DriverError::TrustedInputUnavailable)
    }
}

/// Type `text` as unicode keyboard events (keycode 0, `set_string`) to
/// our own pid. Newlines become a `\n` unicode payload only when
/// `allow_newline` (multiline field); otherwise they are dropped, so a
/// value holding `\n` can never send Return or submit a form.
pub fn trusted_type(text: &str, allow_newline: bool) -> Result<(), DriverError> {
    let filtered: String = if allow_newline {
        text.chars().filter(|c| *c != '\r').collect()
    } else {
        text.chars().filter(|c| *c != '\n' && *c != '\r').collect()
    };
    #[cfg(target_os = "macos")]
    {
        macos::type_text(&filtered)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = filtered;
        Err(DriverError::TrustedInputUnavailable)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::os::raw::{c_int, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};

    use core_graphics::event::{CGEvent, CGEventType, CGMouseButton};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use core_graphics::geometry::CGPoint;

    use super::DriverError;

    static PROMPTED: AtomicBool = AtomicBool::new(false);

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDictionaryCreateMutable(
            alloc: *const c_void,
            capacity: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *mut c_void;
        fn CFDictionaryAddValue(dict: *mut c_void, key: *const c_void, value: *const c_void);
        fn CFRelease(cf: *const c_void);
        static kCFBooleanTrue: *const c_void;
        static kCFAllocatorDefault: *const c_void;
        // CFDictionaryKeyCallBacks / ValueCallBacks are 5-pointer structs;
        // only their addresses are passed (CF copies the contents).
        static kCFTypeDictionaryKeyCallBacks: [usize; 5];
        static kCFTypeDictionaryValueCallBacks: [usize; 5];
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    }

    /// Fire the one-time system Accessibility prompt for Lume, then
    /// release the options dictionary. The key is the exported
    /// `kAXTrustedCheckOptionPrompt` constant and the dictionary uses
    /// the kCFType key/value callbacks — with null callbacks, lookup
    /// is by pointer identity and a freshly created CFString key
    /// never matches, so the prompt would never appear (02-04 fix).
    pub fn prompt_once() {
        if PROMPTED.swap(true, Ordering::SeqCst) {
            return;
        }
        // SAFETY: plain CoreFoundation C calls with the exported
        // constant key and kCFType callbacks (value-equality lookup).
        unsafe {
            let key = &*objc2_application_services::kAXTrustedCheckOptionPrompt as *const _
                as *const c_void;
            let dict = CFDictionaryCreateMutable(
                kCFAllocatorDefault,
                0,
                std::ptr::addr_of!(kCFTypeDictionaryKeyCallBacks) as *const c_void,
                std::ptr::addr_of!(kCFTypeDictionaryValueCallBacks) as *const c_void,
            );
            if dict.is_null() {
                return;
            }
            CFDictionaryAddValue(dict, key, kCFBooleanTrue);
            let _ = AXIsProcessTrustedWithOptions(dict as *const c_void);
            CFRelease(dict);
        }
    }

    fn source() -> Result<CGEventSource, DriverError> {
        CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| DriverError::Js("trusted: no event source".into()))
    }

    fn post(ev: &CGEvent) {
        ev.post_to_pid(std::process::id() as c_int);
    }

    pub fn click(point: (f64, f64)) -> Result<(), DriverError> {
        let src = source()?;
        let pos = CGPoint {
            x: point.0,
            y: point.1,
        };
        for ty in [
            CGEventType::MouseMoved,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
        ] {
            let ev = CGEvent::new_mouse_event(src.clone(), ty, pos, CGMouseButton::Left)
                .map_err(|_| DriverError::Js("trusted: mouse event failed".into()))?;
            post(&ev);
        }
        Ok(())
    }

    pub fn type_text(text: &str) -> Result<(), DriverError> {
        let src = source()?;
        for chunk in text.chars().collect::<Vec<_>>().chunks(20) {
            let s: String = chunk.iter().collect();
            for down in [true, false] {
                let ev = CGEvent::new_keyboard_event(src.clone(), 0, down)
                    .map_err(|_| DriverError::Js("trusted: key event failed".into()))?;
                ev.set_string(&s);
                post(&ev);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_to_screen_zoom_multiply_bounds_no_flip() {
        // CGEvent space is top-left-origin global points: no flip.
        // 100% zoom, scale 1: client (10, 20) -> (10, 20).
        let (x, y) = client_to_screen(10.0, 20.0, (0.0, 0.0), (0.0, 0.0), 1.0, 1.0);
        assert_eq!((x, y), (10.0, 20.0));
        // 125% zoom multiplies: a 1000-pt view reports innerWidth 800,
        // so 100 CSS px -> 125 pt.
        let (x, _) = client_to_screen(100.0, 0.0, (0.0, 0.0), (0.0, 0.0), 1.0, 1.25);
        assert_eq!(x, 125.0);
        // Chrome/bounds offset and window origin add directly.
        let (x, y) = client_to_screen(0.0, 0.0, (0.0, 80.0), (100.0, 50.0), 1.0, 1.0);
        assert_eq!((x, y), (100.0, 130.0));
        // Retina scale 2: physical origin/bounds halve to points,
        // client point unchanged at zoom 1.
        let (x, y) = client_to_screen(10.0, 20.0, (0.0, 160.0), (200.0, 100.0), 2.0, 1.0);
        assert_eq!((x, y), (110.0, 150.0));
        // Mixed-scale: window on a scale-2 display whose physical
        // origin is (2880, 0) while points are (1440, 0).
        let (x, _) = client_to_screen(0.0, 0.0, (0.0, 0.0), (2880.0, 0.0), 2.0, 1.0);
        assert_eq!(x, 1440.0);
    }

    #[test]
    fn client_to_screen_negative_origin_secondary_display() {
        // Window on a display left of the primary: physical origin x is
        // negative; CG x stays negative (points left of primary).
        let (x, y) = client_to_screen(10.0, 10.0, (0.0, 80.0), (-1440.0, 0.0), 1.0, 1.0);
        assert_eq!((x, y), (-1430.0, 90.0));
        // Window below the primary: top-left y grows past the primary
        // height; no flip, no wrap.
        let (_, y) = client_to_screen(0.0, 0.0, (0.0, 0.0), (0.0, 950.0), 1.0, 1.0);
        assert_eq!(y, 950.0);
    }
}
