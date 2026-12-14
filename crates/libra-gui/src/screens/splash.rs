//! Startup splash: real repository context and data-surface availability.

use ely_gpui_component::theme::Palette;
use gpui::{AnyElement, Context, FontWeight, IntoElement, ParentElement, Styled, div, img, px};

use super::super::{
    desktop::Desktop,
    theme::{display_source_state, source_state_tone},
    widgets::{card, column, label, mono, muted, row, title, tone_badge},
};

pub fn render(s: &Desktop, _cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let availability = &s.availability;
    let repo_label = if availability.repo_label == "未检查" {
        "Unchecked".to_string()
    } else {
        availability.repo_label.clone()
    };

    column()
        .size_full()
        .items_center()
        .justify_center()
        .p_6()
        .child(
            card(p)
                .w(px(440.0))
                .gap_4()
                .child(
                    row()
                        .gap_3()
                        .child(img("libra/logo.svg").size(px(34.0)))
                        .child(
                            column()
                                .flex_1()
                                .gap_0p5()
                                .child(title("Libra"))
                                .child(muted(format!("v{}", env!("CARGO_PKG_VERSION")), p)),
                        )
                        .child(tone_badge(
                            display_source_state(&availability.repo),
                            source_state_tone(&availability.repo),
                            p,
                        )),
                )
                .child(
                    mono(format!(
                        "{} · {} · HEAD {} · {}",
                        repo_label,
                        availability.branch,
                        availability.head,
                        availability.object_format
                    ))
                    .text_color(p.fg_muted),
                )
                .child(div().h_px().bg(p.border))
                .child(label("Data surfaces", p))
                .child(
                    column()
                        .gap_1p5()
                        .children(availability.sources.iter().map(|source| {
                            row()
                                .child(
                                    mono(source.name)
                                        .flex_1()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.fg),
                                )
                                .child(tone_badge(
                                    display_source_state(&source.state),
                                    source_state_tone(&source.state),
                                    p,
                                ))
                        })),
                ),
        )
        .into_any_element()
}
