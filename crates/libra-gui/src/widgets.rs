//! Shared native desktop primitives following the Precision Ledger design system.
//!
//! Typography is strictly bounded to two bundled families (`Inter` and
//! `JetBrains Mono`) across three body sizes:
//! - Heading: `18px` SemiBold
//! - Body:    `13px` Regular / Medium / SemiBold
//! - Meta:    `12px` Regular / Medium (and monospace identifiers)
//!
//! All colors come from the active [`Palette`] so Light and Dark modes stay
//! crisp and WCAG AA compliant with zero hardcoded light-mode hex literals.

use ely_gpui_component::{
    buttons::{Button, ButtonVariant, CopyButton},
    forms::Choice,
    navigation::Tabs,
    primitives::{Icon, IconName},
    theme::{ActiveTheme, ControlSize, Elevation, IconSize, Palette},
};
use gpui::{
    App, AppContext, Context, Div, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, RenderOnce, SharedString, Stateful, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder, px,
};

use super::{
    data::GpgSignature,
    desktop::{Desktop, Page},
    theme::{SemanticTone, agent_dot_color},
};

/// Horizontal flex container aligned on center baseline.
pub fn row() -> Div {
    div().flex().flex_none().items_center().gap_2()
}

/// Vertical flex container with clean overflow discipline.
pub fn column() -> Div {
    div().flex().flex_col().gap_3().min_w(px(0.0))
}

/// Secondary meta text (`12px`, `fg_muted`).
pub fn muted(text: impl Into<SharedString>, p: &Palette) -> Div {
    div()
        .text_size(px(12.0))
        .text_color(p.fg_muted)
        .child(text.into())
}

/// Primary screen or inspector heading (`18px` SemiBold).
pub fn title(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(18.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

/// Section subheading differentiated by weight rather than extra font sizes (`13px` SemiBold).
pub fn subheading(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(13.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

/// Sentence-case group or column label (`12px` Medium, `fg_muted`).
///
/// Legacy ALL-CAPS strings from preview screens are normalized to sentence case
/// so labels read calmly without tracked-out uppercase kickers.
pub fn label(text: impl Into<SharedString>, p: &Palette) -> Div {
    let raw: SharedString = text.into();
    let normalized = normalize_label(raw.as_ref());
    div()
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(p.fg_muted)
        .child(normalized)
}

/// Monospace metadata, identifiers, paths, and tabular metrics (`12px`).
pub fn mono(text: impl Into<SharedString>) -> Div {
    div()
        .font_family("JetBrains Mono")
        .text_size(px(12.0))
        .child(text.into())
}

/// Top-level surface container with subtle hairline border.
pub fn card(p: &Palette) -> Div {
    column()
        .flex_none()
        .p_4()
        .rounded(px(8.0))
        .border_1()
        .border_color(p.border)
        .bg(p.surface)
}

/// Flush left-accent callout for contextual notes. Never wraps a nested card box.
pub fn note(text: impl Into<SharedString>, p: &Palette) -> Div {
    div()
        .flex_none()
        .px_3()
        .py_2()
        .rounded_r(px(6.0))
        .border_l_2()
        .border_color(p.border_strong)
        .bg(p.sunken)
        .text_size(px(12.0))
        .text_color(p.fg_muted)
        .child(text.into())
}

/// Theme-aware semantic pill for genuine status cells and semantic indicators.
pub fn tone_badge(text: impl Into<SharedString>, tone: SemanticTone, p: &Palette) -> Div {
    div()
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded(px(4.0))
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(tone.fg(p))
        .bg(tone.bg(p))
        .whitespace_nowrap()
        .child(text.into())
}

/// Compact GPG/SSH signature indicator badge that reveals abbreviated signature
/// metadata (format, algorithm, Key ID, fingerprint, and payload preview) on hover.
pub fn gpg_badge(id: impl Into<ElementId>, sig: &GpgSignature, p: &Palette) -> Stateful<Div> {
    let tip_sig = sig.clone();
    row()
        .id(id)
        .flex_none()
        .gap_1()
        .px_1p5()
        .py_0()
        .rounded(px(4.0))
        .bg(p.success_subtle)
        .border_1()
        .border_color(p.success.opacity(0.45))
        .hover(|v| v.border_color(p.success))
        .tooltip(move |_window, cx| {
            let sig = tip_sig.clone();
            cx.new(|_| GpgSignatureTooltip { sig }).into()
        })
        .child(
            Icon::new(IconName::Shield)
                .size(IconSize::Xs)
                .color(p.success),
        )
        .child(
            div()
                .font_family("JetBrains Mono")
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.success)
                .whitespace_nowrap()
                .child(sig.badge_label()),
        )
}

/// Floating tooltip card showing abbreviated GPG/SSH signature metadata on hover.
struct GpgSignatureTooltip {
    sig: GpgSignature,
}

impl Render for GpgSignatureTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let p = &theme.colors;
        let heading = if self.sig.format == "SSH" {
            "SSH Signature"
        } else {
            "GPG Signature"
        };
        let format_tag = match self.sig.algorithm.as_deref() {
            Some(algo) => format!("{} · {algo}", self.sig.format),
            None => self.sig.format.clone(),
        };

        div().pt(px(8.0)).child(
            column()
                .min_w(px(252.0))
                .max_w(px(348.0))
                .px_3()
                .py_2p5()
                .gap_1p5()
                .rounded(px(7.0))
                .bg(p.tooltip_bg)
                .border_1()
                .border_color(p.border_strong)
                .shadow(theme.elevation(Elevation::Floating))
                .font_family("Inter")
                .text_color(p.tooltip_fg)
                .child(
                    row()
                        .w_full()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Shield)
                                .size(IconSize::Xs)
                                .color(p.success),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.tooltip_fg)
                                .child(heading),
                        )
                        .child(div().flex_1())
                        .child(mono(format_tag).text_size(px(11.0)).text_color(p.accent)),
                )
                .when_some(self.sig.key_id.clone(), |card, key_id| {
                    card.child(tooltip_kv("Key ID", key_id, p))
                })
                .when_some(self.sig.fingerprint_short.clone(), |card, fp| {
                    card.child(tooltip_kv("Fingerprint", fp, p))
                })
                .when_some(self.sig.version.clone(), |card, ver| {
                    card.child(tooltip_kv("Version", ver, p))
                })
                .child(
                    column()
                        .pt_1()
                        .gap_1()
                        .border_t_1()
                        .border_color(p.border)
                        .child(
                            row()
                                .w_full()
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.tooltip_fg.opacity(0.65))
                                        .child("Signature"),
                                )
                                .child(div().flex_1())
                                .child(
                                    mono(format!("{} B", self.sig.byte_len))
                                        .text_size(px(10.5))
                                        .text_color(p.tooltip_fg.opacity(0.6)),
                                ),
                        )
                        .child(
                            mono(self.sig.preview.clone())
                                .text_size(px(11.0))
                                .text_color(p.tooltip_fg.opacity(0.9)),
                        ),
                ),
        )
    }
}

fn tooltip_kv(key: &'static str, value: String, p: &Palette) -> Div {
    row()
        .w_full()
        .gap_3()
        .child(
            div()
                .text_size(px(11.0))
                .text_color(p.tooltip_fg.opacity(0.65))
                .flex_none()
                .child(key),
        )
        .child(div().flex_1())
        .child(mono(value).text_size(px(11.0)).text_color(p.tooltip_fg))
}

/// Mode-aware semantic status pill preserving the legacy call signature for
/// roadmap preview screens while adapting cleanly to both Light and Dark themes.
#[derive(IntoElement)]
pub struct ThemeBadge {
    text: SharedString,
    tone: SemanticTone,
    compact: bool,
}

impl ThemeBadge {
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }
}

impl RenderOnce for ThemeBadge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = &cx.theme().colors;
        let base = tone_badge(self.text, self.tone, p);
        if self.compact {
            base.px_1().py_0()
        } else {
            base
        }
    }
}

pub fn badge(text: impl Into<SharedString>, color: u32, _background: u32) -> ThemeBadge {
    ThemeBadge {
        text: text.into(),
        tone: SemanticTone::from_legacy_fg(color),
        compact: false,
    }
}

/// Minimalist geometric dot indicating agent provenance, calibrated per theme.
#[derive(IntoElement)]
pub struct AgentDot {
    name: SharedString,
}

impl RenderOnce for AgentDot {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let dot_color = agent_dot_color(self.name.as_ref(), theme.mode(), &theme.colors);
        div()
            .size(px(7.0))
            .rounded(px(2.0))
            .bg(dot_color)
            .flex_none()
    }
}

/// Geometric agent marker (replaces loud pastel box badges across screens).
pub fn agent(name: &str) -> AgentDot {
    AgentDot {
        name: SharedString::from(name.to_string()),
    }
}

/// Theme-aware code well using `p.sunken` + hairline border (no dark holes in light mode).
#[derive(IntoElement)]
pub struct CodeBlock {
    text: SharedString,
    expand: bool,
}

impl CodeBlock {
    pub fn expand(mut self) -> Self {
        self.expand = true;
        self
    }
}

impl RenderOnce for CodeBlock {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = &cx.theme().colors;
        mono(self.text)
            .p_3()
            .rounded(px(6.0))
            .bg(p.sunken)
            .border_1()
            .border_color(p.border)
            .text_color(p.fg)
            .when(self.expand, |d| d.flex_1())
    }
}

pub fn code(text: impl Into<SharedString>) -> CodeBlock {
    CodeBlock {
        text: text.into(),
        expand: false,
    }
}

/// Copyable single-line or multi-line command / raw metadata block.
pub fn code_copyable(id: impl Into<ElementId>, text: impl Into<SharedString>, p: &Palette) -> Div {
    let text: SharedString = text.into();
    row()
        .items_start()
        .px_3()
        .py_2()
        .rounded(px(6.0))
        .bg(p.sunken)
        .border_1()
        .border_color(p.border)
        .child(mono(text.clone()).text_color(p.fg).flex_1().min_w(px(0.0)))
        .child(CopyButton::new(id, text))
}

/// Flush selectable row whose left edge carries a semantic or selection rail.
pub fn rail_row(
    id: impl Into<ElementId>,
    selected: bool,
    rail_tone: Option<SemanticTone>,
    p: &Palette,
) -> Stateful<Div> {
    let rail_color = if let Some(tone) = rail_tone {
        tone.fg(p)
    } else if selected {
        p.accent
    } else {
        gpui::transparent_black()
    };
    div()
        .id(id)
        .w_full()
        .flex()
        .flex_none()
        .items_stretch()
        .border_b_1()
        .border_color(p.border)
        .bg(if selected { p.selection } else { p.surface })
        .cursor_pointer()
        .hover(|s| s.bg(if selected { p.selection } else { p.hover }))
        .child(div().w(px(2.0)).flex_none().bg(rail_color))
}

/// Semantic alert banner shown ONLY for genuine warning, error, or stale states.
pub fn alert_banner(
    text: impl Into<SharedString>,
    tone: SemanticTone,
    copy_command: Option<(&'static str, &'static str)>,
    p: &Palette,
) -> Div {
    let icon = match tone {
        SemanticTone::Danger => IconName::CircleAlert,
        SemanticTone::Warning => IconName::TriangleAlert,
        SemanticTone::Success => IconName::CircleCheck,
        SemanticTone::Accent | SemanticTone::Neutral => IconName::Info,
    };
    row()
        .w_full()
        .px_4()
        .py_2()
        .gap_2p5()
        .bg(tone.bg(p))
        .border_b_1()
        .border_color(p.border)
        .child(Icon::new(icon).size(IconSize::Sm).color(tone.fg(p)))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone.fg(p))
                .child(text.into()),
        )
        .when_some(copy_command, |bar, (id, cmd)| {
            bar.child(
                row()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded(px(4.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(mono(cmd).text_color(p.fg))
                    .child(CopyButton::new(id, cmd)),
            )
        })
}

/// Quiet header strip showing list totals or filter counts without warning color.
pub fn list_meta_bar(
    left: impl Into<SharedString>,
    right: impl Into<SharedString>,
    p: &Palette,
) -> Div {
    row()
        .w_full()
        .px_3()
        .py_1p5()
        .border_b_1()
        .border_color(p.border)
        .bg(p.bg)
        .child(muted(left, p).flex_1().min_w(px(0.0)).truncate())
        .child(muted(right, p).flex_none())
}

/// Structured key-value metadata cell for detail headers.
pub fn meta_cell(
    key: &'static str,
    value: impl Into<SharedString>,
    is_mono: bool,
    p: &Palette,
) -> Div {
    let val: SharedString = value.into();
    column()
        .gap_0p5()
        .min_w(px(120.0))
        .child(muted(key, p))
        .child(if is_mono {
            mono(val).text_color(p.fg).truncate()
        } else {
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.fg)
                .truncate()
                .child(val)
        })
}

/// Clean centered empty state with icon, headline, and concise guidance.
pub fn empty_state(
    icon: IconName,
    heading: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    p: &Palette,
) -> Div {
    column()
        .w_full()
        .max_w(px(460.0))
        .gap_2()
        .p_6()
        .child(Icon::new(icon).size(IconSize::Lg).color(p.fg_subtle))
        .child(subheading(heading).text_color(p.fg))
        .child(
            div()
                .text_size(px(13.0))
                .text_color(p.fg_muted)
                .child(detail.into()),
        )
}

/// Navigation button used inside secondary views.
pub fn nav(page: Page, cx: &Context<Desktop>) -> Button {
    let entity = cx.entity();
    Button::new(
        SharedString::from(format!("nav-{}", page.key())),
        page.label(),
    )
    .size(ControlSize::Sm)
    .variant(ButtonVariant::Ghost)
    .on_click(move |_, window, cx| {
        entity.update(cx, |s, cx| {
            s.navigate(page);
            if page == Page::Search {
                s.open_palette(window, cx);
            } else {
                window.focus(&s.focus, cx);
            }
            cx.notify();
        })
    })
}

/// Preview-only action button that surfaces a clean non-destructive notice.
pub fn action(
    id: &'static str,
    text: impl Into<SharedString>,
    primary: bool,
    cx: &Context<Desktop>,
) -> Button {
    let entity = cx.entity();
    let text: SharedString = text.into();
    let notice_text = text.clone();
    Button::new(id, text)
        .size(ControlSize::Sm)
        .variant(if primary {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Secondary
        })
        .on_click(move |_, _, cx| {
            entity.update(cx, |s, cx| {
                s.notice = Some(format!(
                    "{notice_text}: preview only, no repository changes were made."
                ));
                cx.notify();
            })
        })
}

/// Clean underline tab strip backed by Ely's native [`Tabs`] component.
pub fn tabs(labels: &[&'static str], selected: usize, cx: &Context<Desktop>) -> Tabs {
    let entity = cx.entity();
    let choices: Vec<Choice> = labels
        .iter()
        .enumerate()
        .map(|(i, text)| Choice::new(i.to_string(), *text))
        .collect();
    let active = selected.min(labels.len().saturating_sub(1)).to_string();
    Tabs::new("page-tabs", choices, active).on_change(move |value, _, cx| {
        if let Ok(index) = value.as_ref().parse::<usize>() {
            entity.update(cx, |s, cx| {
                s.tab = index;
                cx.notify();
            });
        }
    })
}

/// Hairline-divided read-only data table with sentence-case headers.
pub fn table(headers: &[&str], rows: &[Vec<&str>], p: &Palette) -> Div {
    column()
        .flex_none()
        .gap_0()
        .border_1()
        .border_color(p.border)
        .rounded(px(6.0))
        .overflow_hidden()
        .child(
            row().gap_3().px_3().py_2().bg(p.bg).children(
                headers
                    .iter()
                    .map(|h| label(h.to_string(), p).flex_1().min_w(px(0.0))),
            ),
        )
        .children(rows.iter().map(|cells| {
            row()
                .gap_3()
                .px_3()
                .py_2p5()
                .bg(p.surface)
                .border_t_1()
                .border_color(p.border)
                .children(cells.iter().map(|cell| {
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(13.0))
                        .child(cell.to_string())
                }))
        }))
}

/// An editable, in-memory form field. No value is persisted or submitted.
#[derive(gpui::IntoElement)]
pub struct PreviewField {
    label: &'static str,
    initial: &'static str,
}

pub fn field(label_text: &'static str, value: &'static str, _p: &Palette) -> PreviewField {
    PreviewField {
        label: label_text,
        initial: value,
    }
}

impl gpui::RenderOnce for PreviewField {
    fn render(self, window: &mut gpui::Window, cx: &mut gpui::App) -> impl gpui::IntoElement {
        use ely_gpui_component::forms::{Input, TextInput};
        let normalized = normalize_label(self.label);
        let id = SharedString::from(format!("preview-field:{}:{}", self.label, self.initial));
        let input = window.use_keyed_state(id, cx, |window, cx| {
            let mut input = TextInput::new(window, cx).label(normalized.clone());
            input.set_text(self.initial, cx);
            input
        });
        column()
            .flex_none()
            .gap_1p5()
            .child(label(self.label, &cx.theme().colors))
            .child(Input::new(&input).size(ControlSize::Sm))
    }
}

pub fn check(
    id: &'static str,
    text: &'static str,
    default: bool,
    state: &Desktop,
    cx: &Context<Desktop>,
) -> ely_gpui_component::forms::Checkbox {
    let checked = state.toggles.get(id).copied().unwrap_or(default);
    let entity = cx.entity();
    ely_gpui_component::forms::Checkbox::new(id, checked)
        .label(text)
        .on_change(move |on, _, cx| {
            entity.update(cx, |s, cx| {
                s.toggles.insert(id, on);
                cx.notify();
            });
        })
}

/// Convert ALL-CAPS micro-labels (`"TOKEN STORAGE"`) into calm sentence case
/// (`"Token storage"`), preserving mixed-case labels and whole-word acronyms.
fn normalize_label(raw: &str) -> String {
    let has_alpha = raw.chars().any(|c| c.is_ascii_alphabetic());
    let all_upper = has_alpha
        && raw
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .all(|c| c.is_ascii_uppercase());
    if !all_upper {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut first_word = true;
    for token in raw.split_inclusive(|c: char| !c.is_ascii_alphanumeric()) {
        let split_at = token
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(token.len());
        let (word, sep) = token.split_at(split_at);
        if !word.is_empty() {
            let formatted = match word {
                "RPC" | "ID" | "HEAD" | "AI" | "CLI" | "SHA" | "FTS5" => word.to_string(),
                _ => {
                    let lower = word.to_ascii_lowercase();
                    if first_word {
                        let mut chars = lower.chars();
                        match chars.next() {
                            Some(ch) => {
                                let mut cap = String::with_capacity(lower.len());
                                cap.extend(ch.to_uppercase());
                                cap.push_str(chars.as_str());
                                cap
                            }
                            None => String::new(),
                        }
                    } else {
                        lower
                    }
                }
            };
            out.push_str(&formatted);
            first_word = false;
        }
        out.push_str(sep);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::normalize_label;

    #[test]
    fn sentence_case_normalizes_all_caps_labels() {
        assert_eq!(normalize_label("TOKEN STORAGE"), "Token storage");
        assert_eq!(normalize_label("TOOL EVENTS"), "Tool events");
        assert_eq!(normalize_label("RPC ADAPTER"), "RPC adapter");
        assert_eq!(normalize_label("REPOSITORY ID"), "Repository ID");
        assert_eq!(normalize_label("VALID"), "Valid");
        assert_eq!(normalize_label("Already Mixed"), "Already Mixed");
    }
}
