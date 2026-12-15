//! Capability map: structured availability matrix for all observed local data surfaces.

use ely_gpui_component::theme::Palette;
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};

use super::super::{
    desktop::Desktop,
    theme::{display_source_state, source_state_tone},
    widgets::{column, label, mono, muted, row, title, tone_badge},
};

pub fn render(s: &Desktop, _cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let availability = &s.availability;
    column()
        .id("capabilities-scroll")
        .size_full()
        .overflow_y_scroll()
        .p_6()
        .gap_4()
        .bg(p.surface)
        .child(
            column()
                .max_w(px(760.0))
                .gap_4()
                .child(
                    column()
                        .gap_1()
                        .child(title("Capability map"))
                        .child(muted(
                            "Each data surface reflects the read-only state actually observed by the background worker.",
                            p,
                        )),
                )
                .child(
                    column()
                        .gap_0()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(p.border)
                        .overflow_hidden()
                        .child(
                            row()
                                .px_4()
                                .py_2()
                                .bg(p.bg)
                                .child(label("Surface", p).w(px(140.0)))
                                .child(label("Observed state", p).w(px(160.0)))
                                .child(label("Guidance", p).flex_1()),
                        )
                        .children(availability.sources.iter().map(|source| {
                            let tone = source_state_tone(&source.state);
                            let guidance = source.state.hint().unwrap_or(match source.state {
                                crate::data::SourceState::Available => "Ready for read-only inspection",
                                crate::data::SourceState::Absent => "Not created in this repository yet",
                                crate::data::SourceState::Unchecked => "Waiting for initial worker probe",
                                _ => "Inspect via CLI",
                            });
                            row()
                                .px_4()
                                .py_3()
                                .bg(p.surface)
                                .border_t_1()
                                .border_color(p.border)
                                .child(
                                    mono(source.name)
                                        .w(px(140.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.fg),
                                )
                                .child(
                                    div()
                                        .w(px(160.0))
                                        .flex()
                                        .child(tone_badge(
                                            display_source_state(&source.state),
                                            tone,
                                            p,
                                        )),
                                )
                                .child(
                                    muted(guidance, p)
                                        .flex_1()
                                        .min_w(px(0.0)),
                                )
                        })),
                )
                .when(!availability.repo.is_available(), |col| {
                    col.child(muted(
                        format!(
                            "Repository state: {}",
                            display_source_state(&availability.repo)
                        ),
                        p,
                    ))
                }),
        )
        .into_any_element()
}
