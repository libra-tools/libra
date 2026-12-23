//! Appearance, account, and capture privacy settings using native Ely controls.

use ely_gpui_component::{
    buttons::{Button, ButtonVariant, SegmentedControl},
    forms::{Choice, Select, Switch},
    theme::{ActiveTheme, ControlSize, Mode, Palette, Theme},
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px,
};

use super::super::{
    blueprint::{ZOOM_STEPS, step_zoom},
    desktop::Desktop,
    theme::SemanticTone,
    widgets::{
        action, agent, card, column, label, mono, muted, note, row, subheading, table, title,
        tone_badge,
    },
};

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    let dark = cx.theme().is_dark();
    let active_theme = if dark { "dark" } else { "light" };
    let semantic_summaries = s.toggles.get("semantic-summaries").copied().unwrap_or(true);
    let raw_export_confirm = s.toggles.get("raw-export-confirm").copied().unwrap_or(true);

    row()
        .size_full()
        .items_stretch()
        .gap_0()
        .child(
            column()
                .w(px(220.0))
                .flex_none()
                .p_4()
                .gap_1()
                .bg(p.sunken)
                .border_r_1()
                .border_color(p.border)
                .child(title("Settings"))
                .child(div().h(px(8.0)))
                .children(
                    ["Appearance", "Account & tokens", "Capture & privacy"]
                        .iter()
                        .enumerate()
                        .map(|(i, text)| {
                            Button::new(("setting-tab", i), *text)
                                .size(ControlSize::Sm)
                                .variant(if s.tab == i {
                                    ButtonVariant::Subtle
                                } else {
                                    ButtonVariant::Ghost
                                })
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    s.tab = i;
                                    cx.notify();
                                }))
                        }),
                )
                .child(div().flex_1())
                .child(muted(format!("Libra v{}", env!("CARGO_PKG_VERSION")), p)),
        )
        .child(
            column()
                .id("settings-content")
                .overflow_y_scroll()
                .flex_1()
                .p_6()
                .bg(p.surface)
                .child(
                    column()
                        .max_w(px(680.0))
                        .gap_5()
                        .when(s.tab == 0, |d| {
                            d.child(title("Appearance & layout zoom"))
                                .child(
                                    card(p)
                                        .gap_3()
                                        .child(subheading("Color theme"))
                                        .child(muted(
                                            "Deep Cobalt Blueprint is default; switch to Cyanotype Vellum for daylight rooms.",
                                            p,
                                        ))
                                        .child(
                                            SegmentedControl::new(
                                                "settings-theme-mode",
                                                active_theme,
                                            )
                                            .size(ControlSize::Sm)
                                            .segment("dark", "Blueprint Dark", None)
                                            .segment("light", "Cyanotype Light", None)
                                            .segment("system", "System", None)
                                            .on_change(|value, window, cx| match value.as_ref() {
                                                "light" => Theme::set_mode_now(Mode::Light, cx),
                                                "dark" => Theme::set_mode_now(Mode::Dark, cx),
                                                _ => Theme::set_mode_now(
                                                    window.appearance().into(),
                                                    cx,
                                                ),
                                            }),
                                        ),
                                )
                                .child(
                                    card(p)
                                        .gap_3()
                                        .child(
                                            row()
                                                .child(subheading("Layout scale"))
                                                .child(div().flex_1())
                                                .child(
                                                    mono(format!("{}%", s.ui_zoom))
                                                        .text_color(p.accent),
                                                ),
                                        )
                                        .child(muted(
                                            format!(
                                                "Zoom the engineering data grid, typography, and telemetry panels ({} / {} / {}).",
                                                crate::desktop::shortcut_label("+"),
                                                crate::desktop::shortcut_label("−"),
                                                crate::desktop::shortcut_label("0")
                                            ),
                                            p,
                                        ))
                                        .child(
                                            row()
                                                .flex_wrap()
                                                .gap_1p5()
                                                .child(
                                                    Button::new("settings-zoom-out", "Zoom out")
                                                        .size(ControlSize::Sm)
                                                        .variant(ButtonVariant::Secondary)
                                                        .on_click(cx.listener(|s, _, window, cx| {
                                                            let next = step_zoom(s.ui_zoom, -1);
                                                            s.apply_zoom(next, window, cx);
                                                        })),
                                                )
                                                .children(ZOOM_STEPS.iter().copied().map(|pct| {
                                                    Button::new(
                                                        ("settings-zoom-pct", pct as usize),
                                                        format!("{pct}%"),
                                                    )
                                                    .size(ControlSize::Sm)
                                                    .variant(if s.ui_zoom == pct {
                                                        ButtonVariant::Primary
                                                    } else {
                                                        ButtonVariant::Ghost
                                                    })
                                                    .on_click(cx.listener(move |s, _, window, cx| {
                                                        s.apply_zoom(pct, window, cx);
                                                    }))
                                                }))
                                                .child(
                                                    Button::new("settings-zoom-in", "Zoom in")
                                                        .size(ControlSize::Sm)
                                                        .variant(ButtonVariant::Secondary)
                                                        .on_click(cx.listener(|s, _, window, cx| {
                                                            let next = step_zoom(s.ui_zoom, 1);
                                                            s.apply_zoom(next, window, cx);
                                                        })),
                                                ),
                                        ),
                                )
                        })
                        .when(s.tab == 1, |d| {
                            d.child(title("Account & tokens"))
                                .child(note(
                                    "Account and token controls below are an interactive layout preview. Manage live credentials with `libra auth`.",
                                    p,
                                ))
                                .child(
                                    card(p).child(
                                        row()
                                            .child(agent("You"))
                                            .child(
                                                column()
                                                    .gap_0p5()
                                                    .child(subheading("Signed in to libra.tools"))
                                                    .child(muted(
                                                        "via GitHub · token expires in 27 days",
                                                        p,
                                                    )),
                                            )
                                            .child(div().flex_1())
                                            .child(action("refresh-token", "Refresh", false, cx))
                                            .child(action("sign-out", "Sign out", false, cx)),
                                    ),
                                )
                                .child(
                                    row()
                                        .child(subheading("Host tokens"))
                                        .child(div().flex_1())
                                        .child(action("add-token", "Add token…", false, cx)),
                                )
                                .child(table(
                                    &["Host", "User", "Stored in", "Status"],
                                    &[
                                        vec!["git.acme.internal:443", "eli", "keyring", "valid"],
                                        vec!["mega.acme.internal:443", "eli", "file", "expired"],
                                    ],
                                    p,
                                ))
                                .child(
                                    column()
                                        .gap_1p5()
                                        .child(label("Token storage", p))
                                        .child(
                                            Select::new(
                                                "settings-token-storage",
                                                [
                                                    Choice::new(
                                                        "encrypted",
                                                        "Encrypted file (default)",
                                                    ),
                                                    Choice::new("keyring", "OS Keyring"),
                                                ],
                                            )
                                            .size(ControlSize::Sm)
                                            .selected(SharedString::from(
                                                s.settings_token_storage.clone(),
                                            ))
                                            .on_change(cx.listener(
                                                |s, value: &SharedString, _, cx| {
                                                    s.settings_token_storage = value.to_string();
                                                    cx.notify();
                                                },
                                            )),
                                        ),
                                )
                                .child(
                                    column()
                                        .gap_1p5()
                                        .child(label("After a successful password prompt", p))
                                        .child(
                                            Select::new(
                                                "settings-password-prompt",
                                                [
                                                    Choice::new("ask", "Ask to save (default No)"),
                                                    Choice::new("never", "Never save"),
                                                    Choice::new("always", "Always save"),
                                                ],
                                            )
                                            .size(ControlSize::Sm)
                                            .selected(SharedString::from(
                                                s.settings_password_prompt.clone(),
                                            ))
                                            .on_change(cx.listener(
                                                |s, value: &SharedString, _, cx| {
                                                    s.settings_password_prompt = value.to_string();
                                                    cx.notify();
                                                },
                                            )),
                                        ),
                                )
                        })
                        .when(s.tab == 2, |d| {
                            d.child(title("Capture & privacy")).child(
                                card(p)
                                    .gap_4()
                                    .child(row().child(tone_badge(
                                        "Credential redaction is always enabled for transcripts and tool output",
                                        SemanticTone::Success,
                                        p,
                                    )))
                                    .child({
                                        let entity = cx.entity();
                                        Switch::new("semantic-summaries", semantic_summaries)
                                            .label("Show AI semantic summaries (readable content only)")
                                            .on_change(move |on, _, cx| {
                                                entity.update(cx, |s, cx| {
                                                    s.toggles.insert("semantic-summaries", on);
                                                    cx.notify();
                                                });
                                            })
                                    })
                                    .child({
                                        let entity = cx.entity();
                                        Switch::new("raw-export-confirm", raw_export_confirm)
                                            .label("Require confirmation before raw export")
                                            .on_change(move |on, _, cx| {
                                                entity.update(cx, |s, cx| {
                                                    s.toggles.insert("raw-export-confirm", on);
                                                    cx.notify();
                                                });
                                            })
                                    })
                                    .child(
                                        column()
                                            .gap_1p5()
                                            .child(label(
                                                "Clean up checkpoints of stopped sessions after",
                                                p,
                                            ))
                                            .child(
                                                Select::new(
                                                    "settings-checkpoint-cleanup",
                                                    [
                                                        Choice::new("never", "Never"),
                                                        Choice::new("30d", "30 days"),
                                                        Choice::new("90d", "90 days"),
                                                    ],
                                                )
                                                .size(ControlSize::Sm)
                                                .selected(SharedString::from(
                                                    s.settings_checkpoint_cleanup.clone(),
                                                ))
                                                .on_change(cx.listener(
                                                    |s, value: &SharedString, _, cx| {
                                                        s.settings_checkpoint_cleanup =
                                                            value.to_string();
                                                        cx.notify();
                                                    },
                                                )),
                                            ),
                                    ),
                            )
                        }),
                ),
        )
        .into_any_element()
}
