//! Opt-in trusted (CGEvent) input (D-05..D-09, spike Q6).
//!
//! Every core-graphics / objc2-application-services item lives in this
//! module behind `cfg(target_os = "macos")`; other platforms get a stub
//! whose entry points return `TrustedInputUnavailable` (typed, never a
//! synthetic fallback). Events are posted only to Lume's own pid.

use super::DriverError;

/// Convert a page client point (CSS px, top-left origin, unzoomed) to a
/// CGEvent point (display points, bottom-left origin of the primary
/// display). `bounds`/`origin`/`primary_height` are physical px in
/// top-left-origin screen space; `origin` may be negative (secondary
/// display left of/above the primary). Pure and table-tested below.
pub fn client_to_screen(
    client_x: f64,
    client_y: f64,
    bounds: (f64, f64),
    origin: (f64, f64),
    scale_factor: f64,
    zoom: f64,
    primary_height_physical: f64,
) -> (f64, f64) {
    let scale = if scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let zoom = if zoom > 0.0 { zoom } else { 1.0 };
    let x_physical = origin.0 + bounds.0 + client_x * scale / zoom;
    let y_physical_top = origin.1 + bounds.1 + client_y * scale / zoom;
    (
        x_physical / scale,
        (primary_height_physical - y_physical_top) / scale,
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

/// Physical height (px) of the primary display, for the Y-flip in
/// `client_to_screen`. 0.0 when unavailable (non-macOS stub path never
/// reaches conversion: the AX gate fails first).
pub fn primary_height_physical(scale_factor: f64) -> f64 {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::NSScreen;
        let scale = if scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return 0.0;
        };
        NSScreen::mainScreen(mtm).map_or(0.0, |s| s.frame().size.height) * scale
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = scale_factor;
        0.0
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
    use std::ffi::CString;
    use std::os::raw::{c_int, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};

    use core_graphics::event::{CGEvent, CGEventType, CGMouseButton};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use core_graphics::geometry::CGPoint;

    use super::DriverError;

    static PROMPTED: AtomicBool = AtomicBool::new(false);

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const std::os::raw::c_char,
            encoding: u32,
        ) -> *const c_void;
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
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    }

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    /// Fire the one-time system Accessibility prompt for Lume, then
    /// release the options dictionary. The prompt text itself is
    /// system-generated (it names the responsible process).
    pub fn prompt_once() {
        if PROMPTED.swap(true, Ordering::SeqCst) {
            return;
        }
        // SAFETY: plain CoreFoundation C calls; null allocator means the
        // default allocator, callback pointers are the CF defaults
        // passed as null-with-capacity-0 dict creation (valid per CF).
        unsafe {
            let key_c = CString::new("AXTrustedCheckOptionPrompt").unwrap_or_default();
            let key = CFStringCreateWithCString(
                kCFAllocatorDefault,
                key_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if key.is_null() {
                return;
            }
            let dict = CFDictionaryCreateMutable(
                kCFAllocatorDefault,
                0,
                std::ptr::null(),
                std::ptr::null(),
            );
            if dict.is_null() {
                CFRelease(key);
                return;
            }
            CFDictionaryAddValue(dict, key, kCFBooleanTrue);
            let _ = AXIsProcessTrustedWithOptions(dict as *const c_void);
            CFRelease(dict);
            CFRelease(key);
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
    fn client_to_screen_zoom_divide_bounds_and_flip() {
        // 100% zoom, scale 1, no chrome offset: client (10, 20) on a
        // 800-tall primary -> CG x=10, y flipped to 780.
        let (x, y) = client_to_screen(10.0, 20.0, (0.0, 0.0), (0.0, 0.0), 1.0, 1.0, 800.0);
        assert_eq!((x, y), (10.0, 780.0));
        // 125% zoom divides the client offset: 100 CSS px -> 80 pt.
        let (x, _) = client_to_screen(100.0, 0.0, (0.0, 0.0), (0.0, 0.0), 1.0, 1.25, 800.0);
        assert_eq!(x, 80.0);
        // Chrome/bounds offset and window origin add before the flip.
        let (x, y) = client_to_screen(0.0, 0.0, (0.0, 80.0), (100.0, 50.0), 1.0, 1.0, 800.0);
        assert_eq!((x, y), (100.0, 670.0));
        // Retina scale 2: physical offsets double, CG points unchanged.
        let (x, y) = client_to_screen(10.0, 20.0, (0.0, 160.0), (200.0, 100.0), 2.0, 1.0, 1600.0);
        assert_eq!((x, y), (110.0, 650.0));
    }

    #[test]
    fn client_to_screen_negative_origin_secondary_display() {
        // Window on a display left of the primary: physical origin x is
        // negative; CG x stays negative (points left of primary).
        let (x, y) = client_to_screen(10.0, 10.0, (0.0, 80.0), (-1440.0, 0.0), 1.0, 1.0, 900.0);
        assert_eq!((x, y), (-1430.0, 810.0));
        // Window below the primary (physical top beyond its height):
        // CG y goes negative instead of wrapping.
        let (_, y) = client_to_screen(0.0, 0.0, (0.0, 0.0), (0.0, 950.0), 1.0, 1.0, 900.0);
        assert_eq!(y, -50.0);
    }
}
