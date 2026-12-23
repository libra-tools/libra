//! Memory episodes projection with stale fail-closed guidance and 68ch reading canvas.
//!
//! Rows come from the bounded, read-only memory projection read by the window
//! worker; a stale projection shows zero rows with a copyable rebuild command.

use ely_gpui_component::{
    buttons::CopyButton,
    forms::{Choice, SearchInput, Select},
    layout::SplitPane,
    primitives::IconName,
    theme::{ControlSize, Palette},
};
use gpui::{
    AnyElement, Axis, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};

use super::super::{
    data::{MemoryRead, SourceState, memory_matches_filter},
    desktop::Desktop,
    theme::{SemanticTone, display_source_state, source_state_tone},
    widgets::{
        alert_banner, column, empty_state, label, list_meta_bar, meta_cell, mono, muted, note,
        rail_row, row, title, tone_badge,
    },
};

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let empty = MemoryRead {
        state: SourceState::Stale,
        rows: Vec::new(),
    };
    let read = s
        .snapshot
        .as_ref()
        .map(|snapshot| &snapshot.memory)
        .unwrap_or(&empty);
    let filtered: Vec<_> = read
        .rows
        .iter()
        .filter(|row| memory_matches_filter(row, &s.memory_source, &s.memory_query))
        .collect();

    let mut sources = vec![Choice::new("", "All sources")];
    let mut seen = std::collections::HashSet::new();
    for item in &read.rows {
        if seen.insert(item.source_kind.clone()) {
            sources.push(Choice::new(
                item.source_kind.clone(),
                item.source_kind.clone(),
            ));
        }
    }

    let selected_idx = if s.memory_selected < filtered.len() {
        s.memory_selected
    } else {
        0
    };
    let selected = filtered.get(selected_idx).copied();

    let degraded = match &read.state {
        SourceState::Available | SourceState::Absent => None,
        SourceState::Stale => Some((
            "Memory projection is stale; showing zero rows until rebuilt.".to_string(),
            SemanticTone::Warning,
            Some(("copy-memory-rebuild", "libra memory rebuild")),
        )),
        other => {
            let detail = s
                .snapshot
                .as_ref()
                .and_then(|snap| snap.memory_error.as_deref())
                .or_else(|| other.hint())
                .unwrap_or("Retry refreshing the snapshot.");
            Some((
                format!(
                    "Memory source is {}: {}",
                    display_source_state(other),
                    detail
                ),
                source_state_tone(other),
                None,
            ))
        }
    };

    let count_left = if matches!(read.state, SourceState::Absent) {
        "No memory projection".to_string()
    } else if filtered.len() == read.rows.len() {
        format!("{} episode(s)", read.rows.len())
    } else {
        format!("{} of {} episode(s)", filtered.len(), read.rows.len())
    };

    let list_pane = column()
        .size_full()
        .gap_0()
        .bg(p.surface)
        .child(
            column()
                .flex_none()
                .p_3()
                .gap_2()
                .border_b_1()
                .border_color(p.border)
                .child(title("Memory"))
                .child(SearchInput::new("memory-search", &s.memory_input).size(ControlSize::Sm))
                .child(
                    Select::new("memory-source-select", sources)
                        .size(ControlSize::Sm)
                        .label("Filter by source")
                        .selected(SharedString::from(s.memory_source.clone()))
                        .on_change(cx.listener(|s, value: &SharedString, _, cx| {
                            s.memory_source = value.to_string();
                            s.memory_selected = 0;
                            cx.notify();
                        })),
                ),
        )
        .child(list_meta_bar(count_left, "Bounded ≤ 200", p))
        .child(
            column()
                .id("memory-list")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .gap_0()
                .when(filtered.is_empty(), |list| {
                    list.child(empty_state(
                        IconName::Database,
                        match read.state {
                            SourceState::Stale => "Projection needs rebuild",
                            SourceState::Absent => "No memory projection yet",
                            _ => "No matching episodes",
                        },
                        match read.state {
                            SourceState::Stale => format!(
                                "Run `libra memory rebuild` and press {} to refresh the window.",
                                crate::desktop::shortcut_label("R")
                            ),
                            SourceState::Absent => {
                                "Build the deterministic development-history projection with `libra memory rebuild`."
                                    .to_string()
                            }
                            _ => "Clear the search query or switch back to All sources.".to_string(),
                        },
                        p,
                    ))
                })
                .children(filtered.iter().enumerate().map(|(index, entry)| {
                    let active = selected_idx == index;
                    rail_row(("memory", index), active, None, p)
                        .on_click(cx.listener(move |s, _, _, cx| {
                            s.memory_selected = index;
                            cx.notify();
                        }))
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
                                                .child(entry.title.clone()),
                                        )
                                        .child(muted(clock(entry.ended_at), p).flex_none()),
                                )
                                .child(
                                    row()
                                        .gap_2()
                                        .child(mono(&entry.source_kind).text_color(p.accent))
                                        .child(muted(
                                            format!(
                                                "{} evidence · {} paths",
                                                entry.evidence_count, entry.path_count
                                            ),
                                            p,
                                        ))
                                        .child(div().flex_1())
                                        .child(mono(short_id(&entry.episode_id)).text_color(p.fg_subtle)),
                                ),
                        )
                })),
        );

    let detail_pane = column()
        .id("memory-detail")
        .size_full()
        .overflow_y_scroll()
        .p_6()
        .gap_5()
        .bg(p.surface)
        .when_some(selected.cloned(), |body, entry| {
            let actor = entry.actor.unwrap_or_else(|| "Unknown".to_string());
            body.child(
                column()
                    .max_w(px(680.0))
                    .gap_4()
                    .child(
                        column()
                            .gap_2()
                            .child(
                                row()
                                    .gap_2()
                                    .child(tone_badge(
                                        entry.source_kind.clone(),
                                        SemanticTone::Accent,
                                        p,
                                    ))
                                    .child(mono(entry.episode_id.clone()).text_color(p.fg_muted))
                                    .child(CopyButton::new(
                                        "copy-episode-id",
                                        entry.episode_id.clone(),
                                    )),
                            )
                            .child(title(entry.title.clone())),
                    )
                    .child(div().h_px().bg(p.border))
                    .child(
                        row()
                            .flex_wrap()
                            .gap_6()
                            .child(meta_cell("Outcome", entry.outcome.clone(), false, p))
                            .child(meta_cell("Actor", actor, false, p))
                            .child(meta_cell(
                                "Evidence",
                                entry.evidence_count.to_string(),
                                true,
                                p,
                            ))
                            .child(meta_cell("Paths", entry.path_count.to_string(), true, p))
                            .child(meta_cell("Ended", clock(entry.ended_at), true, p)),
                    )
                    .child(column().gap_2().child(label("Episode summary", p)).child(
                        if entry.body.trim().is_empty() {
                            note("No episode body recorded.", p)
                        } else {
                            div()
                                .text_size(px(13.0))
                                .line_height(px(20.0))
                                .text_color(p.fg)
                                .child(entry.body.clone())
                        },
                    )),
            )
        })
        .when(selected.is_none(), |body| {
            body.child(empty_state(
                IconName::Database,
                "Select a memory episode",
                "Episodes summarize verified commits, operations, and captured sessions.",
                p,
            ))
        });

    column()
        .size_full()
        .gap_0()
        .when_some(degraded, |root, (msg, tone, copy)| {
            root.child(alert_banner(msg, tone, copy, p))
        })
        .child(
            div().flex_1().min_h(px(0.0)).overflow_hidden().child(
                SplitPane::new("memory-split", Axis::Horizontal, px(280.0))
                    .pane(list_pane)
                    .pane(detail_pane)
                    .sizes(&[0.34, 0.66]),
            ),
        )
        .into_any_element()
}

fn clock(ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
        .map(|value| value.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}
