//! Deep Cobalt Blueprint visual tokens and semantic helpers for `libra ui`.
//!
//! Defaults to an atmospheric deep-cobalt engineering blueprint dark palette
//! harmonized with Libra's geometric cobalt balance logo (`libra-logo.svg`),
//! with an architectural cyanotype light palette for daylight viewing.

use ely_gpui_component::{
    primitives::IconName,
    theme::{Mode, Palette},
};
use gpui::{Hsla, rgb, rgba};

use super::{data::SourceState, desktop::Page};

/// Semantic status tone mapped to mode-aware foreground and surface tints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SemanticTone {
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

impl SemanticTone {
    /// Foreground color on subtle surfaces or standalone indicators.
    pub fn fg(self, p: &Palette) -> Hsla {
        match self {
            Self::Neutral => p.fg_muted,
            Self::Accent => p.accent,
            Self::Success => p.success,
            Self::Warning => p.warning,
            Self::Danger => p.danger,
        }
    }

    /// Subtle wash behind status indicators and callouts.
    pub fn bg(self, p: &Palette) -> Hsla {
        match self {
            Self::Neutral => p.sunken,
            Self::Accent => p.info_subtle,
            Self::Success => p.success_subtle,
            Self::Warning => p.warning_subtle,
            Self::Danger => p.danger_subtle,
        }
    }

    /// Infer a semantic tone from legacy light-mode badge colors so preview
    /// screens stay crisp in both Light and Dark modes without hardcoded fills.
    pub fn from_legacy_fg(hex: u32) -> Self {
        match hex {
            0x166534 | 0x2f6f4e | 0x0f766e => Self::Success,
            0x92400e | 0xc2410c => Self::Warning,
            0xb91c1c => Self::Danger,
            0x1d4ed8 | 0x2563eb | 0x6d28d9 => Self::Accent,
            _ => Self::Neutral,
        }
    }
}

/// Architectural Cyanotype Vellum light palette matching the cobalt blueprint grid.
pub fn light_palette() -> Palette {
    let mut p = Palette::light(false);
    p.bg = rgb(0xecf3fa).into();
    p.surface = rgba(0xf7fafee0).into();
    p.sunken = rgba(0xdfe9f5d0).into();
    p.overlay = rgb(0xf8fbff).into();
    p.hover = rgba(0x0046a814).into();
    p.active = rgba(0x0046a822).into();
    p.border = rgba(0x0046a828).into();
    p.border_strong = rgba(0x0046a84c).into();
    p.fg = rgb(0x0a1d3d).into();
    p.fg_muted = rgb(0x3a5882).into();
    p.fg_subtle = rgb(0x55739b).into();
    p.fg_disabled = rgb(0x8ba3c2).into();
    p.accent = rgb(0x0046a8).into();
    p.accent_hover = rgb(0x003691).into();
    p.on_accent = rgb(0xffffff).into();
    p.focus = rgb(0x0055cc).into();
    p.link = rgb(0x0046a8).into();
    p.selection = rgba(0x0046a81a).into();
    p.success = rgb(0x147a4c).into();
    p.warning = rgb(0xb06a07).into();
    p.danger = rgb(0xc42b47).into();
    p.info = rgb(0x0055cc).into();
    p.success_subtle = rgba(0x147a4c18).into();
    p.warning_subtle = rgba(0xb06a071c).into();
    p.danger_subtle = rgba(0xc42b4718).into();
    p.info_subtle = rgba(0x0046a818).into();
    p.backdrop = rgba(0x06142e66).into();
    p.glass = rgba(0xf7fafec8).into();
    p.tooltip_bg = rgb(0x0a1d3d).into();
    p.tooltip_fg = rgb(0xf4f8ff).into();
    p.chart = [
        rgb(0x0055cc).into(),
        rgb(0x0f766e).into(),
        rgb(0xc2410c).into(),
        rgb(0x6d28d9).into(),
        rgb(0x157347).into(),
        rgb(0x0284c7).into(),
        rgb(0xb45309).into(),
        rgb(0xc42b5c).into(),
    ];
    p
}

/// Deep Cobalt Blueprint dark palette inspired by precision telemetry instruments.
pub fn dark_palette() -> Palette {
    let mut p = Palette::dark(false);
    p.bg = rgb(0x091e42).into();
    p.surface = rgba(0x0c244ecc).into();
    p.sunken = rgba(0x071838d8).into();
    p.overlay = rgb(0x0e2a59).into();
    p.hover = rgba(0x6eb4ff1c).into();
    p.active = rgba(0x6eb4ff2c).into();
    p.border = rgba(0x78b8ff28).into();
    p.border_strong = rgba(0x88c4ff4d).into();
    p.fg = rgb(0xeef5ff).into();
    p.fg_muted = rgb(0x8db2de).into();
    p.fg_subtle = rgb(0x658cc0).into();
    p.fg_disabled = rgb(0x416391).into();
    p.accent = rgb(0x5cb8ff).into();
    p.accent_hover = rgb(0x84ccff).into();
    p.on_accent = rgb(0x061630).into();
    p.focus = rgb(0x5cb8ff).into();
    p.link = rgb(0x7cc8ff).into();
    p.selection = rgba(0x5cb8ff26).into();
    p.success = rgb(0x3dd68c).into();
    p.warning = rgb(0xf5c04e).into();
    p.danger = rgb(0xf46c86).into();
    p.info = rgb(0x5cb8ff).into();
    p.success_subtle = rgba(0x3dd68c1e).into();
    p.warning_subtle = rgba(0xf5c04e1e).into();
    p.danger_subtle = rgba(0xf46c861e).into();
    p.info_subtle = rgba(0x5cb8ff20).into();
    p.backdrop = rgba(0x040e24a8).into();
    p.glass = rgba(0x0b2248ba).into();
    p.tooltip_bg = rgb(0x0e2d61).into();
    p.tooltip_fg = rgb(0xeef5ff).into();
    p.chart = [
        rgb(0xf5c04e).into(), // Warm telemetry gold (primary arc)
        rgb(0x5cb8ff).into(), // Luminous blueprint azure
        rgb(0xf97316).into(), // Claude terracotta
        rgb(0x3dd68c).into(), // Codex emerald
        rgb(0xb07dff).into(), // OpenCode violet
        rgb(0xf46c86).into(), // Telemetry coral
        rgb(0x38d9c0).into(), // Mint cyan
        rgb(0xe8f1ff).into(), // Ice white
    ];
    p
}

/// Signature warm gold color used for prominent primary telemetry metrics.
pub fn blueprint_gold(mode: Mode) -> Hsla {
    if matches!(mode, Mode::Dark) {
        rgb(0xf5c04e).into()
    } else {
        rgb(0xb46906).into()
    }
}

/// Signature coral rose color used for activity burst histogram bars.
pub fn blueprint_coral(mode: Mode) -> Hsla {
    if matches!(mode, Mode::Dark) {
        rgb(0xf26b8a).into()
    } else {
        rgb(0xc9355a).into()
    }
}

/// Translucent blueprint surface wash that lets the engineering grid shine through.
pub fn blueprint_panel_bg(mode: Mode) -> Hsla {
    if matches!(mode, Mode::Dark) {
        rgba(0x0a214794).into()
    } else {
        rgba(0xf7fafe9e).into()
    }
}

/// Calibrated geometric dot color for each known agent or human author.
pub fn agent_dot_color(name: &str, mode: Mode, p: &Palette) -> Hsla {
    let dark = matches!(mode, Mode::Dark);
    match name.to_ascii_lowercase().as_str() {
        "claude code" | "claude-code" | "claude_code" | "cc" => {
            if dark {
                rgb(0xf97316).into()
            } else {
                rgb(0xc2410c).into()
            }
        }
        "codex" | "cx" => {
            if dark {
                rgb(0x3dd68c).into()
            } else {
                rgb(0x0f766e).into()
            }
        }
        "opencode" | "open-code" | "oc" => {
            if dark {
                rgb(0xb07dff).into()
            } else {
                rgb(0x6d28d9).into()
            }
        }
        _ => p.fg_subtle,
    }
}

/// Consistent English display label for a [`SourceState`] in rendered UI chrome.
pub fn display_source_state(state: &SourceState) -> &'static str {
    match state {
        SourceState::Available => "Available",
        SourceState::Absent => "Not created",
        SourceState::Unreadable { .. } => "Unreadable",
        SourceState::Corrupt => "Corrupt",
        SourceState::Busy => "Busy",
        SourceState::SchemaOld => "Upgrade required",
        SourceState::SchemaNew => "Schema too new",
        SourceState::Unchecked => "Unchecked",
        SourceState::Stale => "Stale",
        SourceState::Worker => "Worker failed",
    }
}

/// Semantic tone matching a [`SourceState`].
pub fn source_state_tone(state: &SourceState) -> SemanticTone {
    match state {
        SourceState::Available => SemanticTone::Success,
        SourceState::Absent | SourceState::Unchecked => SemanticTone::Neutral,
        SourceState::Busy | SourceState::Stale | SourceState::SchemaOld => SemanticTone::Warning,
        SourceState::Unreadable { .. }
        | SourceState::Corrupt
        | SourceState::SchemaNew
        | SourceState::Worker => SemanticTone::Danger,
    }
}

/// Navigation tier separating live data surfaces from utility and preview screens.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageTier {
    Live,
    System,
    Preview,
}

/// Classify a desktop page by its data maturity.
pub fn page_tier(page: Page) -> PageTier {
    match page {
        Page::Overview
        | Page::History
        | Page::Sessions
        | Page::Operations
        | Page::Memory
        | Page::Reviews
        | Page::Investigate => PageTier::Live,
        Page::Welcome
        | Page::Capabilities
        | Page::Settings
        | Page::About
        | Page::Search
        | Page::Splash => PageTier::System,
        Page::Lanes
        | Page::Agents
        | Page::Review
        | Page::Automation
        | Page::Conflict
        | Page::Blame
        | Page::Bisect
        | Page::Refs
        | Page::Rebase
        | Page::Cloud
        | Page::Views
        | Page::Deps
        | Page::Mega
        | Page::SplashError => PageTier::Preview,
    }
}

/// Primary live-data surfaces displayed in the borderless blueprint top bar.
pub const LIVE_PAGES: &[Page] = &[
    Page::Overview,
    Page::History,
    Page::Sessions,
    Page::Operations,
    Page::Memory,
    Page::Reviews,
    Page::Investigate,
];

/// Static roadmap preview screens reachable via the `⌘K` Command Palette.
pub const PREVIEW_PAGES: &[Page] = &[
    Page::Lanes,
    Page::Review,
    Page::Conflict,
    Page::Blame,
    Page::Bisect,
    Page::Rebase,
    Page::Refs,
    Page::Agents,
    Page::Automation,
    Page::Cloud,
    Page::Views,
    Page::Deps,
    Page::Mega,
    Page::SplashError,
];

/// Crisp Lucide icon paired with each desktop page.
pub fn page_icon(page: Page) -> IconName {
    match page {
        Page::Overview => IconName::Cpu,
        Page::History => IconName::History,
        Page::Sessions => IconName::MessageSquare,
        Page::Operations => IconName::Activity,
        Page::Memory => IconName::Database,
        Page::Reviews => IconName::ListChecks,
        Page::Investigate => IconName::Compass,
        Page::Lanes => IconName::GitBranch,
        Page::Review => IconName::GitPullRequest,
        Page::Conflict => IconName::GitMerge,
        Page::Blame => IconName::FileCode,
        Page::Bisect => IconName::Bug,
        Page::Rebase => IconName::ListOrdered,
        Page::Refs => IconName::Bookmark,
        Page::Agents => IconName::Bot,
        Page::Automation => IconName::Sparkles,
        Page::Cloud => IconName::Cloud,
        Page::Views => IconName::Layers,
        Page::Deps => IconName::Link,
        Page::Mega => IconName::FolderOpen,
        Page::Welcome => IconName::Folder,
        Page::Capabilities => IconName::Shield,
        Page::Settings => IconName::Settings,
        Page::About => IconName::Info,
        Page::Search => IconName::Search,
        Page::Splash => IconName::Terminal,
        Page::SplashError => IconName::TriangleAlert,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_and_preview_tiers_are_disjoint() {
        assert_eq!(LIVE_PAGES.len(), 7);
        for &page in LIVE_PAGES {
            assert_eq!(page_tier(page), PageTier::Live);
            assert!(!PREVIEW_PAGES.contains(&page));
        }
        for &page in PREVIEW_PAGES {
            assert_eq!(page_tier(page), PageTier::Preview);
        }
    }

    #[test]
    fn display_source_state_is_consistent_english() {
        assert_eq!(display_source_state(&SourceState::Unchecked), "Unchecked");
        assert_eq!(display_source_state(&SourceState::Available), "Available");
        assert_eq!(display_source_state(&SourceState::Stale), "Stale");
    }

    #[test]
    fn palettes_define_distinct_light_and_dark_surfaces() {
        let light = light_palette();
        let dark = dark_palette();
        assert_ne!(light.bg, dark.bg);
        assert_ne!(light.surface, dark.surface);
        assert_ne!(light.sunken, dark.sunken);
        assert_ne!(light.accent, dark.accent);
    }
}
