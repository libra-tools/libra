-- SY-09 / GC-13 (issues/556, ADR-SY-01): Normalize unambiguous legacy full-name
-- `Branch` rows, install the `canonical_reference` view across `reference` and
-- `symbolic_reference`, and enforce remote `Head` uniqueness on the `reference`
-- base table.
--
-- Fail-closed preflight checks run BEFORE any row update so malformed names,
-- legacy full/short collisions, or pre-existing duplicate remote HEAD rows
-- abort the migration transaction without modifying or deleting any user row.
--
-- Cross-table and hierarchy triggers are installed in SY-14 (`2026120302`).

CREATE TABLE IF NOT EXISTS `_symbolic_reference_canonical_up_guard` (
    `probe` INTEGER
);

-- 1. Reject empty or whitespace-only Branch / Tag names.
CREATE TRIGGER IF NOT EXISTS `_sy09_guard_empty_branch_or_tag`
BEFORE INSERT ON `_symbolic_reference_canonical_up_guard`
WHEN EXISTS (
    SELECT 1 FROM `reference`
    WHERE `kind` IN ('Branch', 'Tag')
      AND (`name` IS NULL OR TRIM(`name`) = '')
)
BEGIN
    SELECT RAISE(
        ABORT,
        'SY-09 migration aborted: empty Branch or Tag name in reference table; inspect and repair reference rows manually before upgrading'
    );
END;

-- 2. Reject malformed local Branch refnames (leading/trailing '/', '//', or
-- non-canonical `refs/` prefix other than unambiguous `refs/heads/<short>`).
CREATE TRIGGER IF NOT EXISTS `_sy09_guard_malformed_local_branch`
BEFORE INSERT ON `_symbolic_reference_canonical_up_guard`
WHEN EXISTS (
    SELECT 1 FROM `reference`
    WHERE `kind` = 'Branch'
      AND `remote` IS NULL
      AND (
          substr(`name`, 1, 1) = '/'
          OR substr(`name`, length(`name`), 1) = '/'
          OR instr(`name`, '//') > 0
          OR (
              substr(`name`, 1, 5) = 'refs/'
              AND (
                  substr(`name`, 1, 11) <> 'refs/heads/'
                  OR length(`name`) <= 11
                  OR substr(`name`, 12, 1) = '/'
                  OR substr(`name`, 12, 5) = 'refs/'
              )
          )
      )
)
BEGIN
    SELECT RAISE(
        ABORT,
        'SY-09 migration aborted: malformed local Branch refname in reference table; inspect and repair reference rows manually before upgrading'
    );
END;

-- 3. Reject malformed remote Branch refnames (leading/trailing '/', '//' on
-- the branch suffix, or non-canonical `refs/` prefix other than unambiguous
-- `refs/remotes/<remote>/<short>`). Legacy URL remotes such as `ssh://...`
-- legitimately contain `//` in the `<remote>` segment, so `//` is checked
-- only on the `<short>` branch suffix (or on short names without `refs/`).
CREATE TRIGGER IF NOT EXISTS `_sy09_guard_malformed_remote_branch`
BEFORE INSERT ON `_symbolic_reference_canonical_up_guard`
WHEN EXISTS (
    SELECT 1 FROM `reference`
    WHERE `kind` = 'Branch'
      AND `remote` IS NOT NULL
      AND (
          substr(`name`, 1, 1) = '/'
          OR substr(`name`, length(`name`), 1) = '/'
          OR (
              substr(`name`, 1, 5) <> 'refs/'
              AND instr(`name`, '//') > 0
          )
          OR (
              substr(`name`, 1, 5) = 'refs/'
              AND (
                  substr(`name`, 1, 14 + length(`remote`)) <> ('refs/remotes/' || `remote` || '/')
                  OR length(`name`) <= 14 + length(`remote`)
                  OR substr(`name`, 15 + length(`remote`), 1) = '/'
                  OR substr(`name`, 15 + length(`remote`), 5) = 'refs/'
                  OR instr(substr(`name`, 15 + length(`remote`)), '//') > 0
              )
          )
      )
)
BEGIN
    SELECT RAISE(
        ABORT,
        'SY-09 migration aborted: malformed remote Branch refname in reference table; inspect and repair reference rows manually before upgrading'
    );
END;

-- 4. Reject malformed Tag refnames (leading/trailing '/', '//', or `refs/` prefix
-- other than `refs/tags/<non-empty>`).
CREATE TRIGGER IF NOT EXISTS `_sy09_guard_malformed_tag`
BEFORE INSERT ON `_symbolic_reference_canonical_up_guard`
WHEN EXISTS (
    SELECT 1 FROM `reference`
    WHERE `kind` = 'Tag'
      AND (
          substr(`name`, 1, 1) = '/'
          OR substr(`name`, length(`name`), 1) = '/'
          OR instr(`name`, '//') > 0
          OR (
              substr(`name`, 1, 5) = 'refs/'
              AND (
                  substr(`name`, 1, 10) <> 'refs/tags/'
                  OR length(`name`) <= 10
                  OR substr(`name`, 11, 1) = '/'
              )
          )
      )
)
BEGIN
    SELECT RAISE(
        ABORT,
        'SY-09 migration aborted: malformed Tag refname in reference table; inspect and repair reference rows manually before upgrading'
    );
END;

-- 5. Reject collisions where both `refs/heads/<short>` and `<short>` exist for
-- local branches (never silently pick a winner or discard either row).
CREATE TRIGGER IF NOT EXISTS `_sy09_guard_local_branch_collision`
BEFORE INSERT ON `_symbolic_reference_canonical_up_guard`
WHEN EXISTS (
    SELECT 1
    FROM `reference` AS `full_row`
    JOIN `reference` AS `short_row`
      ON `short_row`.`kind` = 'Branch'
     AND `short_row`.`remote` IS NULL
     AND `short_row`.`name` = substr(`full_row`.`name`, 12)
    WHERE `full_row`.`kind` = 'Branch'
      AND `full_row`.`remote` IS NULL
      AND substr(`full_row`.`name`, 1, 11) = 'refs/heads/'
      AND length(`full_row`.`name`) > 11
)
BEGIN
    SELECT RAISE(
        ABORT,
        'SY-09 migration aborted: conflicting legacy full-name and short-name local Branch rows exist; resolve duplicates manually before upgrading'
    );
END;

-- 6. Reject collisions where both `refs/remotes/<remote>/<short>` and `<short>`
-- exist for the same remote.
CREATE TRIGGER IF NOT EXISTS `_sy09_guard_remote_branch_collision`
BEFORE INSERT ON `_symbolic_reference_canonical_up_guard`
WHEN EXISTS (
    SELECT 1
    FROM `reference` AS `full_row`
    JOIN `reference` AS `short_row`
      ON `short_row`.`kind` = 'Branch'
     AND `short_row`.`remote` = `full_row`.`remote`
     AND `short_row`.`name` = substr(`full_row`.`name`, 15 + length(`full_row`.`remote`))
    WHERE `full_row`.`kind` = 'Branch'
      AND `full_row`.`remote` IS NOT NULL
      AND substr(`full_row`.`name`, 1, 14 + length(`full_row`.`remote`)) = ('refs/remotes/' || `full_row`.`remote` || '/')
      AND length(`full_row`.`name`) > 14 + length(`full_row`.`remote`)
)
BEGIN
    SELECT RAISE(
        ABORT,
        'SY-09 migration aborted: conflicting legacy full-name and short-name remote Branch rows exist; resolve duplicates manually before upgrading'
    );
END;

-- 7. Reject pre-existing duplicate remote HEAD rows (symbolic + symbolic,
-- detached + detached, or symbolic + detached for the same remote).
CREATE TRIGGER IF NOT EXISTS `_sy09_guard_duplicate_remote_heads`
BEFORE INSERT ON `_symbolic_reference_canonical_up_guard`
WHEN EXISTS (
    SELECT 1
    FROM `reference`
    WHERE `kind` = 'Head'
      AND `remote` IS NOT NULL
    GROUP BY `remote`
    HAVING COUNT(*) > 1
)
BEGIN
    SELECT RAISE(
        ABORT,
        'SY-09 migration aborted: duplicate remote HEAD rows exist for the same remote; remove extra remote HEAD rows manually before upgrading'
    );
END;

-- 8. Reject a pre-existing table colliding with the `canonical_reference` view name.
CREATE TRIGGER IF NOT EXISTS `_sy09_guard_canonical_view_collision`
BEFORE INSERT ON `_symbolic_reference_canonical_up_guard`
WHEN EXISTS (
    SELECT 1
    FROM `sqlite_master`
    WHERE `type` = 'table'
      AND `name` = 'canonical_reference'
)
BEGIN
    SELECT RAISE(
        ABORT,
        'SY-09 migration aborted: table named canonical_reference collides with canonical_reference view'
    );
END;

INSERT INTO `_symbolic_reference_canonical_up_guard` (`probe`) VALUES (1);

DROP TRIGGER `_sy09_guard_empty_branch_or_tag`;
DROP TRIGGER `_sy09_guard_malformed_local_branch`;
DROP TRIGGER `_sy09_guard_malformed_remote_branch`;
DROP TRIGGER `_sy09_guard_malformed_tag`;
DROP TRIGGER `_sy09_guard_local_branch_collision`;
DROP TRIGGER `_sy09_guard_remote_branch_collision`;
DROP TRIGGER `_sy09_guard_duplicate_remote_heads`;
DROP TRIGGER `_sy09_guard_canonical_view_collision`;
DROP TABLE `_symbolic_reference_canonical_up_guard`;

-- Normalize unambiguous legacy full-name local Branch rows (`refs/heads/<short>` -> `<short>`).
UPDATE `reference`
SET `name` = substr(`name`, 12)
WHERE `kind` = 'Branch'
  AND `remote` IS NULL
  AND substr(`name`, 1, 11) = 'refs/heads/'
  AND length(`name`) > 11;

-- Normalize unambiguous legacy full-name remote Branch rows (`refs/remotes/<remote>/<short>` -> `<short>`).
UPDATE `reference`
SET `name` = substr(`name`, 15 + length(`remote`))
WHERE `kind` = 'Branch'
  AND `remote` IS NOT NULL
  AND substr(`name`, 1, 14 + length(`remote`)) = ('refs/remotes/' || `remote` || '/')
  AND length(`name`) > 14 + length(`remote`);

-- Enforce at most one remote HEAD row per remote (symbolic or detached) on `reference`.
CREATE UNIQUE INDEX IF NOT EXISTS `idx_reference_remote_head_unique`
ON `reference` (`remote`)
WHERE `kind` = 'Head' AND `remote` IS NOT NULL;

-- Canonical reference projection across normalized `reference` and `symbolic_reference`.
-- Shared scope uses empty string `''`; worktree-scoped local HEAD and root-level
-- symbolic refs use `COALESCE(worktree_id, '')`.
CREATE VIEW IF NOT EXISTS `canonical_reference` AS
SELECT
    CASE
        WHEN `kind` = 'Branch' AND `remote` IS NULL AND substr(`name`, 1, 5) = 'refs/' THEN `name`
        WHEN `kind` = 'Branch' AND `remote` IS NULL THEN 'refs/heads/' || `name`
        WHEN `kind` = 'Branch'
             AND `remote` IS NOT NULL
             AND substr(`name`, 1, 14 + length(`remote`)) = ('refs/remotes/' || `remote` || '/')
            THEN `name`
        WHEN `kind` = 'Branch' AND `remote` IS NOT NULL THEN 'refs/remotes/' || `remote` || '/' || `name`
        WHEN `kind` = 'Tag' THEN `name`
        WHEN `kind` = 'Head' AND `remote` IS NULL THEN 'HEAD'
        WHEN `kind` = 'Head' AND `remote` IS NOT NULL THEN 'refs/remotes/' || `remote` || '/HEAD'
    END AS `canonical_name`,
    CASE
        WHEN `kind` = 'Head' AND `remote` IS NULL THEN COALESCE(`worktree_id`, '')
        ELSE ''
    END AS `scope_key`,
    'reference' AS `source_table`,
    `id` AS `source_id`,
    CASE
        WHEN `kind` = 'Head' AND `name` IS NOT NULL THEN 1
        ELSE 0
    END AS `is_symbolic`
FROM `reference`
UNION ALL
SELECT
    `name` AS `canonical_name`,
    COALESCE(`worktree_id`, '') AS `scope_key`,
    'symbolic_reference' AS `source_table`,
    `id` AS `source_id`,
    1 AS `is_symbolic`
FROM `symbolic_reference`;
