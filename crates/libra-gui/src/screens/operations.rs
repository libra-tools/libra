//! Operation v2 audit log with Select filtering, hairline rows, and structured detail.
//!
//! Rows come from the real Operation v2 id snapshot read by the window worker;
//! paging slices that same snapshot so pages never repeat or lose a row.

use ely_gpui_component::{
    buttons::{Button, ButtonVariant, CopyButton},
    forms::{Choice, SearchInput, Select},
    layout::SplitPane,
    primitives::IconName,
    theme::{ControlSize, Palette},
};
use gpui::{
    AnyElement, Axis, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};

use super::super::{
    data::{OperationsRead, SourceState, filtered_page},
    desktop::Desktop,
    theme::{SemanticTone, display_source_state, source_state_tone},
    widgets::{
        alert_banner, column, empty_state, label, list_meta_bar, meta_cell, mono, muted, note,
        rail_row, row, title, tone_badge,
    },
};

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let empty = OperationsRead {
        state: SourceState::Stale,
        rows: Vec::new(),
        truncated: false,
    };
    let read = s
        .snapshot
        .as_ref()
        .map(|snapshot| &snapshot.operations)
        .unwrap_or(&empty);
    let (filtered, page_count) =
        filtered_page(&read.rows, &s.ops_command, &s.ops_query, s.ops_page);

    let degraded =
        (!read.state.is_available() && !matches!(read.state, SourceState::Absent)).then(|| {
            let detail = s
                .snapshot
                .as_ref()
                .and_then(|snap| snap.operations_error.as_deref())
                .or_else(|| read.state.hint())
                .unwrap_or("Retry refreshing the snapshot.");
            (
                format!(
                    "Operations source is {}: {}",
                    display_source_state(&read.state),
                    detail
                ),
                source_state_tone(&read.state),
            )
        });

    let mut command_choices = vec![Choice::new("", "All commands")];
    let mut seen = std::collections::HashSet::new();
    for item in &read.rows {
        if seen.insert(item.command_name.clone()) {
            command_choices.push(Choice::new(
                item.command_name.clone(),
                item.command_name.clone(),
            ));
        }
    }

    let last_page = page_count.saturating_sub(1);
    let selected_idx = if s.ops_selected < filtered.len() {
        s.ops_selected
    } else {
        0
    };
    let selected = filtered.get(selected_idx).copied();

    let count_left = if matches!(read.state, SourceState::Absent) {
        "No operations recorded".to_string()
    } else {
        format!(
            "{} operation(s){}",
            read.rows.len(),
            if read.truncated {
                " · capped at 50k"
            } else {
                ""
            }
        )
    };
    let page_right = format!("Page {} / {}", s.ops_page + 1, page_count.max(1));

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
                .child(title("Operations"))
                .child(SearchInput::new("ops-search", &s.ops_input).size(ControlSize::Sm))
                .child(
                    Select::new("op-command-select", command_choices)
                        .size(ControlSize::Sm)
                        .label("Filter by command")
                        .selected(SharedString::from(s.ops_command.clone()))
                        .on_change(cx.listener(|s, value: &SharedString, _, cx| {
                            s.ops_command = value.to_string();
                            s.ops_page = 0;
                            s.ops_selected = 0;
                            cx.notify();
                        })),
                ),
        )
        .child(list_meta_bar(count_left, page_right, p))
        .child(
            column()
                .id("op-list")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .gap_0()
                .when(filtered.is_empty(), |list| {
                    list.child(empty_state(
                        IconName::Activity,
                        if read.rows.is_empty() {
                            "No operations recorded yet"
                        } else {
                            "No matching operations"
                        },
                        if read.rows.is_empty() {
                            "Libra records each repository write in the Operation v2 journal."
                        } else {
                            "Clear the filter or choose All commands."
                        },
                        p,
                    ))
                })
                .children(filtered.iter().enumerate().map(|(i, op)| {
                    let active = selected_idx == i;
                    let status_tone = op_status_tone(&op.status);
                    rail_row(
                        ("op", i),
                        active,
                        (status_tone == SemanticTone::Danger).then_some(SemanticTone::Danger),
                        p,
                    )
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.ops_selected = i;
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
                                            .size(px(6.0))
                                            .rounded_full()
                                            .bg(status_tone.fg(p))
                                            .flex_none(),
                                    )
                                    .child(
                                        mono(format!("libra {}", op.command_name))
                                            .text_color(p.fg)
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .truncate(),
                                    )
                                    .child(muted(clock(op.end_ts), p).flex_none()),
                            )
                            .child(
                                row()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .text_size(px(12.0))
                                            .text_color(p.fg_muted)
                                            .truncate()
                                            .child(truncate_summary(&op.description)),
                                    )
                                    .child(mono(short_id(&op.op_id)).text_color(p.fg_subtle)),
                            ),
                    )
                })),
        )
        .when(page_count > 1, |pane| {
            pane.child(
                row()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(p.border)
                    .bg(p.bg)
                    .child(
                        Button::new("op-prev", "Previous")
                            .size(ControlSize::Sm)
                            .variant(ButtonVariant::Ghost)
                            .disabled(s.ops_page == 0)
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.ops_page = s.ops_page.saturating_sub(1);
                                s.ops_selected = 0;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(muted(format!("{} / {}", s.ops_page + 1, page_count), p))
                    .child(div().flex_1())
                    .child(
                        Button::new("op-next", "Next")
                            .size(ControlSize::Sm)
                            .variant(ButtonVariant::Ghost)
                            .disabled(s.ops_page >= last_page)
                            .on_click(cx.listener(move |s, _, _, cx| {
                                s.ops_page = (s.ops_page + 1).min(last_page);
                                s.ops_selected = 0;
                                cx.notify();
                            })),
                    ),
            )
        });

    let detail_pane = column()
        .id("op-detail")
        .size_full()
        .overflow_y_scroll()
        .p_6()
        .gap_5()
        .bg(p.surface)
        .when_some(selected.cloned(), |body, op| {
            let status_tone = op_status_tone(&op.status);
            let actor = if op.actor.is_empty() {
                "Unknown".to_string()
            } else {
                op.actor.clone()
            };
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
                                    .child(tone_badge(op.status.clone(), status_tone, p))
                                    .child(mono(op.op_id.clone()).text_color(p.fg_muted))
                                    .child(CopyButton::new("copy-op-id", op.op_id.clone())),
                            )
                            .child(title(format!("libra {}", op.command_name))),
                    )
                    .child(div().h_px().bg(p.border))
                    .child(
                        row()
                            .flex_wrap()
                            .gap_6()
                            .child(meta_cell("Timestamp", clock(op.end_ts), true, p))
                            .child(meta_cell("Actor", actor, false, p))
                            .child(meta_cell("View", short_id(&op.view_id), true, p)),
                    )
                    .child(column().gap_2().child(label("Redacted summary", p)).child(
                        if op.description.trim().is_empty() {
                            note("No summary recorded for this operation.", p)
                        } else {
                            note(op.description.clone(), p)
                        },
                    )),
            )
        })
        .when(selected.is_none(), |body| {
            body.child(empty_state(
                IconName::Activity,
                "Select an operation",
                "Choose any entry from the operation log to inspect its metadata and summary.",
                p,
            ))
        });

    column()
        .size_full()
        .gap_0()
        .when_some(degraded, |root, (msg, tone)| {
            root.child(alert_banner(msg, tone, None, p))
        })
        .child(
            div().flex_1().min_h(px(0.0)).overflow_hidden().child(
                SplitPane::new("operations-split", Axis::Horizontal, px(280.0))
                    .pane(list_pane)
                    .pane(detail_pane)
                    .sizes(&[0.34, 0.66]),
            ),
        )
        .into_any_element()
}

fn op_status_tone(status: &str) -> SemanticTone {
    match status.to_ascii_lowercase().as_str() {
        "completed" | "committed" | "ok" | "success" => SemanticTone::Success,
        "failed" | "aborted" | "error" => SemanticTone::Danger,
        "running" | "in_progress" | "pending" => SemanticTone::Warning,
        _ => SemanticTone::Neutral,
    }
}

fn clock(end_ts: Option<i64>) -> String {
    end_ts
        .and_then(|value| chrono::DateTime::<chrono::Utc>::from_timestamp(value, 0))
        .map(|value| value.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn truncate_summary(summary: &str) -> String {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return "No summary".to_string();
    }
    trimmed.chars().take(90).collect()
}

fn short_id(value: &str) -> String {
    let short: String = value.chars().take(8).collect();
    if short.is_empty() {
        "—".to_string()
    } else {
        short
    }
}
