mod browser;

use anyhow::Result;
use browser::window::BrowserWindow;
use tao::event::{ElementState, Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::keyboard::{KeyCode, ModifiersState};

fn main() -> Result<()> {
    tracing_subscriber::fmt().init();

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
                // ⌘L focuses the address bar / ⌘R reloads even when the page has focus.
                if key.state == ElementState::Pressed && (modifiers.super_key() || modifiers.control_key()) {
                    match key.physical_key {
                        KeyCode::KeyL => win.focus_address_bar(),
                        KeyCode::KeyR => {
                            win.handle_chrome_command(browser::chrome_ipc::ChromeCommand::Reload)
                        }
                        _ => {}
                    }
                }
            }
            Event::MainEventsCleared => {
                win.poll();
            }
            _ => {}
        }
    });
}
