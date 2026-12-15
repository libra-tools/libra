//! Welcome surface: repository summary inside a repo, clean launcher outside.

use ely_gpui_component::{
    buttons::{Button, ButtonVariant},
    primitives::{Icon, IconName},
    theme::{ControlSize, IconSize, Palette},
};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, img, prelude::FluentBuilder, px,
};

use super::super::{
    data::SourceState,
    desktop::{Desktop, Page},
    theme::{display_source_state, source_state_tone},
    widgets::{
        card, code_copyable, column, label, meta_cell, mono, muted, row, subheading, title,
        tone_badge,
    },
};

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let availability = &s.availability;
    let repo_name = if availability.repo_label == "未检查" {
        "Unchecked".to_string()
    } else {
        availability.repo_label.clone()
    };

    column()
        .id("welcome-scroll")
        .size_full()
        .overflow_y_scroll()
        .items_center()
        .p_8()
        .child(
            column()
                .w_full()
                .max_w(px(740.0))
                .gap_6()
                .child(
                    row()
                        .gap_4()
                        .child(img("libra/logo.svg").size(px(44.0)))
                        .child(
                            column()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(24.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.fg)
                                        .child("Libra"),
                                )
                                .child(muted(
                                    "Version control that remembers how code and agent work were created.",
                                    p,
                                )),
                        ),
                )
                .when(availability.repo.is_available(), |body| {
                    body.child(
                        card(p)
                            .gap_4()
                            .child(
                                row()
                                    .child(subheading("Active repository"))
                                    .child(div().flex_1())
                                    .child(tone_badge(
                                        display_source_state(&availability.repo),
                                        source_state_tone(&availability.repo),
                                        p,
                                    )),
                            )
                            .child(
                                row()
                                    .flex_wrap()
                                    .gap_6()
                                    .child(meta_cell("Worktree", repo_name.clone(), true, p))
                                    .child(meta_cell("Branch", availability.branch.clone(), true, p))
                                    .child(meta_cell("HEAD", availability.head.clone(), true, p))
                                    .child(meta_cell(
                                        "Object format",
                                        availability.object_format.clone(),
                                        true,
                                        p,
                                    )),
                            )
                            .child(
                                row()
                                    .gap_2()
                                    .child(
                                        Button::new("welcome-open-history", "Open Command Deck")
                                            .size(ControlSize::Sm)
                                            .variant(ButtonVariant::Primary)
                                            .on_click(cx.listener(|s, _, window, cx| {
                                                s.navigate(Page::Overview);
                                                window.focus(&s.focus, cx);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("welcome-open-sessions", "Browse Sessions")
                                            .size(ControlSize::Sm)
                                            .variant(ButtonVariant::Secondary)
                                            .on_click(cx.listener(|s, _, window, cx| {
                                                s.navigate(Page::Sessions);
                                                window.focus(&s.focus, cx);
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        column()
                            .gap_2()
                            .child(label("Observed data surfaces", p))
                            .child(
                                column()
                                    .gap_0()
                                    .rounded(px(8.0))
                                    .border_1()
                                    .border_color(p.border)
                                    .bg(p.surface)
                                    .overflow_hidden()
                                    .children(availability.sources.iter().enumerate().map(
                                        |(i, source)| {
                                            let tone = source_state_tone(&source.state);
                                            row()
                                                .px_4()
                                                .py_2p5()
                                                .when(i > 0, |r| {
                                                    r.border_t_1().border_color(p.border)
                                                })
                                                .child(
                                                    div()
                                                        .size(px(6.0))
                                                        .rounded_full()
                                                        .bg(tone.fg(p)),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .text_size(px(13.0))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(p.fg)
                                                        .child(source.name),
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
                })
                .when(
                    !availability.repo.is_available()
                        && !matches!(availability.repo, SourceState::Absent),
                    |body| {
                        body.child(
                            card(p)
                                .gap_2()
                                .child(
                                    row()
                                        .gap_2()
                                        .child(
                                            Icon::new(IconName::TriangleAlert)
                                                .size(IconSize::Sm)
                                                .color(source_state_tone(&availability.repo).fg(p)),
                                        )
                                        .child(subheading(format!(
                                            "Repository is {}",
                                            display_source_state(&availability.repo)
                                        ))),
                                )
                                .child(muted(
                                    availability
                                        .repo
                                        .hint()
                                        .unwrap_or("Retry refreshing or inspect the repository with the CLI."),
                                    p,
                                )),
                        )
                    },
                )
                .when(matches!(availability.repo, SourceState::Absent), |body| {
                    body.child(
                        card(p)
                            .gap_4()
                            .child(
                                column()
                                    .gap_1()
                                    .child(title("No Libra repository in this directory"))
                                    .child(muted(
                                        "Launch `libra ui` inside an initialized repository, or create one from your terminal using the commands below.",
                                        p,
                                    )),
                            )
                            .child(
                                column()
                                    .gap_3()
                                    .child(
                                        column()
                                            .gap_1()
                                            .child(subheading("Initialize a new repository"))
                                            .child(code_copyable("copy-init-cmd", "libra init", p)),
                                    )
                                    .child(
                                        column()
                                            .gap_1()
                                            .child(subheading("Clone an existing repository"))
                                            .child(code_copyable(
                                                "copy-clone-cmd",
                                                "libra clone <repository-url>",
                                                p,
                                            )),
                                    )
                                    .child(
                                        column()
                                            .gap_1()
                                            .child(subheading("Restore from Libra cloud backup"))
                                            .child(code_copyable(
                                                "copy-restore-cmd",
                                                format!(
                                                    "libra cloud restore {}",
                                                    crate::screens::cloud::IMPORT_EXAMPLE
                                                ),
                                                p,
                                            )),
                                    ),
                            )
                            .child(
                                row()
                                    .child(mono("Read-only desktop window").text_color(p.fg_subtle))
                                    .child(div().flex_1())
                                    .child(
                                        Button::new("welcome-refresh", "Check directory again")
                                            .size(ControlSize::Sm)
                                            .variant(ButtonVariant::Secondary)
                                            .on_click(cx.listener(|s, _, _, cx| {
                                                s.refresh(cx);
                                            })),
                                    ),
                            ),
                    )
                }),
        )
        .into_any_element()
}
