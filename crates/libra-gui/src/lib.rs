//! Desktop window for `libra ui`.
//!
//! GPUI owns the process main thread. [`run`] is called from `main` before
//! the CLI worker thread starts. It is not safe to call from `cli::parse`.

use std::{
    sync::{Arc, Mutex, OnceLock},
    thread::JoinHandle,
};

use anyhow::Context;
mod assets;
mod blueprint;
pub mod data;
mod desktop;
mod model;
mod screens;
mod theme;
mod view;
mod widgets;

use desktop::Desktop;
use gpui::{
    App, AppContext, Bounds, KeyBinding, Menu, MenuItem, TitlebarOptions, WindowBounds,
    WindowOptions, px, size,
};

gpui::actions!(libra_application, [Quit]);

/// Close coordinators started by window teardown; joined before the process
/// exits so a bounded shutdown outcome is never lost.
static CLOSE_HANDLES: OnceLock<Mutex<Vec<JoinHandle<()>>>> = OnceLock::new();

fn close_registry() -> &'static Mutex<Vec<JoinHandle<()>>> {
    CLOSE_HANDLES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Register a close coordinator thread.
pub(crate) fn register_close(handle: JoinHandle<()>) {
    if let Ok(mut slot) = close_registry().lock() {
        slot.push(handle);
    }
}

fn join_close_coordinators() {
    let handles = match close_registry().lock() {
        Ok(mut slot) => std::mem::take(&mut *slot),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    };
    for handle in handles {
        let _ = handle.join();
    }
}

/// Open one window and run until the user closes it.
///
/// # Errors
///
/// Returns an error when Ely cannot load its fonts or the window fails to
/// open. The message names that step.
pub fn run() -> anyhow::Result<()> {
    // The window is a UI-only process: never hydrate from remote tiers and
    // never write fetched objects.
    crate::utils::read_policy::set_read_policy(crate::utils::read_policy::ReadPolicy::LocalOnly);
    let startup_error = Arc::new(Mutex::new(None));
    let reported = Arc::clone(&startup_error);
    gpui_platform::application()
        .with_assets(assets::Assets)
        .run(move |cx: &mut App| {
            if let Err(error) = open_window(cx) {
                match reported.lock() {
                    Ok(mut slot) => *slot = Some(error),
                    Err(poisoned) => *poisoned.into_inner() = Some(error),
                }
                cx.quit();
            }
        });
    join_close_coordinators();
    match startup_error.lock() {
        Ok(mut slot) => slot.take().map_or(Ok(()), Err),
        Err(poisoned) => poisoned.into_inner().take().map_or(Ok(()), Err),
    }
}

fn open_window(cx: &mut App) -> anyhow::Result<()> {
    ely_gpui_component::init(cx).context("Ely failed to start")?;
    use ely_gpui_component::theme::{Mode, Theme};
    Theme::set_palette(Mode::Light, Some(theme::light_palette()), cx);
    Theme::set_palette(Mode::Dark, Some(theme::dark_palette()), cx);
    Theme::set_mode_now(Mode::Dark, cx);
    cx.on_action(|_: &Quit, cx| cx.quit());
    #[cfg(target_os = "macos")]
    let bindings = [
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", Quit, None),
    ];
    #[cfg(not(target_os = "macos"))]
    let bindings = [
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("ctrl-w", Quit, None),
    ];
    cx.bind_keys(bindings);
    cx.set_menus([Menu::new("Libra").items([MenuItem::action("Quit Libra", Quit)])]);
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
    let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(1080.0), px(680.0))),
        titlebar: Some(TitlebarOptions {
            title: Some("Libra".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let window = cx
        .open_window(options, |window, cx| cx.new(|cx| Desktop::new(window, cx)))
        .context("failed to open the Libra window")?;
    // macOS terminates through AppKit without returning through `run`; perform
    // the bounded worker shutdown in the awaited quit callback instead. This is
    // the one intended main-thread wait at quit time (bounded by the close
    // budget), so a stalled worker's outcome is never lost.
    let data = window
        .read(cx)
        .map(|desktop| desktop.data.clone())
        .context("the Libra window was not created")?;
    cx.on_app_quit(move |_cx| {
        let data = data.clone();
        async move {
            data.shutdown();
        }
    })
    .detach();
    cx.activate(true);
    Ok(())
}

// Crate-private compatibility namespace so migrated `src/gui/**` code
// continues to resolve `crate::internal::*`, `crate::storage::*`, and
// `crate::utils::*` against `libra-core` and `libra-ai` without leaking them.
pub(crate) mod internal {
    pub use libra_ai as ai;
    pub use libra_core::internal::*;
}

pub(crate) use libra_core::{storage, utils};
