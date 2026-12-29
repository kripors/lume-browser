#[cfg(target_os = "macos")]
pub mod adblock;
pub mod address;
// Plan 05-03 connects the audit log to the gate and the panel.
#[allow(dead_code)]
pub mod audit;
pub mod bridge;
pub mod chats;
pub mod chrome_ipc;
#[cfg(target_os = "macos")]
pub mod context_menu;
// The driver API's only in-tree caller today is the debug harness
// (Phase 3 wires MCP); in release much of it is legitimately unused.
#[allow(dead_code)]
pub mod driver;
#[cfg(target_os = "macos")]
pub mod extensions;
pub mod panel_ipc;
pub mod session;
pub mod shortcuts;
pub mod sleep;
pub mod tabs;
pub mod window;
pub mod zoom;
