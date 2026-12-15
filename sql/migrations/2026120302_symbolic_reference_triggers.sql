-- SY-14 / GC-13 (issues/556, ADR-SY-01): Install cross-table occupancy,
-- `/` parent/child hierarchy, and non-canonical `Branch` write triggers on
-- `reference` and `symbolic_reference`, together with supporting partial
-- indexes so every conflict probe executes via B-tree index seeks rather than
-- table scans.
--
-- All comparisons are case-sensitive literal byte comparisons (`=`, `>=`/`<`,
-- `substr`, `instr`) so `_` and `%` in refnames never act as SQL `LIKE`
-- wildcards.
--
-- Trigger `RAISE(ABORT)` aborts the statement and propagates an error to the
-- caller, which must roll back its enclosing write transaction.

CREATE INDEX IF NOT EXISTS `idx_reference_local_branch_name`
ON `reference` (`kind`, `name`)
WHERE `kind` = 'Branch' AND `remote` IS NULL;

CREATE INDEX IF NOT EXISTS `idx_reference_remote_branch_name`
ON `reference` (`kind`, `remote`, `name`)
WHERE `kind` = 'Branch' AND `remote` IS NOT NULL;

CREATE INDEX IF NOT EXISTS `idx_reference_tag_name`
ON `reference` (`kind`, `name`)
WHERE `kind` = 'Tag' AND `remote` IS NULL;

-- =========================================================================
-- 1. `reference` AFTER INSERT guard
-- =========================================================================
CREATE TRIGGER IF NOT EXISTS `trg_reference_after_insert_canonical_guard`
AFTER INSERT ON `reference`
BEGIN
    -- Reject non-canonical or Git-invalid local Branch rows (`refs/heads/...`,
    -- `refs/tags/...`, empty/slash/dot/lock/control/forbidden-char violations).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: non-canonical Branch refname is forbidden in reference'
    )
    WHERE NEW.`kind` = 'Branch'
      AND NEW.`remote` IS NULL
      AND (
          NEW.`name` IS NULL
          OR length(NEW.`name`) = 0
          OR substr(NEW.`name`, 1, 11) = 'refs/heads/'
          OR substr(NEW.`name`, 1, 10) = 'refs/tags/'
          OR EXISTS (
              SELECT 1
              FROM (
                  SELECT CASE
                      WHEN substr(NEW.`name`, 1, 5) = 'refs/' THEN substr(NEW.`name`, 6)
                      ELSE NEW.`name`
                  END AS `s`
              )
              WHERE length(`s`) = 0
                 OR substr(`s`, 1, 1) = '/'
                 OR substr(`s`, length(`s`), 1) = '/'
                 OR substr(`s`, 1, 1) = '.'
                 OR substr(`s`, length(`s`), 1) = '.'
                 OR instr(`s`, '//') > 0
                 OR instr(`s`, '..') > 0
                 OR instr(`s`, '/.') > 0
                 OR instr(`s`, '@{') > 0
                 OR (length(`s`) >= 5 AND substr(`s`, length(`s`) - 4) = '.lock')
                 OR instr(`s`, '.lock/') > 0
                 OR instr(`s`, ' ') > 0
                 OR instr(`s`, ':') > 0
                 OR instr(`s`, '\') > 0
                 OR instr(`s`, '~') > 0
                 OR instr(`s`, '^') > 0
                 OR instr(`s`, '?') > 0
                 OR instr(`s`, '*') > 0
                 OR instr(`s`, '[') > 0
                 OR instr(`s`, char(0)) > 0
                 OR `s` GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
          )
      );

    -- Reject non-canonical or Git-invalid remote Branch rows (mismatched `refs/`
    -- prefix, nested `refs/` suffix, or Git check-ref-format violations in the
    -- branch suffix while permitting URL characters inside `NEW.remote`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: non-canonical Branch refname is forbidden in reference'
    )
    WHERE NEW.`kind` = 'Branch'
      AND NEW.`remote` IS NOT NULL
      AND (
          NEW.`name` IS NULL
          OR length(NEW.`name`) = 0
          OR (
              substr(NEW.`name`, 1, 5) = 'refs/'
              AND NOT (
                  substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                  AND length(NEW.`name`) > 14 + length(NEW.`remote`)
                  AND substr(NEW.`name`, 15 + length(NEW.`remote`), 5) <> 'refs/'
              )
          )
          OR EXISTS (
              SELECT 1
              FROM (
                  SELECT CASE
                      WHEN substr(NEW.`name`, 1, 5) = 'refs/'
                          THEN substr(NEW.`name`, 15 + length(NEW.`remote`))
                      ELSE NEW.`name`
                  END AS `s`
              )
              WHERE length(`s`) = 0
                 OR substr(`s`, 1, 1) = '/'
                 OR substr(`s`, length(`s`), 1) = '/'
                 OR substr(`s`, 1, 1) = '.'
                 OR substr(`s`, length(`s`), 1) = '.'
                 OR instr(`s`, '//') > 0
                 OR instr(`s`, '..') > 0
                 OR instr(`s`, '/.') > 0
                 OR instr(`s`, '@{') > 0
                 OR (length(`s`) >= 5 AND substr(`s`, length(`s`) - 4) = '.lock')
                 OR instr(`s`, '.lock/') > 0
                 OR instr(`s`, ' ') > 0
                 OR instr(`s`, ':') > 0
                 OR instr(`s`, '\') > 0
                 OR instr(`s`, '~') > 0
                 OR instr(`s`, '^') > 0
                 OR instr(`s`, '?') > 0
                 OR instr(`s`, '*') > 0
                 OR instr(`s`, '[') > 0
                 OR instr(`s`, char(0)) > 0
                 OR `s` GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
          )
      );

    -- Reject duplicate short + full remote Branch rows for the same `(remote, short)`.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: duplicate short and full remote Branch rows are forbidden in reference'
    )
    WHERE NEW.`kind` = 'Branch'
      AND NEW.`remote` IS NOT NULL
      AND NEW.`name` IS NOT NULL
      AND (
          (
              substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
              AND EXISTS (
                  SELECT 1
                  FROM `reference` AS `r`
                  WHERE `r`.`kind` = 'Branch'
                    AND `r`.`remote` IS NOT NULL
                    AND `r`.`remote` = NEW.`remote`
                    AND `r`.`name` = substr(NEW.`name`, 15 + length(NEW.`remote`))
                    AND `r`.`id` <> NEW.`id`
              )
          )
          OR (
              substr(NEW.`name`, 1, 5) <> 'refs/'
              AND EXISTS (
                  SELECT 1
                  FROM `reference` AS `r`
                  WHERE `r`.`kind` = 'Branch'
                    AND `r`.`remote` IS NOT NULL
                    AND `r`.`remote` = NEW.`remote`
                    AND `r`.`name` = ('refs/remotes/' || NEW.`remote` || '/' || NEW.`name`)
                    AND `r`.`id` <> NEW.`id`
              )
          )
      );

    -- Local HEAD vs scoped symbolic_reference exact or child conflict.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: local HEAD row conflicts with existing symbolic_reference row'
    )
    WHERE NEW.`kind` = 'Head'
      AND NEW.`remote` IS NULL
      AND EXISTS (
          SELECT 1
          FROM `symbolic_reference` AS `s`
          WHERE (
              `s`.`name` = 'HEAD'
              OR (`s`.`name` >= 'HEAD/' AND `s`.`name` < 'HEAD0')
          )
            AND COALESCE(`s`.`worktree_id`, '') = COALESCE(NEW.`worktree_id`, '')
      );

    -- Shared reference (Branch / Tag / remote Head) vs symbolic_reference exact conflict.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: reference row conflicts with existing symbolic_reference row'
    )
    WHERE NOT (NEW.`kind` = 'Head' AND NEW.`remote` IS NULL)
      AND EXISTS (
          SELECT 1
          FROM `symbolic_reference` AS `s`
          WHERE `s`.`name` = (
              CASE
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL AND substr(NEW.`name`, 1, 5) = 'refs/' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL THEN 'refs/heads/' || NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL
                       AND substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                      THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/' || NEW.`name`
                  WHEN NEW.`kind` = 'Tag' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Head' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/HEAD'
              END
          )
      );

    -- Shared reference vs child symbolic_reference conflict (`s.name` starts with `canonical || '/'`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: reference row conflicts with child symbolic_reference row'
    )
    WHERE NOT (NEW.`kind` = 'Head' AND NEW.`remote` IS NULL)
      AND EXISTS (
          SELECT 1
          FROM `symbolic_reference` AS `s`
          WHERE `s`.`name` >= (
              CASE
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL AND substr(NEW.`name`, 1, 5) = 'refs/' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL THEN 'refs/heads/' || NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL
                       AND substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                      THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/' || NEW.`name`
                  WHEN NEW.`kind` = 'Tag' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Head' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/HEAD'
              END
          ) || '/'
            AND `s`.`name` < (
              CASE
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL AND substr(NEW.`name`, 1, 5) = 'refs/' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL THEN 'refs/heads/' || NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL
                       AND substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                      THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/' || NEW.`name`
                  WHEN NEW.`kind` = 'Tag' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Head' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/HEAD'
              END
          ) || '0'
      );

    -- Shared reference vs parent symbolic_reference conflict (`canonical` starts with `s.name || '/'`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: reference row conflicts with parent symbolic_reference row'
    )
    WHERE NOT (NEW.`kind` = 'Head' AND NEW.`remote` IS NULL)
      AND EXISTS (
          WITH RECURSIVE `ref_anc`(`p`, `r`) AS (
              SELECT
                  '',
                  CASE
                      WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL AND substr(NEW.`name`, 1, 5) = 'refs/' THEN NEW.`name`
                      WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL THEN 'refs/heads/' || NEW.`name`
                      WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL
                           AND substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                          THEN NEW.`name`
                      WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/' || NEW.`name`
                      WHEN NEW.`kind` = 'Tag' THEN NEW.`name`
                      WHEN NEW.`kind` = 'Head' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/HEAD'
                  END
              UNION ALL
              SELECT
                  CASE
                      WHEN `p` = '' THEN substr(`r`, 1, instr(`r`, '/') - 1)
                      ELSE `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1)
                  END,
                  substr(`r`, instr(`r`, '/') + 1)
              FROM `ref_anc`
              WHERE `r` IS NOT NULL AND instr(`r`, '/') > 0
          )
          SELECT 1
          FROM `ref_anc`
          JOIN `symbolic_reference` AS `s` ON `s`.`name` = `ref_anc`.`p`
          WHERE `ref_anc`.`p` <> ''
      );
END;

-- =========================================================================
-- 2. `reference` AFTER UPDATE guard
-- =========================================================================
CREATE TRIGGER IF NOT EXISTS `trg_reference_after_update_canonical_guard`
AFTER UPDATE ON `reference`
BEGIN
    -- Reject updating a local Branch row to a non-canonical or Git-invalid name.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: non-canonical Branch refname is forbidden in reference'
    )
    WHERE NEW.`kind` = 'Branch'
      AND NEW.`remote` IS NULL
      AND (
          NEW.`name` IS NULL
          OR length(NEW.`name`) = 0
          OR substr(NEW.`name`, 1, 11) = 'refs/heads/'
          OR substr(NEW.`name`, 1, 10) = 'refs/tags/'
          OR EXISTS (
              SELECT 1
              FROM (
                  SELECT CASE
                      WHEN substr(NEW.`name`, 1, 5) = 'refs/' THEN substr(NEW.`name`, 6)
                      ELSE NEW.`name`
                  END AS `s`
              )
              WHERE length(`s`) = 0
                 OR substr(`s`, 1, 1) = '/'
                 OR substr(`s`, length(`s`), 1) = '/'
                 OR substr(`s`, 1, 1) = '.'
                 OR substr(`s`, length(`s`), 1) = '.'
                 OR instr(`s`, '//') > 0
                 OR instr(`s`, '..') > 0
                 OR instr(`s`, '/.') > 0
                 OR instr(`s`, '@{') > 0
                 OR (length(`s`) >= 5 AND substr(`s`, length(`s`) - 4) = '.lock')
                 OR instr(`s`, '.lock/') > 0
                 OR instr(`s`, ' ') > 0
                 OR instr(`s`, ':') > 0
                 OR instr(`s`, '\') > 0
                 OR instr(`s`, '~') > 0
                 OR instr(`s`, '^') > 0
                 OR instr(`s`, '?') > 0
                 OR instr(`s`, '*') > 0
                 OR instr(`s`, '[') > 0
                 OR instr(`s`, char(0)) > 0
                 OR `s` GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
          )
      );

    -- Reject updating a remote Branch row to a malformed, mismatched, or
    -- Git-invalid branch refname.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: non-canonical Branch refname is forbidden in reference'
    )
    WHERE NEW.`kind` = 'Branch'
      AND NEW.`remote` IS NOT NULL
      AND (
          NEW.`name` IS NULL
          OR length(NEW.`name`) = 0
          OR (
              substr(NEW.`name`, 1, 5) = 'refs/'
              AND NOT (
                  substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                  AND length(NEW.`name`) > 14 + length(NEW.`remote`)
                  AND substr(NEW.`name`, 15 + length(NEW.`remote`), 5) <> 'refs/'
              )
          )
          OR EXISTS (
              SELECT 1
              FROM (
                  SELECT CASE
                      WHEN substr(NEW.`name`, 1, 5) = 'refs/'
                          THEN substr(NEW.`name`, 15 + length(NEW.`remote`))
                      ELSE NEW.`name`
                  END AS `s`
              )
              WHERE length(`s`) = 0
                 OR substr(`s`, 1, 1) = '/'
                 OR substr(`s`, length(`s`), 1) = '/'
                 OR substr(`s`, 1, 1) = '.'
                 OR substr(`s`, length(`s`), 1) = '.'
                 OR instr(`s`, '//') > 0
                 OR instr(`s`, '..') > 0
                 OR instr(`s`, '/.') > 0
                 OR instr(`s`, '@{') > 0
                 OR (length(`s`) >= 5 AND substr(`s`, length(`s`) - 4) = '.lock')
                 OR instr(`s`, '.lock/') > 0
                 OR instr(`s`, ' ') > 0
                 OR instr(`s`, ':') > 0
                 OR instr(`s`, '\') > 0
                 OR instr(`s`, '~') > 0
                 OR instr(`s`, '^') > 0
                 OR instr(`s`, '?') > 0
                 OR instr(`s`, '*') > 0
                 OR instr(`s`, '[') > 0
                 OR instr(`s`, char(0)) > 0
                 OR `s` GLOB ('*[' || char(1) || '-' || char(31) || char(127) || ']*')
          )
      );

    -- Reject duplicate short + full remote Branch rows for the same `(remote, short)`.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: duplicate short and full remote Branch rows are forbidden in reference'
    )
    WHERE NEW.`kind` = 'Branch'
      AND NEW.`remote` IS NOT NULL
      AND NEW.`name` IS NOT NULL
      AND (
          (
              substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
              AND EXISTS (
                  SELECT 1
                  FROM `reference` AS `r`
                  WHERE `r`.`kind` = 'Branch'
                    AND `r`.`remote` IS NOT NULL
                    AND `r`.`remote` = NEW.`remote`
                    AND `r`.`name` = substr(NEW.`name`, 15 + length(NEW.`remote`))
                    AND `r`.`id` <> NEW.`id`
              )
          )
          OR (
              substr(NEW.`name`, 1, 5) <> 'refs/'
              AND EXISTS (
                  SELECT 1
                  FROM `reference` AS `r`
                  WHERE `r`.`kind` = 'Branch'
                    AND `r`.`remote` IS NOT NULL
                    AND `r`.`remote` = NEW.`remote`
                    AND `r`.`name` = ('refs/remotes/' || NEW.`remote` || '/' || NEW.`name`)
                    AND `r`.`id` <> NEW.`id`
              )
          )
      );

    -- Local HEAD vs scoped symbolic_reference exact or child conflict.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: local HEAD row conflicts with existing symbolic_reference row'
    )
    WHERE NEW.`kind` = 'Head'
      AND NEW.`remote` IS NULL
      AND EXISTS (
          SELECT 1
          FROM `symbolic_reference` AS `s`
          WHERE (
              `s`.`name` = 'HEAD'
              OR (`s`.`name` >= 'HEAD/' AND `s`.`name` < 'HEAD0')
          )
            AND COALESCE(`s`.`worktree_id`, '') = COALESCE(NEW.`worktree_id`, '')
      );

    -- Shared reference vs symbolic_reference exact conflict.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: reference row conflicts with existing symbolic_reference row'
    )
    WHERE NOT (NEW.`kind` = 'Head' AND NEW.`remote` IS NULL)
      AND EXISTS (
          SELECT 1
          FROM `symbolic_reference` AS `s`
          WHERE `s`.`name` = (
              CASE
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL AND substr(NEW.`name`, 1, 5) = 'refs/' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL THEN 'refs/heads/' || NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL
                       AND substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                      THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/' || NEW.`name`
                  WHEN NEW.`kind` = 'Tag' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Head' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/HEAD'
              END
          )
      );

    -- Shared reference vs child symbolic_reference conflict.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: reference row conflicts with child symbolic_reference row'
    )
    WHERE NOT (NEW.`kind` = 'Head' AND NEW.`remote` IS NULL)
      AND EXISTS (
          SELECT 1
          FROM `symbolic_reference` AS `s`
          WHERE `s`.`name` >= (
              CASE
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL AND substr(NEW.`name`, 1, 5) = 'refs/' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL THEN 'refs/heads/' || NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL
                       AND substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                      THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/' || NEW.`name`
                  WHEN NEW.`kind` = 'Tag' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Head' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/HEAD'
              END
          ) || '/'
            AND `s`.`name` < (
              CASE
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL AND substr(NEW.`name`, 1, 5) = 'refs/' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL THEN 'refs/heads/' || NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL
                       AND substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                      THEN NEW.`name`
                  WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/' || NEW.`name`
                  WHEN NEW.`kind` = 'Tag' THEN NEW.`name`
                  WHEN NEW.`kind` = 'Head' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/HEAD'
              END
          ) || '0'
      );

    -- Shared reference vs parent symbolic_reference conflict.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: reference row conflicts with parent symbolic_reference row'
    )
    WHERE NOT (NEW.`kind` = 'Head' AND NEW.`remote` IS NULL)
      AND EXISTS (
          WITH RECURSIVE `ref_anc`(`p`, `r`) AS (
              SELECT
                  '',
                  CASE
                      WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL AND substr(NEW.`name`, 1, 5) = 'refs/' THEN NEW.`name`
                      WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NULL THEN 'refs/heads/' || NEW.`name`
                      WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL
                           AND substr(NEW.`name`, 1, 14 + length(NEW.`remote`)) = ('refs/remotes/' || NEW.`remote` || '/')
                          THEN NEW.`name`
                      WHEN NEW.`kind` = 'Branch' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/' || NEW.`name`
                      WHEN NEW.`kind` = 'Tag' THEN NEW.`name`
                      WHEN NEW.`kind` = 'Head' AND NEW.`remote` IS NOT NULL THEN 'refs/remotes/' || NEW.`remote` || '/HEAD'
                  END
              UNION ALL
              SELECT
                  CASE
                      WHEN `p` = '' THEN substr(`r`, 1, instr(`r`, '/') - 1)
                      ELSE `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1)
                  END,
                  substr(`r`, instr(`r`, '/') + 1)
              FROM `ref_anc`
              WHERE `r` IS NOT NULL AND instr(`r`, '/') > 0
          )
          SELECT 1
          FROM `ref_anc`
          JOIN `symbolic_reference` AS `s` ON `s`.`name` = `ref_anc`.`p`
          WHERE `ref_anc`.`p` <> ''
      );
END;

-- =========================================================================
-- 3. `symbolic_reference` AFTER INSERT guard
-- =========================================================================
CREATE TRIGGER IF NOT EXISTS `trg_symbolic_reference_after_insert_canonical_guard`
AFTER INSERT ON `symbolic_reference`
BEGIN
    -- Shared `refs/*` names conflict across all worktree scopes.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: shared refs/ symbolic_reference conflicts across worktree scopes'
    )
    WHERE substr(NEW.`name`, 1, 5) = 'refs/'
      AND EXISTS (
          SELECT 1
          FROM `symbolic_reference` AS `s`
          WHERE `s`.`name` = NEW.`name`
            AND `s`.`id` <> NEW.`id`
      );

    -- Self-hierarchy child conflict in `symbolic_reference`: existing `s.name` starts with `NEW.name || '/'`.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with child symbolic_reference row'
    )
    WHERE EXISTS (
        SELECT 1
        FROM `symbolic_reference` AS `s`
        WHERE `s`.`name` >= (NEW.`name` || '/')
          AND `s`.`name` < (NEW.`name` || '0')
          AND (
              substr(NEW.`name`, 1, 5) = 'refs/'
              OR COALESCE(`s`.`worktree_id`, '') = COALESCE(NEW.`worktree_id`, '')
          )
    );

    -- Self-hierarchy parent conflict in `symbolic_reference`: `NEW.name` starts with existing `s.name || '/'`.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with parent symbolic_reference row'
    )
    WHERE instr(NEW.`name`, '/') > 0
      AND EXISTS (
          WITH RECURSIVE `sym_anc`(`p`, `r`) AS (
              SELECT
                  substr(NEW.`name`, 1, instr(NEW.`name`, '/') - 1),
                  substr(NEW.`name`, instr(NEW.`name`, '/') + 1)
              UNION ALL
              SELECT
                  `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                  substr(`r`, instr(`r`, '/') + 1)
              FROM `sym_anc`
              WHERE instr(`r`, '/') > 0
          )
          SELECT 1
          FROM `sym_anc`
          JOIN `symbolic_reference` AS `s` ON `s`.`name` = `sym_anc`.`p`
          WHERE (
              substr(NEW.`name`, 1, 5) = 'refs/'
              OR COALESCE(`s`.`worktree_id`, '') = COALESCE(NEW.`worktree_id`, '')
          )
      );

    -- Cross-table conflict with local `Branch` rows (`refs/heads/<short>` or custom `refs/*`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with local Branch in reference'
    )
    WHERE (NEW.`name` = 'refs' OR NEW.`name` = 'refs/heads')
      AND EXISTS (
          SELECT 1 FROM `reference`
          WHERE `kind` = 'Branch' AND `remote` IS NULL
      );

    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with local Branch in reference'
    )
    WHERE substr(NEW.`name`, 1, 11) = 'refs/heads/'
      AND length(NEW.`name`) > 11
      AND (
          EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NULL
                AND `name` = substr(NEW.`name`, 12)
          )
          OR EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NULL
                AND `name` >= (substr(NEW.`name`, 12) || '/')
                AND `name` < (substr(NEW.`name`, 12) || '0')
          )
          OR (
              instr(substr(NEW.`name`, 12), '/') > 0
              AND EXISTS (
                  WITH RECURSIVE `lb_anc`(`p`, `r`) AS (
                      SELECT
                          substr(substr(NEW.`name`, 12), 1, instr(substr(NEW.`name`, 12), '/') - 1),
                          substr(substr(NEW.`name`, 12), instr(substr(NEW.`name`, 12), '/') + 1)
                      UNION ALL
                      SELECT
                          `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                          substr(`r`, instr(`r`, '/') + 1)
                      FROM `lb_anc`
                      WHERE instr(`r`, '/') > 0
                  )
                  SELECT 1
                  FROM `lb_anc`
                  JOIN `reference` AS `r`
                    ON `r`.`kind` = 'Branch'
                   AND `r`.`remote` IS NULL
                   AND `r`.`name` = `lb_anc`.`p`
              )
          )
      );

    -- Cross-table conflict with custom `refs/*` rows stored in `reference` (`kind='Branch', remote IS NULL`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with custom ref in reference'
    )
    WHERE substr(NEW.`name`, 1, 5) = 'refs/'
      AND substr(NEW.`name`, 1, 11) <> 'refs/heads/'
      AND (
          EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NULL
                AND `name` = NEW.`name`
          )
          OR EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NULL
                AND `name` >= (NEW.`name` || '/')
                AND `name` < (NEW.`name` || '0')
          )
          OR (
              instr(NEW.`name`, '/') > 0
              AND EXISTS (
                  WITH RECURSIVE `cust_anc`(`p`, `r`) AS (
                      SELECT
                          substr(NEW.`name`, 1, instr(NEW.`name`, '/') - 1),
                          substr(NEW.`name`, instr(NEW.`name`, '/') + 1)
                      UNION ALL
                      SELECT
                          `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                          substr(`r`, instr(`r`, '/') + 1)
                      FROM `cust_anc`
                      WHERE instr(`r`, '/') > 0
                  )
                  SELECT 1
                  FROM `cust_anc`
                  JOIN `reference` AS `r`
                    ON `r`.`kind` = 'Branch'
                   AND `r`.`remote` IS NULL
                   AND `r`.`name` = `cust_anc`.`p`
              )
          )
      );

    -- Cross-table conflict with remote `Branch` rows (supports both short `<branch>`
    -- and full `refs/remotes/<remote>/<branch>` stored names).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with remote Branch in reference'
    )
    WHERE (NEW.`name` = 'refs' OR NEW.`name` = 'refs/remotes')
      AND EXISTS (
          SELECT 1 FROM `reference`
          WHERE `kind` = 'Branch' AND `remote` IS NOT NULL
      );

    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with remote Branch in reference'
    )
    WHERE substr(NEW.`name`, 1, 13) = 'refs/remotes/'
      AND length(NEW.`name`) > 13
      AND (
          EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NOT NULL
                AND (
                    `remote` = substr(NEW.`name`, 14)
                    OR (`remote` >= (substr(NEW.`name`, 14) || '/') AND `remote` < (substr(NEW.`name`, 14) || '0'))
                )
          )
          OR EXISTS (
              WITH RECURSIVE `rem_splits`(`rem`, `tail`) AS (
                  SELECT
                      substr(substr(NEW.`name`, 14), 1, instr(substr(NEW.`name`, 14), '/') - 1),
                      substr(substr(NEW.`name`, 14), instr(substr(NEW.`name`, 14), '/') + 1)
                  WHERE instr(substr(NEW.`name`, 14), '/') > 0
                  UNION ALL
                  SELECT
                      `rem` || '/' || substr(`tail`, 1, instr(`tail`, '/') - 1),
                      substr(`tail`, instr(`tail`, '/') + 1)
                  FROM `rem_splits`
                  WHERE instr(`tail`, '/') > 0
              )
              SELECT 1
              FROM `rem_splits`
              JOIN `reference` AS `r`
                ON `r`.`kind` = 'Branch'
               AND `r`.`remote` IS NOT NULL
               AND `r`.`remote` = `rem_splits`.`rem`
               AND (
                   `r`.`name` = `rem_splits`.`tail`
                   OR (`r`.`name` >= (`rem_splits`.`tail` || '/') AND `r`.`name` < (`rem_splits`.`tail` || '0'))
                   OR `r`.`name` = NEW.`name`
                   OR (`r`.`name` >= (NEW.`name` || '/') AND `r`.`name` < (NEW.`name` || '0'))
               )
          )
          OR EXISTS (
              WITH RECURSIVE `rem_splits`(`rem`, `tail`) AS (
                  SELECT
                      substr(substr(NEW.`name`, 14), 1, instr(substr(NEW.`name`, 14), '/') - 1),
                      substr(substr(NEW.`name`, 14), instr(substr(NEW.`name`, 14), '/') + 1)
                  WHERE instr(substr(NEW.`name`, 14), '/') > 0
                  UNION ALL
                  SELECT
                      `rem` || '/' || substr(`tail`, 1, instr(`tail`, '/') - 1),
                      substr(`tail`, instr(`tail`, '/') + 1)
                  FROM `rem_splits`
                  WHERE instr(`tail`, '/') > 0
              ),
              `rb_anc`(`rem`, `p`, `r`) AS (
                  SELECT
                      `rem`,
                      substr(`tail`, 1, instr(`tail`, '/') - 1),
                      substr(`tail`, instr(`tail`, '/') + 1)
                  FROM `rem_splits`
                  WHERE instr(`tail`, '/') > 0
                  UNION ALL
                  SELECT
                      `rem`,
                      `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                      substr(`r`, instr(`r`, '/') + 1)
                  FROM `rb_anc`
                  WHERE instr(`r`, '/') > 0
              )
              SELECT 1
              FROM `rb_anc`
              JOIN `reference` AS `r`
                ON `r`.`kind` = 'Branch'
               AND `r`.`remote` IS NOT NULL
               AND `r`.`remote` = `rb_anc`.`rem`
               AND (
                   `r`.`name` = `rb_anc`.`p`
                   OR `r`.`name` = ('refs/remotes/' || `rb_anc`.`rem` || '/' || `rb_anc`.`p`)
               )
          )
      );

    -- Cross-table conflict with remote `Head` rows (`refs/remotes/<remote>/HEAD`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with remote Head in reference'
    )
    WHERE (NEW.`name` = 'refs' OR NEW.`name` = 'refs/remotes')
      AND EXISTS (
          SELECT 1 FROM `reference`
          WHERE `kind` = 'Head' AND `remote` IS NOT NULL
      );

    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with remote Head in reference'
    )
    WHERE substr(NEW.`name`, 1, 13) = 'refs/remotes/'
      AND length(NEW.`name`) > 13
      AND (
          (
              length(NEW.`name`) > 18
              AND substr(NEW.`name`, length(NEW.`name`) - 4) = '/HEAD'
              AND EXISTS (
                  SELECT 1
                  FROM `reference`
                  WHERE `kind` = 'Head'
                    AND `remote` IS NOT NULL
                    AND `remote` = substr(NEW.`name`, 14, length(NEW.`name`) - 18)
              )
          )
          OR EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Head'
                AND `remote` IS NOT NULL
                AND (
                    `remote` = substr(NEW.`name`, 14)
                    OR (`remote` >= (substr(NEW.`name`, 14) || '/') AND `remote` < (substr(NEW.`name`, 14) || '0'))
                )
          )
          OR EXISTS (
              WITH RECURSIVE `rh_splits`(`rem`, `tail`) AS (
                  SELECT
                      substr(substr(NEW.`name`, 14), 1, instr(substr(NEW.`name`, 14), '/') - 1),
                      substr(substr(NEW.`name`, 14), instr(substr(NEW.`name`, 14), '/') + 1)
                  WHERE instr(substr(NEW.`name`, 14), '/') > 0
                  UNION ALL
                  SELECT
                      `rem` || '/' || substr(`tail`, 1, instr(`tail`, '/') - 1),
                      substr(`tail`, instr(`tail`, '/') + 1)
                  FROM `rh_splits`
                  WHERE instr(`tail`, '/') > 0
              )
              SELECT 1
              FROM `rh_splits`
              JOIN `reference` AS `r`
                ON `r`.`kind` = 'Head'
               AND `r`.`remote` IS NOT NULL
               AND `r`.`remote` = `rh_splits`.`rem`
              WHERE substr(`rh_splits`.`tail`, 1, 5) = 'HEAD/'
          )
      );

    -- Cross-table conflict with `Tag` rows (`reference.name` verbatim, e.g. `refs/tags/<name>`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with Tag in reference'
    )
    WHERE EXISTS (
        SELECT 1
        FROM `reference`
        WHERE `kind` = 'Tag'
          AND `remote` IS NULL
          AND `name` = NEW.`name`
    )
       OR EXISTS (
        SELECT 1
        FROM `reference`
        WHERE `kind` = 'Tag'
          AND `remote` IS NULL
          AND `name` >= (NEW.`name` || '/')
          AND `name` < (NEW.`name` || '0')
    )
       OR (
        instr(NEW.`name`, '/') > 0
        AND EXISTS (
            WITH RECURSIVE `tag_anc`(`p`, `r`) AS (
                SELECT
                    substr(NEW.`name`, 1, instr(NEW.`name`, '/') - 1),
                    substr(NEW.`name`, instr(NEW.`name`, '/') + 1)
                UNION ALL
                SELECT
                    `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                    substr(`r`, instr(`r`, '/') + 1)
                FROM `tag_anc`
                WHERE instr(`r`, '/') > 0
            )
            SELECT 1
            FROM `tag_anc`
            JOIN `reference` AS `r`
              ON `r`.`kind` = 'Tag'
             AND `r`.`remote` IS NULL
             AND `r`.`name` = `tag_anc`.`p`
        )
    );

    -- Cross-table conflict with local `Head` rows (`HEAD`, scoped by worktree_id).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with local Head in reference'
    )
    WHERE (NEW.`name` = 'HEAD' OR substr(NEW.`name`, 1, 5) = 'HEAD/')
      AND (
          (
              COALESCE(NEW.`worktree_id`, '') = ''
              AND EXISTS (
                  SELECT 1
                  FROM `reference`
                  WHERE `kind` = 'Head'
                    AND `remote` IS NULL
                    AND `worktree_id` IS NULL
              )
          )
          OR (
              COALESCE(NEW.`worktree_id`, '') <> ''
              AND EXISTS (
                  SELECT 1
                  FROM `reference`
                  WHERE `kind` = 'Head'
                    AND `remote` IS NULL
                    AND `worktree_id` = NEW.`worktree_id`
              )
          )
      );
END;

-- =========================================================================
-- 4. `symbolic_reference` AFTER UPDATE guard
-- =========================================================================
CREATE TRIGGER IF NOT EXISTS `trg_symbolic_reference_after_update_canonical_guard`
AFTER UPDATE ON `symbolic_reference`
BEGIN
    -- Shared `refs/*` names conflict across all worktree scopes.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: shared refs/ symbolic_reference conflicts across worktree scopes'
    )
    WHERE substr(NEW.`name`, 1, 5) = 'refs/'
      AND EXISTS (
          SELECT 1
          FROM `symbolic_reference` AS `s`
          WHERE `s`.`name` = NEW.`name`
            AND `s`.`id` <> NEW.`id`
      );

    -- Self-hierarchy child conflict in `symbolic_reference`.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with child symbolic_reference row'
    )
    WHERE EXISTS (
        SELECT 1
        FROM `symbolic_reference` AS `s`
        WHERE `s`.`name` >= (NEW.`name` || '/')
          AND `s`.`name` < (NEW.`name` || '0')
          AND `s`.`id` <> NEW.`id`
          AND (
              substr(NEW.`name`, 1, 5) = 'refs/'
              OR COALESCE(`s`.`worktree_id`, '') = COALESCE(NEW.`worktree_id`, '')
          )
    );

    -- Self-hierarchy parent conflict in `symbolic_reference`.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with parent symbolic_reference row'
    )
    WHERE instr(NEW.`name`, '/') > 0
      AND EXISTS (
          WITH RECURSIVE `sym_anc`(`p`, `r`) AS (
              SELECT
                  substr(NEW.`name`, 1, instr(NEW.`name`, '/') - 1),
                  substr(NEW.`name`, instr(NEW.`name`, '/') + 1)
              UNION ALL
              SELECT
                  `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                  substr(`r`, instr(`r`, '/') + 1)
              FROM `sym_anc`
              WHERE instr(`r`, '/') > 0
          )
          SELECT 1
          FROM `sym_anc`
          JOIN `symbolic_reference` AS `s` ON `s`.`name` = `sym_anc`.`p`
          WHERE `s`.`id` <> NEW.`id`
            AND (
                substr(NEW.`name`, 1, 5) = 'refs/'
                OR COALESCE(`s`.`worktree_id`, '') = COALESCE(NEW.`worktree_id`, '')
            )
      );

    -- Cross-table conflict with local `Branch` rows (`refs/heads/<short>`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with local Branch in reference'
    )
    WHERE (NEW.`name` = 'refs' OR NEW.`name` = 'refs/heads')
      AND EXISTS (
          SELECT 1 FROM `reference`
          WHERE `kind` = 'Branch' AND `remote` IS NULL
      );

    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with local Branch in reference'
    )
    WHERE substr(NEW.`name`, 1, 11) = 'refs/heads/'
      AND length(NEW.`name`) > 11
      AND (
          EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NULL
                AND `name` = substr(NEW.`name`, 12)
          )
          OR EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NULL
                AND `name` >= (substr(NEW.`name`, 12) || '/')
                AND `name` < (substr(NEW.`name`, 12) || '0')
          )
          OR (
              instr(substr(NEW.`name`, 12), '/') > 0
              AND EXISTS (
                  WITH RECURSIVE `lb_anc`(`p`, `r`) AS (
                      SELECT
                          substr(substr(NEW.`name`, 12), 1, instr(substr(NEW.`name`, 12), '/') - 1),
                          substr(substr(NEW.`name`, 12), instr(substr(NEW.`name`, 12), '/') + 1)
                      UNION ALL
                      SELECT
                          `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                          substr(`r`, instr(`r`, '/') + 1)
                      FROM `lb_anc`
                      WHERE instr(`r`, '/') > 0
                  )
                  SELECT 1
                  FROM `lb_anc`
                  JOIN `reference` AS `r`
                    ON `r`.`kind` = 'Branch'
                   AND `r`.`remote` IS NULL
                   AND `r`.`name` = `lb_anc`.`p`
              )
          )
      );

    -- Cross-table conflict with custom `refs/*` rows stored in `reference` (`kind='Branch', remote IS NULL`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with custom ref in reference'
    )
    WHERE substr(NEW.`name`, 1, 5) = 'refs/'
      AND substr(NEW.`name`, 1, 11) <> 'refs/heads/'
      AND (
          EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NULL
                AND `name` = NEW.`name`
          )
          OR EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NULL
                AND `name` >= (NEW.`name` || '/')
                AND `name` < (NEW.`name` || '0')
          )
          OR (
              instr(NEW.`name`, '/') > 0
              AND EXISTS (
                  WITH RECURSIVE `cust_anc`(`p`, `r`) AS (
                      SELECT
                          substr(NEW.`name`, 1, instr(NEW.`name`, '/') - 1),
                          substr(NEW.`name`, instr(NEW.`name`, '/') + 1)
                      UNION ALL
                      SELECT
                          `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                          substr(`r`, instr(`r`, '/') + 1)
                      FROM `cust_anc`
                      WHERE instr(`r`, '/') > 0
                  )
                  SELECT 1
                  FROM `cust_anc`
                  JOIN `reference` AS `r`
                    ON `r`.`kind` = 'Branch'
                   AND `r`.`remote` IS NULL
                   AND `r`.`name` = `cust_anc`.`p`
              )
          )
      );

    -- Cross-table conflict with remote `Branch` rows (supports both short `<branch>`
    -- and full `refs/remotes/<remote>/<branch>` stored names).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with remote Branch in reference'
    )
    WHERE (NEW.`name` = 'refs' OR NEW.`name` = 'refs/remotes')
      AND EXISTS (
          SELECT 1 FROM `reference`
          WHERE `kind` = 'Branch' AND `remote` IS NOT NULL
      );

    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with remote Branch in reference'
    )
    WHERE substr(NEW.`name`, 1, 13) = 'refs/remotes/'
      AND length(NEW.`name`) > 13
      AND (
          EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Branch'
                AND `remote` IS NOT NULL
                AND (
                    `remote` = substr(NEW.`name`, 14)
                    OR (`remote` >= (substr(NEW.`name`, 14) || '/') AND `remote` < (substr(NEW.`name`, 14) || '0'))
                )
          )
          OR EXISTS (
              WITH RECURSIVE `rem_splits`(`rem`, `tail`) AS (
                  SELECT
                      substr(substr(NEW.`name`, 14), 1, instr(substr(NEW.`name`, 14), '/') - 1),
                      substr(substr(NEW.`name`, 14), instr(substr(NEW.`name`, 14), '/') + 1)
                  WHERE instr(substr(NEW.`name`, 14), '/') > 0
                  UNION ALL
                  SELECT
                      `rem` || '/' || substr(`tail`, 1, instr(`tail`, '/') - 1),
                      substr(`tail`, instr(`tail`, '/') + 1)
                  FROM `rem_splits`
                  WHERE instr(`tail`, '/') > 0
              )
              SELECT 1
              FROM `rem_splits`
              JOIN `reference` AS `r`
                ON `r`.`kind` = 'Branch'
               AND `r`.`remote` IS NOT NULL
               AND `r`.`remote` = `rem_splits`.`rem`
               AND (
                   `r`.`name` = `rem_splits`.`tail`
                   OR (`r`.`name` >= (`rem_splits`.`tail` || '/') AND `r`.`name` < (`rem_splits`.`tail` || '0'))
                   OR `r`.`name` = NEW.`name`
                   OR (`r`.`name` >= (NEW.`name` || '/') AND `r`.`name` < (NEW.`name` || '0'))
               )
          )
          OR EXISTS (
              WITH RECURSIVE `rem_splits`(`rem`, `tail`) AS (
                  SELECT
                      substr(substr(NEW.`name`, 14), 1, instr(substr(NEW.`name`, 14), '/') - 1),
                      substr(substr(NEW.`name`, 14), instr(substr(NEW.`name`, 14), '/') + 1)
                  WHERE instr(substr(NEW.`name`, 14), '/') > 0
                  UNION ALL
                  SELECT
                      `rem` || '/' || substr(`tail`, 1, instr(`tail`, '/') - 1),
                      substr(`tail`, instr(`tail`, '/') + 1)
                  FROM `rem_splits`
                  WHERE instr(`tail`, '/') > 0
              ),
              `rb_anc`(`rem`, `p`, `r`) AS (
                  SELECT
                      `rem`,
                      substr(`tail`, 1, instr(`tail`, '/') - 1),
                      substr(`tail`, instr(`tail`, '/') + 1)
                  FROM `rem_splits`
                  WHERE instr(`tail`, '/') > 0
                  UNION ALL
                  SELECT
                      `rem`,
                      `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                      substr(`r`, instr(`r`, '/') + 1)
                  FROM `rb_anc`
                  WHERE instr(`r`, '/') > 0
              )
              SELECT 1
              FROM `rb_anc`
              JOIN `reference` AS `r`
                ON `r`.`kind` = 'Branch'
               AND `r`.`remote` IS NOT NULL
               AND `r`.`remote` = `rb_anc`.`rem`
               AND (
                   `r`.`name` = `rb_anc`.`p`
                   OR `r`.`name` = ('refs/remotes/' || `rb_anc`.`rem` || '/' || `rb_anc`.`p`)
               )
          )
      );

    -- Cross-table conflict with remote `Head` rows (`refs/remotes/<remote>/HEAD`).
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with remote Head in reference'
    )
    WHERE (NEW.`name` = 'refs' OR NEW.`name` = 'refs/remotes')
      AND EXISTS (
          SELECT 1 FROM `reference`
          WHERE `kind` = 'Head' AND `remote` IS NOT NULL
      );

    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with remote Head in reference'
    )
    WHERE substr(NEW.`name`, 1, 13) = 'refs/remotes/'
      AND length(NEW.`name`) > 13
      AND (
          (
              length(NEW.`name`) > 18
              AND substr(NEW.`name`, length(NEW.`name`) - 4) = '/HEAD'
              AND EXISTS (
                  SELECT 1
                  FROM `reference`
                  WHERE `kind` = 'Head'
                    AND `remote` IS NOT NULL
                    AND `remote` = substr(NEW.`name`, 14, length(NEW.`name`) - 18)
              )
          )
          OR EXISTS (
              SELECT 1
              FROM `reference`
              WHERE `kind` = 'Head'
                AND `remote` IS NOT NULL
                AND (
                    `remote` = substr(NEW.`name`, 14)
                    OR (`remote` >= (substr(NEW.`name`, 14) || '/') AND `remote` < (substr(NEW.`name`, 14) || '0'))
                )
          )
          OR EXISTS (
              WITH RECURSIVE `rh_splits`(`rem`, `tail`) AS (
                  SELECT
                      substr(substr(NEW.`name`, 14), 1, instr(substr(NEW.`name`, 14), '/') - 1),
                      substr(substr(NEW.`name`, 14), instr(substr(NEW.`name`, 14), '/') + 1)
                  WHERE instr(substr(NEW.`name`, 14), '/') > 0
                  UNION ALL
                  SELECT
                      `rem` || '/' || substr(`tail`, 1, instr(`tail`, '/') - 1),
                      substr(`tail`, instr(`tail`, '/') + 1)
                  FROM `rh_splits`
                  WHERE instr(`tail`, '/') > 0
              )
              SELECT 1
              FROM `rh_splits`
              JOIN `reference` AS `r`
                ON `r`.`kind` = 'Head'
               AND `r`.`remote` IS NOT NULL
               AND `r`.`remote` = `rh_splits`.`rem`
              WHERE substr(`rh_splits`.`tail`, 1, 5) = 'HEAD/'
          )
      );

    -- Cross-table conflict with `Tag` rows.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with Tag in reference'
    )
    WHERE EXISTS (
        SELECT 1
        FROM `reference`
        WHERE `kind` = 'Tag'
          AND `remote` IS NULL
          AND `name` = NEW.`name`
    )
       OR EXISTS (
        SELECT 1
        FROM `reference`
        WHERE `kind` = 'Tag'
          AND `remote` IS NULL
          AND `name` >= (NEW.`name` || '/')
          AND `name` < (NEW.`name` || '0')
    )
       OR (
        instr(NEW.`name`, '/') > 0
        AND EXISTS (
            WITH RECURSIVE `tag_anc`(`p`, `r`) AS (
                SELECT
                    substr(NEW.`name`, 1, instr(NEW.`name`, '/') - 1),
                    substr(NEW.`name`, instr(NEW.`name`, '/') + 1)
                UNION ALL
                SELECT
                    `p` || '/' || substr(`r`, 1, instr(`r`, '/') - 1),
                    substr(`r`, instr(`r`, '/') + 1)
                FROM `tag_anc`
                WHERE instr(`r`, '/') > 0
            )
            SELECT 1
            FROM `tag_anc`
            JOIN `reference` AS `r`
              ON `r`.`kind` = 'Tag'
             AND `r`.`remote` IS NULL
             AND `r`.`name` = `tag_anc`.`p`
        )
    );

    -- Cross-table conflict with local `Head` rows.
    SELECT RAISE(
        ABORT,
        'SY-14 guard: symbolic_reference conflicts with local Head in reference'
    )
    WHERE (NEW.`name` = 'HEAD' OR substr(NEW.`name`, 1, 5) = 'HEAD/')
      AND (
          (
              COALESCE(NEW.`worktree_id`, '') = ''
              AND EXISTS (
                  SELECT 1
                  FROM `reference`
                  WHERE `kind` = 'Head'
                    AND `remote` IS NULL
                    AND `worktree_id` IS NULL
              )
          )
          OR (
              COALESCE(NEW.`worktree_id`, '') <> ''
              AND EXISTS (
                  SELECT 1
                  FROM `reference`
                  WHERE `kind` = 'Head'
                    AND `remote` IS NULL
                    AND `worktree_id` = NEW.`worktree_id`
              )
          )
      );
END;
