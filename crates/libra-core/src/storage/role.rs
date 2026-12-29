//! Backend-independent ownership of database files.

use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DatabaseRole {
    Repository,
    GlobalConfig,
    SystemConfig,
    Derived,
    /// Catalog file `.libra/private/capture.db`. Opened only by the capture store.
    Capture,
    /// Worktree-scoped configuration has no standalone database ledger.
    WorktreeConfig,
}

impl fmt::Display for DatabaseRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Repository => "repository",
            Self::GlobalConfig => "global configuration",
            Self::SystemConfig => "system configuration",
            Self::WorktreeConfig => "worktree configuration",
            Self::Derived => "derived",
            Self::Capture => "capture",
        })
    }
}
