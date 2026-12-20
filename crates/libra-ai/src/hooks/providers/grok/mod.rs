//! Observe-only Grok hook provider.
//!
//! Hook parsing only maps lifecycle events. It never reads Grok logs or writes
//! observer state. The offline observer remains separate for compatibility;
//! live thinking capture is paused pending the shared snapshot/writer integration.

pub mod parser;
pub mod session_files;
pub mod settings;

use anyhow::{Result, bail};
pub use parser::encode_grok_cwd;
pub use session_files::{GrokObserveOutcome, observe_grok_hook};
pub use settings::{
    grok_hook_command, grok_user_hooks_dir, install_grok_boundary_hooks, install_marked_grok_hooks,
    marked_hooks_present, uninstall_marked_grok_hooks,
};

use super::super::{
    lifecycle::{LifecycleEvent, LifecycleEventKind, SessionHookEnvelope},
    provider::{
        CANONICAL_DEDUP_IDENTITY_KEYS, HookProvider, ProviderHookCommand, ProviderInstallOptions,
    },
};

pub static GROK_PROVIDER: GrokProvider = GrokProvider;

const SUPPORTED_COMMANDS: &[ProviderHookCommand] = &[
    ProviderHookCommand::Stop,
    ProviderHookCommand::Compaction,
    ProviderHookCommand::SessionEnd,
];

#[derive(Debug, Clone, Copy)]
pub struct GrokProvider;

impl HookProvider for GrokProvider {
    fn provider_name(&self) -> &'static str {
        "grok"
    }

    fn source_name(&self) -> &'static str {
        "grok_hook"
    }

    fn supported_commands(&self) -> &'static [ProviderHookCommand] {
        SUPPORTED_COMMANDS
    }

    fn parse_hook_event(
        &self,
        hook_event_name: &str,
        envelope: &SessionHookEnvelope,
    ) -> Result<LifecycleEvent> {
        parser::parse_grok_hook_event(hook_event_name, envelope)
    }

    fn recognizes_event(&self, hook_event_name: &str) -> bool {
        parser::recognizes_grok_event(hook_event_name)
    }

    fn accepts_event_kind(&self, expected: LifecycleEventKind, actual: LifecycleEventKind) -> bool {
        expected == actual
            || matches!(
                (expected, actual),
                (LifecycleEventKind::TurnEnd, LifecycleEventKind::SessionEnd)
            )
    }

    fn dedup_identity_keys(&self) -> &'static [&'static str] {
        CANONICAL_DEDUP_IDENTITY_KEYS
    }

    fn install_hooks(&self, options: &ProviderInstallOptions) -> Result<()> {
        let binary = super::super::setup::resolve_hook_binary_path(options.binary_path.as_deref())?;
        let Some(dir) = settings::grok_user_hooks_dir() else {
            bail!("GROK_HOME is unset and the user home directory is unavailable");
        };
        settings::install_grok_boundary_hooks(&dir, &binary)?;
        Ok(())
    }

    fn uninstall_hooks(&self) -> Result<()> {
        let Some(dir) = settings::grok_user_hooks_dir() else {
            return Ok(());
        };
        settings::uninstall_marked_grok_hooks(&dir)?;
        Ok(())
    }

    fn hooks_are_installed(&self) -> Result<bool> {
        Ok(settings::grok_user_hooks_dir()
            .as_deref()
            .is_some_and(settings::marked_hooks_present))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_command_accepts_shutdown_mapped_session_end() {
        assert!(GROK_PROVIDER.accepts_event_kind(
            ProviderHookCommand::Stop.lifecycle_event_kind(),
            LifecycleEventKind::SessionEnd,
        ));
    }
}
