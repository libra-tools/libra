-- SY-01 / GC-13 (issues/556): Repository-only generic symbolic reference table.
-- Stores non-HEAD / non-remote-HEAD symbolic references scoped by `worktree_id`
-- (NULL for shared `refs/*`, non-NULL for worktree-scoped root symbolic refs).
-- Cross-table canonical view and triggers are installed in SY-09 / SY-14;
-- SY-01 introduces the internal table and scoped unique index without exposing
-- any public write entry point.

CREATE TABLE IF NOT EXISTS `symbolic_reference` (
    `id` INTEGER PRIMARY KEY AUTOINCREMENT,
    `name` TEXT NOT NULL,
    `target` TEXT NOT NULL,
    `worktree_id` TEXT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS `idx_symbolic_reference_name_scope`
ON `symbolic_reference` (`name`, COALESCE(`worktree_id`, ''));
