#[cfg(target_os = "macos")]
pub mod adblock;
pub mod address;
// Plan 05-03 connects the audit log to the gate and the panel.
#[allow(dead_code)]
pub mod audit;
pub mod bookmarks_menu;
pub mod bridge;
pub mod chats;
pub mod chrome_ipc;
#[cfg(target_os = "macos")]
pub mod context_menu;
#[cfg(target_os = "macos")]
pub mod downloads;
// The driver API's only in-tree caller today is the debug harness
// (Phase 3 wires MCP); in release much of it is legitimately unused.
#[allow(dead_code)]
pub mod driver;
#[cfg(target_os = "macos")]
pub mod extensions;
// Plan 06-04 connects it to the window.
#[allow(dead_code)]
pub mod library;
pub mod pages_ipc;
pub mod panel_ipc;
pub mod session;
// Plan 06-04 connects it to the window.
#[allow(dead_code)]
pub mod settings;
pub mod shortcuts;
pub mod sleep;
pub mod suggest;
pub mod tab_menu;
pub mod tabs;
pub mod window;
pub mod zoom;
