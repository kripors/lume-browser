#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod acp;
mod browser;
mod diag_tmp;
mod i18n;

use anyhow::Result;
use browser::shortcuts::{SHORTCUTS, ShortcutAction, lookup};
use browser::window::{BrowserWindow, open_private_window};
use i18n::{tr, trf};
use tao::event::{ElementState, Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::keyboard::{KeyCode, ModifiersState};

// muda menu item id for Help > Keyboard Shortcuts (⌘/).
const MENU_CHEAT_SHEET: &str = "lume-cheat-sheet";
// muda checkable item id for View > Tabs on the side (⌘⇧L).
const MENU_TAB_LAYOUT: &str = "lume-tab-layout";
// muda item ids for the Bookmarks submenu.
const MENU_BOOKMARK_PAGE: &str = "lume-bookmark-page";
const MENU_BOOKMARKS_BAR: &str = "lume-bookmarks-bar";
const MENU_MANAGE_BOOKMARKS: &str = "lume-manage-bookmarks";
// muda checkable item id for the D-09 external-access toggle.
const MENU_EXTERNAL_ACCESS: &str = "lume-external-access";
#[cfg(target_os = "macos")]
use browser::extensions::MENU_PREFIX as MENU_EXTENSION_PREFIX;
// Prefix for Tabs-menu items; the suffix is the index into SHORTCUTS.
const MENU_SHORTCUT_PREFIX: &str = "lume-sc-";

/// Menu accelerator for a SHORTCUTS row. Key equivalents are the only path
/// that fires while a page WKWebView is first responder (tao never sees those keys).
fn accelerator(action: ShortcutAction) -> muda::accelerator::Accelerator {
    use muda::accelerator::{Accelerator, Code, Modifiers};
    #[cfg(windows)]
    const PRIMARY: Modifiers = Modifiers::CONTROL;
    #[cfg(not(windows))]
    const PRIMARY: Modifiers = Modifiers::META;
    let (mods, code) = match action {
        ShortcutAction::NewTab => (PRIMARY, Code::KeyT),
        ShortcutAction::CloseTab => (PRIMARY, Code::KeyW),
        ShortcutAction::FocusAddressBar => (PRIMARY, Code::KeyL),
        ShortcutAction::Reload => (PRIMARY, Code::KeyR),
        ShortcutAction::SwitchToTab(n) => (
            PRIMARY,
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
        ShortcutAction::PreviousTab => (PRIMARY, Code::BracketLeft),
        ShortcutAction::NextTab => (PRIMARY, Code::BracketRight),
        ShortcutAction::ZoomIn => (PRIMARY, Code::Equal),
        ShortcutAction::ZoomOut => (PRIMARY, Code::Minus),
        ShortcutAction::ActualSize => (PRIMARY, Code::Digit0),
        ShortcutAction::ToggleBookmark => (PRIMARY, Code::KeyD),
        ShortcutAction::TogglePinTab => (PRIMARY | Modifiers::SHIFT, Code::KeyD),
        ShortcutAction::ToggleBookmarksBar => (PRIMARY | Modifiers::SHIFT, Code::KeyB),
        ShortcutAction::OpenBookmarks => (PRIMARY | Modifiers::ALT, Code::KeyB),
        ShortcutAction::OpenHistory => (PRIMARY, Code::KeyY),
        ShortcutAction::OpenDownloads => (PRIMARY | Modifiers::SHIFT, Code::KeyJ),
        ShortcutAction::OpenSettings => (PRIMARY, Code::Comma),
        ShortcutAction::NewPrivateWindow => (PRIMARY | Modifiers::SHIFT, Code::KeyN),
        ShortcutAction::ToggleCheatSheet => (PRIMARY, Code::Slash),
        ShortcutAction::SummarizeThisPage => (PRIMARY | Modifiers::SHIFT, Code::KeyS),
        ShortcutAction::ToggleAgentChat => (PRIMARY | Modifiers::SHIFT, Code::KeyA),
        ShortcutAction::ToggleTabLayout => (PRIMARY | Modifiers::SHIFT, Code::KeyL),
    };
    Accelerator::new(mods, code)
}

/// Resolve a menu-bar / popup-menu item id to its `ShortcutAction`.
fn resolve_shortcut_menu_id(id: &str) -> Option<ShortcutAction> {
    if id == MENU_CHEAT_SHEET {
        Some(ShortcutAction::ToggleCheatSheet)
    } else if id == MENU_TAB_LAYOUT {
        Some(ShortcutAction::ToggleTabLayout)
    } else if id == MENU_BOOKMARK_PAGE {
        Some(ShortcutAction::ToggleBookmark)
    } else if id == MENU_BOOKMARKS_BAR {
        Some(ShortcutAction::ToggleBookmarksBar)
    } else if id == MENU_MANAGE_BOOKMARKS {
        Some(ShortcutAction::OpenBookmarks)
    } else {
        id.strip_prefix(MENU_SHORTCUT_PREFIX)
            .and_then(|i| i.parse::<usize>().ok())
            .and_then(|i| SHORTCUTS.get(i))
            .map(|sc| sc.action)
    }
}

/// Native menu (D-04). The shortcuts table is the single source for key
/// handling and the cheat-sheet; the Help item carries ⌘/ as its accelerator
/// and its activation routes through the same toggle path.
fn build_menu() -> (
    muda::Menu,
    muda::CheckMenuItem,
    muda::CheckMenuItem,
    muda::CheckMenuItem,
    Vec<muda::CheckMenuItem>,
) {
    let menu = muda::Menu::new();

    // D-09: checkable, process-local, starts unchecked every launch.
    let external = muda::CheckMenuItem::with_id(
        MENU_EXTERNAL_ACCESS,
        tr("Allow external agents to control tabs"),
        true,
        false,
        None,
    );
    #[cfg(windows)]
    let about_meta = Some(muda::AboutMetadata {
        name: Some("Lume".into()),
        version: Some(env!("CARGO_PKG_VERSION").into()),
        license: Some("Apache-2.0".into()),
        ..Default::default()
    });
    #[cfg(not(windows))]
    let about_meta = None;
    let app = muda::Submenu::with_items(
        "Lume",
        true,
        &[
            &muda::PredefinedMenuItem::about(Some(tr("About Lume")), about_meta),
            &muda::PredefinedMenuItem::separator(),
            &external,
            &muda::PredefinedMenuItem::separator(),
            &muda::PredefinedMenuItem::quit(Some(tr("Quit Lume"))),
        ],
    )
    .expect("app submenu items are valid");
    let _ = menu.append(&app);

    let edit = muda::Submenu::with_items(
        tr("Edit"),
        true,
        &[
            &muda::PredefinedMenuItem::undo(Some(tr("Undo"))),
            &muda::PredefinedMenuItem::redo(Some(tr("Redo"))),
            &muda::PredefinedMenuItem::separator(),
            &muda::PredefinedMenuItem::cut(Some(tr("Cut"))),
            &muda::PredefinedMenuItem::copy(Some(tr("Copy"))),
            &muda::PredefinedMenuItem::paste(Some(tr("Paste"))),
            &muda::PredefinedMenuItem::select_all(Some(tr("Select All"))),
        ],
    )
    .expect("edit submenu items are valid");
    let _ = menu.append(&edit);

    let tab_layout = muda::CheckMenuItem::with_id(
        MENU_TAB_LAYOUT,
        tr("Tabs on the side"),
        true,
        browser::window::load_tab_layout() == browser::window::TabLayout::Side,
        Some(accelerator(ShortcutAction::ToggleTabLayout)),
    );
    let view = muda::Submenu::with_items(tr("View"), true, &[&tab_layout])
        .expect("view submenu items are valid");
    let _ = menu.append(&view);

    let bookmark_page = muda::MenuItem::with_id(
        MENU_BOOKMARK_PAGE,
        tr("Bookmark This Page"),
        true,
        Some(accelerator(ShortcutAction::ToggleBookmark)),
    );
    let bookmarks_bar = muda::CheckMenuItem::with_id(
        MENU_BOOKMARKS_BAR,
        tr("Show Bookmarks Bar"),
        true,
        browser::window::bookmarks_bar_enabled(),
        Some(accelerator(ShortcutAction::ToggleBookmarksBar)),
    );
    let manage_bookmarks = muda::MenuItem::with_id(
        MENU_MANAGE_BOOKMARKS,
        tr("Manage Bookmarks"),
        true,
        Some(accelerator(ShortcutAction::OpenBookmarks)),
    );
    let bookmarks_menu = muda::Submenu::with_items(
        tr("Bookmarks"),
        true,
        &[&bookmark_page, &bookmarks_bar, &manage_bookmarks],
    )
    .expect("bookmarks submenu items are valid");
    let _ = menu.append(&bookmarks_menu);

    let tabs_menu = muda::Submenu::new(tr("Tabs"), true);
    for (i, sc) in SHORTCUTS.iter().enumerate() {
        let label = match sc.action {
            ShortcutAction::ToggleCheatSheet
            | ShortcutAction::ToggleTabLayout
            | ShortcutAction::ToggleBookmark
            | ShortcutAction::ToggleBookmarksBar
            | ShortcutAction::OpenBookmarks => continue,
            ShortcutAction::SwitchToTab(n) => trf("Tab {n}", &[("n", &n.to_string())]),
            _ => tr(sc.label).to_string(),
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

    #[allow(unused_mut)]
    let mut extension_items: Vec<muda::CheckMenuItem> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let extensions = muda::Submenu::new(tr("Extensions"), true);
        for (id, name) in browser::extensions::KNOWN {
            let id = format!("{MENU_EXTENSION_PREFIX}{id}");
            let item = muda::CheckMenuItem::with_id(id, name, false, false, None);
            let _ = extensions.append(&item);
            extension_items.push(item);
        }
        let _ = menu.append(&extensions);
    }

    let cheat = muda::MenuItem::with_id(
        MENU_CHEAT_SHEET,
        tr("Keyboard Shortcuts"),
        true,
        Some(accelerator(ShortcutAction::ToggleCheatSheet)),
    );
    let help = muda::Submenu::with_items(tr("Help"), true, &[&cheat])
        .expect("help submenu items are valid");
    let _ = menu.append(&help);

    #[cfg(target_os = "macos")]
    menu.init_for_nsapp();
    (menu, external, tab_layout, bookmarks_bar, extension_items)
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
        KeyCode::KeyD => 'd',
        KeyCode::KeyB => 'b',
        KeyCode::KeyY => 'y',
        KeyCode::KeyJ => 'j',
        KeyCode::Comma => ',',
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

/// Targets that carry raw JSON-RPC payloads (including `_meta.lumeApi.key`)
/// and must never reach Lume's log regardless of `RUST_LOG`.
fn is_blocked_log_target(target: &str) -> bool {
    target == "agent_client_protocol"
        || target.starts_with("agent_client_protocol::")
        || target == "sacp"
        || target.starts_with("sacp::")
}

/// Build Lume's tracing subscriber. Respects `rust_log` (`RUST_LOG`) while
/// unconditionally dropping every event and span from `agent_client_protocol`
/// so API keys in ACP `_meta` can never be written to logs at any level.
pub(crate) fn build_log_subscriber<W>(
    rust_log: Option<&str>,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    use tracing::level_filters::LevelFilter;
    use tracing_subscriber::Layer;
    use tracing_subscriber::filter::{Targets, filter_fn};
    use tracing_subscriber::layer::SubscriberExt;

    let targets = rust_log
        .and_then(|spec| spec.parse::<Targets>().ok())
        .unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO));
    let filter = filter_fn(move |meta| {
        if is_blocked_log_target(meta.target())
            || meta.module_path().is_some_and(is_blocked_log_target)
        {
            return false;
        }
        targets.would_enable(meta.target(), meta.level())
    });
    tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(writer)
            .with_filter(filter),
    )
}

fn init_logging() {
    use tracing_subscriber::util::SubscriberInitExt;
    let rust_log = std::env::var("RUST_LOG").ok();
    let _ = build_log_subscriber(rust_log.as_deref(), std::io::stderr).try_init();
}

fn main() -> Result<()> {
    init_logging();
    i18n::init();
    browser::window::init_settings();

    #[cfg_attr(not(any(target_os = "macos", windows)), allow(unused_variables))]
    let (menu, external_item, tab_layout_item, bookmarks_bar_item, extension_items) = build_menu();
    #[cfg(not(windows))]
    let _ = &menu;
    #[cfg(not(target_os = "macos"))]
    let _ = &extension_items;
    // Sheet answers land here and are applied on the main loop.
    let (confirm_tx, confirm_rx) = std::sync::mpsc::channel::<bool>();
    // Debug-only headless flip: a thread mirrors
    // $runtime/external-toggle ("on"/"off") onto this channel so live
    // UAT without a display can toggle exactly like the menu does.
    #[cfg(debug_assertions)]
    let (debug_toggle_tx, debug_toggle_rx) = std::sync::mpsc::channel::<bool>();
    let mut external_on = false;
    let mut external_confirmed = false;
    let mut confirm_pending = false;
    // Apply a toggle to bridge + normal-window pills; returns real state.
    let apply_external = |on: bool,
                          windows: &[BrowserWindow],
                          server: &Option<browser::bridge::BridgeServer>|
     -> bool {
        let result = server
            .as_ref()
            .map(|s| s.set_external_access(on))
            .unwrap_or(false);
        for w in windows {
            if !w.is_private() {
                w.set_external_access(result);
                w.request_redraw();
            }
        }
        result
    };
    let event_loop = EventLoop::new();
    let _ = browser::window::LOOP_PROXY.set(event_loop.create_proxy());
    // Multi-window registry (01-04): every tao event routes by window id;
    // the app quits when the last window of any kind closes.
    let mut windows: Vec<BrowserWindow> = Vec::new();
    let mut startup_inited = false;
    let mut window_created = false;
    let mut pending_open_urls: Vec<url::Url> = Vec::new();
    let mut modifiers = ModifiersState::default();
    // Host bridge (03-01): owned beside `windows`; no EventLoop type
    // change — driver enqueue wakes the loop via request_redraw.
    let mut bridge_server: Option<browser::bridge::BridgeServer> = None;
    let mut bridge_entry: Option<u64> = None;
    let mut bridge_window_id: Option<tao::window::WindowId> = None;
    // Tokio runtime for the ACP clients, owned beside the bridge: tasks
    // never touch wry; events cross back via channels + request_redraw.
    let mut acp_runtime: Option<tokio::runtime::Runtime> = None;

    event_loop.run(move |event, event_loop, control_flow| {
        // WaitUntil ONLY for the next agent-tab park deadline.
        *control_flow = windows
            .iter()
            .filter_map(|w| w.next_park_deadline())
            .min()
            .map(ControlFlow::WaitUntil)
            .unwrap_or(ControlFlow::Wait);

        if matches!(event, Event::LoopDestroyed) {
            // Quit paths: Cmd+Q (muda predefined Quit -> NSApp
            // terminate -> tao runs LoopDestroyed), last window closed
            // (CloseRequested/poll-close remove it and set Exit, which
            // also lands here). The process exits without dropping
            // this closure, and the runtime dies with it, so first
            // synchronously SIGTERM every recorded agent group, wait
            // at most 500 ms in total, then SIGKILL survivors — no
            // tokio wait on this thread, no hang if an agent ignores
            // SIGTERM, however many windows exist. Only pgids Lume
            // recorded at spawn are signalled (0/1/own refused inside).
            // A non-owner second instance holds no clients, so it
            // signals nothing. SIGTERM to Lume itself runs no cleanup:
            // the process dies, every pipe/socket closes, and agents
            // exit on stdin EOF (kill -9 evidence: groups empty).
            let guards: Vec<_> = windows.iter().filter_map(|w| w.agent_guard()).collect();
            let pgids: Vec<i32> = guards.iter().map(|g| g.live_pgid()).collect();
            crate::acp::client::terminate_groups_sync(
                &pgids,
                std::time::Duration::from_millis(500),
            );
            for guard in &guards {
                guard.disarm();
            }
            // Then drop windows (each Drop shuts its client down and
            // revokes its conversation), the bridge (socket +
            // external.json removal), then the runtime.
            windows.clear();
            #[cfg(any(target_os = "macos", windows))]
            #[cfg(windows)]
            browser::windows::cancel_all_script_dialogs();
            browser::downloads::shutdown();
            #[cfg(windows)]
            browser::windows::forget_private_environment();
            bridge_server = None;
            // Bounded: a task that waits for this thread must not hang the quit.
            if let Some(runtime) = acp_runtime.take() {
                runtime.shutdown_timeout(std::time::Duration::from_secs(3));
            }
            return;
        }
        if let Event::Opened { urls } = &event {
            pending_open_urls.extend(urls.iter().cloned());
        }
        if !startup_inited {
            startup_inited = true;
            set_dock_icon();
            #[cfg(windows)]
            browser::windows::cleanup_stale_private_dirs();
            #[cfg(target_os = "macos")]
            browser::adblock::start();
            browser::window::apply_startup_settings();
            #[cfg(target_os = "macos")]
            {
                browser::extensions::start();
                for item in &extension_items {
                    item.set_enabled(browser::extensions::available());
                }
            }
            acp_runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .ok();
        }
        if !window_created {
            #[cfg(target_os = "macos")]
            if browser::adblock::cookie_rules_pending() {
                return;
            }
            window_created = true;
            match BrowserWindow::new_with_kind(
                event_loop,
                browser::window::WindowKind::Normal,
                acp_runtime.as_ref().map(|r| r.handle().clone()),
            ) {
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
                        w.set_bridge(
                            server.conversation_hub(),
                            server.socket_path().to_path_buf(),
                        );
                        #[cfg(debug_assertions)]
                        if server.owns_socket()
                            && std::env::var_os("LUME_DRIVER_HARNESS").is_some_and(|v| v == "1")
                        {
                            let (conversation, token) = server.mint_launched_conversation();
                            let _ =
                                server.begin_turn(conversation, browser::bridge::TurnKind::Message);
                            server.set_harness_allow_all(conversation);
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
                        if !server.owns_socket() {
                            // D-09: non-owner second instance cannot toggle.
                            external_item.set_enabled(false);
                        }
                        bridge_server = Some(server);
                    }
                    Err(e) => {
                        tracing::warn!("bridge disabled: {e}");
                        external_item.set_enabled(false);
                    }
                }
                #[cfg(debug_assertions)]
                {
                    let tx = debug_toggle_tx.clone();
                    let wake = w.redraw_handle();
                    std::thread::spawn(move || {
                        let path = browser::bridge::bridge_runtime_dir().join("external-toggle");
                        let mut last: Option<String> = None;
                        loop {
                            std::thread::sleep(std::time::Duration::from_millis(200));
                            if let Ok(c) = std::fs::read_to_string(&path) {
                                let c = c.trim().to_string();
                                if last.as_deref() != Some(c.as_str()) {
                                    last = Some(c.clone());
                                    if tx.send(c == "on").is_ok() {
                                        wake.request_redraw();
                                    }
                                }
                            }
                        }
                    });
                }
            }
        }
        if windows.is_empty() {
            *control_flow = ControlFlow::Exit;
            return;
        }
        if !pending_open_urls.is_empty()
            && let Some(win) = windows
                .iter()
                .find(|w| !w.is_private() && w.is_focused())
                .or_else(|| windows.iter().find(|w| !w.is_private()))
                .or_else(|| windows.last())
        {
            for url in pending_open_urls.drain(..) {
                win.open_system_url(url.as_str());
            }
        }
        // Apply a sheet answer (D-10) on the main loop, whatever
        // event woke us.
        while let Ok(approved) = confirm_rx.try_recv() {
            confirm_pending = false;
            if approved {
                external_confirmed = true;
                external_on = apply_external(true, &windows, &bridge_server);
            }
            external_item.set_checked(external_on);
        }
        #[cfg(debug_assertions)]
        while let Ok(on) = debug_toggle_rx.try_recv() {
            external_on = apply_external(on, &windows, &bridge_server);
            external_item.set_checked(external_on);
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
            #[cfg(windows)]
            Event::WindowEvent {
                event: WindowEvent::Moved(_),
                window_id,
                ..
            } => {
                if let Some(i) = by_id(&windows, window_id) {
                    windows[i].on_moved();
                }
            }
            #[cfg(windows)]
            Event::WindowEvent {
                event:
                    WindowEvent::ScaleFactorChanged {
                        scale_factor,
                        new_inner_size,
                    },
                window_id,
                ..
            } => {
                if let Some(i) = by_id(&windows, window_id) {
                    windows[i].on_scale_factor_changed(scale_factor, *new_inner_size);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::ThemeChanged(theme),
                window_id,
                ..
            } => {
                if let Some(i) = by_id(&windows, window_id) {
                    windows[i].apply_theme(theme);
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
                    if removed.is_private() && !windows.iter().any(|w| w.is_private()) {
                        #[cfg(any(target_os = "macos", windows))]
                        browser::downloads::forget_private();
                        #[cfg(target_os = "macos")]
                        browser::adblock::forget_private();
                        #[cfg(windows)]
                        browser::windows::forget_private_environment();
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
                event: WindowEvent::Focused(true),
                window_id,
                ..
            } => {
                // Window became key: restart the 500 ms D-03 answer
                // guard (the card/lines are visible again).
                if let Some(i) = by_id(&windows, window_id) {
                    windows[i].restart_gate_guards_on_key();
                    #[cfg(windows)]
                    windows[i].restore_keyboard();
                }
            }
            Event::WindowEvent {
                event:
                    WindowEvent::KeyboardInput {
                        event: key,
                        is_synthetic,
                        ..
                    },
                window_id,
                ..
            } => {
                // tao repeats the keys still held when a window gets the
                // focus: a new private window would open another one.
                if key.state != ElementState::Pressed || is_synthetic {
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
                #[cfg(windows)]
                let primary_mod = modifiers.control_key() && !modifiers.super_key();
                #[cfg(not(windows))]
                let primary_mod = modifiers.super_key() || modifiers.control_key();
                if primary_mod {
                    let shift = modifiers.shift_key();
                    let alt = modifiers.alt_key();
                    #[cfg(windows)]
                    let action = if key.physical_key == KeyCode::Tab && !alt {
                        Some(if shift {
                            ShortcutAction::PreviousTab
                        } else {
                            ShortcutAction::NextTab
                        })
                    } else {
                        shortcut_key(key.physical_key, shift)
                            .and_then(|ch| lookup(ch, true, shift, alt))
                    };
                    #[cfg(not(windows))]
                    let action = shortcut_key(key.physical_key, shift)
                        .and_then(|ch| lookup(ch, true, shift, alt));
                    if let Some(action) = action {
                        // ⌘⇧N / Ctrl+Shift+N needs the event-loop target to build a whole
                        // new tao window; every other action is scoped to
                        // the focused window's TabModel (SHELL-01/06).
                        if action == browser::shortcuts::ShortcutAction::NewPrivateWindow {
                            if !key.repeat
                                && let Ok(w) = open_private_window(
                                    event_loop,
                                    acp_runtime.as_ref().map(|r| r.handle().clone()),
                                )
                            {
                                windows.push(w);
                            }
                        } else {
                            windows[i].execute_action(action);
                        }
                    }
                }
            }
            Event::MainEventsCleared => {
                let _diag_loop_seq = diag_tmp::next_loop_seq();
                let _diag_loop_t0 = std::time::Instant::now();
                #[cfg(windows)]
                {
                    browser::windows::run_pending_popups(&menu);
                    browser::windows::run_pending_script_dialogs();
                    BrowserWindow::poll_folder_pickers();
                    for (wid, action) in browser::windows::drain_shortcut_actions() {
                        if action == ShortcutAction::NewPrivateWindow {
                            if let Ok(w) = open_private_window(
                                event_loop,
                                acp_runtime.as_ref().map(|r| r.handle().clone()),
                            ) {
                                windows.push(w);
                            }
                        } else if let Some(win) = by_id(&windows, wid)
                            .and_then(|idx| windows.get(idx))
                            .or_else(|| windows.iter().find(|w| w.is_focused()))
                            .or_else(|| windows.last())
                        {
                            win.execute_action(action);
                        }
                    }
                }
                while let Ok(ev) = muda::MenuEvent::receiver().try_recv() {
                    if ev.id.0 == MENU_EXTERNAL_ACCESS {
                        let owner = bridge_server
                            .as_ref()
                            .map(|s| s.owns_socket())
                            .unwrap_or(false);
                        if !owner {
                            external_item.set_checked(external_on);
                            continue;
                        }
                        if external_on {
                            external_on = apply_external(false, &windows, &bridge_server);
                            external_item.set_checked(external_on);
                        } else if external_confirmed {
                            external_on = apply_external(true, &windows, &bridge_server);
                            external_item.set_checked(external_on);
                        } else if !confirm_pending {
                            // Real state is still off while the sheet is up.
                            external_item.set_checked(false);
                            confirm_pending = true;
                            match windows
                                .iter()
                                .find(|w| !w.is_private() && w.is_focused())
                                .or_else(|| windows.iter().find(|w| !w.is_private()))
                                .or_else(|| windows.last())
                            {
                                Some(win) => win.confirm_external_access(confirm_tx.clone()),
                                None => confirm_pending = false,
                            }
                        }
                        continue;
                    }
                    if let Some(what) = ev.id.0.strip_prefix(browser::tab_menu::MENU_PREFIX) {
                        let target = browser::tab_menu::take_target_window()
                            .and_then(|id| by_id(&windows, id))
                            .and_then(|idx| windows.get(idx))
                            .or_else(|| windows.iter().find(|w| w.is_focused()))
                            .or_else(|| windows.last());
                        if let (Some(win), Some(action)) =
                            (target, browser::tab_menu::parse_menu_action(what))
                        {
                            win.handle_tab_menu_action(action);
                        }
                        continue;
                    }
                    if let Some(what) = ev.id.0.strip_prefix(browser::bookmarks_menu::MENU_PREFIX) {
                        let target = browser::bookmarks_menu::take_target_window()
                            .and_then(|id| by_id(&windows, id))
                            .and_then(|idx| windows.get(idx))
                            .or_else(|| windows.iter().find(|w| w.is_focused()))
                            .or_else(|| windows.last());
                        if let (Some(win), Some(action)) =
                            (target, browser::bookmarks_menu::parse_menu_action(what))
                        {
                            match action {
                                browser::bookmarks_menu::BookmarkMenuAction::Open(id) => {
                                    let new_tab = browser::bookmarks_menu::command_key_held();
                                    win.open_bookmark_by_id(id, new_tab);
                                }
                                browser::bookmarks_menu::BookmarkMenuAction::OpenNewTab(id) => {
                                    win.open_bookmark_by_id(id, true);
                                }
                                browser::bookmarks_menu::BookmarkMenuAction::Delete(id) => {
                                    win.delete_bookmark_by_id(id);
                                }
                                browser::bookmarks_menu::BookmarkMenuAction::Manage => {
                                    win.execute_action(ShortcutAction::OpenBookmarks);
                                }
                            }
                        }
                        continue;
                    }
                    #[cfg(any(target_os = "macos", windows))]
                    if let Some(what) = ev.id.0.strip_prefix(browser::downloads::MENU_PREFIX) {
                        if what == "all:0" {
                            if let Some(win) = windows
                                .iter()
                                .find(|w| w.is_focused())
                                .or_else(|| windows.last())
                            {
                                win.execute_action(ShortcutAction::OpenDownloads);
                            }
                        } else {
                            browser::downloads::menu_action(what);
                        }
                        continue;
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(id) = ev.id.0.strip_prefix(MENU_EXTENSION_PREFIX) {
                        use browser::extensions;
                        let Some((id, name)) = extensions::KNOWN.iter().find(|k| k.0 == id) else {
                            continue;
                        };
                        if extensions::is_on(id) {
                            extensions::turn_off(id);
                        } else if let Some(win) = windows
                            .iter()
                            .find(|w| w.is_focused())
                            .or_else(|| windows.last())
                        {
                            win.confirm_extension(id, name);
                        }
                        // The click flipped the mark; show the real state.
                        for item in &extension_items {
                            let id = &item.id().0[MENU_EXTENSION_PREFIX.len()..];
                            item.set_checked(extensions::is_on(id));
                        }
                        continue;
                    }
                    let Some(action) = resolve_shortcut_menu_id(&ev.id.0) else {
                        continue;
                    };
                    #[cfg(target_os = "macos")]
                    if action == ShortcutAction::CloseTab
                        && browser::extensions::close_focused_popup()
                    {
                        continue;
                    }
                    if action == ShortcutAction::NewPrivateWindow {
                        if let Ok(w) = open_private_window(
                            event_loop,
                            acp_runtime.as_ref().map(|r| r.handle().clone()),
                        ) {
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
                #[cfg(target_os = "macos")]
                if browser::extensions::take_menu_change() {
                    for item in &extension_items {
                        let id = &item.id().0[MENU_EXTENSION_PREFIX.len()..];
                        item.set_checked(browser::extensions::is_on(id));
                    }
                }
                #[cfg(target_os = "macos")]
                for name in browser::extensions::take_failures() {
                    if let Some(win) = windows.last() {
                        win.report_extension_failure(name);
                    }
                }
                #[cfg(target_os = "macos")]
                for url in browser::context_menu::drain_private_links() {
                    if let Ok(w) = open_private_window(
                        event_loop,
                        acp_runtime.as_ref().map(|r| r.handle().clone()),
                    ) {
                        w.navigate_active(&url);
                        windows.push(w);
                    }
                }
                // Poll every window; a window whose last tab closed is
                // closed now (no confirmation). Quit only when none remain.
                let mut idx = 0;
                while idx < windows.len() {
                    let _diag_wt0 = std::time::Instant::now();
                    let closed = windows[idx].poll();
                    let _diag_wdt = _diag_wt0.elapsed().as_millis();
                    if _diag_wdt >= 500 {
                        diag_tmp::log(format!("SLOW_STEP loop={_diag_loop_seq} step=poll_win_{idx} dur={_diag_wdt}ms"));
                    }
                    if closed {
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
                if !windows.iter().any(|w| w.is_private()) {
                    #[cfg(any(target_os = "macos", windows))]
                    browser::downloads::forget_private();
                    #[cfg(target_os = "macos")]
                    browser::adblock::forget_private();
                    #[cfg(windows)]
                    browser::windows::forget_private_environment();
                }
                if windows.is_empty() {
                    *control_flow = ControlFlow::Exit;
                } else if let Some(win) = windows
                    .iter()
                    .find(|w| w.is_focused())
                    .or_else(|| windows.last())
                {
                    let is_side = win.tab_layout_is_side();
                    // Clicking the item flips its own mark, so compare with that.
                    if is_side != tab_layout_item.is_checked() {
                        tab_layout_item.set_checked(is_side);
                    }
                    let bar_on = browser::window::bookmarks_bar_enabled();
                    if bar_on != bookmarks_bar_item.is_checked() {
                        bookmarks_bar_item.set_checked(bar_on);
                    }
                }
                let _diag_loop_dt = _diag_loop_t0.elapsed().as_millis();
                if _diag_loop_dt >= 500 {
                    diag_tmp::log(format!("SLOW_LOOP#{_diag_loop_seq} total={_diag_loop_dt}ms"));
                }
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod menu_id_tests {
    use super::*;

    /// A right-click menu prefix that also matches a menu-bar id swallows that item.
    #[test]
    fn menu_prefixes_never_match_another_menu_id() {
        let ids = [
            MENU_CHEAT_SHEET,
            MENU_TAB_LAYOUT,
            MENU_BOOKMARK_PAGE,
            MENU_BOOKMARKS_BAR,
            MENU_MANAGE_BOOKMARKS,
            MENU_EXTERNAL_ACCESS,
        ];
        let prefixes: &[&str] = &[
            browser::tab_menu::MENU_PREFIX,
            browser::bookmarks_menu::MENU_PREFIX,
            browser::downloads::MENU_PREFIX,
            #[cfg(target_os = "macos")]
            MENU_EXTENSION_PREFIX,
            MENU_SHORTCUT_PREFIX,
        ];
        for (i, prefix) in prefixes.iter().enumerate() {
            assert!(ids.iter().all(|id| !id.starts_with(prefix)), "{prefix}");
            assert!(
                prefixes
                    .iter()
                    .enumerate()
                    .all(|(j, other)| i == j || !other.starts_with(prefix)),
                "{prefix}"
            );
        }
    }

    #[test]
    fn every_menu_id_has_a_handler() {
        let handled = |id: &str| -> bool {
            if id == MENU_EXTERNAL_ACCESS {
                return true;
            }
            if let Some(what) = id.strip_prefix(browser::tab_menu::MENU_PREFIX) {
                return browser::tab_menu::parse_menu_action(what).is_some();
            }
            if let Some(what) = id.strip_prefix(browser::bookmarks_menu::MENU_PREFIX) {
                return browser::bookmarks_menu::parse_menu_action(what).is_some();
            }
            if let Some(what) = id.strip_prefix(browser::downloads::MENU_PREFIX) {
                return what == "all:0"
                    || matches!(
                        what.split_once(':'),
                        Some(("cancel" | "pause" | "resume" | "open" | "reveal" | "folder", rest))
                            if rest.parse::<i64>().is_ok()
                    );
            }
            #[cfg(target_os = "macos")]
            if let Some(ext_id) = id.strip_prefix(MENU_EXTENSION_PREFIX) {
                return browser::extensions::KNOWN.iter().any(|(k, _)| *k == ext_id);
            }
            resolve_shortcut_menu_id(id).is_some()
        };

        for id in [
            MENU_CHEAT_SHEET,
            MENU_TAB_LAYOUT,
            MENU_BOOKMARK_PAGE,
            MENU_BOOKMARKS_BAR,
            MENU_MANAGE_BOOKMARKS,
            MENU_EXTERNAL_ACCESS,
        ] {
            assert!(handled(id), "unhandled fixed menu id: {id}");
        }

        for (i, sc) in SHORTCUTS.iter().enumerate() {
            let id = format!("{MENU_SHORTCUT_PREFIX}{i}");
            assert_eq!(
                resolve_shortcut_menu_id(&id),
                Some(sc.action),
                "shortcut menu id {id} must resolve to {:?}",
                sc.action
            );
            assert!(handled(&id), "unhandled shortcut menu id: {id}");
        }

        for suffix in [
            "pin:1",
            "unpin:1",
            "return:1",
            "newgroup:1",
            "movegroup:1:2",
            "ungrouptab:1",
            "close:1",
            "renamegroup:2",
            "groupcolor:2:blue",
            "newtabgroup:2",
            "dissolvegroup:2",
            "closegroup:2",
        ] {
            let id = format!("{}{suffix}", browser::tab_menu::MENU_PREFIX);
            assert!(handled(&id), "unhandled tab menu id: {id}");
        }

        for suffix in ["open:1", "newtab:1", "delete:1", "manage:0"] {
            let id = format!("{}{suffix}", browser::bookmarks_menu::MENU_PREFIX);
            assert!(handled(&id), "unhandled bookmark menu id: {id}");
        }

        for suffix in [
            "pause:1", "resume:1", "cancel:1", "open:1", "reveal:1", "all:0", "folder:0",
        ] {
            let id = format!("{}{suffix}", browser::downloads::MENU_PREFIX);
            assert!(handled(&id), "unhandled download menu id: {id}");
        }
    }
}
