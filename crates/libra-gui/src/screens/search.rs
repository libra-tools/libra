//! Full-screen search fallback (primary quick jump runs in the floating command palette).

use ely_gpui_component::{
    forms::SearchInput,
    primitives::Icon,
    theme::{ControlSize, IconSize, Palette},
};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};

use super::super::{
    desktop::{Desktop, Page},
    theme::{PageTier, display_source_state, page_icon, page_tier, source_state_tone},
    widgets::{column, label, mono, muted, row, title, tone_badge},
};

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let query = s.query.trim().to_lowercase();
    let matches_query = |page: &Page| page.label().to_lowercase().contains(&query);
    let live: Vec<Page> = Page::ALL
        .iter()
        .copied()
        .filter(|page| page_tier(*page) == PageTier::Live && matches_query(page))
        .collect();
    let previews: Vec<Page> = Page::ALL
        .iter()
        .copied()
        .filter(|page| {
            page_tier(*page) != PageTier::Live && *page != Page::Search && matches_query(page)
        })
        .collect();
    let availability = &s.availability;

    column()
        .id("search-results")
        .size_full()
        .overflow_y_scroll()
        .items_center()
        .p_6()
        .bg(p.surface)
        .child(
            column()
                .w_full()
                .max_w(px(720.0))
                .gap_4()
                .child(title("Command search"))
                .child(SearchInput::new("full-page-search", &s.input).size(ControlSize::Sm))
                .when(!live.is_empty(), |col| {
                    col.child(label("Live workspaces", p)).child(
                        column()
                            .gap_1()
                            .children(live.iter().copied().map(|page| page_link_row(page, cx, p))),
                    )
                })
                .when(!previews.is_empty(), |col| {
                    col.child(label("Roadmap previews", p)).child(
                        column().gap_1().children(
                            previews
                                .iter()
                                .copied()
                                .map(|page| page_link_row(page, cx, p)),
                        ),
                    )
                })
                .when(live.is_empty() && previews.is_empty(), |col| {
                    col.child(muted("No views match the query.", p))
                })
                .child(label("Observed data surfaces", p))
                .child(
                    column()
                        .gap_0()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(p.border)
                        .overflow_hidden()
                        .children(availability.sources.iter().enumerate().map(|(i, source)| {
                            row()
                                .px_3()
                                .py_2()
                                .when(i > 0, |r| r.border_t_1().border_color(p.border))
                                .child(mono(source.name).flex_1().text_color(p.fg))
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

fn page_link_row(page: Page, cx: &Context<Desktop>, p: &Palette) -> impl IntoElement {
    row()
        .id(SharedString::from(format!("search-page-{}", page.key())))
        .px_3()
        .py_2()
        .rounded(px(6.0))
        .bg(p.bg)
        .cursor_pointer()
        .hover(|v| v.bg(p.hover))
        .on_click(cx.listener(move |s, _, window, cx| {
            s.navigate(page);
            window.focus(&s.focus, cx);
            cx.notify();
        }))
        .child(
            Icon::new(page_icon(page))
                .size(IconSize::Sm)
                .color(p.fg_muted),
        )
        .child(
            div()
                .flex_1()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.fg)
                .child(page.label()),
        )
        .when_some(page.shortcut(), |r, sc| {
            r.child(mono(sc).text_color(p.fg_subtle))
        })
}
