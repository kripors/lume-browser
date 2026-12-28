mod browser;

use anyhow::Result;
use browser::shortcuts::{SHORTCUTS, ShortcutAction, lookup};
use browser::window::{BrowserWindow, open_private_window};
use tao::event::{ElementState, Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::keyboard::{KeyCode, ModifiersState};

// muda menu item id for Help > Keyboard Shortcuts (⌘/).
const MENU_CHEAT_SHEET: &str = "lume-cheat-sheet";
// Prefix for Tabs-menu items; the suffix is the index into SHORTCUTS.
const MENU_SHORTCUT_PREFIX: &str = "lume-sc-";

/// Menu accelerator for a SHORTCUTS row. Key equivalents are the only path
/// that fires while a page WKWebView is first responder (tao never sees those keys).
fn accelerator(action: ShortcutAction) -> muda::accelerator::Accelerator {
    use muda::accelerator::{Accelerator, Code, Modifiers};
    let (mods, code) = match action {
        ShortcutAction::NewTab => (Modifiers::META, Code::KeyT),
        ShortcutAction::CloseTab => (Modifiers::META, Code::KeyW),
        ShortcutAction::FocusAddressBar => (Modifiers::META, Code::KeyL),
        ShortcutAction::Reload => (Modifiers::META, Code::KeyR),
        ShortcutAction::SwitchToTab(n) => (
            Modifiers::META,
            [
                Code::Digit1,
                Code::Digit2,
                Code::Digit3,
                Code::Digit4,
                Code::Digit5,
                Code::Digit6,
                Code::Digit7,
                Code::Digit8,
                Code::Digit9,
            ][usize::from(n.clamp(1, 9)) - 1],
        ),
        ShortcutAction::PreviousTab => (Modifiers::META, Code::BracketLeft),
        ShortcutAction::NextTab => (Modifiers::META, Code::BracketRight),
        ShortcutAction::ZoomIn => (Modifiers::META, Code::Equal),
        ShortcutAction::ZoomOut => (Modifiers::META, Code::Minus),
        ShortcutAction::ActualSize => (Modifiers::META, Code::Digit0),
        ShortcutAction::NewPrivateWindow => (Modifiers::META | Modifiers::SHIFT, Code::KeyN),
        ShortcutAction::ToggleCheatSheet => (Modifiers::META, Code::Slash),
    };
    Accelerator::new(mods, code)
}

/// Native menu (D-04). The shortcuts table is the single source for key
/// handling and the cheat-sheet; the Help item carries ⌘/ as its accelerator
/// and its activation routes through the same toggle path.
fn build_menu() -> muda::Menu {
    let menu = muda::Menu::new();

    let app = muda::Submenu::with_items(
        "Lume",
        true,
        &[
            &muda::PredefinedMenuItem::about(Some("About Lume"), None),
            &muda::PredefinedMenuItem::separator(),
            &muda::PredefinedMenuItem::quit(Some("Quit Lume")),
        ],
    )
    .expect("app submenu items are valid");
    let _ = menu.append(&app);

    let edit = muda::Submenu::with_items(
        "Edit",
        true,
        &[
            &muda::PredefinedMenuItem::undo(None),
            &muda::PredefinedMenuItem::redo(None),
            &muda::PredefinedMenuItem::separator(),
            &muda::PredefinedMenuItem::cut(None),
            &muda::PredefinedMenuItem::copy(None),
            &muda::PredefinedMenuItem::paste(None),
            &muda::PredefinedMenuItem::select_all(None),
        ],
    )
    .expect("edit submenu items are valid");
    let _ = menu.append(&edit);

    let tabs_menu = muda::Submenu::new("Tabs", true);
    for (i, sc) in SHORTCUTS.iter().enumerate() {
        let label = match sc.action {
            ShortcutAction::ToggleCheatSheet => continue, // lives under Help
            ShortcutAction::SwitchToTab(n) => format!("Tab {n}"),
            _ => sc.label.to_string(),
        };
        let item = muda::MenuItem::with_id(
            format!("{MENU_SHORTCUT_PREFIX}{i}"),
            label,
            true,
            Some(accelerator(sc.action)),
        );
        let _ = tabs_menu.append(&item);
    }
    let _ = menu.append(&tabs_menu);

    let cheat = muda::MenuItem::with_id(
        MENU_CHEAT_SHEET,
        "Keyboard Shortcuts",
        true,
        Some(accelerator(ShortcutAction::ToggleCheatSheet)),
    );
    let help =
        muda::Submenu::with_items("Help", true, &[&cheat]).expect("help submenu items are valid");
    let _ = menu.append(&help);

    #[cfg(target_os = "macos")]
    menu.init_for_nsapp();
    menu
}

/// Map a tao physical key to the unmodified character `shortcuts::lookup`
/// expects. Returns None for keys with no advertised shortcut.
fn shortcut_key(code: KeyCode, shift: bool) -> Option<char> {
    Some(match code {
        KeyCode::KeyT => 't',
        KeyCode::KeyW => 'w',
        KeyCode::KeyL => 'l',
        KeyCode::KeyR => 'r',
        KeyCode::KeyN => 'n',
        KeyCode::Digit1 => '1',
        KeyCode::Digit2 => '2',
        KeyCode::Digit3 => '3',
        KeyCode::Digit4 => '4',
        KeyCode::Digit5 => '5',
        KeyCode::Digit6 => '6',
        KeyCode::Digit7 => '7',
        KeyCode::Digit8 => '8',
        KeyCode::Digit9 => '9',
        KeyCode::Digit0 => '0',
        KeyCode::BracketLeft => '[',
        KeyCode::BracketRight => ']',
        KeyCode::Equal => {
            if shift {
                '+'
            } else {
                '='
            }
        }
        KeyCode::Minus => {
            if shift {
                '_'
            } else {
                '-'
            }
        }
        KeyCode::Slash => '/',
        _ => return None,
    })
}

/// Dock icon for unbundled runs (`cargo run`); a packaged `.app` gets it from its `.icns`.
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::AnyThread;
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return;
    };
    let data = objc2_foundation::NSData::with_bytes(include_bytes!("../assets/icon.png"));
    if let Some(img) = objc2_app_kit::NSImage::initWithData(objc2_app_kit::NSImage::alloc(), &data)
    {
        unsafe {
            objc2_app_kit::NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&img))
        };
    }
}

#[cfg(not(target_os = "macos"))]
fn set_dock_icon() {}

fn main() -> Result<()> {
    tracing_subscriber::fmt().init();

    let _menu = build_menu();
    let event_loop = EventLoop::new();
    // Multi-window registry (01-04): every tao event routes by window id;
    // the app quits when the last window of any kind closes.
    let mut windows: Vec<BrowserWindow> = Vec::new();
    let mut booted = false;
    let mut modifiers = ModifiersState::default();
    // Host bridge (03-01): owned beside `windows`; no EventLoop type
    // change — driver enqueue wakes the loop via request_redraw.
    let mut bridge_server: Option<browser::bridge::BridgeServer> = None;
    let mut bridge_entry: Option<u64> = None;
    let mut bridge_window_id: Option<tao::window::WindowId> = None;

    event_loop.run(move |event, event_loop, control_flow| {
        // WaitUntil ONLY for the next agent-tab park deadline.
        *control_flow = windows
            .iter()
            .filter_map(|w| w.next_park_deadline())
            .min()
            .map(ControlFlow::WaitUntil)
            .unwrap_or(ControlFlow::Wait);

        if !booted {
            booted = true;
            set_dock_icon();
            match BrowserWindow::new(event_loop) {
                Ok(w) => windows.push(w),
                Err(_) => {
                    *control_flow = ControlFlow::Exit;
                    return;
                }
            }
            if let Some(w) = windows.last() {
                match browser::bridge::BridgeServer::start() {
                    Ok(server) => {
                        bridge_window_id = Some(w.window_id());
                        let driver = w.page_driver();
                        bridge_entry = server.register_window(driver, w.bridge_snapshot_fn());
                        #[cfg(debug_assertions)]
                        if server.owns_socket()
                            && std::env::var_os("LUME_DRIVER_HARNESS").is_some_and(|v| v == "1")
                        {
                            let token = server.mint_launched_token();
                            eprintln!(
                                "LUME_BRIDGE_HARNESS socket={} token={token}",
                                server.socket_path().display()
                            );
                            // Debug-only external-kind token so live UAT
                            // can exercise an External session before the
                            // Plan 03 toggle exists.
                            let external = uuid::Uuid::new_v4().to_string();
                            server.register_external_token(external.clone());
                            eprintln!("LUME_BRIDGE_EXTERNAL token={external}");
                        }
                        bridge_server = Some(server);
                    }
                    Err(e) => {
                        tracing::warn!("bridge disabled: {e}");
                    }
                }
            }
        }
        if windows.is_empty() {
            *control_flow = ControlFlow::Exit;
            return;
        }
        let by_id = |windows: &[BrowserWindow], id: tao::window::WindowId| {
            windows.iter().position(|w| w.window_id() == id)
        };

        match event {
            Event::WindowEvent {
                event: WindowEvent::Resized(size),
                window_id,
                ..
            } => {
                if let Some(i) = by_id(&windows, window_id) {
                    windows[i].apply_bounds(size);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } => {
                // User closed this window (private or normal): drop it from
                // the registry immediately — no confirmation (D-15). Unknown
                // ids (already removed via poll-close) are ignored.
                if let Some(i) = by_id(&windows, window_id) {
                    let removed = windows.remove(i);
                    if bridge_window_id == Some(removed.window_id())
                        && let (Some(server), Some(entry)) = (&bridge_server, bridge_entry)
                    {
                        server.unregister_window(entry);
                        bridge_entry = None;
                        bridge_window_id = None;
                    }
                }
                if windows.is_empty() {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                event: WindowEvent::ModifiersChanged(m),
                ..
            } => {
                modifiers = m;
            }
            Event::WindowEvent {
                event: WindowEvent::KeyboardInput { event: key, .. },
                window_id,
                ..
            } => {
                if key.state != ElementState::Pressed {
                    return;
                }
                let Some(i) = by_id(&windows, window_id).or_else(|| windows.len().checked_sub(1))
                else {
                    return;
                };
                // Esc closes the cheat-sheet (host side; chrome JS covers the
                // case where the chrome webview itself holds focus).
                if key.physical_key == KeyCode::Escape && windows[i].is_cheat_open() {
                    windows[i].execute_action(browser::shortcuts::ShortcutAction::ToggleCheatSheet);
                    return;
                }
                // Host-side only (T-02-02): page content can never synthesise
                // a shortcut. Fires even with a page text field focused.
                if modifiers.super_key() || modifiers.control_key() {
                    let shift = modifiers.shift_key();
                    if let Some(ch) = shortcut_key(key.physical_key, shift)
                        && let Some(action) = lookup(ch, true, shift)
                    {
                        // ⌘⇧N needs the event-loop target to build a whole
                        // new tao window; every other action is scoped to
                        // the focused window's TabModel (SHELL-01/06).
                        if action == browser::shortcuts::ShortcutAction::NewPrivateWindow {
                            if let Ok(w) = open_private_window(event_loop) {
                                windows.push(w);
                            }
                        } else {
                            windows[i].execute_action(action);
                        }
                    }
                }
            }
            Event::MainEventsCleared => {
                while let Ok(ev) = muda::MenuEvent::receiver().try_recv() {
                    let action = if ev.id.0 == MENU_CHEAT_SHEET {
                        Some(ShortcutAction::ToggleCheatSheet)
                    } else {
                        ev.id
                            .0
                            .strip_prefix(MENU_SHORTCUT_PREFIX)
                            .and_then(|i| i.parse::<usize>().ok())
                            .and_then(|i| SHORTCUTS.get(i))
                            .map(|sc| sc.action)
                    };
                    let Some(action) = action else { continue };
                    if action == ShortcutAction::NewPrivateWindow {
                        if let Ok(w) = open_private_window(event_loop) {
                            windows.push(w);
                        }
                    } else if let Some(win) = windows
                        .iter()
                        .find(|w| w.is_focused())
                        .or_else(|| windows.last())
                    {
                        win.execute_action(action);
                    }
                }
                // Poll every window; a window whose last tab closed is
                // closed now (no confirmation). Quit only when none remain.
                let mut idx = 0;
                while idx < windows.len() {
                    if windows[idx].poll() {
                        let wid = windows[idx].window_id();
                        windows[idx].request_close();
                        windows.remove(idx);
                        if bridge_window_id == Some(wid)
                            && let (Some(server), Some(entry)) = (&bridge_server, bridge_entry)
                        {
                            server.unregister_window(entry);
                            bridge_entry = None;
                            bridge_window_id = None;
                        }
                    } else {
                        idx += 1;
                    }
                }
                if windows.is_empty() {
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}
