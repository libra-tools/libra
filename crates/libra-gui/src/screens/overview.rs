//! Deep Blueprint Telemetry Command Deck (`Overview`): two-state expandable
//! engineering matrix with interactive zoomable/pannable provenance topology,
//! live cadence histogram, and direct drill-down into every real data surface.

use std::collections::HashMap;

use ely_gpui_component::{
    primitives::{Icon, IconName, Tooltip},
    theme::{ActiveTheme, IconSize, Mode, Palette},
};
use gpui::{
    AnyElement, AppContext, Bounds, Context, EmptyView, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, PathBuilder, Pixels, ScrollDelta,
    StatefulInteractiveElement, Styled, canvas, div, point, prelude::FluentBuilder, px, rgba, size,
};

use super::super::{
    blueprint::{clamp_canvas_zoom, scaled},
    data::{AttributionFilter, BranchSummary, HistoryRow, Snapshot, SourceState},
    desktop::{Desktop, Page},
    theme::{
        agent_dot_color, blueprint_coral, blueprint_gold, blueprint_panel_bg, display_source_state,
        source_state_tone,
    },
    widgets::{column, gpg_badge, mono, muted, row},
};

/// Drag token for interactive topology canvas panning.
#[derive(Clone, Copy)]
struct TopologyPan;

/// One node radiating from the central repository `HEAD` anchor.
#[derive(Clone)]
struct TopologyArc {
    label: String,
    count_label: String,
    target_page: Page,
    /// Normalized `(x, y)` in `[0.0, 1.0]` inside the topology stage.
    x: f32,
    y: f32,
    /// Arc curvature lift in normalized Y.
    lift: f32,
    /// Visual weight `[1.0..3.6]` proportional to real activity count.
    weight: f32,
    color: Hsla,
    active: bool,
}

/// One bucket in the live commit/operation cadence histogram.
#[derive(Clone, Copy)]
struct CadenceBar {
    height_ratio: f32,
    agent_heavy: bool,
    recent_burst: bool,
}

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let mode = cx.theme().mode();
    let zoom = s.ui_zoom;
    let expanded = s.overview_expanded;

    let ctx = s.snapshot.as_ref().and_then(|snap| snap.context.as_ref());
    let repo_name = ctx
        .map(|c| c.worktree_label.clone())
        .unwrap_or_else(|| "No repository".to_string());
    let branch_name = ctx
        .map(|c| c.branch.clone())
        .unwrap_or_else(|| "—".to_string());
    let head_short = ctx
        .map(|c| c.head.clone())
        .unwrap_or_else(|| "—".to_string());
    let obj_format = ctx
        .map(|c| c.object_format.clone())
        .unwrap_or_else(|| "—".to_string());
    let storage_label = ctx
        .map(|c| c.storage_label.clone())
        .unwrap_or_else(|| ".libra".to_string());
    let branches: &[BranchSummary] = ctx.map(|c| c.branches.as_slice()).unwrap_or(&[]);

    let all_history = s
        .snapshot
        .as_ref()
        .map(|snap| snap.history.as_slice())
        .unwrap_or(&[]);
    let filtered_history: Vec<&HistoryRow> = all_history
        .iter()
        .filter(|row| row.matches(attribution_filter(s.history_filter)))
        .collect();

    let total_commits = all_history.len();
    let agent_commits = all_history.iter().filter(|r| r.sessions > 0).count();
    let checkpoint_commits = all_history.iter().filter(|r| r.checkpoints > 0).count();
    let merge_commits = all_history.iter().filter(|r| r.parents > 1).count();
    let sessions_count = s
        .snapshot
        .as_ref()
        .map(|snap| snap.sessions.len())
        .unwrap_or(0);
    let ops_count = s
        .snapshot
        .as_ref()
        .map(|snap| snap.operations.rows.len())
        .unwrap_or(0);
    let memory_count = s
        .snapshot
        .as_ref()
        .map(|snap| snap.memory.rows.len())
        .unwrap_or(0);
    let review_count = s
        .snapshot
        .as_ref()
        .map(|snap| {
            snap.runs
                .rows
                .iter()
                .filter(|r| super::super::data::visible_on(r, "review"))
                .count()
        })
        .unwrap_or(0);
    let investigate_count = s
        .snapshot
        .as_ref()
        .map(|snap| {
            snap.runs
                .rows
                .iter()
                .filter(|r| super::super::data::visible_on(r, "investigate"))
                .count()
        })
        .unwrap_or(0);

    let arcs = build_topology_arcs(
        s.snapshot.as_ref(),
        filtered_history.len(),
        sessions_count,
        ops_count,
        memory_count,
        review_count + investigate_count,
        p,
    );

    let top_stage = row()
        .flex_1()
        .min_h(scaled(if expanded { 360.0 } else { 336.0 }, zoom))
        .items_stretch()
        .gap_0()
        .child(hero_column(
            s,
            &repo_name,
            &branch_name,
            &head_short,
            &obj_format,
            &storage_label,
            branches,
            all_history,
            filtered_history.len(),
            total_commits,
            agent_commits,
            sessions_count,
            ops_count,
            &filtered_history,
            expanded,
            mode,
            zoom,
            cx,
            p,
        ))
        .child(topology_stage(
            s,
            &arcs,
            &filtered_history,
            expanded,
            mode,
            zoom,
            cx,
            p,
        ));

    if expanded {
        return column()
            .size_full()
            .gap_0()
            .child(top_stage)
            .child(expanded_footer_matrix(
                s,
                &filtered_history,
                total_commits,
                agent_commits,
                sessions_count,
                ops_count,
                mode,
                zoom,
                cx,
                p,
            ))
            .into_any_element();
    }

    let cadence = compute_cadence_bars(all_history, 32);
    let contributors = compute_top_contributors(all_history);

    column()
        .id("overview-deck")
        .size_full()
        .overflow_y_scroll()
        .gap_0()
        .child(top_stage)
        .child(
            row()
                .flex_none()
                .min_h(scaled(192.0, zoom))
                .items_stretch()
                .gap_0()
                .border_t_1()
                .border_color(p.border)
                .child(mode_filter_cell(
                    s,
                    total_commits,
                    agent_commits,
                    checkpoint_commits,
                    zoom,
                    cx,
                    p,
                ))
                .child(surfaces_status_cell(s, zoom, cx, p))
                .child(provenance_breakdown_cell(
                    total_commits,
                    agent_commits,
                    merge_commits,
                    sessions_count,
                    ops_count,
                    memory_count,
                    review_count + investigate_count,
                    mode,
                    zoom,
                    cx,
                    p,
                )),
        )
        .child(
            row()
                .flex_none()
                .min_h(scaled(176.0, zoom))
                .items_stretch()
                .gap_0()
                .border_t_1()
                .border_color(p.border)
                .child(cadence_histogram_cell(
                    &cadence,
                    total_commits,
                    ops_count,
                    agent_commits,
                    mode,
                    zoom,
                    p,
                ))
                .child(contributors_cell(
                    &contributors,
                    total_commits,
                    sessions_count,
                    mode,
                    zoom,
                    cx,
                    p,
                ))
                .child(recent_stream_cell(s, zoom, cx, p)),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn hero_column(
    s: &Desktop,
    repo_name: &str,
    branch_name: &str,
    head_short: &str,
    obj_format: &str,
    storage_label: &str,
    branches: &[BranchSummary],
    all_history: &[HistoryRow],
    visible_commits: usize,
    total_commits: usize,
    agent_commits: usize,
    sessions_count: usize,
    ops_count: usize,
    recent_rows: &[&HistoryRow],
    expanded: bool,
    mode: Mode,
    zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let gold = blueprint_gold(mode);
    let share_pct = (agent_commits * 100)
        .checked_div(total_commits)
        .unwrap_or(0);

    if expanded {
        return column()
            .w(scaled(228.0, zoom))
            .flex_none()
            .h_full()
            .p_5()
            .gap_3()
            .border_r_1()
            .border_color(p.border)
            .child(muted(format!("{repo_name} · {storage_label}"), p))
            .child(
                row()
                    .gap_2()
                    .child(div().size(px(8.0)).rounded_full().bg(p.accent))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(scaled(18.0, zoom))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .truncate()
                            .child(branch_name.to_string()),
                    ),
            )
            .child(
                mono(format!("HEAD {head_short} · {obj_format}"))
                    .text_color(p.fg_muted)
                    .truncate(),
            )
            .child(muted(
                format!("{visible_commits} commits · {sessions_count} sessions"),
                p,
            ))
            .child(muted(format!("Agent share: {share_pct}%"), p))
            .child(local_branches_section(
                "overview-branches-expanded",
                branches,
                all_history,
                true,
                zoom,
                cx,
                p,
            ))
            .child(outlined_pill(
                "collapse-topology",
                "Collapse view",
                true,
                cx.listener(|s, _, _, cx| {
                    s.overview_expanded = false;
                    cx.notify();
                }),
                p,
            ));
    }

    column()
        .w(scaled(368.0, zoom))
        .flex_none()
        .h_full()
        .px_6()
        .py_5()
        .gap_3()
        .child(
            row()
                .id("overview-repo-kicker")
                .gap_1p5()
                .cursor_pointer()
                .on_click(cx.listener(|s, _, window, cx| {
                    s.navigate(Page::Welcome);
                    window.focus(&s.focus, cx);
                    cx.notify();
                }))
                .child(muted(format!("{repo_name} · {storage_label}"), p))
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(IconSize::Xs)
                        .color(p.fg_subtle),
                ),
        )
        .child(
            row()
                .gap_3()
                .child(
                    div()
                        .size(scaled(26.0, zoom))
                        .rounded_full()
                        .bg(p.info_subtle)
                        .border_1()
                        .border_color(p.accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(IconName::GitBranch)
                                .size(IconSize::Sm)
                                .color(p.accent),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(scaled(30.0, zoom))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.fg)
                        .truncate()
                        .child(branch_name.to_string()),
                ),
        )
        .child(
            column()
                .gap_1()
                .child(
                    row()
                        .gap_2()
                        .child(mono(format!("HEAD {head_short}")).text_color(p.fg))
                        .child(
                            div()
                                .px_1p5()
                                .py_0()
                                .rounded(px(3.0))
                                .bg(p.sunken)
                                .border_1()
                                .border_color(p.border)
                                .text_size(px(11.0))
                                .text_color(p.fg_muted)
                                .child("Read-only"),
                        )
                        .child(mono(obj_format.to_string()).text_color(p.fg_muted)),
                )
                .child(muted(
                    format!(
                        "{ops_count} operations · {sessions_count} captured sessions · agent share {share_pct}%"
                    ),
                    p,
                )),
        )
        .child(local_branches_section(
            "overview-branches-balanced",
            branches,
            all_history,
            false,
            zoom,
            cx,
            p,
        ))
        .child(
            row()
                .items_end()
                .gap_4()
                .child(
                    row()
                        .items_baseline()
                        .gap_1()
                        .child(
                            div()
                                .font_family("JetBrains Mono")
                                .text_size(scaled(30.0, zoom))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(gold)
                                .child(visible_commits.to_string()),
                        )
                        .child(muted("commits", p)),
                )
                .child(
                    column()
                        .gap_1p5()
                        .pb_1()
                        .child(muted("Recent 10 commits", p))
                        .child(
                            row().gap_1().children((0..10).map(|idx| {
                                let bar_color = recent_rows
                                    .get(idx)
                                    .map(|r| {
                                        if r.sessions > 0 {
                                            gold
                                        } else if r.parents > 1 {
                                            p.accent
                                        } else {
                                            p.fg_subtle
                                        }
                                    })
                                    .unwrap_or(p.border);
                                div()
                                    .w(px(7.0))
                                    .h(px(2.5))
                                    .rounded(px(1.0))
                                    .bg(bar_color)
                            })),
                        ),
                ),
        )
        .child(
            row()
                .pt_2()
                .gap_2()
                .child(outlined_pill(
                    "hero-open-history",
                    "Commit DAG",
                    false,
                    cx.listener(|s, _, window, cx| {
                        s.navigate(Page::History);
                        window.focus(&s.focus, cx);
                        cx.notify();
                    }),
                    p,
                ))
                .child(outlined_pill(
                    "hero-expand-canvas",
                    "Expand canvas",
                    true,
                    cx.listener(|s, _, _, cx| {
                        s.overview_expanded = true;
                        cx.notify();
                    }),
                    p,
                ))
                .child(outlined_pill(
                    "hero-refresh",
                    if s.refreshing { "Syncing…" } else { "Refresh" },
                    false,
                    cx.listener(|s, _, _, cx| {
                        s.refresh(cx);
                    }),
                    p,
                )),
        )
}

fn local_branches_section(
    list_id: &'static str,
    branches: &[BranchSummary],
    all_history: &[HistoryRow],
    compact: bool,
    zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    column()
        .flex_1()
        .min_h(scaled(if compact { 88.0 } else { 72.0 }, zoom))
        .pt_2p5()
        .gap_1p5()
        .border_t_1()
        .border_color(p.border)
        .child(
            row()
                .w_full()
                .gap_1p5()
                .child(
                    Icon::new(IconName::GitBranch)
                        .size(IconSize::Xs)
                        .color(p.fg_subtle),
                )
                .child(muted(format!("Local branches ({})", branches.len()), p))
                .child(div().flex_1())
                .when(!compact, |r| {
                    r.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.fg_subtle)
                            .child("Read-only"),
                    )
                }),
        )
        .child(
            column()
                .id(list_id)
                .flex_1()
                .min_h(px(0.0))
                .max_h(scaled(if compact { 260.0 } else { 132.0 }, zoom))
                .overflow_y_scroll()
                .gap_0p5()
                .when(branches.is_empty(), |col| {
                    col.child(muted("No local branches found.", p))
                })
                .children(branches.iter().enumerate().map(|(i, b)| {
                    let tip_in_history = b.oid.as_deref().and_then(|oid| {
                        all_history
                            .iter()
                            .any(|row| row.oid == oid)
                            .then(|| oid.to_string())
                    });
                    let tip_text = if tip_in_history.is_some() {
                        format!(
                            "{} ({}) · click to inspect tip in History (read-only)",
                            b.name, b.short
                        )
                    } else {
                        format!(
                            "{} ({}) · read-only (switch via `libra switch {}`)",
                            b.name, b.short, b.name
                        )
                    };
                    let row_el = row()
                        .id((list_id, i))
                        .w_full()
                        .px_1p5()
                        .py_0p5()
                        .gap_1p5()
                        .rounded(px(4.0))
                        .bg(if b.is_current {
                            p.selection
                        } else {
                            gpui::transparent_black()
                        })
                        .hover(|v| v.bg(p.hover))
                        .tooltip(Tooltip::text(tip_text))
                        .child(if b.is_current {
                            div().size(px(6.0)).rounded_full().bg(p.accent).flex_none()
                        } else {
                            div()
                                .size(px(6.0))
                                .rounded_full()
                                .border_1()
                                .border_color(p.fg_subtle)
                                .flex_none()
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .font_weight(if b.is_current {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if b.is_current { p.fg } else { p.fg_muted })
                                .truncate()
                                .child(b.name.clone()),
                        )
                        .when(b.is_current && !compact, |r| {
                            r.child(
                                div()
                                    .flex_none()
                                    .px_1()
                                    .py_0()
                                    .rounded(px(3.0))
                                    .bg(p.info_subtle)
                                    .font_family("JetBrains Mono")
                                    .text_size(px(10.0))
                                    .text_color(p.accent)
                                    .child("HEAD"),
                            )
                        })
                        .child(
                            mono(&b.short)
                                .text_size(px(11.0))
                                .text_color(p.fg_subtle)
                                .flex_none(),
                        );

                    if let Some(oid) = tip_in_history {
                        row_el
                            .cursor_pointer()
                            .on_click(cx.listener(move |s, _, window, cx| {
                                s.open_commit(&oid, window, cx);
                            }))
                    } else {
                        row_el
                    }
                })),
        )
}

#[allow(clippy::too_many_arguments)]
fn topology_stage(
    s: &Desktop,
    arcs: &[TopologyArc],
    recent_rows: &[&HistoryRow],
    expanded: bool,
    mode: Mode,
    zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let canvas_zoom = s.canvas_zoom;
    let pan = s.canvas_pan;
    let dark = matches!(mode, Mode::Dark);
    let paint_arcs = arcs.to_vec();
    let zoom_pct = (canvas_zoom * 100.0).round() as u32;
    let bounds_cell = s.canvas_bounds.clone();
    let measured_bounds = s.canvas_bounds.get();
    let weak_desktop = cx.entity().downgrade();
    let right_inset = if expanded {
        f32::from(scaled(288.0, zoom))
    } else {
        16.0
    };

    let vector_canvas = canvas(
        |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window, cx| {
            let changed = match bounds_cell.get() {
                Some(prev) => {
                    (f32::from(prev.size.width) - f32::from(bounds.size.width)).abs() > 0.5
                        || (f32::from(prev.size.height) - f32::from(bounds.size.height)).abs() > 0.5
                }
                None => true,
            };
            if changed {
                bounds_cell.set(Some(bounds));
                let target = weak_desktop.clone();
                cx.defer(move |cx| {
                    let _ = target.update(cx, |_, cx| cx.notify());
                });
            }
            paint_topology(
                bounds,
                &paint_arcs,
                canvas_zoom,
                pan,
                right_inset,
                dark,
                window,
            );
        },
    )
    .absolute()
    .inset_0()
    .size_full();

    // Compute pixel-accurate floating labels for HEAD and each surface endpoint.
    let head_label_pos = measured_bounds.map(|b| {
        let w = (f32::from(b.size.width) - right_inset).max(160.0);
        let h = f32::from(b.size.height);
        (
            w * 0.5 + (0.24 - 0.5) * w * canvas_zoom + pan.0 + 10.0,
            h * 0.5 + (0.34 - 0.5) * h * canvas_zoom + pan.1 - 18.0,
        )
    });
    let node_labels: Vec<(usize, String, Page, f32, f32, bool)> = measured_bounds
        .map(|b| {
            let full_w = f32::from(b.size.width);
            let w = (full_w - right_inset).max(160.0);
            let h = f32::from(b.size.height);
            let max_label_x = (full_w - right_inset - 24.0).max(120.0);
            arcs.iter()
                .enumerate()
                .filter_map(|(i, arc)| {
                    let x = w * 0.5 + (arc.x - 0.5) * w * canvas_zoom + pan.0 + 10.0;
                    let y = h * 0.5 + (arc.y - 0.5) * h * canvas_zoom + pan.1 - 9.0;
                    if x < 4.0 || x > max_label_x || y < 28.0 || y > h - 18.0 {
                        return None;
                    }
                    Some((
                        i,
                        format!("{} · {}", arc.label, arc.count_label),
                        arc.target_page,
                        x,
                        y,
                        arc.active,
                    ))
                })
                .collect()
        })
        .unwrap_or_default();

    let hint_text = if expanded {
        "Topology canvas · drag to pan · scroll to zoom · double-click or Esc to collapse"
    } else {
        "Live repository provenance · line weight reflects activity · scroll to zoom · double-click to expand"
    };

    div()
        .id("engineering-topology-stage")
        .relative()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .overflow_hidden()
        .cursor_grab()
        .on_scroll(cx.listener(|s, event: &gpui::ScrollEvent, window, cx| {
            let dy = match event.delta {
                ScrollDelta::Pixels(delta) => f32::from(delta.y),
                ScrollDelta::Lines(lines) => lines.y * f32::from(window.line_height()),
            };
            if dy.abs() > 0.01 {
                let factor = (-dy / 260.0).exp();
                s.canvas_zoom = clamp_canvas_zoom(s.canvas_zoom * factor);
                cx.notify();
            }
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|s, event: &gpui::MouseDownEvent, _, cx| {
                if event.click_count >= 2 {
                    s.overview_expanded = !s.overview_expanded;
                    s.canvas_drag_anchor = None;
                    cx.notify();
                } else {
                    s.canvas_drag_anchor = Some((event.position, s.canvas_pan));
                }
            }),
        )
        .on_drag(TopologyPan, |_, _, _, cx| cx.new(|_| EmptyView))
        .on_drag_move::<TopologyPan>(cx.listener(
            |s, event: &gpui::DragMoveEvent<TopologyPan>, _, cx| {
                if let Some((start_pos, start_pan)) = s.canvas_drag_anchor {
                    let dx = f32::from(event.event.position.x - start_pos.x);
                    let dy = f32::from(event.event.position.y - start_pos.y);
                    s.canvas_pan = (
                        (start_pan.0 + dx).clamp(-420.0, 420.0),
                        (start_pan.1 + dy).clamp(-260.0, 260.0),
                    );
                    cx.notify();
                }
            },
        ))
        .on_drop(cx.listener(|s, _: &TopologyPan, _, _| {
            s.canvas_drag_anchor = None;
        }))
        .child(vector_canvas)
        // Floating clickable HEAD beacon label and endpoint labels tracking zoom & pan.
        .when_some(head_label_pos, |stage, (hx, hy)| {
            stage.child(
                div()
                    .absolute()
                    .left(px(hx))
                    .top(px(hy))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.fg)
                    .child("HEAD"),
            )
        })
        .children(
            node_labels
                .into_iter()
                .map(|(i, label_text, page, nx, ny, active)| {
                    div()
                        .id(("topology-node-label", i))
                        .absolute()
                        .left(px(nx))
                        .top(px(ny))
                        .px_1p5()
                        .py_0()
                        .rounded(px(3.0))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if active { p.fg } else { p.fg_subtle })
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover).text_color(p.fg))
                        .on_click(cx.listener(move |s, _, window, cx| {
                            s.navigate(page);
                            window.focus(&s.focus, cx);
                            cx.notify();
                        }))
                        .child(label_text)
                }),
        )
        // Top-left technical hint + top-right canvas zoom controls.
        .child(
            row()
                .absolute()
                .top_3()
                .left_4()
                .right_4()
                .child(muted(hint_text, p).flex_1().min_w(px(0.0)).truncate())
                .child(
                    row()
                        .gap_1()
                        .px_2()
                        .py_0p5()
                        .rounded(px(6.0))
                        .bg(blueprint_panel_bg(mode))
                        .border_1()
                        .border_color(p.border)
                        .child(canvas_ctrl_btn(
                            "canvas-zoom-out",
                            "−",
                            cx.listener(|s, _, _, cx| {
                                s.canvas_zoom = clamp_canvas_zoom(s.canvas_zoom * 0.85);
                                cx.notify();
                            }),
                            p,
                        ))
                        .child(
                            div()
                                .id("canvas-zoom-reset")
                                .px_1()
                                .cursor_pointer()
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.canvas_zoom = 1.0;
                                    s.canvas_pan = (0.0, 0.0);
                                    cx.notify();
                                }))
                                .child(mono(format!("{zoom_pct}%")).text_color(p.fg_muted)),
                        )
                        .child(canvas_ctrl_btn(
                            "canvas-zoom-in",
                            "+",
                            cx.listener(|s, _, _, cx| {
                                s.canvas_zoom = clamp_canvas_zoom(s.canvas_zoom * 1.18);
                                cx.notify();
                            }),
                            p,
                        ))
                        .child(div().w_px().h(px(12.0)).bg(p.border))
                        .child(canvas_ctrl_btn(
                            "canvas-toggle-expand",
                            if expanded { "Collapse" } else { "Expand" },
                            cx.listener(|s, _, _, cx| {
                                s.overview_expanded = !s.overview_expanded;
                                cx.notify();
                            }),
                            p,
                        )),
                ),
        )
        // Right-edge overlay: minimalist legend in balanced mode, floating live cards in expanded mode.
        .when(!expanded, |stage| {
            stage.child(
                column()
                    .absolute()
                    .right_4()
                    .bottom_3()
                    .gap_1()
                    .items_end()
                    .children(arcs.iter().enumerate().map(|(i, arc)| {
                        let page = arc.target_page;
                        row()
                            .id(("topology-legend", i))
                            .gap_2()
                            .cursor_pointer()
                            .hover(|v| v.opacity(0.85))
                            .on_click(cx.listener(move |s, _, window, cx| {
                                s.navigate(page);
                                window.focus(&s.focus, cx);
                                cx.notify();
                            }))
                            .child(muted(format!("{} ({})", arc.label, arc.count_label), p))
                            .child(div().w(px(10.0)).h(px(2.0)).rounded_full().bg(arc.color))
                    })),
            )
        })
        .when(expanded, |stage| {
            let panel_bg = blueprint_panel_bg(mode);
            stage.child(
                column()
                    .id("expanded-node-rail")
                    .absolute()
                    .top(scaled(48.0, zoom))
                    .right_4()
                    .bottom_4()
                    .w(scaled(268.0, zoom))
                    .overflow_y_scroll()
                    .gap_2()
                    .children(recent_rows.iter().take(7).enumerate().map(|(i, commit)| {
                        let oid = commit.oid.clone();
                        let dot = if commit.sessions > 0 {
                            agent_dot_color(&commit.author, mode, p)
                        } else if commit.parents > 1 {
                            p.accent
                        } else {
                            p.fg_subtle
                        };
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as usize)
                            .unwrap_or(0);
                        let age = super::super::data::age_label(commit.timestamp, now);

                        column()
                            .id(("expanded-commit-card", i))
                            .p_2p5()
                            .gap_1()
                            .rounded(px(5.0))
                            .bg(panel_bg)
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .hover(|v| v.border_color(p.accent))
                            .on_click(cx.listener(move |s, _, window, cx| {
                                s.open_commit(&oid, window, cx);
                            }))
                            .child(
                                row()
                                    .gap_2()
                                    .child(div().size(px(6.0)).rounded(px(2.0)).bg(dot))
                                    .child(mono(&commit.short).text_color(p.fg))
                                    .when_some(commit.gpg_signature.as_ref(), |r, sig| {
                                        r.child(gpg_badge(("overview-gpg", i), sig, p))
                                    })
                                    .child(div().flex_1())
                                    .child(mono(age).text_color(p.fg_muted)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(p.fg)
                                    .truncate()
                                    .child(commit.subject.clone()),
                            )
                            .child(muted(
                                if commit.sessions > 0 {
                                    format!("{} · {} session(s)", commit.author, commit.sessions)
                                } else {
                                    commit.author.clone()
                                },
                                p,
                            ))
                    })),
            )
        })
}

fn paint_topology(
    bounds: Bounds<Pixels>,
    arcs: &[TopologyArc],
    zoom: f32,
    pan: (f32, f32),
    right_inset: f32,
    dark: bool,
    window: &mut gpui::Window,
) {
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let full_w = f32::from(bounds.size.width);
    let w = (full_w - right_inset).max(160.0);
    let h = f32::from(bounds.size.height);
    if full_w <= 20.0 || h <= 20.0 {
        return;
    }

    let cx = ox + w * 0.5;
    let cy = oy + h * 0.5;
    let project = |nx: f32, ny: f32| -> (f32, f32) {
        let sx = cx + ((nx - 0.5) * w) * zoom + pan.0;
        let sy = cy + ((ny - 0.5) * h) * zoom + pan.1;
        (sx, sy)
    };

    // 1. Procedural dotted telemetry field echoing an engineering radar/map matrix.
    let dot_color: Hsla = if dark {
        rgba(0x98ccff30).into()
    } else {
        rgba(0x0046a828).into()
    };
    let dot_size = (2.0 * zoom.sqrt()).clamp(1.5, 3.0);
    let cols = 42usize;
    let rows = 22usize;
    for r in 0..rows {
        for c in 0..cols {
            let nx = (c as f32 + 0.5) / cols as f32;
            let ny = (r as f32 + 0.5) / rows as f32;
            // Sculpt organic telemetry clusters around anchor zones.
            let d1 = ((nx - 0.24).powi(2) * 2.2 + (ny - 0.34).powi(2) * 3.0).sqrt();
            let d2 = ((nx - 0.52).powi(2) * 1.4 + (ny - 0.56).powi(2) * 2.4).sqrt();
            let d3 = ((nx - 0.78).powi(2) * 2.4 + (ny - 0.38).powi(2) * 2.8).sqrt();
            let wave = ((c as f32 * 0.45).sin() * (r as f32 * 0.55).cos()).abs();
            let in_field = d1 < 0.24 || (d2 < 0.28 && wave > 0.18) || (d3 < 0.20 && wave > 0.22);
            if !in_field {
                continue;
            }
            let (px_x, px_y) = project(nx, ny);
            if px_x < ox || px_x > ox + full_w || px_y < oy || px_y > oy + h {
                continue;
            }
            window.paint_quad(
                gpui::fill(
                    Bounds::new(
                        point(px(px_x - dot_size * 0.5), px(px_y - dot_size * 0.5)),
                        size(px(dot_size), px(dot_size)),
                    ),
                    dot_color,
                )
                .corner_radii(px(dot_size * 0.5)),
            );
        }
    }

    // 2. Central repository HEAD anchor point.
    let (ax, ay) = project(0.24, 0.34);

    // 3. Smooth luminous cubic Bézier arcs from HEAD to each live surface anchor.
    for arc in arcs {
        let (tx, ty) = project(arc.x, arc.y);
        let ctrl1_x = ax + (tx - ax) * 0.32;
        let ctrl1_y = ay.min(ty) - arc.lift * h * zoom;
        let ctrl2_x = ax + (tx - ax) * 0.68;
        let ctrl2_y = ay.min(ty) - arc.lift * h * zoom * 0.88;

        let stroke_w = (arc.weight * zoom.sqrt()).clamp(1.2, 4.2);
        let mut path = PathBuilder::stroke(px(stroke_w));
        path.move_to(point(px(ax), px(ay)));
        path.cubic_bezier_to(
            point(px(tx), px(ty)),
            point(px(ctrl1_x), px(ctrl1_y)),
            point(px(ctrl2_x), px(ctrl2_y)),
        );
        let line_color = if arc.active {
            arc.color
        } else {
            arc.color.opacity(0.35)
        };
        if let Ok(built) = path.build() {
            window.paint_path(built, line_color);
        }

        // Luminous data-packet beads along active arcs.
        if arc.active {
            for t in [0.28_f32, 0.58_f32, 0.82_f32] {
                let (bx, by) = cubic_point(
                    (ax, ay),
                    (ctrl1_x, ctrl1_y),
                    (ctrl2_x, ctrl2_y),
                    (tx, ty),
                    t,
                );
                let bead = (4.2 * zoom.sqrt()).clamp(3.0, 6.0);
                window.paint_quad(
                    gpui::fill(
                        Bounds::new(
                            point(px(bx - bead * 0.5), px(by - bead * 0.5)),
                            size(px(bead), px(bead)),
                        ),
                        arc.color,
                    )
                    .corner_radii(px(bead * 0.5)),
                );
            }
        }

        // Crisp hollow-ring destination endpoint node (○).
        let outer = (9.5 * zoom.sqrt()).clamp(7.0, 14.0);
        let inner = (5.0 * zoom.sqrt()).clamp(3.5, 7.5);
        let ring_color: Hsla = if dark {
            rgba(0xeef5ffff).into()
        } else {
            arc.color
        };
        let core_color: Hsla = if dark {
            rgba(0x091e42ff).into()
        } else {
            rgba(0xecf3faff).into()
        };
        window.paint_quad(
            gpui::fill(
                Bounds::new(
                    point(px(tx - outer * 0.5), px(ty - outer * 0.5)),
                    size(px(outer), px(outer)),
                ),
                ring_color,
            )
            .corner_radii(px(outer * 0.5)),
        );
        window.paint_quad(
            gpui::fill(
                Bounds::new(
                    point(px(tx - inner * 0.5), px(ty - inner * 0.5)),
                    size(px(inner), px(inner)),
                ),
                core_color,
            )
            .corner_radii(px(inner * 0.5)),
        );
    }

    // 4. Central glowing HEAD beacon node.
    let halo = (22.0 * zoom.sqrt()).clamp(16.0, 30.0);
    let core = (10.0 * zoom.sqrt()).clamp(8.0, 14.0);
    let halo_color: Hsla = if dark {
        rgba(0x5cb8ff44).into()
    } else {
        rgba(0x0046a833).into()
    };
    let head_core: Hsla = if dark {
        rgba(0xffffffff).into()
    } else {
        rgba(0x0046a8ff).into()
    };
    window.paint_quad(
        gpui::fill(
            Bounds::new(
                point(px(ax - halo * 0.5), px(ay - halo * 0.5)),
                size(px(halo), px(halo)),
            ),
            halo_color,
        )
        .corner_radii(px(halo * 0.5)),
    );
    window.paint_quad(
        gpui::fill(
            Bounds::new(
                point(px(ax - core * 0.5), px(ay - core * 0.5)),
                size(px(core), px(core)),
            ),
            head_core,
        )
        .corner_radii(px(core * 0.5)),
    );
}

fn cubic_point(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    t: f32,
) -> (f32, f32) {
    let u = 1.0 - t;
    let tt = t * t;
    let uu = u * u;
    let uuu = uu * u;
    let ttt = tt * t;
    let x = uuu * p0.0 + 3.0 * uu * t * p1.0 + 3.0 * u * tt * p2.0 + ttt * p3.0;
    let y = uuu * p0.1 + 3.0 * uu * t * p1.1 + 3.0 * u * tt * p2.1 + ttt * p3.1;
    (x, y)
}

fn build_topology_arcs(
    snapshot: Option<&Snapshot>,
    commits: usize,
    sessions: usize,
    ops: usize,
    memory: usize,
    runs: usize,
    p: &Palette,
) -> Vec<TopologyArc> {
    let weight_for = |n: usize| -> f32 {
        if n == 0 {
            1.2
        } else {
            (1.4 + ((n as f32).ln_1p() * 0.45)).min(3.4)
        }
    };
    let state_ok = |s: &SourceState| s.is_available();
    let hist_ok = snapshot.is_some_and(|sn| state_ok(&sn.history_state));
    let sess_ok = snapshot.is_some_and(|sn| state_ok(&sn.sessions_state));
    let ops_ok = snapshot.is_some_and(|sn| state_ok(&sn.operations.state));
    let mem_ok = snapshot.is_some_and(|sn| state_ok(&sn.memory.state));
    let runs_ok = snapshot.is_some_and(|sn| state_ok(&sn.runs.state));

    vec![
        TopologyArc {
            label: "Commit history".to_string(),
            count_label: commits.to_string(),
            target_page: Page::History,
            x: 0.84,
            y: 0.40,
            lift: 0.28,
            weight: weight_for(commits),
            color: p.chart[0], // Warm telemetry gold
            active: hist_ok && commits > 0,
        },
        TopologyArc {
            label: "Operations v2".to_string(),
            count_label: ops.to_string(),
            target_page: Page::Operations,
            x: 0.56,
            y: 0.62,
            lift: 0.14,
            weight: weight_for(ops),
            color: p.chart[1], // Luminous azure
            active: ops_ok && ops > 0,
        },
        TopologyArc {
            label: "Agent sessions".to_string(),
            count_label: sessions.to_string(),
            target_page: Page::Sessions,
            x: 0.34,
            y: 0.74,
            lift: 0.06,
            weight: weight_for(sessions),
            color: p.chart[2], // Claude terracotta
            active: sess_ok && sessions > 0,
        },
        TopologyArc {
            label: "Memory episodes".to_string(),
            count_label: memory.to_string(),
            target_page: Page::Memory,
            x: 0.17,
            y: 0.78,
            lift: 0.04,
            weight: weight_for(memory),
            color: p.chart[4], // Violet
            active: mem_ok && memory > 0,
        },
        TopologyArc {
            label: "Review & investigate".to_string(),
            count_label: runs.to_string(),
            target_page: Page::Reviews,
            x: 0.68,
            y: 0.78,
            lift: 0.10,
            weight: weight_for(runs),
            color: p.chart[3], // Emerald
            active: runs_ok && runs > 0,
        },
    ]
}

fn mode_filter_cell(
    s: &Desktop,
    total_commits: usize,
    agent_commits: usize,
    checkpoint_commits: usize,
    zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let modes = [
        (0usize, "All"),
        (1, "Human"),
        (2, "Agent"),
        (3, "Checkpoints"),
    ];
    column()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .px_6()
        .py_4()
        .gap_3()
        .border_r_1()
        .border_color(p.border)
        .child(muted("Attribution filter", p))
        .child(
            row().flex_wrap().gap_4().children(modes.into_iter().map(
                |(idx, label_text)| {
                    let active = s.history_filter == idx;
                    div()
                        .id(("overview-filter-mode", idx))
                        .text_size(scaled(20.0, zoom))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if active { p.fg } else { p.fg_disabled })
                        .cursor_pointer()
                        .hover(|v| v.text_color(p.fg))
                        .on_click(cx.listener(move |s, _, _, cx| {
                            s.history_filter = idx;
                            cx.notify();
                        }))
                        .child(label_text)
                },
            )),
        )
        .child(muted(
            format!(
                "{total_commits} commits indexed · {agent_commits} agent-authored · {checkpoint_commits} checkpointed"
            ),
            p,
        ))
}

fn surfaces_status_cell(
    s: &Desktop,
    zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let mapping = [
        ("history", "Commit history", Page::History),
        ("capture", "Capture & sessions", Page::Sessions),
        ("operation", "Operation v2 ledger", Page::Operations),
        ("memory", "Memory projection", Page::Memory),
        ("runs", "Review & investigate", Page::Reviews),
    ];
    column()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .px_6()
        .py_4()
        .gap_1p5()
        .border_r_1()
        .border_color(p.border)
        .child(muted("Local data surfaces", p))
        .children(
            mapping
                .into_iter()
                .enumerate()
                .map(|(i, (key, title, page))| {
                    let state = s
                        .availability
                        .sources
                        .iter()
                        .find(|src| src.name == key)
                        .map(|src| src.state.clone())
                        .unwrap_or(SourceState::Unchecked);
                    let tone = source_state_tone(&state);
                    let active = state.is_available();

                    row()
                        .id(("overview-surface", i))
                        .w_full()
                        .py_1()
                        .when(i > 0, |r| r.border_t_1().border_color(p.border))
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover))
                        .on_click(cx.listener(move |s, _, window, cx| {
                            s.navigate(page);
                            window.focus(&s.focus, cx);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(scaled(14.0, zoom))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if active { p.fg } else { p.fg_subtle })
                                .truncate()
                                .child(title),
                        )
                        .child(div().size(px(5.0)).rounded(px(1.0)).bg(tone.fg(p)))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(if active { tone.fg(p) } else { p.fg_muted })
                                .child(display_source_state(&state)),
                        )
                }),
        )
}

#[allow(clippy::too_many_arguments)]
fn provenance_breakdown_cell(
    total_commits: usize,
    agent_commits: usize,
    merge_commits: usize,
    sessions_count: usize,
    ops_count: usize,
    memory_count: usize,
    runs_count: usize,
    mode: Mode,
    zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let human_commits = total_commits.saturating_sub(agent_commits);
    let rows = [
        ("Human commits", human_commits, p.chart[1], Page::History),
        (
            "Agent commits",
            agent_commits,
            blueprint_gold(mode),
            Page::History,
        ),
        ("Merge commits", merge_commits, p.chart[5], Page::History),
        (
            "Captured sessions",
            sessions_count,
            p.chart[2],
            Page::Sessions,
        ),
        ("Operation rows", ops_count, p.chart[6], Page::Operations),
        ("Memory episodes", memory_count, p.chart[4], Page::Memory),
        ("Agent runs", runs_count, p.chart[3], Page::Reviews),
    ];

    column()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .px_6()
        .py_3p5()
        .gap_0p5()
        .child(muted("Provenance breakdown", p))
        .children(
            rows.into_iter()
                .enumerate()
                .map(|(i, (name, count, color, page))| {
                    row()
                        .id(("overview-breakdown", i))
                        .w_full()
                        .py_0p5()
                        .gap_2()
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover))
                        .on_click(cx.listener(move |s, _, window, cx| {
                            s.navigate(page);
                            window.focus(&s.focus, cx);
                            cx.notify();
                        }))
                        .child(div().size(px(6.0)).rounded(px(1.5)).bg(color).flex_none())
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(scaled(12.5, zoom))
                                .text_color(p.fg)
                                .truncate()
                                .child(name),
                        )
                        .child(mono(count.to_string()).text_color(p.fg_muted))
                }),
        )
}

fn cadence_histogram_cell(
    bars: &[CadenceBar],
    total_commits: usize,
    ops_count: usize,
    agent_commits: usize,
    mode: Mode,
    zoom: u32,
    p: &Palette,
) -> impl IntoElement {
    let coral = blueprint_coral(mode);
    let gold = blueprint_gold(mode);
    let azure = p.accent;
    let baseline = p.border;
    let bars_owned = bars.to_vec();

    column()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .px_6()
        .py_4()
        .gap_2()
        .border_r_1()
        .border_color(p.border)
        .child(muted("Commit & operation cadence", p))
        .child(
            row()
                .gap_4()
                .child(
                    div()
                        .font_family("JetBrains Mono")
                        .text_size(scaled(15.0, zoom))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.fg)
                        .child(format!("↓ {total_commits} commits")),
                )
                .child(mono(format!("↑ {ops_count} ops")).text_color(p.fg_muted)),
        )
        .child(
            div().flex_1().min_h(px(46.0)).w_full().child(
                canvas(
                    |_, _, _| {},
                    move |bounds: Bounds<Pixels>, _, window, _| {
                        let ox = f32::from(bounds.origin.x);
                        let oy = f32::from(bounds.origin.y);
                        let w = f32::from(bounds.size.width);
                        let h = f32::from(bounds.size.height);
                        if w <= 8.0 || h <= 8.0 || bars_owned.is_empty() {
                            return;
                        }
                        let n = bars_owned.len() as f32;
                        let gap = 2.0_f32;
                        let bar_w = ((w - gap * (n - 1.0)) / n).max(2.0);
                        window.paint_quad(gpui::fill(
                            Bounds::new(point(px(ox), px(oy + h - 1.0)), size(px(w), px(1.0))),
                            baseline,
                        ));
                        for (i, bar) in bars_owned.iter().enumerate() {
                            let x = ox + i as f32 * (bar_w + gap);
                            let bh = (bar.height_ratio * (h - 4.0)).max(2.0);
                            let color = if bar.agent_heavy {
                                gold
                            } else if bar.recent_burst {
                                coral
                            } else {
                                azure.opacity(0.75)
                            };
                            window.paint_quad(
                                gpui::fill(
                                    Bounds::new(
                                        point(px(x), px(oy + h - 1.0 - bh)),
                                        size(px(bar_w), px(bh)),
                                    ),
                                    color,
                                )
                                .corner_radii(px(1.0)),
                            );
                        }
                    },
                )
                .size_full(),
            ),
        )
        .child(
            row()
                .child(muted(format!("Agent-linked: {agent_commits}"), p))
                .child(div().flex_1())
                .child(muted("Color = attribution", p)),
        )
}

fn contributors_cell(
    contributors: &[(String, usize, bool)],
    total_commits: usize,
    sessions_count: usize,
    mode: Mode,
    zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let max_count = contributors.first().map(|(_, c, _)| *c).unwrap_or(1).max(1);
    let gold = blueprint_gold(mode);

    column()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .px_6()
        .py_4()
        .gap_2()
        .border_r_1()
        .border_color(p.border)
        .child(muted("Top contributors", p))
        .child(
            column()
                .flex_1()
                .gap_2()
                .when(contributors.is_empty(), |col| {
                    col.child(muted("No commits in the current window.", p))
                })
                .children(contributors.iter().take(4).enumerate().map(
                    |(i, (author, count, is_agent))| {
                        let ratio = (*count as f32 / max_count as f32).clamp(0.12, 1.0);
                        let bar_color = if *is_agent {
                            gold
                        } else if i == 0 {
                            p.fg
                        } else {
                            p.accent
                        };
                        let query = author.clone();
                        row()
                            .id(("overview-author", i))
                            .w_full()
                            .gap_3()
                            .cursor_pointer()
                            .hover(|v| v.bg(p.hover))
                            .on_click(cx.listener(move |s, _, window, cx| {
                                s.navigate(Page::History);
                                s.history_query = query.clone();
                                s.history_input.update(cx, |inp, cx| {
                                    inp.set_text(query.clone(), cx);
                                });
                                window.focus(&s.focus, cx);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .w(scaled(140.0, zoom))
                                    .flex_none()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.fg)
                                    .truncate()
                                    .child(author.clone()),
                            )
                            .child(
                                div().flex_1().h(px(3.0)).rounded_full().bg(p.border).child(
                                    div()
                                        .w(gpui::relative(ratio))
                                        .h_full()
                                        .rounded_full()
                                        .bg(bar_color),
                                ),
                            )
                            .child(
                                mono(format!("{count} cmt"))
                                    .w(px(56.0))
                                    .flex_none()
                                    .text_color(p.fg_muted),
                            )
                    },
                )),
        )
        .child(
            row()
                .child(muted(
                    format!("{total_commits} commits · {sessions_count} sessions"),
                    p,
                ))
                .child(div().flex_1())
                .child(
                    div()
                        .id("overview-open-all-history")
                        .text_size(px(12.0))
                        .text_color(p.accent)
                        .cursor_pointer()
                        .hover(|v| v.text_color(p.accent_hover))
                        .on_click(cx.listener(|s, _, window, cx| {
                            s.navigate(Page::History);
                            window.focus(&s.focus, cx);
                            cx.notify();
                        }))
                        .child("View all →"),
                ),
        )
}

fn recent_stream_cell(
    s: &Desktop,
    _zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let mut entries: Vec<(String, String, Page, Option<String>)> = Vec::new();
    if let Some(snap) = s.snapshot.as_ref() {
        for op in snap.operations.rows.iter().take(3) {
            let ts = op
                .end_ts
                .and_then(|v| chrono::DateTime::<chrono::Utc>::from_timestamp(v, 0))
                .map(|dt| dt.format("%H:%M").to_string())
                .unwrap_or_else(|| "—".to_string());
            let desc: String = op.description.trim().chars().take(42).collect();
            let text = if desc.is_empty() {
                format!("libra {}", op.command_name)
            } else {
                format!("libra {} → {desc}", op.command_name)
            };
            entries.push((ts, text, Page::Operations, None));
        }
        for commit in snap
            .history
            .iter()
            .take(5usize.saturating_sub(entries.len()))
        {
            let ts = chrono::DateTime::<chrono::Utc>::from_timestamp(commit.timestamp as i64, 0)
                .map(|dt| dt.format("%H:%M").to_string())
                .unwrap_or_else(|| "—".to_string());
            entries.push((
                ts,
                format!("{} → {}", commit.short, commit.subject),
                Page::History,
                Some(commit.oid.clone()),
            ));
        }
    }

    column()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .px_6()
        .py_4()
        .gap_1p5()
        .child(muted("Recent ledger", p))
        .when(entries.is_empty(), |col| {
            col.child(muted("No recent operations or commits yet.", p))
        })
        .children(
            entries
                .into_iter()
                .enumerate()
                .map(|(i, (ts, text, page, oid))| {
                    row()
                        .id(("overview-recent", i))
                        .w_full()
                        .gap_2p5()
                        .py_0p5()
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover))
                        .on_click(cx.listener(move |s, _, window, cx| {
                            if let Some(oid) = oid.as_deref() {
                                s.open_commit(oid, window, cx);
                            } else {
                                s.navigate(page);
                                window.focus(&s.focus, cx);
                                cx.notify();
                            }
                        }))
                        .child(mono(ts).text_color(p.fg_subtle).w(px(38.0)).flex_none())
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.0))
                                .text_color(p.fg_muted)
                                .truncate()
                                .child(text),
                        )
                }),
        )
}

/// Condensed 6-cell bottom telemetry strip shown in Expanded Canvas Mode (Image 2).
#[allow(clippy::too_many_arguments)]
fn expanded_footer_matrix(
    s: &Desktop,
    filtered_history: &[&HistoryRow],
    total_commits: usize,
    agent_commits: usize,
    sessions_count: usize,
    ops_count: usize,
    mode: Mode,
    zoom: u32,
    cx: &Context<Desktop>,
    p: &Palette,
) -> impl IntoElement {
    let filter_label = match s.history_filter {
        1 => "Human",
        2 => "Agent",
        3 => "Checkpoints",
        _ => "All",
    };
    let ready = s
        .availability
        .sources
        .iter()
        .filter(|src| src.state.is_available())
        .count();
    let total_surfaces = s.availability.sources.len();
    let top_author = filtered_history
        .first()
        .map(|r| r.author.clone())
        .unwrap_or_else(|| "—".to_string());

    column()
        .flex_none()
        .w_full()
        .gap_0()
        .border_t_1()
        .border_color(p.border)
        .bg(blueprint_panel_bg(mode))
        .child(
            row()
                .h(scaled(74.0, zoom))
                .items_stretch()
                .gap_0()
                .child(
                    column()
                        .id("exp-cell-filter")
                        .flex_1()
                        .px_5()
                        .py_2p5()
                        .gap_1()
                        .border_r_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover))
                        .on_click(cx.listener(|s, _, _, cx| {
                            s.history_filter = (s.history_filter + 1) % 4;
                            cx.notify();
                        }))
                        .child(muted("Filter", p))
                        .child(
                            div()
                                .text_size(scaled(16.0, zoom))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg)
                                .child(filter_label),
                        )
                        .child(muted(
                            format!("{} of {total_commits} commits", filtered_history.len()),
                            p,
                        )),
                )
                .child(
                    column()
                        .id("exp-cell-surfaces")
                        .flex_1()
                        .px_5()
                        .py_2p5()
                        .gap_1()
                        .border_r_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover))
                        .on_click(cx.listener(|s, _, _, cx| {
                            s.health_open = true;
                            cx.notify();
                        }))
                        .child(muted("Surfaces", p))
                        .child(
                            div()
                                .text_size(scaled(16.0, zoom))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg)
                                .child(format!("{ready} / {total_surfaces} available")),
                        )
                        .child(muted("Read-only local inspection", p)),
                )
                .child(
                    column()
                        .id("exp-cell-dist")
                        .flex_1()
                        .px_5()
                        .py_2p5()
                        .gap_1()
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover))
                        .on_click(cx.listener(|s, _, window, cx| {
                            s.navigate(Page::Sessions);
                            window.focus(&s.focus, cx);
                            cx.notify();
                        }))
                        .child(muted("Provenance", p))
                        .child(
                            row()
                                .gap_1()
                                .children(
                                    (0..5).map(|i| {
                                        div().size(px(6.0)).rounded(px(1.5)).bg(p.chart[i])
                                    }),
                                )
                                .child(mono(format!("{sessions_count} sessions")).text_color(p.fg)),
                        )
                        .child(muted(format!("{agent_commits} agent-authored commits"), p)),
                ),
        )
        .child(
            row()
                .h(scaled(74.0, zoom))
                .items_stretch()
                .gap_0()
                .border_t_1()
                .border_color(p.border)
                .child(
                    column()
                        .flex_1()
                        .px_5()
                        .py_2p5()
                        .gap_1()
                        .border_r_1()
                        .border_color(p.border)
                        .child(muted("Cadence", p))
                        .child(
                            div()
                                .font_family("JetBrains Mono")
                                .text_size(scaled(16.0, zoom))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg)
                                .child(format!("↓ {total_commits} cmt · ↑ {ops_count} ops")),
                        ),
                )
                .child(
                    column()
                        .flex_1()
                        .px_5()
                        .py_2p5()
                        .gap_1()
                        .border_r_1()
                        .border_color(p.border)
                        .child(muted("Latest author", p))
                        .child(
                            div()
                                .text_size(scaled(16.0, zoom))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.fg)
                                .truncate()
                                .child(top_author),
                        ),
                )
                .child(
                    column()
                        .id("exp-cell-live")
                        .flex_1()
                        .px_5()
                        .py_2p5()
                        .gap_1()
                        .cursor_pointer()
                        .hover(|v| v.bg(p.hover))
                        .on_click(cx.listener(|s, _, window, cx| {
                            s.navigate(Page::Operations);
                            window.focus(&s.focus, cx);
                            cx.notify();
                        }))
                        .child(muted("Ledger", p))
                        .child(
                            row()
                                .gap_1p5()
                                .child(div().size(px(6.0)).rounded(px(1.5)).bg(p.success))
                                .child(
                                    div()
                                        .text_size(scaled(15.0, zoom))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.fg)
                                        .child("Live snapshot"),
                                ),
                        )
                        .child(muted("Click to open Operations v2", p)),
                ),
        )
}

fn outlined_pill(
    id: &'static str,
    label_text: &'static str,
    highlighted: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    p: &Palette,
) -> impl IntoElement {
    div()
        .id(id)
        .px_3()
        .py_1p5()
        .rounded(px(16.0))
        .border_1()
        .border_color(if highlighted {
            p.accent
        } else {
            p.border_strong
        })
        .bg(if highlighted {
            p.selection
        } else {
            gpui::transparent_black()
        })
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(if highlighted { p.fg } else { p.fg_muted })
        .cursor_pointer()
        .hover(|v| v.border_color(p.accent).text_color(p.fg))
        .on_click(on_click)
        .child(label_text)
}

fn canvas_ctrl_btn(
    id: &'static str,
    text: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    p: &Palette,
) -> impl IntoElement {
    div()
        .id(id)
        .px_1p5()
        .py_0p5()
        .rounded(px(4.0))
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.fg_muted)
        .cursor_pointer()
        .hover(|v| v.bg(p.hover).text_color(p.fg))
        .on_click(on_click)
        .child(text)
}

fn attribution_filter(index: usize) -> AttributionFilter {
    match index {
        1 => AttributionFilter::Human,
        2 => AttributionFilter::AgentAuthored,
        3 => AttributionFilter::HasCheckpoint,
        _ => AttributionFilter::All,
    }
}

fn compute_cadence_bars(rows: &[HistoryRow], buckets: usize) -> Vec<CadenceBar> {
    if buckets == 0 {
        return Vec::new();
    }
    if rows.is_empty() {
        return vec![
            CadenceBar {
                height_ratio: 0.08,
                agent_heavy: false,
                recent_burst: false,
            };
            buckets
        ];
    }
    let min_ts = rows.iter().map(|r| r.timestamp).min().unwrap_or(0);
    let max_ts = rows.iter().map(|r| r.timestamp).max().unwrap_or(min_ts);
    let span = max_ts.saturating_sub(min_ts).max(1);

    let mut total_counts = vec![0usize; buckets];
    let mut agent_counts = vec![0usize; buckets];
    for (idx, row) in rows.iter().enumerate() {
        let bucket = if max_ts == min_ts {
            (idx * buckets) / rows.len().max(1)
        } else {
            (((row.timestamp.saturating_sub(min_ts)) as f64 / span as f64)
                * (buckets.saturating_sub(1)) as f64)
                .round() as usize
        }
        .min(buckets - 1);
        total_counts[bucket] += 1;
        if row.sessions > 0 {
            agent_counts[bucket] += 1;
        }
    }
    let peak = total_counts.iter().copied().max().unwrap_or(1).max(1);
    total_counts
        .into_iter()
        .zip(agent_counts)
        .enumerate()
        .map(|(i, (count, agent_c))| CadenceBar {
            height_ratio: if count == 0 {
                0.06
            } else {
                (count as f32 / peak as f32).clamp(0.14, 1.0)
            },
            agent_heavy: agent_c > 0,
            recent_burst: i >= buckets * 2 / 3 && count > 0,
        })
        .collect()
}

fn compute_top_contributors(rows: &[HistoryRow]) -> Vec<(String, usize, bool)> {
    let mut map: HashMap<String, (usize, bool)> = HashMap::new();
    for row in rows {
        let entry = map.entry(row.author.clone()).or_insert((0, false));
        entry.0 += 1;
        if row.sessions > 0 {
            entry.1 = true;
        }
    }
    let mut list: Vec<(String, usize, bool)> = map
        .into_iter()
        .map(|(author, (count, is_agent))| (author, count, is_agent))
        .collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list
}

#[cfg(test)]
mod tests {
    use super::{compute_cadence_bars, compute_top_contributors};
    use crate::data::HistoryRow;

    fn sample(author: &str, ts: usize, sessions: i64) -> HistoryRow {
        HistoryRow {
            oid: format!("{ts:040}"),
            short: format!("{ts:07}"),
            author: author.to_string(),
            subject: "commit".to_string(),
            body: String::new(),
            gpg_signature: None,
            timestamp: ts,
            parents: 1,
            parent_oids: Vec::new(),
            sessions,
            checkpoints: 0,
        }
    }

    #[test]
    fn cadence_histogram_normalizes_buckets() {
        let rows = vec![
            sample("alice", 100, 0),
            sample("bob", 150, 1),
            sample("alice", 200, 0),
        ];
        let bars = compute_cadence_bars(&rows, 8);
        assert_eq!(bars.len(), 8);
        assert!(bars.iter().any(|b| b.agent_heavy));
        assert!(bars.iter().all(|b| b.height_ratio <= 1.0));
    }

    #[test]
    fn contributors_sort_by_commit_count() {
        let rows = vec![
            sample("bob", 100, 1),
            sample("alice", 110, 0),
            sample("alice", 120, 0),
        ];
        let top = compute_top_contributors(&rows);
        assert_eq!(top[0].0, "alice");
        assert_eq!(top[0].1, 2);
        assert_eq!(top[1].0, "bob");
        assert!(top[1].2);
    }
}
