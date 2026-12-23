mod browser;

use anyhow::Result;
use browser::shortcuts::lookup;
use browser::window::BrowserWindow;
use tao::event::{ElementState, Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::keyboard::{KeyCode, ModifiersState};

// muda menu item id for Help > Keyboard Shortcuts (⌘/).
const MENU_CHEAT_SHEET: &str = "lume-cheat-sheet";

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

    let cheat = muda::MenuItem::with_id(
        MENU_CHEAT_SHEET,
        "Keyboard Shortcuts",
        true,
        Some(muda::accelerator::Accelerator::new(
            muda::accelerator::Modifiers::META,
            muda::accelerator::Code::Slash,
        )),
    );
    let help = muda::Submenu::with_items("Help", true, &[&cheat]).expect("help submenu items are valid");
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

fn main() -> Result<()> {
    tracing_subscriber::fmt().init();

    let _menu = build_menu();
    let event_loop = EventLoop::new();
    let mut window: Option<BrowserWindow> = None;
    let mut modifiers = ModifiersState::default();

    event_loop.run(move |event, event_loop, control_flow| {
        *control_flow = ControlFlow::Wait;

        if window.is_none() {
            if let Ok(w) = BrowserWindow::new(event_loop) {
                window = Some(w);
            } else {
                *control_flow = ControlFlow::Exit;
                return;
            }
        }
        let win = window.as_ref().expect("window created above");

        match event {
            Event::WindowEvent { event: WindowEvent::Resized(size), .. } => {
                win.apply_bounds(size);
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, window_id, .. } => {
                if window_id == win.window_id() {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent { event: WindowEvent::ModifiersChanged(m), .. } => {
                modifiers = m;
            }
            Event::WindowEvent { event: WindowEvent::KeyboardInput { event: key, .. }, .. } => {
                if key.state != ElementState::Pressed {
                    return;
                }
                // Esc closes the cheat-sheet (host side; chrome JS covers the
                // case where the chrome webview itself holds focus).
                if key.physical_key == KeyCode::Escape && win.is_cheat_open() {
                    win.execute_action(browser::shortcuts::ShortcutAction::ToggleCheatSheet);
                    return;
                }
                // Host-side only (T-02-02): page content can never synthesise
                // a shortcut. Fires even with a page text field focused.
                if modifiers.super_key() || modifiers.control_key() {
                    let shift = modifiers.shift_key();
                    if let Some(ch) = shortcut_key(key.physical_key, shift)
                        && let Some(action) = lookup(ch, true, shift)
                    {
                        win.execute_action(action);
                    }
                }
            }
            Event::MainEventsCleared => {
                while let Ok(ev) = muda::MenuEvent::receiver().try_recv() {
                    if ev.id.0 == MENU_CHEAT_SHEET {
                        win.execute_action(browser::shortcuts::ShortcutAction::ToggleCheatSheet);
                    }
                }
                if win.poll() {
                    // Last tab closed: close the window (no confirmation).
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
}
