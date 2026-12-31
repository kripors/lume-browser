//! Opt-in trusted input (D-05 amended..D-09): NSEvents created
//! in-process and delivered DIRECTLY to the page WKWebView
//! (`mouseDown`/`mouseUp`/`keyDown`/`keyUp`), never via `sendEvent`
//! (which drops events when the window is not key) and never via
//! CGEvent `post_to_pid` (windowNumber 0; never reaches the page).
//! No Accessibility permission is involved (D-07 amended). Events are
//! posted only to Lume's own page webview, only for the visible
//! active tab (rechecked by the caller on the main thread).

#[cfg(target_os = "macos")]
use super::DriverError;

/// Strip every control character and Unicode line/paragraph separator from
/// trusted-typing text, keeping `\n` and `\t` only when the target field is
/// multiline (blocks NSEnterCharacter U+0003, `\r`, NUL, ESC, U+2028, U+2029).
pub fn sanitize_trusted_text(text: &str, multiline: bool) -> String {
    text.chars()
        .filter(|&c| {
            (!c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
                || (multiline && matches!(c, '\n' | '\t'))
        })
        .collect()
}

/// Keyboard owner saved while a trusted fill temporarily makes a page webview
/// first responder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedResponder<R> {
    /// The page webview that took first responder for the fill.
    pub stolen_for: R,
    /// The original responder to restore once read-back ends.
    pub original: R,
}

/// Decide which responder to keep saved when starting a trusted Type/Backspace
/// on `page`. Preserves the original owner across consecutive trusted fills.
pub fn take_responder_for_type<R: PartialEq>(
    saved: Option<SavedResponder<R>>,
    current: Option<R>,
    page: R,
) -> Option<SavedResponder<R>> {
    match (saved, current) {
        // A prior trusted fill still holds focus on our stolen webview: keep its original owner.
        (Some(prev), Some(cur)) if cur == prev.stolen_for => Some(SavedResponder {
            stolen_for: page,
            original: prev.original,
        }),
        // Someone other than the target page owns the keyboard: remember them.
        (_, Some(cur)) if cur != page => Some(SavedResponder {
            stolen_for: page,
            original: cur,
        }),
        // Page already owned the keyboard (or nothing did): nothing to restore.
        _ => None,
    }
}

/// Decide whether to restore first responder after trusted fill read-back ends,
/// and to whom. Returns `(restore_target, remaining_saved)`.
pub fn finish_responder_for_type<R: PartialEq>(
    saved: Option<SavedResponder<R>>,
    current: Option<R>,
    page: Option<R>,
) -> (Option<R>, Option<SavedResponder<R>>) {
    let Some(prev) = saved else {
        return (None, None);
    };
    let Some(page) = page else {
        // Tab or window is gone: do nothing and drop the saved owner.
        return (None, None);
    };
    if prev.stolen_for != page {
        // Another webview's fill owns the saved state; leave it untouched.
        return (None, Some(prev));
    }
    // Restore only if the page webview is still first responder; if the user
    // clicked elsewhere meanwhile, leave focus where they put it.
    if current.as_ref() == Some(&page) && prev.original != page {
        (Some(prev.original), None)
    } else {
        (None, None)
    }
}

/// Client CSS point → webview-local points: one CSS px is `zoom`
/// points (at pageZoom 1.25 a 1000-pt view reports innerWidth 800).
/// Pure; the caller converts this with `convertPoint:toView:nil`,
/// which respects the webview's flipped coordinate system.
pub fn webview_point(client_x: f64, client_y: f64, zoom: f64) -> (f64, f64) {
    let zoom = if zoom > 0.0 { zoom } else { 1.0 };
    (client_x * zoom, client_y * zoom)
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType, NSGraphicsContext};
    use objc2_foundation::{NSPoint, NSString};
    use objc2_web_kit::WKWebView;

    use super::DriverError;

    fn mouse_event(
        ty: NSEventType,
        location: NSPoint,
        window_number: isize,
        pressure: f32,
    ) -> Result<objc2::rc::Retained<NSEvent>, DriverError> {
        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            ty,
            location,
            NSEventModifierFlags::empty(),
            monotonic_now(),
            window_number,
            None::<&NSGraphicsContext>,
            0,
            1,
            pressure,
        )
        .ok_or_else(|| DriverError::Js("trusted: mouse event creation failed".into()))
    }

    fn monotonic_now() -> f64 {
        // NSEvent timestamps are seconds from system uptime; the
        // value only needs to be monotonic for delivery.
        static START: std::sync::LazyLock<std::time::Instant> =
            std::sync::LazyLock::new(std::time::Instant::now);
        START.elapsed().as_secs_f64()
    }

    /// Deliver a left click at a window-coordinate point by calling
    /// mouseDown/mouseUp directly on the webview. Direct delivery
    /// works with the window behind others and not key, and does
    /// not activate the app.
    pub fn deliver_click(
        webview: &WKWebView,
        window_number: isize,
        location_in_window: NSPoint,
    ) -> Result<(), DriverError> {
        let down = mouse_event(
            NSEventType::LeftMouseDown,
            location_in_window,
            window_number,
            1.0,
        )?;
        let up = mouse_event(
            NSEventType::LeftMouseUp,
            location_in_window,
            window_number,
            0.0,
        )?;
        webview.mouseDown(&down);
        webview.mouseUp(&up);
        Ok(())
    }

    /// Deliver typing as keyDown/keyUp NSEvents carrying the text as
    /// their characters string. One event pair per grapheme-ish
    /// chunk: base char plus following combining marks stay together
    /// so composed sequences (and surrogate pairs) insert intact.
    pub fn deliver_type(
        webview: &WKWebView,
        window_number: isize,
        location_in_window: NSPoint,
        text: &str,
    ) -> Result<(), DriverError> {
        for chunk in grapheme_chunks(text) {
            let s = NSString::from_str(chunk);
            for ty in [NSEventType::KeyDown, NSEventType::KeyUp] {
                let ev = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                    ty,
                    location_in_window,
                    NSEventModifierFlags::empty(),
                    monotonic_now(),
                    window_number,
                    None::<&NSGraphicsContext>,
                    &s,
                    &s,
                    false,
                    0,
                )
                .ok_or_else(|| DriverError::Js("trusted: key event creation failed".into()))?;
                match ty {
                    NSEventType::KeyDown => webview.keyDown(&ev),
                    _ => webview.keyUp(&ev),
                }
            }
        }
        Ok(())
    }

    /// Deliver one Backspace (keyCode 51, U+007F) keyDown/keyUp pair:
    /// deletes the current selection in the focused field.
    pub fn deliver_backspace(
        webview: &WKWebView,
        window_number: isize,
        location_in_window: NSPoint,
    ) -> Result<(), DriverError> {
        let s = NSString::from_str("\u{7f}");
        for ty in [NSEventType::KeyDown, NSEventType::KeyUp] {
            let ev = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                ty,
                location_in_window,
                NSEventModifierFlags::empty(),
                monotonic_now(),
                window_number,
                None::<&NSGraphicsContext>,
                &s,
                &s,
                false,
                51,
            )
            .ok_or_else(|| DriverError::Js("trusted: backspace event creation failed".into()))?;
            match ty {
                NSEventType::KeyDown => webview.keyDown(&ev),
                _ => webview.keyUp(&ev),
            }
        }
        Ok(())
    }

    fn is_combining(c: char) -> bool {
        let cp = c as u32;
        // Common combining-mark blocks (Mn/Me/Mc ranges most text uses;
        // anything outside still inserts, just as its own chunk).
        (0x0300..=0x036F).contains(&cp)
            || (0x1AB0..=0x1AFF).contains(&cp)
            || (0x1DC0..=0x1DFF).contains(&cp)
            || (0x20D0..=0x20FF).contains(&cp)
            || (0xFE20..=0xFE2F).contains(&cp)
    }

    pub(super) fn grapheme_chunks(text: &str) -> Vec<&str> {
        let mut chunks = Vec::new();
        let mut start = 0;
        for (i, c) in text.char_indices() {
            if i > start && !is_combining(c) {
                chunks.push(&text[start..i]);
                start = i;
            }
        }
        if start < text.len() {
            chunks.push(&text[start..]);
        }
        chunks
    }
}

#[cfg(target_os = "macos")]
pub use macos::{deliver_backspace, deliver_click, deliver_type};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webview_point_multiplies_by_zoom() {
        assert_eq!(webview_point(10.0, 20.0, 1.0), (10.0, 20.0));
        // 125%: 100 CSS px in a 1000-pt view (innerWidth 800) -> 125 pt.
        assert_eq!(webview_point(100.0, 0.0, 1.25), (125.0, 0.0));
        // Degenerate zoom falls back to 1.
        assert_eq!(webview_point(5.0, 5.0, 0.0), (5.0, 5.0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn grapheme_chunks_keep_combining_and_emoji_intact() {
        assert_eq!(macos::grapheme_chunks("abc").len(), 3);
        // e + combining acute stays one chunk.
        assert_eq!(macos::grapheme_chunks("e\u{301}x").len(), 2);
        // Emoji (surrogate pair in UTF-16) is one Rust char = one chunk.
        let chunks = macos::grapheme_chunks("漢🙂é");
        assert_eq!(chunks, vec!["漢", "🙂", "é"]);
        assert!(macos::grapheme_chunks("").is_empty());
        assert_eq!(
            macos::grapheme_chunks("e\u{301}\u{302}"),
            vec!["e\u{301}\u{302}"]
        );
    }

    #[test]
    fn sanitize_trusted_text_strips_controls_except_multiline_newline_and_tab() {
        // Single-line strips every control char plus U+2028/U+2029 (line/paragraph separators).
        assert_eq!(
            sanitize_trusted_text(
                "a\u{0003}b\nc\rd\te\u{0000}\u{001b}\u{007f}f\u{2028}g\u{2029}h",
                false
            ),
            "abcdefgh"
        );
        // Multiline keeps \n and \t, still strips U+0003, \r, NUL, ESC, C1, U+2028, U+2029.
        assert_eq!(
            sanitize_trusted_text(
                "a\u{0003}b\nc\rd\te\u{0000}\u{001b}\u{0085}f\u{2028}g\u{2029}h",
                true
            ),
            "ab\ncd\tefgh"
        );
    }

    #[test]
    fn responder_restore_decision_preserves_owner_and_respects_user_focus() {
        const CHAT: u64 = 1;
        const PAGE: u64 = 2;
        const ADDR: u64 = 3;
        const PAGE2: u64 = 4;

        // Chat holds focus -> save chat, then restore chat when page still holds focus.
        let saved = take_responder_for_type(None, Some(CHAT), PAGE);
        assert_eq!(
            saved,
            Some(SavedResponder {
                stolen_for: PAGE,
                original: CHAT
            })
        );
        let (restore, rem) = finish_responder_for_type(saved.clone(), Some(PAGE), Some(PAGE));
        assert_eq!(restore, Some(CHAT));
        assert_eq!(rem, None);

        // User clicked address bar meanwhile -> leave focus in address bar.
        let (restore, rem) = finish_responder_for_type(saved.clone(), Some(ADDR), Some(PAGE));
        assert_eq!(restore, None);
        assert_eq!(rem, None);

        // Two trusted fills in a row while page is still first responder -> keep CHAT as owner.
        let saved2 = take_responder_for_type(saved.clone(), Some(PAGE), PAGE);
        assert_eq!(
            saved2,
            Some(SavedResponder {
                stolen_for: PAGE,
                original: CHAT
            })
        );
        let (restore, rem) = finish_responder_for_type(saved2, Some(PAGE), Some(PAGE));
        assert_eq!(restore, Some(CHAT));
        assert_eq!(rem, None);

        // Second fill on another tab while first fill's page still held keyboard -> keep CHAT.
        let saved_other = take_responder_for_type(saved.clone(), Some(PAGE), PAGE2);
        assert_eq!(
            saved_other,
            Some(SavedResponder {
                stolen_for: PAGE2,
                original: CHAT
            })
        );

        // Page already owned keyboard -> nothing saved, nothing restored.
        let none_saved = take_responder_for_type(None, Some(PAGE), PAGE);
        assert_eq!(none_saved, None);
        assert_eq!(
            finish_responder_for_type(none_saved, Some(PAGE), Some(PAGE)),
            (None, None)
        );

        // Tab or window gone -> do nothing and drop saved state.
        assert_eq!(
            finish_responder_for_type(saved.clone(), Some(PAGE), None),
            (None, None)
        );

        // Restore arriving for a different webview leaves active saved state alone.
        let (restore, rem) = finish_responder_for_type(saved.clone(), Some(PAGE), Some(PAGE2));
        assert_eq!(restore, None);
        assert_eq!(rem, saved);
    }
}
