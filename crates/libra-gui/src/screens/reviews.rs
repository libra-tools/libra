//! Multi-reviewer runs console with unified SplitPane layout and item-level fault isolation.
//!
//! Rows come from item-level bounded reads of real run directories; corrupt,
//! oversized or unknown-kind runs stay visible with semantic left rails.

use ely_gpui_component::{
    buttons::CopyButton,
    forms::SearchInput,
    layout::SplitPane,
    primitives::IconName,
    theme::{ControlSize, Palette},
};
use gpui::{
    AnyElement, Axis, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};

use super::super::{
    data::{RUN_ROWS_PER_KIND, RunsRead, SourceState, runs_matches_filter, visible_on},
    desktop::Desktop,
    theme::{SemanticTone, display_source_state, source_state_tone},
    widgets::{
        alert_banner, column, empty_state, label, list_meta_bar, meta_cell, mono, muted, note,
        rail_row, row, title, tone_badge,
    },
};

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    render_runs_console(
        s,
        cx,
        p,
        RunConsoleConfig {
            kind: "review",
            heading: "Reviews",
            id_prefix: "review",
            empty_label: "No review runs recorded yet",
            empty_hint: "Run `libra review` to capture multi-reviewer findings and conclusions.",
            actors_label: "Reviewers",
            selected: s.review_selected,
        },
    )
}

pub(crate) struct RunConsoleConfig {
    pub kind: &'static str,
    pub heading: &'static str,
    pub id_prefix: &'static str,
    pub empty_label: &'static str,
    pub empty_hint: &'static str,
    pub actors_label: &'static str,
    pub selected: usize,
}

pub(crate) fn render_runs_console(
    s: &Desktop,
    cx: &Context<Desktop>,
    p: &Palette,
    cfg: RunConsoleConfig,
) -> AnyElement {
    let empty = RunsRead {
        state: SourceState::Stale,
        rows: Vec::new(),
        truncated: false,
    };
    let read = s
        .snapshot
        .as_ref()
        .map(|snapshot| &snapshot.runs)
        .unwrap_or(&empty);
    let filtered: Vec<_> = read
        .rows
        .iter()
        .filter(|run| visible_on(run, cfg.kind) && runs_matches_filter(run, "", &s.runs_query))
        .collect();

    let selected_idx = if cfg.selected < filtered.len() {
        cfg.selected
    } else {
        0
    };
    let selected = filtered.get(selected_idx).copied();

    let degraded =
        (!read.state.is_available() && !matches!(read.state, SourceState::Absent)).then(|| {
            let detail = s
                .snapshot
                .as_ref()
                .and_then(|snap| snap.runs_error.as_deref())
                .or_else(|| read.state.hint())
                .unwrap_or("Retry refreshing the snapshot.");
            (
                format!(
                    "Runs source is {}: {}",
                    display_source_state(&read.state),
                    detail
                ),
                source_state_tone(&read.state),
            )
        });

    let count_left = format!(
        "{} run(s){}",
        filtered.len(),
        if read.truncated {
            " · truncated subset"
        } else {
            ""
        }
    );
    let count_right = format!("Newest {RUN_ROWS_PER_KIND} / kind");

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
                .child(title(cfg.heading))
                .child(
                    SearchInput::new(
                        gpui::SharedString::from(format!("{}-search", cfg.id_prefix)),
                        &s.runs_input,
                    )
                    .size(ControlSize::Sm),
                ),
        )
        .child(list_meta_bar(count_left, count_right, p))
        .child(
            column()
                .id(gpui::SharedString::from(format!(
                    "{}-runs-list",
                    cfg.id_prefix
                )))
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .gap_0()
                .when(filtered.is_empty(), |list| {
                    list.child(empty_state(
                        if cfg.kind == "review" {
                            IconName::ListChecks
                        } else {
                            IconName::Compass
                        },
                        if s.runs_query.trim().is_empty() {
                            cfg.empty_label
                        } else {
                            "No matching runs"
                        },
                        if s.runs_query.trim().is_empty() {
                            cfg.empty_hint
                        } else {
                            "Clear the search query to inspect all captured runs."
                        },
                        p,
                    ))
                })
                .children(filtered.iter().enumerate().map(|(index, run)| {
                    let active = selected_idx == index;
                    let item_tone = run_item_tone(&run.item_state, &run.status);
                    let faulty = run.item_state != "available";
                    let is_review = cfg.kind == "review";

                    rail_row(
                        (cfg.id_prefix, index),
                        active,
                        faulty.then_some(item_tone),
                        p,
                    )
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if is_review {
                            s.review_selected = index;
                        } else {
                            s.investigate_selected = index;
                        }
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
                                            .bg(item_tone.fg(p))
                                            .flex_none(),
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
                                            .child(if run.summary.is_empty() {
                                                "Run summary unavailable".to_string()
                                            } else {
                                                run.summary.clone()
                                            }),
                                    )
                                    .child(muted(clock(run.started_at), p).flex_none()),
                            )
                            .child(
                                row()
                                    .gap_2()
                                    .child(mono(short_id(&run.run_id)).text_color(p.fg_muted))
                                    .child(muted(run.status.clone(), p))
                                    .when(faulty, |r| {
                                        r.child(tone_badge(run.item_state.clone(), item_tone, p))
                                    }),
                            ),
                    )
                })),
        );

    let detail_pane = column()
        .id(gpui::SharedString::from(format!("{}-detail", cfg.id_prefix)))
        .size_full()
        .overflow_y_scroll()
        .p_6()
        .gap_5()
        .bg(p.surface)
        .when_some(selected.cloned(), |body, run| {
            let item_tone = run_item_tone(&run.item_state, &run.status);
            let rounds_text = match run.rounds {
                Some(rounds) => format!("{rounds}"),
                None => "Not recorded".to_string(),
            };
            let conclusion_text = match run.conclusion_state.as_str() {
                "recorded" => run.conclusion.clone(),
                "oversized" => "Conclusion exceeds the bounded read limit and is not shown inline.".to_string(),
                "unavailable" => "Conclusion file is unreadable or missing.".to_string(),
                _ => "No conclusion recorded for this run.".to_string(),
            };
            let conclusion_recorded = run.conclusion_state == "recorded";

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
                                    .child(tone_badge(run.status.clone(), item_tone, p))
                                    .when(run.item_state != "available", |r| {
                                        r.child(tone_badge(run.item_state.clone(), item_tone, p))
                                    })
                                    .child(mono(run.run_id.clone()).text_color(p.fg_muted))
                                    .child(CopyButton::new(
                                        gpui::SharedString::from(format!("copy-{}-id", cfg.id_prefix)),
                                        run.run_id.clone(),
                                    )),
                            )
                            .child(title(if run.summary.is_empty() {
                                "Run summary unavailable".to_string()
                            } else {
                                run.summary.clone()
                            })),
                    )
                    .when(run.item_state != "available", |col| {
                        col.child(note(
                            format!(
                                "Item-level isolation: this run directory was classified as `{}` and does not affect other rows.",
                                run.item_state
                            ),
                            p,
                        ))
                    })
                    .child(div().h_px().bg(p.border))
                    .child(
                        row()
                            .flex_wrap()
                            .gap_6()
                            .child(meta_cell("Kind", run.kind.clone(), true, p))
                            .child(meta_cell("Started", clock(run.started_at), true, p))
                            .child(meta_cell("Rounds", rounds_text, true, p))
                            .child(meta_cell("Item state", run.item_state.clone(), false, p)),
                    )
                    .child(
                        column()
                            .gap_2()
                            .child(label("Conclusion", p))
                            .child(if conclusion_recorded {
                                div()
                                    .text_size(px(13.0))
                                    .line_height(px(20.0))
                                    .text_color(p.fg)
                                    .child(conclusion_text)
                            } else {
                                note(conclusion_text, p)
                            }),
                    )
                    .child(
                        column()
                            .gap_1p5()
                            .child(label(cfg.actors_label, p))
                            .child(if run.reviewers.is_empty() {
                                muted("None recorded", p)
                            } else {
                                div()
                                    .text_size(px(13.0))
                                    .text_color(p.fg)
                                    .child(run.reviewers.join(", "))
                            }),
                    ),
            )
        })
        .when(selected.is_none(), |body| {
            body.child(empty_state(
                if cfg.kind == "review" {
                    IconName::ListChecks
                } else {
                    IconName::Compass
                },
                "Select a run",
                "Inspect bounded run metadata, participating agents, and recorded conclusions.",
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
                SplitPane::new(
                    gpui::SharedString::from(format!("{}-split", cfg.id_prefix)),
                    Axis::Horizontal,
                    px(280.0),
                )
                .pane(list_pane)
                .pane(detail_pane)
                .sizes(&[0.34, 0.66]),
            ),
        )
        .into_any_element()
}

fn run_item_tone(item_state: &str, status: &str) -> SemanticTone {
    if item_state != "available" {
        return match item_state {
            "corrupt" | "malformed" | "unreadable" => SemanticTone::Danger,
            _ => SemanticTone::Warning,
        };
    }
    match status.to_ascii_lowercase().as_str() {
        "completed" | "passed" | "approved" | "done" | "ok" => SemanticTone::Success,
        "failed" | "error" | "aborted" | "rejected" => SemanticTone::Danger,
        "running" | "in_progress" | "pending" => SemanticTone::Warning,
        _ => SemanticTone::Accent,
    }
}

fn clock(ts: i64) -> String {
    if ts <= 0 {
        return "—".to_string();
    }
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
        .map(|value| value.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}
