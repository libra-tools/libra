//! Sessions window laid out like the sessions prototype.
//!
//! The top bar, session list, and Overview / Conversation / Changes views are
//! interactive. The rows are real captured sessions read from the read-only
//! capture catalog; the capability map stays catalog-backed.

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use ely_gpui_component::{
    buttons::{Button, ButtonVariant, CopyButton},
    data_display::{Badge, Tone},
    forms::{Choice, ChoiceChips, InputEvent, SearchInput, Select, TextInput},
    layout::SplitPane,
    navigation::Tabs,
    overlays::Dialog,
    primitives::{Icon, IconName},
    theme::{ActiveTheme, ControlSize, IconSize, Mode},
    typography::{Heading, Paragraph},
};
use gpui::{
    App, Axis, Context, Entity, FocusHandle, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder, px,
};

use super::{
    data::{SessionDetail, SessionEventDetail, SessionRow, SourceState, short_session_id},
    model::{
        self, Catalog, CommitRecord, Event, FileRecord, Session, Turn, Usage, clock, date_bucket,
    },
    theme::{SemanticTone, agent_dot_color},
    widgets::{
        column, empty_state, list_meta_bar, mono, muted, note, rail_row, row, title, tone_badge,
    },
};

type OnOpenCommit = Rc<dyn Fn(String, &mut Window, &mut App)>;
type OnRequestDetail = Rc<dyn Fn(String)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Overview,
    Conversation,
    Changes,
}

impl Pane {
    fn key(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Conversation => "conversation",
            Self::Changes => "changes",
        }
    }

    fn from_key(key: &str) -> Self {
        match key {
            "conversation" => Self::Conversation,
            "changes" => Self::Changes,
            _ => Self::Overview,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drawer {
    None,
    Info,
    Usage,
    Capture,
}

/// The sessions screen.
pub struct SessionsWindow {
    focus: FocusHandle,
    search: Entity<TextInput>,
    query: String,
    search_open: bool,
    filters_open: bool,
    pane: Pane,
    drawer: Drawer,
    map_open: bool,
    worktree: String,
    agents: Vec<String>,
    dates: Vec<String>,
    statuses: Vec<String>,
    selected: String,
    expanded: HashSet<String>,
    catalog: Option<Catalog>,
    error: Option<String>,
    source_state: Option<SourceState>,
    readable_only: bool,
    on_open_commit: Option<OnOpenCommit>,
    on_request_detail: Option<OnRequestDetail>,
    detail_cache: HashMap<String, SessionDetail>,
    loading_detail: Option<String>,
}

impl SessionsWindow {
    pub fn new(focus: FocusHandle, search: Entity<TextInput>, cx: &mut Context<Self>) -> Self {
        cx.subscribe(&search, |window, input, event: &InputEvent, cx| {
            if *event == InputEvent::Changed || *event == InputEvent::Focus {
                window.query = input.read(cx).text().to_string();
                window.search_open = !window.query.trim().is_empty();
                cx.notify();
            }
        })
        .detach();
        Self {
            focus,
            search,
            query: String::new(),
            search_open: false,
            filters_open: false,
            pane: Pane::Overview,
            drawer: Drawer::None,
            map_open: false,
            worktree: "all".into(),
            agents: Vec::new(),
            dates: Vec::new(),
            statuses: Vec::new(),
            selected: String::new(),
            expanded: HashSet::new(),
            catalog: None,
            error: None,
            source_state: None,
            readable_only: false,
            on_open_commit: None,
            on_request_detail: None,
            detail_cache: HashMap::new(),
            loading_detail: None,
        }
    }

    /// Register a callback invoked when the user clicks a linked commit SHA.
    pub fn set_on_open_commit(&mut self, handler: OnOpenCommit) {
        self.on_open_commit = Some(handler);
    }

    /// Register a callback to fetch full session details off the main thread.
    pub fn set_on_request_detail(&mut self, handler: OnRequestDetail) {
        self.on_request_detail = Some(handler);
    }

    fn ensure_detail_loaded(&mut self) {
        if self.selected.is_empty()
            || self.detail_cache.contains_key(&self.selected)
            || self.loading_detail.as_deref() == Some(self.selected.as_str())
        {
            return;
        }
        if let Some(request) = self.on_request_detail.as_ref() {
            self.loading_detail = Some(self.selected.clone());
            request(self.selected.clone());
        }
    }

    /// Apply an asynchronously loaded [`SessionDetail`] from the background worker.
    pub fn apply_session_detail(&mut self, detail: SessionDetail, cx: &mut Context<Self>) {
        if self.loading_detail.as_deref() == Some(detail.session_id.as_str()) {
            self.loading_detail = None;
        }
        if let Some(catalog) = self.catalog.as_mut()
            && let Some(session) = catalog
                .sessions
                .iter_mut()
                .find(|s| s.id == detail.session_id)
        {
            enrich_session_from_detail(session, &detail);
        }
        self.detail_cache.insert(detail.session_id.clone(), detail);
        cx.notify();
    }

    /// Jump directly to a captured session by ID, resetting filters that would hide it.
    pub fn select_session_by_id(&mut self, id: &str, cx: &mut Context<Self>) {
        self.worktree = "all".into();
        self.agents.clear();
        self.dates.clear();
        self.statuses.clear();
        self.readable_only = false;
        self.selected = id.to_string();
        self.drawer = Drawer::None;
        self.ensure_detail_loaded();
        cx.notify();
    }

    /// Step the selected session with keyboard navigation (`↑` / `↓`).
    pub fn step_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog.as_ref() else {
            return;
        };
        let visible = visible_sessions(catalog, self);
        if visible.is_empty() {
            return;
        }
        let current = visible
            .iter()
            .position(|session| session.id == self.selected)
            .unwrap_or(0);
        let next = (current as isize + delta).clamp(0, visible.len() as isize - 1) as usize;
        self.selected = visible[next].id.clone();
        self.drawer = Drawer::None;
        self.ensure_detail_loaded();
        cx.notify();
    }

    /// Refresh only the capability rows (late availability merges).
    pub fn set_capabilities(
        &mut self,
        capabilities: Vec<model::Capability>,
        cx: &mut Context<Self>,
    ) {
        if let Some(catalog) = self.catalog.as_mut() {
            catalog.capability_map = capabilities;
            cx.notify();
        }
    }

    /// Install the real sessions read by the window worker.
    pub fn set_catalog(
        &mut self,
        catalog: Catalog,
        error: Option<String>,
        source_state: Option<SourceState>,
        cx: &mut Context<Self>,
    ) {
        self.selected = select_session(&self.selected, &catalog);
        self.catalog = Some(catalog);
        self.error = error;
        self.source_state = source_state;
        self.detail_cache.clear();
        self.loading_detail = None;
        self.ensure_detail_loaded();
        cx.notify();
    }

    fn catalog(&self) -> Result<&Catalog, &'static str> {
        match self.catalog.as_ref() {
            Some(catalog) => Ok(catalog),
            None => Err("Sessions are loading from the capture catalog"),
        }
    }
}

/// Map real captured rows onto the sessions surface. Missing optional fields
/// stay empty instead of being invented; the capability map stays catalog-backed
/// elsewhere and is empty here.
pub fn catalog_from_sessions(rows: &[SessionRow], capabilities: Vec<model::Capability>) -> Catalog {
    let sessions = rows
        .iter()
        .map(|row| {
            let start = stamp(row.started_at);
            let end = row.stopped_at.map(stamp).unwrap_or_else(|| "—".to_string());
            let commits: Vec<CommitRecord> = row
                .commits
                .iter()
                .map(|sha| CommitRecord {
                    sha: sha.clone(),
                    message: String::new(),
                    kind: "linked commit".into(),
                })
                .collect();
            let evidence = if commits.is_empty() {
                "—".to_string()
            } else {
                format!("{} linked commit(s)", commits.len())
            };
            Session {
                id: row.id.clone(),
                agent: row.agent.clone(),
                title: row
                    .title
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| format!("{} · {}", row.agent, short_session_id(&row.id))),
                summary: row.summary.clone(),
                summary_source: "captured".into(),
                model: row.model.clone().unwrap_or_else(|| "—".into()),
                start,
                end,
                worktree: row.workdir_label.clone(),
                head: "—".into(),
                running_label: row.state.clone(),
                capture: row.state.clone(),
                capture_label: format!("{} checkpoint(s)", row.checkpoints),
                readable_label: format!(
                    "{} · {}",
                    if row.readable {
                        "readable content"
                    } else {
                        "no readable content"
                    },
                    row.summary_status
                ),
                evidence,
                readable: row.readable,
                usage: Usage {
                    input: number(row.usage_input),
                    output: number(row.usage_output),
                    calls: number(row.usage_calls),
                    reasoning: "—".into(),
                    cost_note: format!("{} checkpoint(s)", row.checkpoints),
                },
                verification: Vec::new(),
                files: Vec::new(),
                commits,
                ai_summary: Vec::new(),
                turns: Vec::new(),
            }
        })
        .collect();
    Catalog {
        today: chrono::Utc::now().format("%Y-%m-%d").to_string(),
        sessions,
        capability_map: capabilities,
    }
}

fn stamp(epoch: i64) -> String {
    if epoch <= 0 {
        return "—".into();
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp(epoch, 0)
        .map(|value| value.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".into())
}

fn number(value: Option<i64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "—".into())
}

fn enrich_session_from_detail(session: &mut Session, detail: &SessionDetail) {
    if let Some(oid) = detail.parent_commit.as_deref() {
        session.head = oid.chars().take(7).collect();
    }
    if let Some(m) = detail.model.as_deref() {
        session.model = m.to_string();
    }
    let fallback_title = format!("{} · {}", session.agent, short_session_id(&session.id));
    if session.title == fallback_title
        && let Some(derived) = detail.derived_title.as_deref()
    {
        session.title = derived.to_string();
    }
    if session.summary.is_empty()
        && let Some(excerpt) = detail.summary_excerpt.as_deref()
    {
        session.summary = excerpt.to_string();
    }
    if detail.usage_input.is_some() {
        session.usage.input = number(detail.usage_input);
    }
    if detail.usage_output.is_some() {
        session.usage.output = number(detail.usage_output);
    }
    if detail.tool_call_count > 0 {
        session.usage.calls = detail.tool_call_count.to_string();
    }
    if let Some(reasoning) = detail.usage_reasoning {
        session.usage.reasoning = reasoning.to_string();
    }
    session.files = detail
        .files
        .iter()
        .map(|f| FileRecord {
            path: f.path.clone(),
            source: f.source.clone(),
            note: f.note.clone(),
        })
        .collect();
    session.turns = detail
        .turns
        .iter()
        .map(|t| Turn {
            id: t.id.clone(),
            n: t.n,
            time: t.time.clone(),
            user: t.user.clone(),
            events: t
                .events
                .iter()
                .map(|ev| match ev {
                    SessionEventDetail::Reasoning {
                        status,
                        provider,
                        text,
                    } => Event::Reasoning {
                        status: status.clone(),
                        provider: provider.clone(),
                        text: text.clone(),
                    },
                    SessionEventDetail::Tool {
                        name,
                        input,
                        output,
                        status,
                    } => Event::Tool {
                        name: name.clone(),
                        input: input.clone(),
                        output: output.clone(),
                        status: status.clone(),
                    },
                    SessionEventDetail::Assistant { text, model } => Event::Assistant {
                        text: text.clone(),
                        model: model.clone(),
                    },
                    SessionEventDetail::Note { label, text } => Event::Note {
                        label: label.clone(),
                        text: text.clone(),
                    },
                })
                .collect(),
        })
        .collect();
    if !session.turns.is_empty() {
        session.readable = true;
        session.readable_label = detail.transcript_source.clone();
        session.summary_source = detail.transcript_source.clone();
    }
    let mut ev_parts = Vec::new();
    if !detail.checkpoints.is_empty() {
        ev_parts.push(format!("{} checkpoint(s)", detail.checkpoints.len()));
    }
    if !detail.lifecycle_events.is_empty() {
        ev_parts.push(format!(
            "{} lifecycle event(s)",
            detail.lifecycle_events.len()
        ));
    }
    if !session.commits.is_empty() {
        ev_parts.push(format!("{} linked commit(s)", session.commits.len()));
    } else if detail.parent_commit.is_some() {
        ev_parts.push(format!("base {}", session.head));
    }
    if !ev_parts.is_empty() {
        session.evidence = ev_parts.join(" · ");
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    if bytes < 1024 * 1024 {
        return format!("{:.1} KiB", bytes as f64 / 1024.0);
    }
    format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn format_duration(started_at: i64, stopped_at: Option<i64>, last_event_at: i64) -> String {
    let end = stopped_at.unwrap_or(last_event_at);
    if started_at <= 0 || end <= started_at {
        return "—".to_string();
    }
    let secs = end.saturating_sub(started_at);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

impl Render for SessionsWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        let this = cx.entity();
        if self.selected.is_empty()
            && let Some(id) = self
                .catalog
                .as_ref()
                .and_then(|catalog| catalog.sessions.first())
                .map(|session| session.id.clone())
        {
            self.selected = id;
            self.ensure_detail_loaded();
        }
        let catalog = match self.catalog() {
            Ok(catalog) => catalog,
            Err(error) => {
                return ely_gpui_component::primitives::FocusScope::new(&self.focus)
                    .root()
                    .size_full()
                    .p_8()
                    .bg(colors.bg)
                    .child(Heading::h1("Libra Sessions"))
                    .child(Paragraph::new(error.to_string()))
                    .into_any_element();
            }
        };
        let mode = cx.theme().mode();
        let visible = visible_sessions(catalog, self);
        let selected = visible
            .iter()
            .copied()
            .find(|session| session.id == self.selected)
            .or_else(|| visible.first().copied());

        ely_gpui_component::primitives::FocusScope::new(&self.focus)
            .root()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.surface)
            .text_color(colors.fg)
            .child(
                div().flex_1().min_h(px(0.0)).overflow_hidden().child(
                    SplitPane::new("sessions-split", Axis::Horizontal, px(280.0))
                        .pane(sidebar(
                            self,
                            catalog,
                            &visible,
                            this.clone(),
                            mode,
                            &colors,
                        ))
                        .pane(main_column(self, selected, this.clone(), mode, &colors))
                        .sizes(&[0.32, 0.68]),
                ),
            )
            .when(self.map_open, |root| {
                let close = this.clone();
                root.child(
                    Dialog::new("capability-map", "Interface capability", move |_, cx| {
                        close.update(cx, |window, cx| {
                            window.map_open = false;
                            cx.notify();
                        });
                    })
                    .detail("Observed data-surface availability for the current repository.")
                    .child(capability_body(catalog, &colors)),
                )
            })
            .into_any_element()
    }
}

fn sidebar(
    window: &SessionsWindow,
    catalog: &Catalog,
    visible: &[&Session],
    this: Entity<SessionsWindow>,
    mode: Mode,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    let worktrees = worktree_choices(catalog);
    let filters = filter_choices(catalog);
    let selected_filters = selected_filters(window);
    let active_filter_count = window.agents.len()
        + window.dates.len()
        + window.statuses.len()
        + usize::from(window.readable_only);
    let filter_btn_label = if active_filter_count > 0 {
        format!("Filters ({active_filter_count})")
    } else {
        "Filters".to_string()
    };

    column()
        .size_full()
        .gap_0()
        .bg(colors.surface)
        .child(
            column()
                .flex_none()
                .p_3()
                .gap_2()
                .border_b_1()
                .border_color(colors.border)
                .child(
                    row()
                        .child(title("Sessions"))
                        .child(div().flex_1())
                        .child(text_button(
                            "toggle-session-filters",
                            filter_btn_label,
                            if window.filters_open || active_filter_count > 0 {
                                ButtonVariant::Subtle
                            } else {
                                ButtonVariant::Ghost
                            },
                            this.clone(),
                            |w| w.filters_open = !w.filters_open,
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .relative()
                        .child(
                            SearchInput::new("session-search", &window.search)
                                .size(ControlSize::Sm),
                        )
                        .when(window.search_open, |bar| {
                            bar.child(search_results(window, catalog, this.clone(), colors))
                        }),
                )
                .when(worktrees.len() > 1, |col| {
                    let this = this.clone();
                    col.child(
                        Select::new("session-worktree-select", worktrees)
                            .size(ControlSize::Sm)
                            .label("Worktree scope")
                            .selected(SharedString::from(window.worktree.clone()))
                            .on_change(move |value, _, cx| {
                                let value = value.to_string();
                                this.update(cx, |window, cx| {
                                    window.worktree = value;
                                    cx.notify();
                                });
                            }),
                    )
                })
                .when(window.filters_open, |col| {
                    let this = this.clone();
                    col.child(
                        ChoiceChips::new("filters", filters)
                            .multiple()
                            .selected(selected_filters)
                            .on_change(move |values, _, cx| {
                                let values: Vec<String> =
                                    values.iter().map(|value| value.to_string()).collect();
                                this.update(cx, |window, cx| {
                                    window.agents = take_prefix(&values, "agent:");
                                    window.dates = take_prefix(&values, "date:");
                                    window.statuses = take_prefix(&values, "status:");
                                    window.readable_only =
                                        values.iter().any(|value| value == "readable:readable");
                                    cx.notify();
                                });
                            }),
                    )
                }),
        )
        .child(list_meta_bar(
            format!("{} of {} session(s)", visible.len(), catalog.sessions.len()),
            if window.worktree == "all" {
                "All worktrees".to_string()
            } else {
                window.worktree.clone()
            },
            colors,
        ))
        .child(
            div()
                .id("session-list")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .when(visible.is_empty(), |list| {
                    list.child(empty_state(
                        IconName::MessageSquare,
                        if catalog.sessions.is_empty() {
                            "No captured sessions"
                        } else {
                            "No matching sessions"
                        },
                        sessions_message(window.source_state.as_ref(), window.error.as_deref()),
                        colors,
                    ))
                })
                .children(
                    grouped(catalog, visible)
                        .into_iter()
                        .map(|(label, sessions)| {
                            session_group(
                                label,
                                sessions,
                                &window.selected,
                                this.clone(),
                                mode,
                                colors,
                            )
                        }),
                ),
        )
}

fn main_column(
    window: &SessionsWindow,
    session: Option<&Session>,
    this: Entity<SessionsWindow>,
    mode: Mode,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    let Some(session) = session else {
        let message = sessions_message(window.source_state.as_ref(), window.error.as_deref());
        return column()
            .size_full()
            .bg(colors.surface)
            .child(empty_state(
                IconName::MessageSquare,
                "No session selected",
                message,
                colors,
            ))
            .into_any_element();
    };
    let detail = window.detail_cache.get(&session.id);
    let is_loading = window.loading_detail.as_deref() == Some(session.id.as_str());
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(colors.surface)
        .child(session_header(
            window,
            session,
            detail,
            is_loading,
            this.clone(),
            mode,
            colors,
        ))
        .child(
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .overflow_hidden()
                .child(
                    div()
                        .id("session-body")
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_y_scroll()
                        .p_5()
                        .child(pane_body(
                            window,
                            session,
                            detail,
                            is_loading,
                            this.clone(),
                            colors,
                        )),
                )
                .when(window.drawer != Drawer::None, |row| {
                    row.child(drawer(window.drawer, session, detail, this, colors))
                }),
        )
        .into_any_element()
}

fn session_header(
    state: &SessionsWindow,
    session: &Session,
    detail: Option<&SessionDetail>,
    is_loading: bool,
    this: Entity<SessionsWindow>,
    mode: Mode,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    let dot = agent_dot_color(&session.agent, mode, colors);
    let parent_oid = detail.and_then(|d| d.parent_commit.clone());
    let on_open_commit = state.on_open_commit.clone();
    let duration = detail
        .map(|d| format_duration(d.started_at, d.stopped_at, d.last_event_at))
        .filter(|d| d != "—");
    let conv_label = if session.turns.is_empty() {
        "Conversation".to_string()
    } else {
        format!("Conversation ({})", session.turns.len())
    };
    let change_count = session.files.len()
        + session.commits.len()
        + usize::from(parent_oid.is_some() && session.commits.is_empty());
    let changes_label = if change_count == 0 {
        "Changes".to_string()
    } else {
        format!("Changes ({change_count})")
    };

    column()
        .flex_none()
        .px_5()
        .pt_4()
        .pb_0()
        .gap_2p5()
        .border_b_1()
        .border_color(colors.border)
        .child(
            row()
                .gap_2()
                .child(div().size(px(7.0)).rounded(px(2.0)).bg(dot))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.fg)
                        .child(session.agent.clone()),
                )
                .child(muted(
                    format!(
                        "{} · {} to {}",
                        session.start.get(..10).unwrap_or(""),
                        clock(&session.start),
                        clock(&session.end)
                    ),
                    colors,
                ))
                .when_some(duration, |r, dur| {
                    r.child(tone_badge(dur, SemanticTone::Neutral, colors))
                })
                .when(is_loading, |r| {
                    r.child(tone_badge("Loading details…", SemanticTone::Accent, colors))
                })
                .child(CopyButton::new("copy-session-id", session.id.clone()))
                .child(div().flex_1())
                .child(drawer_button(
                    "info",
                    "Info",
                    Drawer::Info,
                    state.drawer,
                    this.clone(),
                ))
                .child(drawer_button(
                    "usage",
                    "Usage",
                    Drawer::Usage,
                    state.drawer,
                    this.clone(),
                ))
                .child(drawer_button(
                    "capture",
                    "Capture",
                    Drawer::Capture,
                    state.drawer,
                    this.clone(),
                )),
        )
        .child(title(session.title.clone()))
        .child(
            row()
                .flex_wrap()
                .gap_2()
                .child(mono(format!("libra @ {}", session.worktree)).text_color(colors.fg_muted))
                .child(muted("·", colors))
                .child(if let Some(oid) = parent_oid {
                    let short: String = oid.chars().take(7).collect();
                    let open = on_open_commit.clone();
                    row()
                        .id(SharedString::from(format!("header-head-{short}")))
                        .gap_1()
                        .px_1p5()
                        .py_0()
                        .rounded(px(4.0))
                        .bg(colors.info_subtle)
                        .border_1()
                        .border_color(colors.accent.opacity(0.45))
                        .cursor_pointer()
                        .hover(|v| v.border_color(colors.accent))
                        .on_click(move |_, window, cx| {
                            if let Some(handler) = open.as_ref() {
                                handler(oid.clone(), window, cx);
                            }
                        })
                        .child(
                            Icon::new(IconName::GitCommitHorizontal)
                                .size(IconSize::Xs)
                                .color(colors.accent),
                        )
                        .child(mono(format!("HEAD {short}")).text_color(colors.accent))
                        .into_any_element()
                } else {
                    mono(format!("HEAD {}", session.head))
                        .text_color(colors.fg_muted)
                        .into_any_element()
                })
                .child(muted("·", colors))
                .child(
                    mono(session.model.clone()).text_color(if session.model == "—" {
                        colors.fg_subtle
                    } else {
                        colors.fg
                    }),
                )
                .child(muted("·", colors))
                .child(mono(short_session_id(&session.id)).text_color(colors.fg_subtle)),
        )
        .when(!session.summary.is_empty(), |col| {
            col.child(
                div()
                    .max_w(px(720.0))
                    .text_size(px(13.0))
                    .text_color(colors.fg_muted)
                    .child(session.summary.clone()),
            )
        })
        .child(
            Tabs::new(
                "session-pane-tabs",
                [
                    Choice::new("overview", "Overview"),
                    Choice::new("conversation", conv_label),
                    Choice::new("changes", changes_label),
                ],
                state.pane.key(),
            )
            .on_change(move |value, _, cx| {
                this.update(cx, |s, cx| {
                    s.pane = Pane::from_key(value.as_ref());
                    cx.notify();
                });
            }),
        )
}

fn pane_body(
    window: &SessionsWindow,
    session: &Session,
    detail: Option<&SessionDetail>,
    is_loading: bool,
    this: Entity<SessionsWindow>,
    colors: &ely_gpui_component::theme::Palette,
) -> gpui::AnyElement {
    match window.pane {
        Pane::Overview => overview(
            session,
            detail,
            is_loading,
            window.on_open_commit.clone(),
            this,
            colors,
        )
        .into_any_element(),
        Pane::Conversation => {
            conversation(window, session, detail, is_loading, this, colors).into_any_element()
        }
        Pane::Changes => {
            changes(session, detail, window.on_open_commit.clone(), colors).into_any_element()
        }
    }
}

fn overview(
    session: &Session,
    detail: Option<&SessionDetail>,
    is_loading: bool,
    on_open_commit: Option<OnOpenCommit>,
    this: Entity<SessionsWindow>,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    let first_user = session.turns.iter().find_map(|turn| {
        if turn.user.is_empty() {
            None
        } else {
            Some(turn.user.as_str())
        }
    });
    let last_answer = session.turns.iter().rev().find_map(|turn| {
        turn.events.iter().rev().find_map(|event| match event {
            Event::Assistant { text, .. } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
    });

    let capture_sub = if let Some(d) = detail {
        if d.receipt_count > 0 {
            format!(
                "{} lifecycle · {} receipts",
                d.lifecycle_events.len(),
                d.receipt_count
            )
        } else {
            format!("{} lifecycle event(s)", d.lifecycle_events.len())
        }
    } else if is_loading {
        "Reading checkpoints…".to_string()
    } else {
        capture_detail(session).to_string()
    };

    let (readability_val, readability_sub) = if let Some(d) = detail {
        let total_scanned: u64 = d.checkpoints.iter().map(|c| c.bytes_scanned).sum();
        let total_tr: u64 = d.checkpoints.iter().map(|c| c.transcript_bytes).sum();
        let val = if !d.turns.is_empty() {
            d.transcript_source.clone()
        } else if let Some(reason) = d
            .checkpoints
            .iter()
            .rev()
            .find_map(|c| c.partial_reason.as_deref())
        {
            format!("partial · {reason}")
        } else {
            session.readable_label.clone()
        };
        let sub = if total_tr > 0 {
            format!(
                "{} transcript · {} scanned",
                format_bytes(total_tr),
                format_bytes(total_scanned)
            )
        } else if total_scanned > 0 {
            format!("{} scanned by redactor", format_bytes(total_scanned))
        } else {
            "Redacted readable text only".to_string()
        };
        (val, sub)
    } else {
        (
            session.readable_label.clone(),
            "Redacted readable text only".to_string(),
        )
    };

    let (evidence_val, evidence_sub) = if let Some(d) = detail {
        if d.usage_input.is_some() || d.usage_output.is_some() {
            (
                format!(
                    "{} in · {} out",
                    number(d.usage_input),
                    number(d.usage_output)
                ),
                format!(
                    "{} tool call(s) · {} file(s)",
                    d.tool_call_count,
                    d.files.len()
                ),
            )
        } else if let Some(oid) = d.parent_commit.as_deref() {
            let short: String = oid.chars().take(7).collect();
            (
                format!("HEAD {short}"),
                format!(
                    "{} checkpoint(s) · {} file(s)",
                    d.checkpoints.len(),
                    d.files.len()
                ),
            )
        } else {
            (
                if session.evidence.is_empty() {
                    "No artifacts".to_string()
                } else {
                    session.evidence.clone()
                },
                "Recorded artifacts only".to_string(),
            )
        }
    } else {
        (
            if session.evidence.is_empty() {
                "None recorded".to_string()
            } else {
                session.evidence.clone()
            },
            "Recorded artifacts only".to_string(),
        )
    };

    column()
        .max_w(px(820.0))
        .gap_4()
        .child(
            div()
                .w_full()
                .flex()
                .rounded(px(8.0))
                .border_1()
                .border_color(colors.border)
                .bg(colors.bg)
                .overflow_hidden()
                .child(metric_strip_cell(
                    "Session status",
                    &session.running_label,
                    &end_label(session),
                    false,
                    colors,
                ))
                .child(metric_strip_cell(
                    "Capture",
                    &session.capture_label,
                    &capture_sub,
                    true,
                    colors,
                ))
                .child(metric_strip_cell(
                    "Transcript",
                    &readability_val,
                    &readability_sub,
                    true,
                    colors,
                ))
                .child(metric_strip_cell(
                    "Usage & repo",
                    &evidence_val,
                    &evidence_sub,
                    true,
                    colors,
                )),
        )
        .when(first_user.is_some() || last_answer.is_some(), |body| {
            body.child(
                div()
                    .flex()
                    .gap_3()
                    .when_some(first_user, |r, prompt| {
                        r.child(quote_card(
                            "First prompt",
                            prompt,
                            this.clone(),
                            colors,
                        ))
                    })
                    .when_some(last_answer, |r, reply| {
                        r.child(quote_card(
                            "Latest captured reply",
                            reply,
                            this.clone(),
                            colors,
                        ))
                    }),
            )
        })
        .when_some(detail, |body, d| {
            body.when_some(d.error.as_deref(), |b, err| {
                b.child(note(format!("Detail load warning: {err}"), colors))
            })
            .when(!d.checkpoints.is_empty(), |b| {
                b.child(section(
                    &format!("Checkpoints ({})", d.checkpoints.len()),
                    column()
                        .gap_2()
                        .children(d.checkpoints.iter().enumerate().map(|(i, cp)| {
                            let cp_short = short_session_id(&cp.checkpoint_id);
                            let traces_short: String = cp.traces_commit.chars().take(7).collect();
                            let open = on_open_commit.clone();
                            let comp_label = match cp.partial_reason.as_deref() {
                                Some(reason) => format!("{} · {reason}", cp.transcript_completeness),
                                None => cp.transcript_completeness.clone(),
                            };
                            let comp_tone = if cp.transcript_completeness == "complete"
                                || cp.transcript_bytes > 0
                            {
                                SemanticTone::Success
                            } else if cp.partial_reason.is_some() {
                                SemanticTone::Warning
                            } else {
                                SemanticTone::Neutral
                            };
                            column()
                                .p_2p5()
                                .gap_1p5()
                                .rounded(px(6.0))
                                .bg(colors.bg)
                                .border_1()
                                .border_color(colors.border)
                                .child(
                                    row()
                                        .flex_wrap()
                                        .gap_2()
                                        .child(mono(cp_short).text_color(colors.fg))
                                        .child(tone_badge(
                                            cp.scope.clone(),
                                            SemanticTone::Accent,
                                            colors,
                                        ))
                                        .child(tone_badge(comp_label, comp_tone, colors))
                                        .when_some(cp.model.clone(), |r, m| {
                                            r.child(tone_badge(m, SemanticTone::Neutral, colors))
                                        })
                                        .child(div().flex_1())
                                        .child(muted(stamp(cp.created_at), colors)),
                                )
                                .child(
                                    row()
                                        .flex_wrap()
                                        .gap_2p5()
                                        .when_some(cp.parent_commit.clone(), |r, oid| {
                                            let pshort: String = oid.chars().take(7).collect();
                                            r.child(
                                                row()
                                                    .id(("cp-parent-commit", i))
                                                    .gap_1()
                                                    .px_1p5()
                                                    .py_0()
                                                    .rounded(px(4.0))
                                                    .bg(colors.sunken)
                                                    .border_1()
                                                    .border_color(colors.border)
                                                    .cursor_pointer()
                                                    .hover(|v| v.border_color(colors.accent))
                                                    .on_click(move |_, window, cx| {
                                                        if let Some(handler) = open.as_ref() {
                                                            handler(oid.clone(), window, cx);
                                                        }
                                                    })
                                                    .child(
                                                        Icon::new(IconName::GitCommitHorizontal)
                                                            .size(IconSize::Xs)
                                                            .color(colors.accent),
                                                    )
                                                    .child(
                                                        mono(format!("parent {pshort}"))
                                                            .text_color(colors.accent),
                                                    ),
                                            )
                                        })
                                        .child(
                                            row()
                                                .gap_1()
                                                .child(
                                                    mono(format!("traces {traces_short}"))
                                                        .text_color(colors.fg_muted),
                                                )
                                                .child(CopyButton::new(
                                                    ("copy-traces-commit", i),
                                                    cp.traces_commit.clone(),
                                                )),
                                        )
                                        .child(div().flex_1())
                                        .child(muted(
                                            format!(
                                                "transcript {} · scanned {}",
                                                format_bytes(cp.transcript_bytes),
                                                format_bytes(cp.bytes_scanned)
                                            ),
                                            colors,
                                        )),
                                )
                                .when_some(cp.description.clone(), |col, desc| {
                                    col.child(muted(desc, colors))
                                })
                        }))
                        .into_any_element(),
                    colors,
                ))
            })
            .when(!d.lifecycle_events.is_empty(), |b| {
                b.child(section(
                    &format!("Lifecycle events ({})", d.lifecycle_events.len()),
                    column()
                        .gap_1p5()
                        .children(d.lifecycle_events.iter().map(|ev| {
                            column()
                                .p_2()
                                .gap_1()
                                .rounded(px(6.0))
                                .bg(colors.bg)
                                .border_1()
                                .border_color(colors.border)
                                .child(
                                    row()
                                        .gap_2()
                                        .child(mono(ev.timestamp.clone()).text_color(colors.fg_subtle))
                                        .child(tone_badge(
                                            ev.kind.clone(),
                                            if ev.kind == "turn_end" {
                                                SemanticTone::Success
                                            } else {
                                                SemanticTone::Neutral
                                            },
                                            colors,
                                        ))
                                        .when_some(ev.channel.clone(), |r, ch| {
                                            r.child(muted(format!("via {ch}"), colors))
                                        })
                                        .child(div().flex_1())
                                        .child(
                                            mono(short_session_id(&ev.checkpoint_id))
                                                .text_color(colors.fg_subtle),
                                        ),
                                )
                                .when_some(ev.excerpt.clone(), |col, ex| {
                                    col.child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(colors.fg_muted)
                                            .child(ex),
                                    )
                                })
                        }))
                        .into_any_element(),
                    colors,
                ))
            })
            .when(!d.diagnostics.is_empty(), |b| {
                b.child(section(
                    "Capture diagnostics",
                    column()
                        .gap_1p5()
                        .children(d.diagnostics.iter().map(|warn| {
                            row()
                                .items_start()
                                .gap_2()
                                .px_2p5()
                                .py_1p5()
                                .rounded(px(5.0))
                                .bg(colors.warning_subtle)
                                .border_1()
                                .border_color(colors.warning.opacity(0.35))
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(IconSize::Xs)
                                        .color(colors.warning),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .text_size(px(12.0))
                                        .text_color(colors.fg)
                                        .child(warn.clone()),
                                )
                        }))
                        .into_any_element(),
                    colors,
                ))
            })
            .when(
                d.checkpoints.is_empty()
                    && d.lifecycle_events.is_empty()
                    && d.diagnostics.is_empty(),
                |b| {
                    b.child(note(
                        format!(
                            "No checkpoints have been committed for this session yet ({} catalog receipt(s) recorded while {}).",
                            d.receipt_count, d.state
                        ),
                        colors,
                    ))
                },
            )
        })
        .when(detail.is_none() && is_loading, |body| {
            body.child(note(
                "Loading checkpoint metadata, lifecycle events, and redacted transcript off the main thread…",
                colors,
            ))
        })
        .when(!session.verification.is_empty(), |body| {
            body.child(section(
                "Recorded verification results",
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(session.verification.iter().map(|item| {
                        div()
                            .flex()
                            .gap_2()
                            .items_center()
                            .child(Badge::new(item.result.clone()).tone(
                                if item.result == "failed" {
                                    Tone::Danger
                                } else {
                                    Tone::Success
                                },
                            ))
                            .child(item.label.clone())
                            .child(div().text_color(colors.fg_muted).child(item.detail.clone()))
                            .into_any_element()
                    }))
                    .into_any_element(),
                colors,
            ))
        })
        .when(!session.ai_summary.is_empty(), |body| {
            body.child(section(
                "AI semantic summary",
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(
                        session
                            .ai_summary
                            .iter()
                            .map(|line| div().child(line.clone()).into_any_element()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.fg_muted)
                            .child("Summaries use readable content only. Ciphertext is excluded."),
                    )
                    .into_any_element(),
                colors,
            ))
        })
}

fn conversation(
    window: &SessionsWindow,
    session: &Session,
    detail: Option<&SessionDetail>,
    is_loading: bool,
    this: Entity<SessionsWindow>,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    if is_loading && session.turns.is_empty() {
        return column()
            .max_w(px(760.0))
            .child(note(
                "Reading redacted transcript and lifecycle hooks off the main thread…",
                colors,
            ))
            .into_any_element();
    }
    if session.turns.is_empty() {
        let reason = detail
            .and_then(|d| {
                if !d.diagnostics.is_empty() {
                    Some(d.diagnostics.join(" · "))
                } else if d.checkpoints.is_empty() {
                    Some(format!(
                        "0 checkpoints recorded yet ({} catalog receipt(s)).",
                        d.receipt_count
                    ))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| {
                "No redacted transcript or lifecycle message was captured for this session."
                    .to_string()
            });
        return column()
            .max_w(px(760.0))
            .child(empty_state(
                IconName::MessageSquare,
                "No readable conversation captured",
                reason,
                colors,
            ))
            .into_any_element();
    }

    let source_note = detail.map(|d| {
        if d.transcript_truncated {
            format!(
                "Source: {} (display bounded to recent/initial redacted turns)",
                d.transcript_source
            )
        } else {
            format!("Source: {}", d.transcript_source)
        }
    });

    column()
        .max_w(px(820.0))
        .gap_4()
        .when_some(source_note, |col, text| col.child(note(text, colors)))
        .children(
            session
                .turns
                .iter()
                .map(|turn| turn_card(window, session, turn, this.clone(), colors)),
        )
        .into_any_element()
}

fn changes(
    session: &Session,
    detail: Option<&SessionDetail>,
    on_open_commit: Option<OnOpenCommit>,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    let mut base_commits: Vec<String> = Vec::new();
    if let Some(d) = detail {
        if let Some(oid) = d.parent_commit.as_ref()
            && !base_commits.contains(oid)
        {
            base_commits.push(oid.clone());
        }
        for cp in &d.checkpoints {
            if let Some(oid) = cp.parent_commit.as_ref()
                && !base_commits.contains(oid)
            {
                base_commits.push(oid.clone());
            }
        }
    }

    let mut all_commits: Vec<CommitRecord> = session.commits.clone();
    for oid in base_commits {
        let short: String = oid.chars().take(7).collect();
        if !all_commits
            .iter()
            .any(|c| c.sha == short || oid.starts_with(c.sha.as_str()))
        {
            all_commits.push(CommitRecord {
                sha: oid,
                message: "Base repository HEAD at checkpoint".to_string(),
                kind: "parent commit".to_string(),
            });
        }
    }

    let traces: Vec<(String, String)> = detail
        .map(|d| {
            d.checkpoints
                .iter()
                .map(|cp| {
                    (
                        short_session_id(&cp.checkpoint_id),
                        cp.traces_commit.clone(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    column()
        .max_w(px(820.0))
        .gap_4()
        .child(section(
            &format!("File records ({})", session.files.len()),
            if session.files.is_empty() {
                note("No sourced file records captured for this session.", colors)
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(session.files.iter().map(|file| {
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(mono(file.path.clone()).text_color(colors.fg))
                            .child(muted(file.source.clone(), colors))
                            .when(!file.note.is_empty(), |r| {
                                r.child(muted(file.note.clone(), colors))
                            })
                            .into_any_element()
                    }))
                    .into_any_element()
            },
            colors,
        ))
        .child(section(
            &format!("Repository commits ({})", all_commits.len()),
            if all_commits.is_empty() {
                note("No repository commits linked to this session yet.", colors).into_any_element()
            } else {
                column()
                    .gap_1p5()
                    .children(all_commits.iter().enumerate().map(|(i, commit)| {
                        let sha = commit.sha.clone();
                        let short: String = sha.chars().take(7).collect();
                        let open = on_open_commit.clone();
                        row()
                            .id(("session-linked-commit", i))
                            .px_2p5()
                            .py_2()
                            .rounded(px(6.0))
                            .bg(colors.bg)
                            .border_1()
                            .border_color(colors.border)
                            .cursor_pointer()
                            .hover(|v| v.border_color(colors.accent))
                            .on_click(move |_, window, cx| {
                                if let Some(handler) = open.as_ref() {
                                    handler(sha.clone(), window, cx);
                                }
                            })
                            .child(
                                Icon::new(IconName::GitCommitHorizontal)
                                    .size(IconSize::Xs)
                                    .color(colors.accent),
                            )
                            .child(mono(short).text_color(colors.accent))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .text_size(px(13.0))
                                    .text_color(colors.fg)
                                    .truncate()
                                    .child(if commit.message.is_empty() {
                                        "Open in History".to_string()
                                    } else {
                                        commit.message.clone()
                                    }),
                            )
                            .when(!commit.kind.is_empty(), |r| {
                                r.child(tone_badge(
                                    commit.kind.clone(),
                                    SemanticTone::Neutral,
                                    colors,
                                ))
                            })
                            .child(
                                Icon::new(IconName::ArrowUpRight)
                                    .size(IconSize::Xs)
                                    .color(colors.fg_muted),
                            )
                            .into_any_element()
                    }))
                    .into_any_element()
            },
            colors,
        ))
        .when(!traces.is_empty(), |col| {
            col.child(section(
                &format!("Traces commits ({})", traces.len()),
                column()
                    .gap_1p5()
                    .children(traces.into_iter().enumerate().map(|(i, (cp, oid))| {
                        let short: String = oid.chars().take(12).collect();
                        row()
                            .px_2p5()
                            .py_1p5()
                            .rounded(px(6.0))
                            .bg(colors.bg)
                            .border_1()
                            .border_color(colors.border)
                            .child(mono(short).text_color(colors.fg))
                            .child(muted(format!("checkpoint {cp}"), colors))
                            .child(div().flex_1())
                            .child(CopyButton::new(("copy-change-traces", i), oid))
                    }))
                    .into_any_element(),
                colors,
            ))
        })
}

fn turn_card(
    window: &SessionsWindow,
    session: &Session,
    turn: &model::Turn,
    this: Entity<SessionsWindow>,
    colors: &ely_gpui_component::theme::Palette,
) -> gpui::AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .gap_2()
                .items_center()
                .child(Badge::new(format!("Turn {}", turn.n)).tone(Tone::Accent))
                .child(div().text_color(colors.fg_muted).child(turn.time.clone()))
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.fg_muted)
                        .child(session.agent.clone()),
                ),
        )
        .when(!turn.user.is_empty(), |card| {
            card.child(
                div()
                    .p_3()
                    .rounded(px(8.0))
                    .bg(colors.selection)
                    .child(div().text_xs().text_color(colors.fg_muted).child("User"))
                    .child(turn.user.clone()),
            )
        })
        .children(
            turn.events
                .iter()
                .enumerate()
                .map(|(index, event)| event_row(window, turn, index, event, this.clone(), colors)),
        )
        .into_any_element()
}

fn event_row(
    window: &SessionsWindow,
    turn: &model::Turn,
    index: usize,
    event: &Event,
    this: Entity<SessionsWindow>,
    colors: &ely_gpui_component::theme::Palette,
) -> gpui::AnyElement {
    let key = format!("{}:{index}", turn.id);
    let open = window.expanded.contains(&key);
    match event {
        Event::Reasoning {
            status,
            provider,
            text,
        } => {
            let preview: String = text.chars().take(90).collect();
            div()
                .flex()
                .flex_col()
                .rounded(px(8.0))
                .border_1()
                .border_color(colors.border)
                .child(row_button(
                    format!("reason-{key}"),
                    format!(
                        "Reasoning · {provider} · {} · {preview}",
                        plain_status(status)
                    ),
                    this.clone(),
                    move |window| toggle(window, key.clone()),
                ))
                .when(open, |block| {
                    block.child(div().p_3().text_sm().child(plain(text)))
                })
                .into_any_element()
        }
        Event::Tool {
            name,
            input,
            output,
            status,
        } => div()
            .flex()
            .flex_col()
            .rounded(px(8.0))
            .border_1()
            .border_color(colors.border)
            .child(row_button(
                format!("tool-{key}"),
                format!("{name} · {} · {input}", tool_status(status)),
                this,
                move |window| toggle(window, key.clone()),
            ))
            .when(open && !output.is_empty(), |block| {
                block.child(div().p_3().text_sm().bg(colors.bg).child(output.clone()))
            })
            .into_any_element(),
        Event::Assistant { text, model } => div()
            .p_3()
            .rounded(px(8.0))
            .bg(colors.surface)
            .border_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors.fg_muted)
                            .child("Assistant"),
                    )
                    .when(!model.is_empty(), |row| {
                        row.child(Badge::new(model.clone()))
                    }),
            )
            .child(plain(text))
            .into_any_element(),
        Event::Note { label, text } => div()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .rounded(px(8.0))
            .bg(colors.surface)
            .child(Badge::new(label.clone()).tone(Tone::Warning))
            .when(!text.is_empty(), |block| block.child(text.clone()))
            .into_any_element(),
    }
}

fn drawer(
    drawer: Drawer,
    session: &Session,
    detail: Option<&SessionDetail>,
    this: Entity<SessionsWindow>,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    let (heading, rows): (&str, Vec<(&str, String)>) = match drawer {
        Drawer::Info => {
            let mut list = vec![
                ("Agent", session.agent.clone()),
                ("Model", session.model.clone()),
                ("Session ID", session.id.clone()),
            ];
            if let Some(d) = detail {
                list.push(("Provider ID", d.provider_session_id.clone()));
                list.push(("Scope state", d.scope_state.clone()));
                list.push(("Worktree", d.working_dir_label.clone()));
                if let Some(pc) = d.parent_commit.as_deref() {
                    list.push(("Parent commit", pc.chars().take(12).collect()));
                }
                list.push((
                    "Duration",
                    format_duration(d.started_at, d.stopped_at, d.last_event_at),
                ));
            } else {
                list.push(("Worktree", session.worktree.clone()));
                list.push(("HEAD", session.head.clone()));
            }
            list.push(("Source", session.summary_source.clone()));
            ("Session info", list)
        }
        Drawer::Usage => {
            let mut list = vec![
                ("Input tokens", session.usage.input.clone()),
                ("Output tokens", session.usage.output.clone()),
                ("Tool calls", session.usage.calls.clone()),
                ("Reasoning tokens", session.usage.reasoning.clone()),
            ];
            if let Some(d) = detail {
                if let Some(cached) = d.usage_cached {
                    list.push(("Cached input", cached.to_string()));
                }
                list.push(("Files touched", d.files.len().to_string()));
            }
            list.push(("Checkpoints", session.usage.cost_note.clone()));
            ("Usage", list)
        }
        Drawer::Capture => {
            let mut list = vec![
                ("State", session.running_label.clone()),
                ("Checkpoints", session.capture_label.clone()),
                ("Transcript", session.readable_label.clone()),
            ];
            if let Some(d) = detail {
                list.push(("Catalog receipts", d.receipt_count.to_string()));
                list.push(("Lifecycle events", d.lifecycle_events.len().to_string()));
                if let Some(fin) = d.finalizer_status.as_deref() {
                    list.push(("Finalizer", fin.to_string()));
                }
                let scanned: u64 = d.checkpoints.iter().map(|c| c.bytes_scanned).sum();
                let redacted: u64 = d.checkpoints.iter().map(|c| c.bytes_redacted).sum();
                let matches: usize = d.checkpoints.iter().map(|c| c.redaction_matches).sum();
                list.push(("Bytes scanned", format_bytes(scanned)));
                list.push((
                    "Bytes redacted",
                    format!("{} ({matches} matches)", format_bytes(redacted)),
                ));
            } else {
                list.push(("Evidence", session.evidence.clone()));
            }
            ("Capture details", list)
        }
        Drawer::None => ("", Vec::new()),
    };

    div()
        .id("session-drawer")
        .w(px(308.0))
        .flex_none()
        .h_full()
        .overflow_y_scroll()
        .p_4()
        .border_l_1()
        .border_color(colors.border)
        .bg(colors.surface)
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(heading))
                .child(div().flex_1())
                .child(text_button(
                    "close-drawer",
                    "Close",
                    ButtonVariant::Ghost,
                    this,
                    |window| {
                        window.drawer = Drawer::None;
                    },
                )),
        )
        .children(rows.into_iter().map(|(k, v)| {
            column()
                .gap_0p5()
                .pb_2()
                .border_b_1()
                .border_color(colors.border)
                .child(muted(k.to_string(), colors))
                .child(mono(v).text_color(colors.fg))
        }))
}

fn search_results(
    window: &SessionsWindow,
    catalog: &Catalog,
    this: Entity<SessionsWindow>,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    let query = window.query.trim().to_lowercase();
    let hits = search_hits(catalog, &window.worktree, &query);
    div()
        .id("search-results")
        .absolute()
        .top(px(36.0))
        .left_0()
        .right_0()
        .max_h(px(280.0))
        .overflow_y_scroll()
        .p_2()
        .rounded(px(8.0))
        .border_1()
        .border_color(colors.border)
        .bg(colors.surface)
        .flex()
        .flex_col()
        .gap_1()
        .children(if hits.is_empty() {
            vec![
                div()
                    .text_sm()
                    .text_color(colors.fg_muted)
                    .child("No matches in stored, redacted text.")
                    .into_any_element(),
            ]
        } else {
            hits.into_iter()
                .map(|hit| {
                    let id = hit.id.clone();
                    row_button(
                        format!("hit-{id}-{}", hit.label),
                        format!("{} · {}", hit.title, hit.label),
                        this.clone(),
                        move |window| {
                            window.selected = id.clone();
                            window.pane = Pane::Conversation;
                            window.search_open = false;
                            window.ensure_detail_loaded();
                        },
                    )
                })
                .collect()
        })
        .child(
            div()
                .text_xs()
                .text_color(colors.fg_muted)
                .child("Only readable projections are indexed. Searching does not import history."),
        )
}

fn capability_body(
    catalog: &Catalog,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    div()
        .id("capability-rows")
        .flex()
        .flex_col()
        .gap_2()
        .max_h(px(420.0))
        .overflow_y_scroll()
        .children(catalog.capability_map.iter().map(|row| {
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .pb_2()
                .border_b_1()
                .border_color(colors.border)
                .child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(row.capability.clone()),
                )
                .child(div().text_sm().child(row.basis.clone()))
                .child(
                    div()
                        .text_sm()
                        .text_color(colors.fg_muted)
                        .child(row.data.clone()),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(colors.fg_muted)
                        .child(format!("Missing: {}", row.missing)),
                )
                .into_any_element()
        }))
}

fn session_group(
    label: &'static str,
    sessions: Vec<&Session>,
    selected: &str,
    this: Entity<SessionsWindow>,
    mode: Mode,
    colors: &ely_gpui_component::theme::Palette,
) -> gpui::AnyElement {
    column()
        .gap_0()
        .child(
            div()
                .px_3()
                .py_1p5()
                .bg(colors.bg)
                .border_b_1()
                .border_color(colors.border)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.fg_subtle)
                .child(label),
        )
        .children(sessions.into_iter().map(|session| {
            let id = session.id.clone();
            let active = session.id == selected;
            let dot = agent_dot_color(&session.agent, mode, colors);
            rail_row(
                SharedString::from(format!("session-{id}")),
                active,
                None,
                colors,
            )
            .on_click({
                let this = this.clone();
                move |_, _, cx| {
                    let id = id.clone();
                    this.update(cx, |window, cx| {
                        window.selected = id;
                        window.drawer = Drawer::None;
                        window.ensure_detail_loaded();
                        cx.notify();
                    });
                }
            })
            .child(
                column()
                    .flex_1()
                    .min_w(px(0.0))
                    .px_3()
                    .py_2p5()
                    .gap_1()
                    .child(
                        row()
                            .gap_2()
                            .child(div().size(px(7.0)).rounded(px(2.0)).bg(dot).flex_none())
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
                                    .text_color(colors.fg)
                                    .truncate()
                                    .child(session.title.clone()),
                            )
                            .child(
                                muted(
                                    if label == "Earlier" {
                                        session
                                            .start
                                            .get(5..16)
                                            .unwrap_or(clock(&session.start))
                                            .to_string()
                                    } else {
                                        clock(&session.start).to_string()
                                    },
                                    colors,
                                )
                                .flex_none(),
                            ),
                    )
                    .child(
                        row()
                            .gap_2()
                            .child(muted(session.agent.clone(), colors))
                            .child(muted(session.running_label.clone(), colors))
                            .child(div().flex_1())
                            .child(
                                mono(session.capture_label.clone()).text_color(colors.fg_subtle),
                            ),
                    )
                    .when(!session.summary.is_empty(), |r| {
                        r.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(colors.fg_muted)
                                .truncate()
                                .child(session.summary.clone()),
                        )
                    }),
            )
            .into_any_element()
        }))
        .into_any_element()
}

fn metric_strip_cell(
    label_text: &str,
    value: &str,
    detail: &str,
    divider_left: bool,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    column()
        .flex_1()
        .min_w(px(0.0))
        .p_3()
        .gap_1()
        .when(divider_left, |c| c.border_l_1().border_color(colors.border))
        .child(muted(label_text.to_string(), colors))
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.fg)
                .truncate()
                .child(value.to_string()),
        )
        .child(muted(detail.to_string(), colors).truncate())
}

fn quote_card(
    title: &str,
    body: &str,
    this: Entity<SessionsWindow>,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(0.0))
        .p_3()
        .rounded(px(8.0))
        .bg(colors.surface)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(title.to_string()),
                )
                .child(div().flex_1())
                .child(text_button(
                    format!("goto-{title}"),
                    "Conversation",
                    ButtonVariant::Ghost,
                    this,
                    |window| window.pane = Pane::Conversation,
                )),
        )
        .child(
            div()
                .id(SharedString::from(format!("quote-{title}")))
                .max_h(px(140.0))
                .overflow_y_scroll()
                .child(plain(body)),
        )
}

fn section(
    title: &str,
    body: gpui::AnyElement,
    colors: &ely_gpui_component::theme::Palette,
) -> impl IntoElement {
    div()
        .p_3()
        .rounded(px(8.0))
        .bg(colors.surface)
        .border_1()
        .border_color(colors.border)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(title.to_string()),
        )
        .child(body)
}

fn text_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    this: Entity<SessionsWindow>,
    apply: impl Fn(&mut SessionsWindow) + 'static,
) -> impl IntoElement {
    Button::new(id, label)
        .variant(variant)
        .size(ControlSize::Sm)
        .on_click(move |_, _, cx| {
            this.update(cx, |window, cx| {
                apply(window);
                cx.notify();
            });
        })
}

fn row_button(
    id: String,
    label: String,
    this: Entity<SessionsWindow>,
    apply: impl Fn(&mut SessionsWindow) + 'static,
) -> gpui::AnyElement {
    Button::new(SharedString::from(id), SharedString::from(label))
        .variant(ButtonVariant::Ghost)
        .size(ControlSize::Sm)
        .on_click(move |_, _, cx| {
            this.update(cx, |window, cx| {
                apply(window);
                cx.notify();
            });
        })
        .into_any_element()
}

fn drawer_button(
    id: &'static str,
    label: &'static str,
    drawer: Drawer,
    current: Drawer,
    this: Entity<SessionsWindow>,
) -> impl IntoElement {
    let variant = if current == drawer {
        ButtonVariant::Subtle
    } else {
        ButtonVariant::Ghost
    };
    text_button(id, label, variant, this, move |window| {
        window.drawer = if window.drawer == drawer {
            Drawer::None
        } else {
            drawer
        };
    })
}

fn toggle(window: &mut SessionsWindow, key: String) {
    if !window.expanded.insert(key.clone()) {
        window.expanded.remove(&key);
    }
}

/// The production Sessions filter predicate, shared by rendering and tests.
pub(crate) fn passes_filters(
    session: &Session,
    worktree: &str,
    agents: &[String],
    dates: &[String],
    statuses: &[String],
    readable_only: bool,
    today: &str,
) -> bool {
    (worktree == "all" || session.worktree == worktree)
        && (agents.is_empty() || agents.iter().any(|agent| session.agent.starts_with(agent)))
        && (dates.is_empty()
            || dates
                .iter()
                .any(|date| date_bucket(&session.start, today) == date))
        && (!readable_only || session.readable)
        && (statuses.is_empty() || statuses.iter().any(|status| status == &session.capture))
}

fn visible_sessions<'a>(catalog: &'a Catalog, window: &SessionsWindow) -> Vec<&'a Session> {
    catalog
        .sessions
        .iter()
        .filter(|session| {
            passes_filters(
                session,
                &window.worktree,
                &window.agents,
                &window.dates,
                &window.statuses,
                window.readable_only,
                &catalog.today,
            )
        })
        .collect()
}

fn grouped<'a>(
    catalog: &Catalog,
    visible: &[&'a Session],
) -> Vec<(&'static str, Vec<&'a Session>)> {
    let mut groups: Vec<(&'static str, Vec<&Session>)> = Vec::new();
    for label in ["Today", "Yesterday", "Earlier"] {
        let bucket = label.to_ascii_lowercase();
        let items: Vec<&Session> = visible
            .iter()
            .copied()
            .filter(|session| date_bucket(&session.start, &catalog.today) == bucket)
            .collect();
        if !items.is_empty() {
            groups.push((label, items));
        }
    }
    groups
}

fn worktree_choices(catalog: &Catalog) -> Vec<Choice> {
    let mut choices = vec![Choice::new("all", "All worktrees")];
    let mut seen = HashSet::new();
    for session in &catalog.sessions {
        if seen.insert(session.worktree.clone()) {
            choices.push(Choice::new(
                session.worktree.clone(),
                session.worktree.clone(),
            ));
        }
    }
    choices
}

/// The running-state detail line: the session STATE decides whether it is
/// still running, never the presence of an end timestamp (quarantined or
/// stale rows can clear or keep it independently).
pub(crate) fn end_label(session: &Session) -> String {
    if session.running_label == "active" {
        "Still running".to_string()
    } else if session.end == "—" {
        "No recorded end".to_string()
    } else {
        format!("Ended at {}", clock(&session.end))
    }
}

/// Selection is kept across refreshes while its row still exists.
pub(crate) fn select_session(current: &str, catalog: &Catalog) -> String {
    if catalog.sessions.iter().any(|session| session.id == current) {
        current.to_string()
    } else {
        catalog
            .sessions
            .first()
            .map(|session| session.id.clone())
            .unwrap_or_default()
    }
}

/// The empty-state message for a Sessions source state.
pub(crate) fn sessions_message(state: Option<&SourceState>, error: Option<&str>) -> String {
    match state {
        Some(SourceState::Absent) => {
            "No captured sessions yet: this repository has no capture catalog.".to_string()
        }
        Some(SourceState::Stale) => "Sessions were not checked yet.".to_string(),
        Some(state) if !state.is_available() => format!(
            "Sessions source is {}: {} ({})",
            state.label(),
            source_hint(state),
            error.unwrap_or("no detail")
        ),
        _ => error
            .map(str::to_string)
            .unwrap_or_else(|| "No sessions match the current scope.".to_string()),
    }
}

fn source_hint(state: &SourceState) -> &'static str {
    match state {
        SourceState::Busy => "the capture catalog is locked; retry shortly",
        SourceState::SchemaOld => "run `libra agent doctor`, then retry",
        SourceState::SchemaNew => "upgrade Libra to read this catalog",
        SourceState::Unreadable { .. } => "check the capture file and its permissions",
        SourceState::Corrupt => "run `libra agent doctor`",
        _ => "retry after the source becomes available",
    }
}

pub(crate) fn filter_choices(catalog: &Catalog) -> Vec<Choice> {
    let mut choices: Vec<Choice> = [
        ("agent:Claude Code", "Claude Code"),
        ("agent:Codex", "Codex"),
        ("agent:OpenCode", "OpenCode"),
        ("date:today", "Today"),
        ("date:yesterday", "Yesterday"),
        ("date:earlier", "Earlier"),
        ("readable:readable", "Readable content"),
    ]
    .into_iter()
    .map(|(value, label)| Choice::new(value, label))
    .collect();
    // Status chips reflect the statuses actually present, so selecting one
    // never empties the list.
    let mut seen = HashSet::new();
    for session in &catalog.sessions {
        if session.capture.is_empty() || !seen.insert(session.capture.clone()) {
            continue;
        }
        choices.push(Choice::new(
            format!("status:{}", session.capture),
            session.capture.clone(),
        ));
    }
    choices
}

fn selected_filters(window: &SessionsWindow) -> Vec<SharedString> {
    window
        .agents
        .iter()
        .map(|agent| SharedString::from(format!("agent:{agent}")))
        .chain(
            window
                .dates
                .iter()
                .map(|date| SharedString::from(format!("date:{date}"))),
        )
        .chain(
            window
                .statuses
                .iter()
                .map(|status| SharedString::from(format!("status:{status}"))),
        )
        .chain(
            window
                .readable_only
                .then(|| SharedString::from("readable:readable")),
        )
        .collect()
}

fn take_prefix(values: &[String], prefix: &str) -> Vec<String> {
    values
        .iter()
        .filter_map(|value| value.strip_prefix(prefix).map(str::to_string))
        .collect()
}

#[derive(Debug)]
pub(crate) struct Hit {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) label: String,
}

pub(crate) fn search_hits(catalog: &Catalog, worktree: &str, query: &str) -> Vec<Hit> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for session in catalog
        .sessions
        .iter()
        .filter(|session| worktree == "all" || session.worktree == worktree)
    {
        push_hit(&mut hits, session, "Title", &session.title, query);
        push_hit(&mut hits, session, "Summary", &session.summary, query);
        for turn in &session.turns {
            push_hit(&mut hits, session, "User", &turn.user, query);
            for event in &turn.events {
                match event {
                    Event::Reasoning { text, .. } => {
                        push_hit(&mut hits, session, "Reasoning", text, query)
                    }
                    Event::Assistant { text, .. } => {
                        push_hit(&mut hits, session, "Reply", text, query)
                    }
                    Event::Tool { name, input, .. } => {
                        push_hit(&mut hits, session, name, input, query);
                    }
                    Event::Note { label, text } => push_hit(&mut hits, session, label, text, query),
                }
            }
        }
        if hits.len() >= 12 {
            break;
        }
    }
    hits.truncate(12);
    hits
}

fn push_hit(hits: &mut Vec<Hit>, session: &Session, label: &str, text: &str, query: &str) {
    if hits.len() >= 12 || text.is_empty() || !text.to_lowercase().contains(query) {
        return;
    }
    hits.push(Hit {
        id: session.id.clone(),
        title: session.title.clone(),
        label: label.to_string(),
    });
}

fn capture_detail(session: &Session) -> &'static str {
    match session.capture.as_str() {
        "complete" => "Content captured and archived",
        "finalize_pending" => "Session stopped, finalize pending",
        "partial" => "Some turns or blocks are missing",
        "metadata_only" => "Content was not exported",
        "oc_partial" => "Checkpoints written, coverage partial",
        _ => "Capture state recorded",
    }
}

fn plain_status(status: &str) -> String {
    status.replace('_', " ")
}

fn tool_status(status: &str) -> &'static str {
    if status == "ok" {
        "Succeeded"
    } else {
        "Recorded"
    }
}

fn plain(text: &str) -> String {
    text.replace("**", "")
}
