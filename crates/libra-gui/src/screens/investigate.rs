//! Investigation runs console sharing the unified bounded-evidence SplitPane layout.

use ely_gpui_component::theme::Palette;
use gpui::{AnyElement, Context};

use super::{
    super::desktop::Desktop,
    reviews::{RunConsoleConfig, render_runs_console},
};

pub fn render(s: &Desktop, cx: &Context<Desktop>, p: &Palette) -> AnyElement {
    render_runs_console(
        s,
        cx,
        p,
        RunConsoleConfig {
            kind: "investigate",
            heading: "Investigations",
            id_prefix: "investigate",
            empty_label: "No investigation runs recorded yet",
            empty_hint: "Run `libra investigate` to inspect multi-agent diagnostic evidence.",
            actors_label: "Participating agents",
            selected: s.investigate_selected,
        },
    )
}
