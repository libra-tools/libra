//! History commit DAG and honest creation-history provenance inspector.
//!
//! Renders real commits from the read-only worker using `ely_git::lanes` for
//! multi-lane branch/merge topology, paired with real capture-catalog session
//! links and cross-surface navigation into Sessions.

use std::collections::HashMap;

use ely_gpui_component::{
    buttons::{CopyButton, SegmentedControl},
    forms::{Choice, SearchInput},
    git::{GraphRow, Half, lanes},
    layout::SplitPane,
    navigation::Tabs,
    primitives::{Icon, IconName},
    theme::{ActiveTheme, ControlSize, IconSize, Palette},
};
use gpui::{
    AnyElement, Axis, Bounds, Context, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, PathBuilder, Pixels, StatefulInteractiveElement, Styled, canvas, div, point,
    prelude::FluentBuilder, px, size,
};

use super::super::{
    data::{AttributionFilter, BranchSummary, GpgSignature, HistoryRow, SessionRow, SourceState},
    desktop::Desktop,
    theme::{SemanticTone, agent_dot_color, display_source_state, source_state_tone},
    widgets::{
        alert_banner, code_copyable, column, empty_state, gpg_badge, label, list_meta_bar,
        meta_cell, mono, muted, note, rail_row, row, subheading, title, tone_badge,
    },
};

#[derive(Clone)]
struct RowView {
    subject: String,
    body: String,
    gpg_signature: Option<GpgSignature>,
    author: String,
    short: String,
    oid: String,
    parent_oids: Vec<String>,
    timestamp: usize,
    age: String,
    branch_label: String,
    merge: bool,
    sessions: i64,
    checkpoints: i64,
}

/// Indices into `snapshot.history` matching the active search query and attribution filter.
pub fn visible_indices(rows: &[HistoryRow], query: &str, filter: usize) -> Vec<usize> {
    visible_history(rows, query, filter)
        .into_iter()
        .map(|(idx, _)| idx)
        .collect()
}

fn visible_history(rows: &[HistoryRow], query: &str, filter: usize) -> Vec<(usize, RowView)> {
    let query = query.trim().to_lowercase();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as usize)
        .unwrap_or(0);
    rows.iter()
        .enumerate()
        .filter(|(_, c)| {
            (c.subject.to_lowercase().contains(&query)
                || c.author.to_lowercase().contains(&query)
                || c.short.contains(&query)
                || c.oid.contains(&query))
                && {
                    let selected_filter = match filter {
                        1 => AttributionFilter::Human,
                        2 => AttributionFilter::AgentAuthored,
                        3 => AttributionFilter::HasCheckpoint,
                        _ => AttributionFilter::All,
                    };
                    c.matches(selected_filter)
                }
        })
        .map(|(i, c)| {
            (
                i,
                RowView {
                    subject: c.subject.clone(),
                    body: c.body.clone(),
                    gpg_signature: c.gpg_signature.clone(),
                    author: c.author.clone(),
                    short: c.short.clone(),
                    oid: c.oid.clone(),
                    parent_oids: c.parent_oids.clone(),
                    timestamp: c.timestamp,
                    age: super::super::data::age_label(c.timestamp, now),
                    branch_label: if c.parents > 1 {
                        "merge".to_string()
                    } else {
                        String::new()
                    },
                    merge: c.parents > 1,
                    sessions: c.sessions,
                    checkpoints: c.checkpoints,
                },
            )
        })
        .collect()
}

/// Compute multi-lane DAG graph rows from visible commits using `ely_git::lanes`.
fn compute_graph_rows(visible: &[(usize, RowView)]) -> Vec<GraphRow> {
    let parent_refs: Vec<Vec<&str>> = visible
        .iter()
        .map(|(_, row)| row.parent_oids.iter().map(String::as_str).collect())
        .collect();
    let inputs = visible
        .iter()
        .zip(parent_refs.iter())
        .map(|((_, row), parents)| (row.oid.as_str(), parents.as_slice()));
    lanes(inputs)
}

/// Paint one row's topological commit graph cell with smooth curves and merge rings.
fn graph_cell(
    row: GraphRow,
    span: usize,
    is_merge: bool,
    surface_bg: Hsla,
    palette: [Hsla; 8],
) -> AnyElement {
    let lane_w = px(14.0);
    let height = px(44.0);
    let capped_span = span.clamp(1, 6);
    let width = lane_w * capped_span as f32 + px(8.0);
    let stroke = px(1.75);

    canvas(
        |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window, _| {
            let x = |at: usize| bounds.origin.x + px(4.0) + lane_w * (at.min(5) as f32 + 0.5);
            let top = bounds.origin.y;
            let middle = bounds.origin.y + height / 2.0;
            let bottom = bounds.origin.y + height;

            for piece in &row.strokes {
                let color = palette[piece.from.max(piece.to) % palette.len()];
                let mut path = PathBuilder::stroke(stroke);
                match piece.half {
                    Half::Top => {
                        let start = point(x(piece.from), top);
                        let end = point(x(piece.to), middle);
                        path.move_to(start);
                        if piece.from == piece.to {
                            path.line_to(end);
                        } else {
                            let mid_y = top + (middle - top) * 0.55;
                            path.cubic_bezier_to(end, point(start.x, mid_y), point(end.x, mid_y));
                        }
                    }
                    Half::Bottom => {
                        let start = point(x(piece.from), middle);
                        let end = point(x(piece.to), bottom);
                        path.move_to(start);
                        if piece.from == piece.to {
                            path.line_to(end);
                        } else {
                            let mid_y = middle + (bottom - middle) * 0.45;
                            path.cubic_bezier_to(end, point(start.x, mid_y), point(end.x, mid_y));
                        }
                    }
                    Half::Through => {
                        path.move_to(point(x(piece.from), top));
                        path.line_to(point(x(piece.to), bottom));
                    }
                }
                if let Ok(built) = path.build() {
                    window.paint_path(built, color);
                }
            }

            let center = point(x(row.lane), middle);
            let node_color = palette[row.lane % palette.len()];
            let dot = if is_merge { px(9.5) } else { px(7.5) };
            window.paint_quad(
                gpui::fill(
                    Bounds::new(center - point(dot / 2.0, dot / 2.0), size(dot, dot)),
                    node_color,
                )
                .corner_radii(dot / 2.0),
            );
            if is_merge {
                let inner = px(4.5);
                window.paint_quad(
                    gpui::fill(
                        Bounds::new(center - point(inner / 2.0, inner / 2.0), size(inner, inner)),
                        surface_bg,
                    )
                    .corner_radii(inner / 2.0),
                );
            }
        },
    )
    .flex_none()
    .w(width)
    .h(height)
    .into_any_element()
}

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let mode = cx.theme().mode();
    let rows = s
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.history.as_slice())
        .unwrap_or(&[]);
    let mut branches_by_oid: HashMap<&str, Vec<&BranchSummary>> = HashMap::new();
    if let Some(ctx) = s.snapshot.as_ref().and_then(|snap| snap.context.as_ref()) {
        for b in &ctx.branches {
            if let Some(oid) = b.oid.as_deref() {
                branches_by_oid.entry(oid).or_default().push(b);
            }
        }
    }
    let visible = visible_history(rows, &s.history_query, s.history_filter);
    let graph_rows = compute_graph_rows(&visible);
    let max_lanes = graph_rows
        .iter()
        .map(|r| r.width)
        .max()
        .unwrap_or(1)
        .clamp(1, 6);
    let graph_col_w = px(14.0 * max_lanes as f32 + 8.0);

    let selected_index = if visible.iter().any(|(i, _)| *i == s.history_selected) {
        Some(s.history_selected)
    } else {
        visible.first().map(|(i, _)| *i)
    };
    let selected_view = selected_index.and_then(|index| {
        visible
            .iter()
            .find(|(i, _)| *i == index)
            .map(|(_, view)| view.clone())
    });

    let degraded_banner = s.snapshot.as_ref().and_then(|snap| {
        if !snap.history_state.is_available() && !matches!(snap.history_state, SourceState::Absent)
        {
            let detail = snap
                .history_error
                .as_deref()
                .or_else(|| snap.history_state.hint())
                .unwrap_or("History source is currently unavailable.");
            Some((
                format!(
                    "History is {}: {}",
                    display_source_state(&snap.history_state),
                    detail
                ),
                source_state_tone(&snap.history_state),
            ))
        } else {
            None
        }
    });

    let active_filter_key = match s.history_filter {
        1 => "human",
        2 => "agent",
        3 => "checkpoint",
        _ => "all",
    };

    let filter_bar = row()
        .w_full()
        .px_4()
        .py_2p5()
        .gap_3()
        .bg(p.surface)
        .border_b_1()
        .border_color(p.border)
        .child(title("History"))
        .child(
            SegmentedControl::new("history-attribution-filter", active_filter_key)
                .size(ControlSize::Sm)
                .segment("all", "All", None)
                .segment("human", "Human", None)
                .segment("agent", "Agent", None)
                .segment("checkpoint", "Checkpointed", None)
                .on_change(cx.listener(|s, value: &gpui::SharedString, _, cx| {
                    s.history_filter = match value.as_ref() {
                        "human" => 1,
                        "agent" => 2,
                        "checkpoint" => 3,
                        _ => 0,
                    };
                    cx.notify();
                })),
        )
        .child(div().flex_1())
        .child(
            div()
                .w(px(260.0))
                .flex_none()
                .child(SearchInput::new("history-search", &s.history_input).size(ControlSize::Sm)),
        );

    let count_summary = if rows.len() == visible.len() {
        format!("{} commit(s)", rows.len())
    } else {
        format!("{} of {} commit(s)", visible.len(), rows.len())
    };
    let agent_count = rows.iter().filter(|r| r.sessions > 0).count();
    let count_right = if agent_count > 0 {
        format!("{agent_count} agent-linked")
    } else {
        "Local commits".to_string()
    };

    let commit_list = column()
        .size_full()
        .gap_0()
        .bg(p.surface)
        .child(list_meta_bar(count_summary, count_right, p))
        .child(
            row()
                .w_full()
                .h(px(30.0))
                .px_3()
                .gap_2()
                .bg(p.bg)
                .border_b_1()
                .border_color(p.border)
                .child(label("Graph", p).w(graph_col_w).flex_none())
                .child(label("Commit", p).flex_1().min_w(px(0.0)))
                .child(label("Author", p).w(px(152.0)).flex_none())
                .child(label("Provenance", p).w(px(82.0)).flex_none())
                .child(label("SHA", p).w(px(108.0)).flex_none()),
        )
        .child(
            column()
                .id("commit-list")
                .gap_0()
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .when(visible.is_empty(), |list| {
                    list.child(empty_state(
                        IconName::History,
                        empty_heading(s),
                        empty_detail(s),
                        p,
                    ))
                })
                .children(visible.iter().zip(graph_rows).map(|((i, c), graph_row)| {
                    let index = *i;
                    let oid = c.oid.clone();
                    let selected = selected_index == Some(index);
                    let row_bg = if selected { p.selection } else { p.surface };
                    let has_agent = c.sessions > 0 || c.checkpoints > 0;
                    let dot_color = agent_dot_color(&c.author, mode, p);
                    let row_branches: Vec<(&str, bool)> = branches_by_oid
                        .get(c.oid.as_str())
                        .map(|list| {
                            list.iter()
                                .map(|b| (b.name.as_str(), b.is_current))
                                .collect()
                        })
                        .unwrap_or_default();
                    let extra_branches = row_branches.len().saturating_sub(2);

                    rail_row(("commit", index), selected, None, p)
                        .h(px(44.0))
                        .on_click(cx.listener(move |s, _, _, cx| {
                            s.history_selected = index;
                            s.history_selected_oid = Some(oid.clone());
                            cx.notify();
                        }))
                        .child(
                            row()
                                .flex_1()
                                .min_w(px(0.0))
                                .h_full()
                                .px_3()
                                .gap_2()
                                .child(graph_cell(graph_row, max_lanes, c.merge, row_bg, p.chart))
                                .child(
                                    row()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap_2()
                                        .children(row_branches.iter().take(2).map(
                                            |(name, is_current)| {
                                                branch_ref_pill(name, *is_current, p)
                                            },
                                        ))
                                        .when(extra_branches > 0, |r| {
                                            r.child(tone_badge(
                                                format!("+{extra_branches}"),
                                                SemanticTone::Neutral,
                                                p,
                                            ))
                                        })
                                        .when(!c.branch_label.is_empty(), |r| {
                                            r.child(tone_badge(
                                                c.branch_label.clone(),
                                                SemanticTone::Accent,
                                                p,
                                            ))
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .text_size(px(13.0))
                                                .font_weight(if selected {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(p.fg)
                                                .truncate()
                                                .child(c.subject.clone()),
                                        )
                                        .when_some(c.gpg_signature.as_ref(), |r, sig| {
                                            r.child(gpg_badge(("history-gpg", index), sig, p))
                                        }),
                                )
                                .child(
                                    row()
                                        .w(px(152.0))
                                        .flex_none()
                                        .gap_1p5()
                                        .when(has_agent, |r| {
                                            r.child(
                                                div()
                                                    .size(px(6.0))
                                                    .rounded(px(2.0))
                                                    .bg(dot_color)
                                                    .flex_none(),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .text_size(px(12.0))
                                                .text_color(p.fg_muted)
                                                .truncate()
                                                .child(c.author.clone()),
                                        ),
                                )
                                .child(div().w(px(82.0)).flex_none().flex().items_center().child(
                                    if has_agent {
                                        mono(format!("{}s · {}c", c.sessions, c.checkpoints))
                                            .text_color(p.accent)
                                    } else {
                                        muted("Manual", p)
                                    },
                                ))
                                .child(
                                    row()
                                        .w(px(108.0))
                                        .flex_none()
                                        .justify_between()
                                        .child(mono(&c.short).text_color(p.fg))
                                        .child(muted(&c.age, p)),
                                ),
                        )
                })),
        );

    let inspector = render_inspector(s, selected_view.as_ref(), &branches_by_oid, cx, p);

    column()
        .size_full()
        .gap_0()
        .when_some(degraded_banner, |root, (msg, tone)| {
            root.child(alert_banner(msg, tone, None, p))
        })
        .child(filter_bar)
        .child(
            div().flex_1().min_h(px(0.0)).overflow_hidden().child(
                SplitPane::new("history-split", Axis::Horizontal, px(340.0))
                    .pane(commit_list)
                    .pane(inspector)
                    .sizes(&[0.62, 0.38]),
            ),
        )
        .into_any_element()
}

fn branch_ref_pill(name: &str, is_current: bool, p: &Palette) -> gpui::Div {
    let tone = if is_current {
        SemanticTone::Accent
    } else if name == "main" || name == "master" {
        SemanticTone::Success
    } else {
        SemanticTone::Neutral
    };
    let label_text = if is_current {
        format!("HEAD · {name}")
    } else {
        name.to_string()
    };
    row()
        .flex_none()
        .max_w(px(176.0))
        .gap_1()
        .px_1p5()
        .py_0()
        .rounded(px(4.0))
        .bg(tone.bg(p))
        .border_1()
        .border_color(tone.fg(p).opacity(0.4))
        .child(
            Icon::new(IconName::GitBranch)
                .size(IconSize::Xs)
                .color(tone.fg(p)),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone.fg(p))
                .truncate()
                .child(label_text),
        )
}

fn render_inspector(
    s: &Desktop,
    selected_view: Option<&RowView>,
    branches_by_oid: &HashMap<&str, Vec<&BranchSummary>>,
    cx: &Context<Desktop>,
    p: &Palette,
) -> gpui::Div {
    let Some(c) = selected_view else {
        return column().size_full().bg(p.surface).child(empty_state(
            IconName::GitCommitHorizontal,
            empty_heading(s),
            empty_detail(s),
            p,
        ));
    };

    let commit_branches: Vec<(&str, bool)> = branches_by_oid
        .get(c.oid.as_str())
        .map(|list| {
            list.iter()
                .map(|b| (b.name.as_str(), b.is_current))
                .collect()
        })
        .unwrap_or_default();

    let linked_sessions: Vec<&SessionRow> = s
        .snapshot
        .as_ref()
        .map(|snap| {
            snap.sessions
                .iter()
                .filter(|sess| {
                    sess.commits
                        .iter()
                        .any(|sha| sha == &c.short || c.oid.starts_with(sha.as_str()))
                })
                .collect()
        })
        .unwrap_or_default();

    let tab_key = if s.history_tab == 1 {
        "raw"
    } else {
        "provenance"
    };
    let entity = cx.entity();

    column()
        .size_full()
        .gap_0()
        .bg(p.surface)
        .child(
            column()
                .flex_none()
                .px_5()
                .pt_4()
                .pb_0()
                .gap_3()
                .border_b_1()
                .border_color(p.border)
                .child(
                    row()
                        .flex_wrap()
                        .gap_2()
                        .child(mono(&c.short).text_color(p.accent))
                        .child(CopyButton::new("copy-commit-oid", c.oid.clone()))
                        .children(
                            commit_branches
                                .iter()
                                .map(|(name, is_current)| branch_ref_pill(name, *is_current, p)),
                        )
                        .when_some(c.gpg_signature.as_ref(), |r, sig| {
                            r.child(gpg_badge(
                                gpui::SharedString::from(format!("inspector-gpg-{}", c.short)),
                                sig,
                                p,
                            ))
                        })
                        .when(c.merge, |r| {
                            r.child(tone_badge("Merge commit", SemanticTone::Accent, p))
                        })
                        .child(div().flex_1())
                        .child(muted(format_utc(c.timestamp), p)),
                )
                .child(title(c.subject.clone()).text_color(p.fg))
                .child(
                    row()
                        .flex_wrap()
                        .gap_5()
                        .child(meta_cell("Author", c.author.clone(), false, p))
                        .child(meta_cell(
                            "Linked sessions",
                            c.sessions.to_string(),
                            true,
                            p,
                        ))
                        .child(meta_cell("Checkpoints", c.checkpoints.to_string(), true, p)),
                )
                .child(
                    Tabs::new(
                        "history-inspector-tabs",
                        [
                            Choice::new("provenance", "Provenance"),
                            Choice::new("raw", "Raw metadata"),
                        ],
                        tab_key,
                    )
                    .on_change(move |value, _, cx| {
                        entity.update(cx, |s, cx| {
                            s.history_tab = usize::from(value.as_ref() == "raw");
                            cx.notify();
                        });
                    }),
                ),
        )
        .child(
            column()
                .id("creation-inspector")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .p_5()
                .gap_4()
                .children(if s.history_tab == 1 {
                    raw_tab(c, p)
                } else {
                    provenance_tab(c, &linked_sessions, cx, p)
                }),
        )
}

fn provenance_tab(
    c: &RowView,
    linked_sessions: &[&SessionRow],
    cx: &Context<Desktop>,
    p: &Palette,
) -> Vec<AnyElement> {
    let mut blocks: Vec<AnyElement> = Vec::new();

    if !c.body.is_empty() {
        blocks.push(
            column()
                .gap_1p5()
                .child(label("Message", p))
                .child(
                    div()
                        .max_w(px(640.0))
                        .text_size(px(13.0))
                        .text_color(p.fg_muted)
                        .child(c.body.clone()),
                )
                .into_any_element(),
        );
    }

    if !c.parent_oids.is_empty() {
        blocks.push(
            column()
                .gap_1p5()
                .child(label("Parents", p))
                .child(
                    row()
                        .flex_wrap()
                        .gap_2()
                        .children(c.parent_oids.iter().enumerate().map(|(i, parent)| {
                            let short: String = parent.chars().take(7).collect();
                            let target = parent.clone();
                            row()
                                .id(("parent-link", i))
                                .px_2()
                                .py_1()
                                .rounded(px(5.0))
                                .bg(p.sunken)
                                .border_1()
                                .border_color(p.border)
                                .cursor_pointer()
                                .hover(|v| v.border_color(p.accent))
                                .on_click(cx.listener(move |s, _, window, cx| {
                                    s.open_commit(&target, window, cx);
                                }))
                                .child(
                                    Icon::new(IconName::GitCommitHorizontal)
                                        .size(IconSize::Xs)
                                        .color(p.fg_muted),
                                )
                                .child(mono(short).text_color(p.fg))
                        })),
                )
                .into_any_element(),
        );
    }

    if c.sessions == 0 && linked_sessions.is_empty() {
        blocks.push(
            note(
                "Authored manually. No agent session or checkpoint is linked to this commit in the capture catalog.",
                p,
            )
            .into_any_element(),
        );
    } else {
        blocks.push(
            column()
                .gap_2()
                .child(subheading("Captured agent sessions"))
                .when(linked_sessions.is_empty(), |col| {
                    col.child(note(
                        format!(
                            "{} session(s) and {} checkpoint(s) are recorded for this commit, outside the current Sessions window slice.",
                            c.sessions, c.checkpoints
                        ),
                        p,
                    ))
                })
                .children(linked_sessions.iter().enumerate().map(|(i, sess)| {
                    let sess_id = sess.id.clone();
                    let sess_title = sess
                        .title
                        .clone()
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| {
                            let short = super::super::data::short_session_id(&sess.id);
                            format!("{} · {short}", sess.agent)
                        });
                    let mode = cx.theme().mode();
                    let dot = agent_dot_color(&sess.agent, mode, p);

                    column()
                        .id(("linked-session", i))
                        .p_3()
                        .gap_1p5()
                        .rounded(px(6.0))
                        .bg(p.bg)
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .hover(|v| v.border_color(p.accent))
                        .on_click(cx.listener(move |s, _, window, cx| {
                            s.open_session(&sess_id, window, cx);
                        }))
                        .child(
                            row()
                                .gap_2()
                                .child(div().size(px(7.0)).rounded(px(2.0)).bg(dot))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.fg)
                                        .truncate()
                                        .child(sess_title),
                                )
                                .child(
                                    Icon::new(IconName::ArrowUpRight)
                                        .size(IconSize::Xs)
                                        .color(p.fg_muted),
                                ),
                        )
                        .child(muted(
                            format!(
                                "{} · {} · {} checkpoint(s){}",
                                sess.agent,
                                sess.state,
                                sess.checkpoints,
                                sess.model
                                    .as_deref()
                                    .map(|m| format!(" · {m}"))
                                    .unwrap_or_default()
                            ),
                            p,
                        ))
                        .when(!sess.summary.is_empty(), |card| {
                            card.child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(p.fg_muted)
                                    .child(sess.summary.clone()),
                            )
                        })
                }))
                .into_any_element(),
        );
    }

    blocks.push(
        note(
            "Commit file diffs and inline hunks are read on the CLI today (`libra show <sha>`); the desktop inspector displays verified commit and capture metadata only.",
            p,
        )
        .into_any_element(),
    );
    blocks
}

fn raw_tab(c: &RowView, p: &Palette) -> Vec<AnyElement> {
    let parents = if c.parent_oids.is_empty() {
        "none (root commit)".to_string()
    } else {
        c.parent_oids.join("\nparent ")
    };
    let sig_line = c
        .gpg_signature
        .as_ref()
        .map(|sig| format!("\nsignature {}", sig.one_line_summary()))
        .unwrap_or_default();
    let full_msg = if c.body.is_empty() {
        c.subject.clone()
    } else {
        format!("{}\n\n{}", c.subject, c.body)
    };
    let raw = format!(
        "commit {}\nparent {}\nauthor {}\ndate {}{}\nsessions {}\ncheckpoints {}\n\n{}",
        c.oid,
        parents,
        c.author,
        format_utc(c.timestamp),
        sig_line,
        c.sessions,
        c.checkpoints,
        full_msg
    );
    vec![
        code_copyable("copy-raw-commit", raw, p).into_any_element(),
        code_copyable("copy-show-cmd", format!("libra show {}", c.short), p).into_any_element(),
    ]
}

fn empty_heading(s: &Desktop) -> &'static str {
    match s.snapshot.as_ref() {
        None => "Loading commit history…",
        Some(snap) if snap.history_error.is_some() => "History is unavailable",
        Some(snap) if !snap.state.is_available() => "No readable repository history",
        Some(snap) if snap.history.is_empty() => "No commits yet",
        _ => "No matching commits",
    }
}

fn empty_detail(s: &Desktop) -> String {
    match s.snapshot.as_ref() {
        None => "Reading commits from the local object store off the main thread.".to_string(),
        Some(snap) if snap.history_error.is_some() => snap
            .history_error
            .clone()
            .unwrap_or_else(|| "Retry refreshing the snapshot.".to_string()),
        Some(snap) if !snap.state.is_available() => snap
            .state
            .hint()
            .unwrap_or("Open a Libra repository to inspect commit history.")
            .to_string(),
        Some(snap) if snap.history.is_empty() => {
            format!(
                "Create your first commit with `libra commit` and press {} to refresh.",
                crate::desktop::shortcut_label("R")
            )
        }
        _ => "Clear the search box or switch the attribution filter back to All.".to_string(),
    }
}

fn format_utc(ts: usize) -> String {
    if ts == 0 {
        return "—".to_string();
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts as i64, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "—".to_string())
}

#[cfg(test)]
fn connector_between(visible: &[(usize, RowView)], position: usize) -> bool {
    let Some((_, current)) = visible.get(position) else {
        return false;
    };
    visible
        .iter()
        .take(position)
        .any(|(_, prev)| prev.parent_oids.iter().any(|parent| parent == &current.oid))
}

#[cfg(test)]
mod tests {
    use super::{
        super::super::data::HistoryRow, RowView, compute_graph_rows, connector_between,
        visible_history,
    };

    fn row(
        subject: &str,
        author: &str,
        short: &str,
        sessions: i64,
        checkpoints: i64,
    ) -> HistoryRow {
        HistoryRow {
            oid: format!("{short}0000000000000000000000000000000000"),
            short: short.to_string(),
            author: author.to_string(),
            subject: subject.to_string(),
            body: String::new(),
            gpg_signature: None,
            timestamp: 0,
            parents: 1,
            parent_oids: vec!["parent".to_string()],
            sessions,
            checkpoints,
        }
    }

    #[test]
    fn uid02_search_and_filter() {
        let rows = vec![
            row("Add limiter", "Claude Code", "9f2c4e1", 1, 0),
            row("Tighten config", "eli", "41be07a", 0, 0),
            row("feat(search): index", "Codex", "c07d5aa", 1, 2),
        ];
        let mut merged = row("merge branch", "eli", "deadbee", 0, 0);
        merged.parents = 2;
        let mut rows = rows;
        rows.push(merged);
        assert_eq!(visible_history(&rows, "  CODEX  ", 2).len(), 1);
        assert!(visible_history(&rows, "codex", 1).is_empty());
        assert_eq!(visible_history(&rows, "C07D5AA", 0)[0].1.short, "c07d5aa");
        assert_eq!(visible_history(&rows, "", 1).len(), 2);
        assert!(visible_history(&rows, "no matching record", 0).is_empty());
        assert_eq!(
            visible_history(&rows, "", 3)[0].1.short,
            "c07d5aa",
            "Has checkpoint keeps only checkpoint-linked rows"
        );
        assert_eq!(visible_history(&rows, "", 0).len(), 4);
        let merge_row = visible_history(&rows, "merge branch", 0);
        assert_eq!(merge_row[0].1.branch_label, "merge");

        let view = |oid: &str, parents: &[&str]| RowView {
            subject: oid.to_string(),
            body: String::new(),
            gpg_signature: None,
            author: String::new(),
            short: oid.to_string(),
            oid: oid.to_string(),
            parent_oids: parents.iter().map(|p| p.to_string()).collect(),
            timestamp: 0,
            age: String::new(),
            branch_label: String::new(),
            merge: parents.len() > 1,
            sessions: 0,
            checkpoints: 0,
        };
        let chain = vec![
            (0, view("m", &["a", "side"])),
            (1, view("x", &["elsewhere"])),
            (2, view("a", &["root"])),
        ];
        assert!(
            connector_between(&chain, 2),
            "an intervening row still links the non-adjacent merge parent"
        );
        assert!(
            !connector_between(&chain, 0),
            "no connector above the newest row"
        );
        assert!(
            !connector_between(&chain, 1),
            "an unrelated intervening row is not connected"
        );

        let graph = compute_graph_rows(&chain);
        assert_eq!(graph.len(), 3);
        assert!(graph[0].width >= 2, "merge commit opens a second lane");
    }
}
