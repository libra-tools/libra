-- SY-14 guarded down (issues/556): cleanly drop the four cross-table/hierarchy
-- triggers and supporting partial indexes ONLY when `symbolic_reference` is
-- empty; fail closed if any symbolic_reference row exists so rolling back
-- never removes cross-table occupancy protection while user symbolic refs exist.

CREATE TABLE IF NOT EXISTS `_symbolic_reference_triggers_down_guard` (`probe` INTEGER);

CREATE TRIGGER IF NOT EXISTS `_symbolic_reference_triggers_down_guard_trig`
BEFORE INSERT ON `_symbolic_reference_triggers_down_guard`
WHEN EXISTS (
    SELECT 1 FROM `sqlite_master`
    WHERE `type` = 'table' AND `name` = 'symbolic_reference'
)
AND EXISTS (
    SELECT 1 FROM `symbolic_reference`
)
BEGIN
    SELECT RAISE(
        ABORT,
        'refusing to drop symbolic_reference triggers: non-empty symbolic_reference rows exist; install a Libra version >= SY-14 or restore from backup instead of rolling back'
    );
END;

INSERT INTO `_symbolic_reference_triggers_down_guard` (`probe`) VALUES (1);
DROP TRIGGER `_symbolic_reference_triggers_down_guard_trig`;
DROP TABLE `_symbolic_reference_triggers_down_guard`;

DROP TRIGGER IF EXISTS `trg_reference_after_insert_canonical_guard`;
DROP TRIGGER IF EXISTS `trg_reference_after_update_canonical_guard`;
DROP TRIGGER IF EXISTS `trg_symbolic_reference_after_insert_canonical_guard`;
DROP TRIGGER IF EXISTS `trg_symbolic_reference_after_update_canonical_guard`;

DROP INDEX IF EXISTS `idx_reference_local_branch_name`;
DROP INDEX IF EXISTS `idx_reference_remote_branch_name`;
DROP INDEX IF EXISTS `idx_reference_tag_name`;
