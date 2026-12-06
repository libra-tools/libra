//! About Libra: build metadata, repository identity, and data-surface summary.

use ely_gpui_component::theme::Palette;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::FluentBuilder, px,
};

use super::super::{
    desktop::Desktop,
    theme::{display_source_state, source_state_tone},
    widgets::{column, label, meta_cell, mono, muted, row, title, tone_badge},
};

pub fn render(s: &Desktop, _cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let availability = &s.availability;
    let repo_label = if availability.repo_label == "未检查" {
        "Unchecked".to_string()
    } else {
        availability.repo_label.clone()
    };

    column()
        .id("about-scroll")
        .size_full()
        .overflow_y_scroll()
        .p_6()
        .bg(p.surface)
        .child(
            column()
                .max_w(px(700.0))
                .gap_5()
                .child(
                    row()
                        .gap_3()
                        .child(img("libra/logo.svg").size(px(36.0)))
                        .child(
                            column()
                                .gap_0p5()
                                .child(title("About Libra"))
                                .child(mono(format!(
                                    "v{} · {} · {}",
                                    env!("CARGO_PKG_VERSION"),
                                    std::env::consts::OS,
                                    std::env::consts::ARCH
                                ))
                                .text_color(p.fg_muted)),
                        ),
                )
                .child(div().h_px().bg(p.border))
                .child(
                    column()
                        .gap_2()
                        .child(label("Repository context", p))
                        .child(
                            row()
                                .flex_wrap()
                                .gap_6()
                                .child(meta_cell("Worktree", repo_label, true, p))
                                .child(meta_cell("Branch", availability.branch.clone(), true, p))
                                .child(meta_cell("HEAD", availability.head.clone(), true, p))
                                .child(meta_cell(
                                    "Format",
                                    availability.object_format.clone(),
                                    true,
                                    p,
                                ))
                                .child(meta_cell(
                                    "Status",
                                    display_source_state(&availability.repo),
                                    false,
                                    p,
                                )),
                        ),
                )
                .child(
                    column()
                        .gap_2()
                        .child(label("Data surfaces", p))
                        .child(
                            column()
                                .gap_0()
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(p.border)
                                .overflow_hidden()
                                .children(availability.sources.iter().enumerate().map(
                                    |(i, source)| {
                                        let tone = source_state_tone(&source.state);
                                        row()
                                            .px_4()
                                            .py_2p5()
                                            .bg(p.surface)
                                            .when(i > 0, |r| {
                                                r.border_t_1().border_color(p.border)
                                            })
                                            .child(
                                                mono(source.name)
                                                    .flex_1()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.fg),
                                            )
                                            .child(tone_badge(
                                                display_source_state(&source.state),
                                                tone,
                                                p,
                                            ))
                                    },
                                )),
                        ),
                )
                .child(muted(
                    "Desktop window built with GPUI and Ely GPUI Components. All reads run off the main thread in read-only mode.",
                    p,
                )),
        )
        .into_any_element()
}
