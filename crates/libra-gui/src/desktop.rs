//! Borderless Deep Blueprint desktop shell with continuous engineering grid,
//! global layout zoom shortcuts, expandable telemetry command deck,
//! per-surface isolated state, and a floating command palette.

use std::{cell::Cell, collections::HashMap, rc::Rc};

use ely_gpui_component::{
    buttons::{Button, ButtonVariant, IconButton},
    forms::{Input, InputEvent, TextInput},
    overlays::Dialog,
    primitives::{FocusScope, Icon, IconName},
    theme::{ActiveTheme, ControlSize, IconSize, Mode, Palette, Theme},
};
use gpui::{
    AnyElement, AppContext, Bounds, Context, Entity, FocusHandle, FontWeight, InteractiveElement,
    IntoElement, KeyBinding, ParentElement, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, img, prelude::FluentBuilder, px,
};

use super::{
    blueprint::{engineering_grid_backdrop, scaled, step_zoom},
    data::{DataHandle, Snapshot, SourceState},
    screens,
    theme::{
        LIVE_PAGES, PREVIEW_PAGES, PageTier, SemanticTone, blueprint_panel_bg,
        display_source_state, page_icon, page_tier, source_state_tone,
    },
    view::SessionsWindow,
    widgets::{column, mono, muted, row, subheading, tone_badge},
};

gpui::actions!(
    libra_desktop,
    [
        OpenSearch,
        CloseOverlay,
        RefreshData,
        ToggleExpandCanvas,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        OpenSettings,
        JumpOverview,
        JumpHistory,
        JumpSessions,
        JumpOperations,
        JumpMemory,
        JumpReviews,
        JumpInvestigate,
        MoveUp,
        MoveDown,
        ConfirmSelection,
    ]
);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Page {
    Overview,
    About,
    SplashError,
    Splash,
    Settings,
    Mega,
    Deps,
    Views,
    Cloud,
    Rebase,
    Refs,
    Bisect,
    Blame,
    Conflict,
    Welcome,
    Automation,
    Review,
    Investigate,
    Reviews,
    Agents,
    Memory,
    Operations,
    Search,
    Capabilities,
    Lanes,
    History,
    Sessions,
}

pub(crate) fn shortcut_label(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌘{key}")
    } else {
        format!("Ctrl+{key}")
    }
}

impl Page {
    pub const ALL: &'static [Self] = &[
        Self::Overview,
        Self::History,
        Self::Sessions,
        Self::Lanes,
        Self::Capabilities,
        Self::Search,
        Self::Operations,
        Self::Memory,
        Self::Agents,
        Self::Reviews,
        Self::Investigate,
        Self::Review,
        Self::Automation,
        Self::Welcome,
        Self::Conflict,
        Self::Blame,
        Self::Bisect,
        Self::Refs,
        Self::Rebase,
        Self::Cloud,
        Self::Views,
        Self::Deps,
        Self::Mega,
        Self::Settings,
        Self::Splash,
        Self::SplashError,
        Self::About,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::About => "about",
            Self::SplashError => "splash_error",
            Self::Splash => "splash",
            Self::Settings => "settings",
            Self::Mega => "mega",
            Self::Deps => "deps",
            Self::Views => "views",
            Self::Cloud => "cloud",
            Self::Rebase => "rebase",
            Self::Refs => "refs",
            Self::Bisect => "bisect",
            Self::Blame => "blame",
            Self::Conflict => "conflict",
            Self::Welcome => "welcome",
            Self::Automation => "automation",
            Self::Review => "review",
            Self::Investigate => "investigate",
            Self::Reviews => "reviews",
            Self::Agents => "agents",
            Self::Memory => "memory",
            Self::Operations => "operations",
            Self::Search => "search",
            Self::Capabilities => "capabilities",
            Self::Lanes => "lanes",
            Self::History => "history",
            Self::Sessions => "sessions",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::About => "About Libra",
            Self::SplashError => "Startup error",
            Self::Splash => "Splash",
            Self::Settings => "Settings",
            Self::Mega => "Mega2 browser",
            Self::Deps => "Dependencies",
            Self::Views => "Views & layers",
            Self::Cloud => "Cloud & remotes",
            Self::Rebase => "Rebase",
            Self::Refs => "Stashes, tags & worktrees",
            Self::Bisect => "Bisect",
            Self::Blame => "Blame",
            Self::Conflict => "Conflicts",
            Self::Welcome => "Welcome",
            Self::Automation => "Automation",
            Self::Review => "Merge review",
            Self::Investigate => "Investigate",
            Self::Reviews => "Reviews",
            Self::Agents => "Agents",
            Self::Memory => "Memory",
            Self::Operations => "Operations",
            Self::Search => "Command search",
            Self::Capabilities => "Capability map",
            Self::Lanes => "Lanes",
            Self::History => "History",
            Self::Sessions => "Sessions",
        }
    }

    pub fn shortcut(self) -> Option<String> {
        match self {
            Self::Overview => Some(shortcut_label("1")),
            Self::History => Some(shortcut_label("2")),
            Self::Sessions => Some(shortcut_label("3")),
            Self::Operations => Some(shortcut_label("4")),
            Self::Memory => Some(shortcut_label("5")),
            Self::Reviews => Some(shortcut_label("6")),
            Self::Investigate => Some(shortcut_label("7")),
            Self::Settings => Some(shortcut_label(",")),
            _ => None,
        }
    }
}

/// One executable entry in the floating command palette.
#[derive(Clone)]
enum PaletteEntry {
    OpenPage(Page),
    OpenCommit {
        oid: String,
        short: String,
        subject: String,
        author: String,
    },
    OpenSession {
        id: String,
        title: String,
        agent: String,
    },
    Refresh,
    ToggleExpand,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ToggleTheme,
}

pub struct Desktop {
    pub focus: FocusHandle,
    pub page: Page,
    pub return_page: Page,
    pub user_navigated: bool,
    pub palette_open: bool,
    pub palette_index: usize,
    pub health_open: bool,
    pub refreshing: bool,
    pub last_updated: Option<String>,
    /// Global layout zoom percentage (`75`..=`150`, default `100`).
    pub ui_zoom: u32,
    /// Two-state expandable topology layout on the Overview command deck.
    pub overview_expanded: bool,
    /// Interactive topology canvas zoom multiplier (`0.55`..=`2.80`).
    pub canvas_zoom: f32,
    /// Interactive topology canvas pan offset `(dx, dy)` in pixels.
    pub canvas_pan: (f32, f32),
    /// Active mouse drag anchor for panning the topology canvas.
    pub canvas_drag_anchor: Option<(Point<Pixels>, (f32, f32))>,
    /// Last painted topology canvas bounds for pixel-exact node label placement.
    pub canvas_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Shared preview-screen state (kept isolated from live surfaces).
    pub tab: usize,
    pub selected: usize,
    pub filter: usize,
    /// History surface isolated state.
    pub history_selected: usize,
    pub history_selected_oid: Option<String>,
    pub history_filter: usize,
    pub history_tab: usize,
    pub history_input: Entity<TextInput>,
    pub history_query: String,
    /// Operations surface isolated state.
    pub ops_page: usize,
    pub ops_selected: usize,
    pub ops_command: String,
    pub ops_query: String,
    pub ops_input: Entity<TextInput>,
    /// Memory surface isolated state.
    pub memory_selected: usize,
    pub memory_source: String,
    pub memory_query: String,
    pub memory_input: Entity<TextInput>,
    /// Reviews & Investigate isolated state.
    pub review_selected: usize,
    pub investigate_selected: usize,
    pub runs_input: Entity<TextInput>,
    pub runs_query: String,
    /// Settings preview dropdown state.
    pub settings_token_storage: String,
    pub settings_password_prompt: String,
    pub settings_checkpoint_cleanup: String,
    pub rebase_actions: [usize; 6],
    pub notice: Option<String>,
    pub sessions: Entity<SessionsWindow>,
    pub input: Entity<TextInput>,
    pub query: String,
    pub toggles: HashMap<&'static str, bool>,
    pub draft: Entity<TextInput>,
    pub review_comment: Entity<TextInput>,
    /// Background read worker; the UI only sends requests and takes snapshots.
    pub data: DataHandle,
    /// Latest snapshot delivered by the worker.
    pub snapshot: Option<Snapshot>,
    /// Bounded availability probe (published before row loading).
    pub availability: crate::data::Availability,
    /// The raw probe, kept for merging with failed snapshots.
    pub probe_availability: Option<crate::data::Availability>,
}

/// A new snapshot always starts on the first page (A7).
pub fn reset_page_for_new_snapshot() -> usize {
    0
}

/// Page state after a replacement snapshot is delivered: always page one.
pub fn delivered_page(_previous: usize) -> usize {
    reset_page_for_new_snapshot()
}

impl Desktop {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        cx.bind_keys([
            KeyBinding::new("secondary-k", OpenSearch, Some("LibraDesktop")),
            KeyBinding::new("escape", CloseOverlay, Some("LibraDesktop")),
            KeyBinding::new("secondary-r", RefreshData, Some("LibraDesktop")),
            KeyBinding::new("secondary-e", ToggleExpandCanvas, Some("LibraDesktop")),
            KeyBinding::new("secondary-=", ZoomIn, Some("LibraDesktop")),
            KeyBinding::new("secondary-+", ZoomIn, Some("LibraDesktop")),
            KeyBinding::new("secondary--", ZoomOut, Some("LibraDesktop")),
            KeyBinding::new("secondary-0", ZoomReset, Some("LibraDesktop")),
            KeyBinding::new("secondary-,", OpenSettings, Some("LibraDesktop")),
            KeyBinding::new("secondary-1", JumpOverview, Some("LibraDesktop")),
            KeyBinding::new("secondary-2", JumpHistory, Some("LibraDesktop")),
            KeyBinding::new("secondary-3", JumpSessions, Some("LibraDesktop")),
            KeyBinding::new("secondary-4", JumpOperations, Some("LibraDesktop")),
            KeyBinding::new("secondary-5", JumpMemory, Some("LibraDesktop")),
            KeyBinding::new("secondary-6", JumpReviews, Some("LibraDesktop")),
            KeyBinding::new("secondary-7", JumpInvestigate, Some("LibraDesktop")),
            KeyBinding::new("up", MoveUp, Some("LibraDesktop")),
            KeyBinding::new("down", MoveDown, Some("LibraDesktop")),
            KeyBinding::new("enter", ConfirmSelection, Some("LibraDesktop")),
        ]);

        let data = DataHandle::spawn();
        let search = cx.new(|cx| {
            TextInput::new(window, cx).placeholder("Search sessions, prompts, or reasoning")
        });
        let desktop_weak = cx.entity().downgrade();
        let detail_handle = data.clone();
        let sessions = cx.new(|cx| {
            let mut win = SessionsWindow::new(cx.focus_handle(), search, cx);
            let target = desktop_weak.clone();
            win.set_on_open_commit(Rc::new(move |oid, window, cx| {
                let _ = target.update(cx, |desktop, cx| {
                    desktop.open_commit(&oid, window, cx);
                });
            }));
            win.set_on_request_detail(Rc::new(move |session_id| {
                detail_handle.request_session_detail(session_id);
            }));
            win
        });

        let input = cx.new(|cx| {
            TextInput::new(window, cx).placeholder("Jump to view, commit, session, or action…")
        });
        cx.subscribe(&input, |s, input, event: &InputEvent, cx| {
            if *event == InputEvent::Changed {
                s.query = input.read(cx).text().to_string();
                s.palette_index = 0;
                cx.notify();
            }
        })
        .detach();

        let history_input = cx
            .new(|cx| TextInput::new(window, cx).placeholder("Filter by message, author, or SHA"));
        cx.subscribe(&history_input, |s, input, event: &InputEvent, cx| {
            if *event == InputEvent::Changed {
                s.history_query = input.read(cx).text().to_string();
                cx.notify();
            }
        })
        .detach();

        let draft = cx
            .new(|cx| TextInput::new(window, cx).placeholder("What should this lane accomplish?"));
        let review_comment =
            cx.new(|cx| TextInput::new(window, cx).placeholder("Leave a review comment…"));

        let ops_input = cx.new(|cx| TextInput::new(window, cx).placeholder("Filter operations"));
        cx.subscribe(&ops_input, |s, input, event: &InputEvent, cx| {
            if *event == InputEvent::Changed || *event == InputEvent::Focus {
                s.ops_query = input.read(cx).text().to_string();
                s.ops_page = 0;
                s.ops_selected = 0;
                cx.notify();
            }
        })
        .detach();

        let memory_input = cx.new(|cx| TextInput::new(window, cx).placeholder("Filter episodes"));
        cx.subscribe(&memory_input, |s, input, event: &InputEvent, cx| {
            if *event == InputEvent::Changed || *event == InputEvent::Focus {
                s.memory_query = input.read(cx).text().to_string();
                s.memory_selected = 0;
                cx.notify();
            }
        })
        .detach();

        let runs_input = cx.new(|cx| TextInput::new(window, cx).placeholder("Filter runs"));
        cx.subscribe(&runs_input, |s, input, event: &InputEvent, cx| {
            if *event == InputEvent::Changed || *event == InputEvent::Focus {
                s.runs_query = input.read(cx).text().to_string();
                s.review_selected = 0;
                s.investigate_selected = 0;
                cx.notify();
            }
        })
        .detach();

        let mut updates = data.subscribe();
        data.request();
        let polled = data.clone();
        let sessions_handle = sessions.clone();

        cx.spawn(async move |this, cx| {
            loop {
                if this.upgrade().is_none() {
                    break;
                }
                if let Some(probe) = polled.take_probe() {
                    let delivered = this.update(cx, |desktop, cx| {
                        desktop.apply_probe(probe, &sessions_handle, cx);
                    });
                    if delivered.is_err() {
                        break;
                    }
                }
                if let Some(snapshot) = polled.take_snapshot() {
                    let delivered = this.update(cx, |desktop, cx| {
                        desktop.apply_snapshot(snapshot, &sessions_handle, cx);
                    });
                    if delivered.is_err() {
                        break;
                    }
                }
                if let Some(detail) = polled.take_session_detail() {
                    let delivered = this.update(cx, |_desktop, cx| {
                        sessions_handle.update(cx, |win, cx| {
                            win.apply_session_detail(detail, cx);
                        });
                    });
                    if delivered.is_err() {
                        break;
                    }
                }
                if updates.changed().await.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            data,
            snapshot: None,
            availability: crate::data::Availability::unchecked(),
            probe_availability: None,
            user_navigated: false,
            palette_open: false,
            palette_index: 0,
            health_open: false,
            refreshing: true,
            last_updated: None,
            ui_zoom: 100,
            overview_expanded: false,
            canvas_zoom: 1.0,
            canvas_pan: (0.0, 0.0),
            canvas_drag_anchor: None,
            canvas_bounds: Rc::new(Cell::new(None)),
            history_selected: 0,
            history_selected_oid: None,
            history_filter: 0,
            history_tab: 0,
            history_input,
            history_query: String::new(),
            review_comment,
            return_page: Page::Overview,
            toggles: HashMap::new(),
            draft,
            query: String::new(),
            focus,
            page: Page::Overview,
            tab: 0,
            selected: 0,
            filter: 0,
            ops_page: 0,
            ops_selected: 0,
            ops_command: String::new(),
            ops_query: String::new(),
            ops_input,
            memory_selected: 0,
            memory_source: String::new(),
            memory_query: String::new(),
            memory_input,
            review_selected: 0,
            investigate_selected: 0,
            runs_input,
            runs_query: String::new(),
            settings_token_storage: "encrypted".to_string(),
            settings_password_prompt: "ask".to_string(),
            settings_checkpoint_cleanup: "never".to_string(),
            rebase_actions: [0, 4, 3, 1, 0, 5],
            notice: None,
            sessions,
            input,
        }
    }

    /// Apply a new global layout zoom percentage (`75%`..=`150%`) to both GPUI rem
    /// sizing and blueprint grid/layout coordinates.
    pub fn apply_zoom(&mut self, percent: u32, window: &mut Window, cx: &mut Context<Self>) {
        let clamped = percent.clamp(75, 150);
        self.ui_zoom = clamped;
        let base = cx.theme().base_rem();
        window.set_rem_size(base * (clamped as f32 / 100.0));
        window.refresh();
        cx.notify();
    }

    fn apply_probe(
        &mut self,
        probe: crate::data::Availability,
        sessions_handle: &Entity<SessionsWindow>,
        cx: &mut Context<Self>,
    ) {
        if let Some(snapshot) = self.snapshot.as_ref() {
            self.availability = if snapshot.context.is_some() {
                crate::data::availability(Some(snapshot))
            } else {
                crate::data::merge_availability(&probe, snapshot)
            };
        } else {
            self.availability = probe.clone();
        }
        let capabilities = crate::data::capabilities(&self.availability);
        sessions_handle.update(cx, |window, cx| {
            window.set_capabilities(capabilities, cx);
        });
        self.probe_availability = Some(probe);
        cx.notify();
    }

    fn apply_snapshot(
        &mut self,
        snapshot: Snapshot,
        sessions_handle: &Entity<SessionsWindow>,
        cx: &mut Context<Self>,
    ) {
        let rows = snapshot.sessions.clone();
        let sessions_error = snapshot.sessions_error.clone();
        let sessions_state = snapshot.sessions_state.clone();
        let had_context = snapshot.context.is_some();
        let outside_repo = matches!(snapshot.state, SourceState::Absent);
        self.snapshot = Some(snapshot);
        self.refreshing = false;
        self.last_updated = Some(chrono::Local::now().format("%H:%M:%S").to_string());

        if outside_repo && !self.user_navigated {
            self.page = Page::Welcome;
        }

        if had_context {
            self.availability = crate::data::availability(self.snapshot.as_ref());
        } else if let (Some(probe), Some(snapshot)) =
            (self.probe_availability.as_ref(), self.snapshot.as_ref())
        {
            self.availability = crate::data::merge_availability(probe, snapshot);
        } else {
            self.availability = crate::data::availability(self.snapshot.as_ref());
        }

        let merged_capabilities = crate::data::capabilities(&self.availability);
        self.ops_page = delivered_page(self.ops_page);
        self.ops_selected = 0;
        self.memory_selected = 0;
        self.review_selected = 0;
        self.investigate_selected = 0;

        if let Some(target_oid) = self.history_selected_oid.as_deref()
            && let Some(snapshot) = self.snapshot.as_ref()
            && let Some(idx) = snapshot
                .history
                .iter()
                .position(|row| row.oid == target_oid || row.short == target_oid)
        {
            self.history_selected = idx;
        } else {
            self.history_selected = 0;
            self.history_selected_oid = self
                .snapshot
                .as_ref()
                .and_then(|snap| snap.history.first())
                .map(|row| row.oid.clone());
        }

        sessions_handle.update(cx, |window, cx| {
            window.set_catalog(
                crate::view::catalog_from_sessions(&rows, merged_capabilities),
                sessions_error,
                Some(sessions_state),
                cx,
            );
        });
        cx.notify();
    }

    pub fn navigate(&mut self, page: Page) {
        if page == Page::Search && self.page != Page::Search {
            self.return_page = self.page;
        }
        self.user_navigated = true;
        self.page = page;
        self.palette_open = false;
        self.health_open = false;
        if page_tier(page) == PageTier::Preview {
            self.tab = 0;
            self.filter = 0;
            self.selected = match page {
                Page::Mega => 5,
                Page::Deps => 3,
                _ => 0,
            };
        }
        self.notice = None;
    }

    /// Trigger a fresh non-blocking read on the background worker.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refreshing = true;
        self.data.request();
        cx.notify();
    }

    /// Open the floating command palette while keeping the active workspace visible.
    pub fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = true;
        self.health_open = false;
        self.palette_index = 0;
        self.query.clear();
        self.input.update(cx, |input, cx| {
            input.set_text("", cx);
            window.focus(input.focus(), cx);
        });
        cx.notify();
    }

    /// Jump directly to a commit in History (cross-surface provenance link).
    pub fn open_commit(&mut self, oid: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Page::History);
        self.history_filter = 0;
        self.history_query.clear();
        self.history_input.update(cx, |input, cx| {
            input.set_text("", cx);
        });
        if let Some(snapshot) = self.snapshot.as_ref()
            && let Some((index, row)) = snapshot
                .history
                .iter()
                .enumerate()
                .find(|(_, row)| row.oid == oid || row.short == oid || row.oid.starts_with(oid))
        {
            self.history_selected = index;
            self.history_selected_oid = Some(row.oid.clone());
        } else {
            self.history_selected_oid = Some(oid.to_string());
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Jump directly to a captured Session by ID (cross-surface provenance link).
    pub fn open_session(&mut self, session_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Page::Sessions);
        let id = session_id.to_string();
        self.sessions.update(cx, |win, cx| {
            win.select_session_by_id(&id, cx);
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn palette_entries(&self) -> Vec<PaletteEntry> {
        let query = self.query.trim().to_lowercase();
        let mut items = Vec::new();

        for &page in LIVE_PAGES {
            if query.is_empty()
                || page.label().to_lowercase().contains(&query)
                || page.key().contains(&query)
            {
                items.push(PaletteEntry::OpenPage(page));
            }
        }

        if let Some(snapshot) = self.snapshot.as_ref() {
            let commit_limit = if query.is_empty() { 4 } else { 6 };
            for row in snapshot
                .history
                .iter()
                .filter(|c| {
                    query.is_empty()
                        || c.subject.to_lowercase().contains(&query)
                        || c.short.contains(&query)
                        || c.author.to_lowercase().contains(&query)
                })
                .take(commit_limit)
            {
                items.push(PaletteEntry::OpenCommit {
                    oid: row.oid.clone(),
                    short: row.short.clone(),
                    subject: row.subject.clone(),
                    author: row.author.clone(),
                });
            }

            let session_limit = if query.is_empty() { 3 } else { 5 };
            for session in snapshot
                .sessions
                .iter()
                .filter(|sess| {
                    let title = sess.title.as_deref().unwrap_or("");
                    query.is_empty()
                        || title.to_lowercase().contains(&query)
                        || sess.agent.to_lowercase().contains(&query)
                        || sess.summary.to_lowercase().contains(&query)
                        || sess.id.contains(&query)
                })
                .take(session_limit)
            {
                let title = session
                    .title
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| {
                        let short = super::data::short_session_id(&session.id);
                        format!("{} · {short}", session.agent)
                    });
                items.push(PaletteEntry::OpenSession {
                    id: session.id.clone(),
                    title,
                    agent: session.agent.clone(),
                });
            }
        }

        for (label, entry) in [
            (
                "Expand or collapse topology canvas".to_string(),
                PaletteEntry::ToggleExpand,
            ),
            (
                format!("Zoom in layout ({})", shortcut_label("+")),
                PaletteEntry::ZoomIn,
            ),
            (
                format!("Zoom out layout ({})", shortcut_label("-")),
                PaletteEntry::ZoomOut,
            ),
            (
                format!("Reset layout zoom to 100% ({})", shortcut_label("0")),
                PaletteEntry::ZoomReset,
            ),
            (
                "Refresh repository snapshot".to_string(),
                PaletteEntry::Refresh,
            ),
            (
                "Toggle blueprint dark and light theme".to_string(),
                PaletteEntry::ToggleTheme,
            ),
        ] {
            if query.is_empty() || label.to_lowercase().contains(&query) {
                items.push(entry);
            }
        }

        for &page in [
            Page::Welcome,
            Page::Capabilities,
            Page::Settings,
            Page::About,
            Page::Splash,
        ]
        .iter()
        .chain(PREVIEW_PAGES.iter())
        {
            if query.is_empty()
                || page.label().to_lowercase().contains(&query)
                || page.key().contains(&query)
            {
                items.push(PaletteEntry::OpenPage(page));
            }
        }

        items
    }

    fn execute_palette_entry(
        &mut self,
        entry: PaletteEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        match entry {
            PaletteEntry::OpenPage(page) => {
                self.navigate(page);
                window.focus(&self.focus, cx);
            }
            PaletteEntry::OpenCommit { oid, .. } => {
                self.open_commit(&oid, window, cx);
            }
            PaletteEntry::OpenSession { id, .. } => {
                self.open_session(&id, window, cx);
            }
            PaletteEntry::Refresh => {
                self.refresh(cx);
                window.focus(&self.focus, cx);
            }
            PaletteEntry::ToggleExpand => {
                self.page = Page::Overview;
                self.overview_expanded = !self.overview_expanded;
                window.focus(&self.focus, cx);
            }
            PaletteEntry::ZoomIn => {
                let next = step_zoom(self.ui_zoom, 1);
                self.apply_zoom(next, window, cx);
                window.focus(&self.focus, cx);
            }
            PaletteEntry::ZoomOut => {
                let next = step_zoom(self.ui_zoom, -1);
                self.apply_zoom(next, window, cx);
                window.focus(&self.focus, cx);
            }
            PaletteEntry::ZoomReset => {
                self.canvas_zoom = 1.0;
                self.canvas_pan = (0.0, 0.0);
                self.apply_zoom(100, window, cx);
                window.focus(&self.focus, cx);
            }
            PaletteEntry::ToggleTheme => {
                let dark = cx.theme().is_dark();
                Theme::set_mode_now(if dark { Mode::Light } else { Mode::Dark }, cx);
                window.focus(&self.focus, cx);
            }
        }
        cx.notify();
    }

    fn step_active_list(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.palette_open {
            let count = self.palette_entries().len();
            if count > 0 {
                let next = (self.palette_index as isize + delta).clamp(0, count as isize - 1);
                self.palette_index = next as usize;
                cx.notify();
            }
            return;
        }
        match self.page {
            Page::History => {
                let rows = self
                    .snapshot
                    .as_ref()
                    .map(|snap| snap.history.as_slice())
                    .unwrap_or(&[]);
                let visible = screens::history::visible_indices(
                    rows,
                    &self.history_query,
                    self.history_filter,
                );
                if let Some(pos) = visible.iter().position(|&idx| idx == self.history_selected) {
                    let next = (pos as isize + delta).clamp(0, visible.len() as isize - 1) as usize;
                    let idx = visible[next];
                    self.history_selected = idx;
                    self.history_selected_oid = rows.get(idx).map(|r| r.oid.clone());
                    cx.notify();
                } else if let Some(&first) = visible.first() {
                    self.history_selected = first;
                    self.history_selected_oid = rows.get(first).map(|r| r.oid.clone());
                    cx.notify();
                }
            }
            Page::Sessions => {
                self.sessions.update(cx, |win, cx| {
                    win.step_selection(delta, cx);
                });
            }
            Page::Operations => {
                if let Some(snap) = self.snapshot.as_ref() {
                    let (rows, _) = super::data::filtered_page(
                        &snap.operations.rows,
                        &self.ops_command,
                        &self.ops_query,
                        self.ops_page,
                    );
                    if !rows.is_empty() {
                        let next = (self.ops_selected as isize + delta)
                            .clamp(0, rows.len() as isize - 1)
                            as usize;
                        self.ops_selected = next;
                        cx.notify();
                    }
                }
            }
            Page::Memory => {
                if let Some(snap) = self.snapshot.as_ref() {
                    let count = snap
                        .memory
                        .rows
                        .iter()
                        .filter(|row| {
                            super::data::memory_matches_filter(
                                row,
                                &self.memory_source,
                                &self.memory_query,
                            )
                        })
                        .count();
                    if count > 0 {
                        let next = (self.memory_selected as isize + delta)
                            .clamp(0, count as isize - 1)
                            as usize;
                        self.memory_selected = next;
                        cx.notify();
                    }
                }
            }
            Page::Reviews => {
                if let Some(snap) = self.snapshot.as_ref() {
                    let count = snap
                        .runs
                        .rows
                        .iter()
                        .filter(|r| {
                            super::data::visible_on(r, "review")
                                && super::data::runs_matches_filter(r, "", &self.runs_query)
                        })
                        .count();
                    if count > 0 {
                        let next = (self.review_selected as isize + delta)
                            .clamp(0, count as isize - 1)
                            as usize;
                        self.review_selected = next;
                        cx.notify();
                    }
                }
            }
            Page::Investigate => {
                if let Some(snap) = self.snapshot.as_ref() {
                    let count = snap
                        .runs
                        .rows
                        .iter()
                        .filter(|r| {
                            super::data::visible_on(r, "investigate")
                                && super::data::runs_matches_filter(r, "", &self.runs_query)
                        })
                        .count();
                    if count > 0 {
                        let next = (self.investigate_selected as isize + delta)
                            .clamp(0, count as isize - 1)
                            as usize;
                        self.investigate_selected = next;
                        cx.notify();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let data = self.data.clone();
        match std::thread::Builder::new()
            .name("libra-ui-close".to_string())
            .spawn(move || {
                data.shutdown();
            }) {
            Ok(handle) => super::register_close(handle),
            Err(_) => {
                self.data.shutdown();
            }
        }
    }
}

impl Render for Desktop {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.theme().colors.clone();
        let mode = cx.theme().mode();
        let dark = cx.theme().is_dark();

        let body = match self.page {
            Page::Overview => screens::overview::render(self, cx, &p),
            Page::About => screens::about::render(self, cx, &p),
            Page::SplashError => screens::splash_error::render(self, cx, &p),
            Page::Splash => screens::splash::render(self, cx, &p),
            Page::Settings => screens::settings::render(self, cx, &p),
            Page::Mega => screens::mega::render(self, cx, &p),
            Page::Deps => screens::deps::render(self, cx, &p),
            Page::Views => screens::views::render(self, cx, &p),
            Page::Cloud => screens::cloud::render(self, cx, &p),
            Page::Rebase => screens::rebase::render(self, cx, &p),
            Page::Refs => screens::refs::render(self, cx, &p),
            Page::Bisect => screens::bisect::render(self, cx, &p),
            Page::Blame => screens::blame::render(self, cx, &p),
            Page::Conflict => screens::conflict::render(self, cx, &p),
            Page::Welcome => screens::welcome::render(self, cx, &p),
            Page::Automation => screens::automation::render(self, cx, &p),
            Page::Review => screens::review::render(self, cx, &p),
            Page::Investigate => screens::investigate::render(self, cx, &p),
            Page::Reviews => screens::reviews::render(self, cx, &p),
            Page::Agents => screens::agents::render(self, cx, &p),
            Page::Memory => screens::memory::render(self, cx, &p),
            Page::Operations => screens::operations::render(self, cx, &p),
            Page::Search => screens::search::render(self, cx, &p),
            Page::Capabilities => screens::capabilities::render(self, cx, &p),
            Page::Lanes => screens::lanes::render(self, cx, &p),
            Page::History => screens::history::render(self, cx, &p),
            Page::Sessions => self.sessions.clone().into_any_element(),
        };

        let is_preview = page_tier(self.page) == PageTier::Preview;
        let show_footer = self.page != Page::Overview;

        div()
            .id("desktop-keybindings")
            .key_context("LibraDesktop")
            .on_action(cx.listener(|s, _: &OpenSearch, window, cx| {
                s.open_palette(window, cx);
            }))
            .on_action(cx.listener(|s, _: &CloseOverlay, window, cx| {
                if s.palette_open {
                    s.palette_open = false;
                } else if s.health_open {
                    s.health_open = false;
                } else if s.page == Page::Search {
                    s.navigate(s.return_page);
                } else if s.page == Page::Overview && s.overview_expanded {
                    s.overview_expanded = false;
                } else {
                    s.notice = None;
                }
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &RefreshData, _, cx| {
                s.refresh(cx);
            }))
            .on_action(cx.listener(|s, _: &ToggleExpandCanvas, _, cx| {
                s.page = Page::Overview;
                s.overview_expanded = !s.overview_expanded;
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &ZoomIn, window, cx| {
                let next = step_zoom(s.ui_zoom, 1);
                s.apply_zoom(next, window, cx);
            }))
            .on_action(cx.listener(|s, _: &ZoomOut, window, cx| {
                let next = step_zoom(s.ui_zoom, -1);
                s.apply_zoom(next, window, cx);
            }))
            .on_action(cx.listener(|s, _: &ZoomReset, window, cx| {
                s.canvas_zoom = 1.0;
                s.canvas_pan = (0.0, 0.0);
                s.apply_zoom(100, window, cx);
            }))
            .on_action(cx.listener(|s, _: &OpenSettings, window, cx| {
                s.navigate(Page::Settings);
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &JumpOverview, window, cx| {
                s.navigate(Page::Overview);
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &JumpHistory, window, cx| {
                s.navigate(Page::History);
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &JumpSessions, window, cx| {
                s.navigate(Page::Sessions);
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &JumpOperations, window, cx| {
                s.navigate(Page::Operations);
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &JumpMemory, window, cx| {
                s.navigate(Page::Memory);
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &JumpReviews, window, cx| {
                s.navigate(Page::Reviews);
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &JumpInvestigate, window, cx| {
                s.navigate(Page::Investigate);
                window.focus(&s.focus, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|s, _: &MoveUp, _, cx| {
                s.step_active_list(-1, cx);
            }))
            .on_action(cx.listener(|s, _: &MoveDown, _, cx| {
                s.step_active_list(1, cx);
            }))
            .on_action(cx.listener(|s, _: &ConfirmSelection, window, cx| {
                if s.palette_open {
                    let entries = s.palette_entries();
                    if let Some(entry) = entries.get(s.palette_index).cloned() {
                        s.execute_palette_entry(entry, window, cx);
                    }
                }
            }))
            .size_full()
            .relative()
            .flex()
            .flex_col()
            // Continuous full-viewport engineering data grid behind all surfaces.
            .child(engineering_grid_backdrop(mode, self.ui_zoom))
            .child(
                FocusScope::new(&self.focus)
                    .root()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_col()
                    .text_color(p.fg)
                    .font_family("Inter")
                    .text_size(scaled(13.0, self.ui_zoom))
                    .child(top_bar(self, mode, dark, cx, &p))
                    .child(
                        div()
                            .id(SharedString::from(format!("page-{}", self.page.key())))
                            .flex_1()
                            .min_w(px(0.0))
                            .min_h(px(0.0))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .when(is_preview, |pane| pane.child(preview_notice_bar(&p)))
                            .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(body)),
                    )
                    .when_some(self.notice.clone(), |root, text| {
                        root.child(
                            row()
                                .px_4()
                                .py_2()
                                .bg(blueprint_panel_bg(mode))
                                .border_t_1()
                                .border_color(p.border)
                                .child(Icon::new(IconName::Info).size(IconSize::Sm).color(p.accent))
                                .child(muted(text, &p).flex_1().min_w(px(0.0)).truncate())
                                .child(
                                    Button::new("dismiss-notice", "Dismiss")
                                        .size(ControlSize::Sm)
                                        .variant(ButtonVariant::Ghost)
                                        .on_click(cx.listener(|s, _, _, cx| {
                                            s.notice = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            )
            .when(show_footer, |root| root.child(status_bar(self, mode, &p)))
            .when(self.palette_open, |root| {
                root.child(command_palette_overlay(self, cx, &p))
            })
            .when(self.health_open, |root| {
                let entity = cx.entity();
                root.child(
                    Dialog::new(
                        "surface-health-dialog",
                        "Repository & data surfaces",
                        move |_, cx| {
                            entity.update(cx, |s, cx| {
                                s.health_open = false;
                                cx.notify();
                            });
                        },
                    )
                    .detail("Observed read-only status for each local Libra data surface.")
                    .child(health_dialog_body(self, &p)),
                )
            })
    }
}

/// Borderless single-line top bar floating directly over the engineering grid.
fn top_bar(
    s: &Desktop,
    mode: Mode,
    dark: bool,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let degraded_sources = s
        .availability
        .sources
        .iter()
        .filter(|src| {
            !src.state.is_available()
                && !matches!(src.state, SourceState::Absent | SourceState::Unchecked)
        })
        .count();

    let (status_label, status_tone) = if degraded_sources > 0 {
        (
            format!("{degraded_sources} degraded"),
            SemanticTone::Warning,
        )
    } else if s.availability.repo.is_available() {
        ("Normal".to_string(), SemanticTone::Success)
    } else {
        (
            display_source_state(&s.availability.repo).to_string(),
            source_state_tone(&s.availability.repo),
        )
    };

    let pill_bg = blueprint_panel_bg(mode);

    row()
        .id("global-navigation")
        .w_full()
        .h(scaled(42.0, s.ui_zoom))
        .px_4()
        .gap_2()
        .border_b_1()
        .border_color(p.border)
        .child(
            row()
                .id("brand-home")
                .gap_2()
                .pr_2()
                .cursor_pointer()
                .on_click(cx.listener(|s, _, window, cx| {
                    let target = if s.availability.repo.is_available() {
                        Page::Overview
                    } else {
                        Page::Welcome
                    };
                    s.navigate(target);
                    window.focus(&s.focus, cx);
                    cx.notify();
                }))
                .child(img("libra/logo.svg").size(scaled(18.0, s.ui_zoom)))
                .child(
                    div()
                        .text_size(scaled(13.5, s.ui_zoom))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.fg)
                        .child("Libra"),
                ),
        )
        .children(LIVE_PAGES.iter().copied().map(|page| {
            let active = s.page == page;
            div()
                .id(SharedString::from(format!("top-tab-{}", page.key())))
                .px_2p5()
                .py_1()
                .rounded(px(5.0))
                .text_size(scaled(12.5, s.ui_zoom))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active { p.fg } else { p.fg_muted })
                .bg(if active {
                    p.selection
                } else {
                    gpui::transparent_black()
                })
                .border_1()
                .border_color(if active {
                    p.border_strong
                } else {
                    gpui::transparent_black()
                })
                .cursor_pointer()
                .hover(|v| v.text_color(p.fg).bg(p.hover))
                .on_click(cx.listener(move |s, _, window, cx| {
                    s.navigate(page);
                    window.focus(&s.focus, cx);
                    cx.notify();
                }))
                .child(page.label())
        }))
        .child(
            div()
                .id("palette-trigger")
                .ml_1()
                .px_2p5()
                .py_1()
                .rounded(px(5.0))
                .bg(pill_bg)
                .border_1()
                .border_color(p.border)
                .flex()
                .items_center()
                .gap_1p5()
                .cursor_pointer()
                .hover(|v| v.border_color(p.accent))
                .on_click(cx.listener(|s, _, window, cx| {
                    s.open_palette(window, cx);
                }))
                .child(
                    Icon::new(IconName::Search)
                        .size(IconSize::Xs)
                        .color(p.fg_muted),
                )
                .child(muted("Tools", p))
                .child(mono(shortcut_label("K")).text_color(p.fg_subtle)),
        )
        .child(div().flex_1())
        // Global layout zoom stepper (- 100% +).
        .child(
            row()
                .gap_0p5()
                .px_1p5()
                .py_0p5()
                .rounded(px(5.0))
                .bg(pill_bg)
                .border_1()
                .border_color(p.border)
                .child(
                    div()
                        .id("ui-zoom-out")
                        .px_1p5()
                        .rounded(px(3.0))
                        .text_size(px(12.0))
                        .text_color(p.fg_muted)
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover).text_color(p.fg))
                        .on_click(cx.listener(|s, _, window, cx| {
                            let next = step_zoom(s.ui_zoom, -1);
                            s.apply_zoom(next, window, cx);
                        }))
                        .child("−"),
                )
                .child(
                    div()
                        .id("ui-zoom-reset")
                        .px_1()
                        .cursor_pointer()
                        .on_click(cx.listener(|s, _, window, cx| {
                            s.apply_zoom(100, window, cx);
                        }))
                        .child(mono(format!("{}%", s.ui_zoom)).text_color(p.fg_muted)),
                )
                .child(
                    div()
                        .id("ui-zoom-in")
                        .px_1p5()
                        .rounded(px(3.0))
                        .text_size(px(12.0))
                        .text_color(p.fg_muted)
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover).text_color(p.fg))
                        .on_click(cx.listener(|s, _, window, cx| {
                            let next = step_zoom(s.ui_zoom, 1);
                            s.apply_zoom(next, window, cx);
                        }))
                        .child("+"),
                ),
        )
        // Signature frosted status pill matching reference top-right badge (`■ 正常`).
        .child(
            row()
                .id("surface-health-trigger")
                .px_2p5()
                .py_1()
                .rounded(px(5.0))
                .bg(pill_bg)
                .border_1()
                .border_color(p.border)
                .gap_1p5()
                .cursor_pointer()
                .hover(|v| v.border_color(p.border_strong))
                .on_click(cx.listener(|s, _, _, cx| {
                    s.health_open = !s.health_open;
                    cx.notify();
                }))
                .child(div().size(px(6.0)).rounded(px(1.5)).bg(status_tone.fg(p)))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.fg)
                        .child(status_label),
                ),
        )
        .child(
            IconButton::new("refresh-btn", IconName::RefreshCw)
                .size(ControlSize::Sm)
                .tooltip(format!("Refresh snapshot ({})", shortcut_label("R")))
                .on_click(cx.listener(|s, _, _, cx| {
                    s.refresh(cx);
                })),
        )
        .child(
            IconButton::new("theme", if dark { IconName::Sun } else { IconName::Moon })
                .size(ControlSize::Sm)
                .tooltip(if dark {
                    "Switch to cyanotype light theme"
                } else {
                    "Switch to deep blueprint dark theme"
                })
                .on_click(move |_, _, cx| {
                    Theme::set_mode_now(if dark { Mode::Light } else { Mode::Dark }, cx);
                }),
        )
        .child(
            row()
                .id("nav-settings-btn")
                .px_2()
                .py_1()
                .rounded(px(5.0))
                .gap_1p5()
                .bg(if s.page == Page::Settings {
                    p.selection
                } else {
                    gpui::transparent_black()
                })
                .cursor_pointer()
                .hover(|v| v.bg(p.hover))
                .on_click(cx.listener(|s, _, window, cx| {
                    s.navigate(Page::Settings);
                    window.focus(&s.focus, cx);
                    cx.notify();
                }))
                .child(Icon::new(IconName::Settings).size(IconSize::Xs).color(
                    if s.page == Page::Settings {
                        p.fg
                    } else {
                        p.fg_muted
                    },
                ))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(if s.page == Page::Settings {
                            p.fg
                        } else {
                            p.fg_muted
                        })
                        .child("Settings"),
                ),
        )
}

/// Calm single-line disclosure strip for static roadmap preview screens.
fn preview_notice_bar(p: &Palette) -> gpui::Div {
    row()
        .w_full()
        .h(px(28.0))
        .px_4()
        .gap_2()
        .bg(p.sunken)
        .border_b_1()
        .border_color(p.border)
        .child(Icon::new(IconName::Info).size(IconSize::Xs).color(p.fg_muted))
        .child(muted(
            "Roadmap preview: static interface reference with sample data. No repository changes occur.",
            p,
        ))
}

/// Floating command palette rendered over the engineering blueprint grid.
fn command_palette_overlay(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> impl IntoElement {
    let entries = s.palette_entries();
    let highlighted = s.palette_index.min(entries.len().saturating_sub(1));

    div()
        .id("command-palette-backdrop")
        .absolute()
        .inset_0()
        .bg(p.backdrop)
        .flex()
        .justify_center()
        .items_start()
        .pt(px(72.0))
        .on_click(cx.listener(|s, _, window, cx| {
            s.palette_open = false;
            window.focus(&s.focus, cx);
            cx.notify();
        }))
        .child(
            column()
                .id("command-palette-card")
                .w(px(620.0))
                .max_h(px(500.0))
                .gap_0()
                .rounded(px(8.0))
                .bg(p.overlay)
                .border_1()
                .border_color(p.border_strong)
                .shadow_lg()
                .overflow_hidden()
                .on_click(|_, _, _| {})
                .child(
                    row()
                        .px_3()
                        .py_2p5()
                        .gap_2()
                        .border_b_1()
                        .border_color(p.border)
                        .child(
                            Icon::new(IconName::Search)
                                .size(IconSize::Sm)
                                .color(p.fg_muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&s.input).size(ControlSize::Sm)),
                        )
                        .child(
                            mono("Esc")
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.0))
                                .bg(p.sunken)
                                .text_color(p.fg_muted),
                        ),
                )
                .child(
                    column()
                        .id("palette-list")
                        .flex_1()
                        .min_h(px(0.0))
                        .max_h(px(390.0))
                        .overflow_y_scroll()
                        .gap_0()
                        .p_1p5()
                        .when(entries.is_empty(), |list| {
                            list.child(
                                div()
                                    .p_6()
                                    .text_color(p.fg_muted)
                                    .child("No matching views, commits, or sessions."),
                            )
                        })
                        .children(entries.into_iter().enumerate().map(|(i, entry)| {
                            let active = i == highlighted;
                            palette_row(i, entry, active, cx, p)
                        })),
                )
                .child(
                    row()
                        .px_3()
                        .py_1p5()
                        .border_t_1()
                        .border_color(p.border)
                        .bg(p.sunken)
                        .gap_4()
                        .child(muted("↑↓ Navigate", p))
                        .child(muted("↵ Open", p))
                        .child(muted(
                            format!("{}/{} Zoom", shortcut_label("+"), shortcut_label("−")),
                            p,
                        ))
                        .child(div().flex_1())
                        .child(muted("Read-only local index", p)),
                ),
        )
}

fn palette_row(
    index: usize,
    entry: PaletteEntry,
    active: bool,
    cx: &Context<Desktop>,
    p: &Palette,
) -> AnyElement {
    let (icon, primary, secondary, kind_tag) = match &entry {
        PaletteEntry::OpenPage(page) => {
            let tag = match page_tier(*page) {
                PageTier::Live => page.shortcut().unwrap_or_else(|| "Live".to_string()),
                PageTier::System => "System".to_string(),
                PageTier::Preview => "Preview".to_string(),
            };
            (
                page_icon(*page),
                page.label().to_string(),
                String::new(),
                tag.to_string(),
            )
        }
        PaletteEntry::OpenCommit {
            short,
            subject,
            author,
            ..
        } => (
            IconName::GitCommitHorizontal,
            subject.clone(),
            format!("{short} · {author}"),
            "Commit".to_string(),
        ),
        PaletteEntry::OpenSession { title, agent, .. } => (
            IconName::MessageSquare,
            title.clone(),
            agent.clone(),
            "Session".to_string(),
        ),
        PaletteEntry::Refresh => (
            IconName::RefreshCw,
            "Refresh repository snapshot".to_string(),
            String::new(),
            shortcut_label("R"),
        ),
        PaletteEntry::ToggleExpand => (
            IconName::Layers,
            "Expand or collapse topology canvas".to_string(),
            String::new(),
            shortcut_label("E"),
        ),
        PaletteEntry::ZoomIn => (
            IconName::ArrowUpRight,
            "Zoom in layout".to_string(),
            String::new(),
            shortcut_label("+"),
        ),
        PaletteEntry::ZoomOut => (
            IconName::ArrowDownLeft,
            "Zoom out layout".to_string(),
            String::new(),
            shortcut_label("-"),
        ),
        PaletteEntry::ZoomReset => (
            IconName::Compass,
            "Reset layout zoom (100%)".to_string(),
            String::new(),
            shortcut_label("0"),
        ),
        PaletteEntry::ToggleTheme => (
            IconName::Sun,
            "Toggle dark and light blueprint theme".to_string(),
            String::new(),
            "Theme".to_string(),
        ),
    };

    row()
        .id(("palette-item", index))
        .w_full()
        .px_2p5()
        .py_2()
        .gap_2p5()
        .rounded(px(5.0))
        .cursor_pointer()
        .bg(if active {
            p.selection
        } else {
            gpui::transparent_black()
        })
        .hover(|v| v.bg(if active { p.selection } else { p.hover }))
        .on_click(cx.listener(move |s, _, window, cx| {
            s.execute_palette_entry(entry.clone(), window, cx);
        }))
        .child(
            Icon::new(icon)
                .size(IconSize::Sm)
                .color(if active { p.accent } else { p.fg_muted }),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_size(px(13.0))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(p.fg)
                .truncate()
                .child(primary),
        )
        .when(!secondary.is_empty(), |r| {
            r.child(
                mono(secondary)
                    .text_color(p.fg_muted)
                    .max_w(px(180.0))
                    .truncate(),
            )
        })
        .child(mono(kind_tag).text_color(p.fg_subtle))
        .into_any_element()
}

/// Content inside the top-bar Surface Health & About dialog.
fn health_dialog_body(s: &Desktop, p: &Palette) -> impl IntoElement {
    let availability = &s.availability;
    column()
        .w(px(460.0))
        .gap_3()
        .child(
            row()
                .px_3()
                .py_2()
                .rounded(px(6.0))
                .bg(p.sunken)
                .child(
                    column()
                        .flex_1()
                        .gap_0p5()
                        .child(subheading(if availability.repo_label == "未检查" {
                            "Unchecked".to_string()
                        } else {
                            availability.repo_label.clone()
                        }))
                        .child(
                            mono(format!(
                                "branch {} · HEAD {} · {}",
                                availability.branch, availability.head, availability.object_format
                            ))
                            .text_color(p.fg_muted),
                        ),
                )
                .child(tone_badge(
                    display_source_state(&availability.repo),
                    source_state_tone(&availability.repo),
                    p,
                )),
        )
        .child(
            column()
                .gap_0()
                .border_1()
                .border_color(p.border)
                .rounded(px(6.0))
                .overflow_hidden()
                .children(availability.sources.iter().enumerate().map(|(i, src)| {
                    let tone = source_state_tone(&src.state);
                    row()
                        .px_3()
                        .py_2()
                        .bg(p.surface)
                        .when(i > 0, |r| r.border_t_1().border_color(p.border))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.fg)
                                .child(src.name),
                        )
                        .child(tone_badge(display_source_state(&src.state), tone, p))
                })),
        )
        .child(
            row()
                .child(muted(format!("Libra v{}", env!("CARGO_PKG_VERSION")), p))
                .child(div().flex_1())
                .child(muted("Read-only local inspection", p)),
        )
}

/// Translucent status bar shown below secondary detail screens.
fn status_bar(s: &Desktop, mode: Mode, p: &Palette) -> gpui::Div {
    let bar = row()
        .w_full()
        .h(px(26.0))
        .px_4()
        .gap_3()
        .border_t_1()
        .border_color(p.border)
        .bg(blueprint_panel_bg(mode));

    let Some(snapshot) = s.snapshot.as_ref() else {
        return bar
            .child(muted("Reading repository…", p).flex_1())
            .child(muted(
                format!(
                    "{} Commands · {}/{} Zoom",
                    shortcut_label("K"),
                    shortcut_label("+"),
                    shortcut_label("−")
                ),
                p,
            ));
    };

    if let (SourceState::Available, Some(context)) = (&snapshot.state, &snapshot.context) {
        let location = format!("{} · {}", context.worktree_label, context.branch);
        let revision = if context.head_oid.is_some() {
            format!("HEAD {}", context.head)
        } else {
            "No commits yet".to_string()
        };
        let sync_text = if s.refreshing {
            "Refreshing…".to_string()
        } else if let Some(ts) = &s.last_updated {
            format!("Updated {ts}")
        } else {
            String::new()
        };
        return bar
            .child(muted(location, p).flex_1().min_w(px(0.0)).truncate())
            .when(!sync_text.is_empty(), |b| b.child(muted(sync_text, p)))
            .child(mono(format!("{}%", s.ui_zoom)).text_color(p.fg_subtle))
            .child(mono(revision).text_color(p.fg_muted).flex_none());
    }

    let mut status = display_source_state(&snapshot.state).to_string();
    if let Some(message) = &snapshot.message {
        status.push_str(": ");
        status.push_str(message);
    }
    if let Some(hint) = snapshot.state.hint() {
        status.push_str(" (");
        status.push_str(hint);
        status.push(')');
    }
    bar.child(muted(status, p).flex_1().min_w(px(0.0)).truncate())
        .child(muted(format!("{} Commands", shortcut_label("K")), p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_shortcuts_use_secondary_modifier() {
        let source = include_str!("desktop.rs");
        let raw_cmd_binding = ["KeyBinding::new(", "\"cmd-"].concat();
        assert!(
            !source.contains(&raw_cmd_binding),
            "desktop shortcuts must use `secondary-` so Windows/Linux bind Ctrl"
        );
        let secondary_count = source
            .lines()
            .filter(|line| {
                line.trim_start()
                    .starts_with("KeyBinding::new(\"secondary-")
            })
            .count();
        assert_eq!(
            secondary_count, 15,
            "all 15 desktop shortcuts must use secondary-"
        );
    }

    #[test]
    fn shortcut_labels_match_platform_modifier() {
        let expected = if cfg!(target_os = "macos") {
            "⌘K"
        } else {
            "Ctrl+K"
        };
        assert_eq!(shortcut_label("K"), expected);
        assert_eq!(Page::Overview.shortcut(), Some(shortcut_label("1")));
    }
}
