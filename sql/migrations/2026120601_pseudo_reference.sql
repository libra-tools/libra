-- RBT-02 / DEFER-UR-01 (issues/541): Repository-only worktree-scoped writable
-- pseudo-reference table (`ORIG_HEAD`, `CHERRY_PICK_HEAD`, `MERGE_HEAD`,
-- `REVERT_HEAD`, `REBASE_HEAD`, `FETCH_HEAD`, `AUTO_MERGE`, `MERGE_AUTOSTASH`).
-- Main worktree rows store `worktree_id IS NULL`; linked worktrees store their
-- non-empty `worktree_id` so concurrent worktrees never collide.

CREATE TABLE IF NOT EXISTS `pseudo_reference` (
    `id` INTEGER PRIMARY KEY AUTOINCREMENT,
    `name` TEXT NOT NULL,
    `target_oid` TEXT NOT NULL,
    `worktree_id` TEXT NULL,
    CHECK (`name` <> ''),
    CHECK (`target_oid` <> '')
);

CREATE UNIQUE INDEX IF NOT EXISTS `idx_pseudo_reference_name_scope`
ON `pseudo_reference` (`name`, COALESCE(`worktree_id`, ''));

-- RBT-02 / DEFER-UR-02 (issues/541): Repository-scoped arbitrary `refs/*`
-- generic direct references (`refs/odd/*`, `refs/pull/*`, `refs/notes/*`,
-- `refs/replace/*`, etc.), stored separately from `reference` (`LocalBranch`)
-- so a local branch named `refs/foo` (`refs/heads/refs/foo`) can never collide
-- with or be overwritten by a generic ref `refs/foo`.

CREATE TABLE IF NOT EXISTS `generic_reference` (
    `name` TEXT PRIMARY KEY NOT NULL,
    `target_oid` TEXT NOT NULL,
    CHECK (`name` LIKE 'refs/%'),
    CHECK (`target_oid` <> '')
);
