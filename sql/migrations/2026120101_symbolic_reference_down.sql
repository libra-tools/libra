-- SY-01 guarded down (issues/556): cleanly drop `symbolic_reference` and its
-- scoped unique index ONLY when the table is empty; fail closed if any user
-- row exists so rolling back never silently discards symbolic references.

CREATE TABLE IF NOT EXISTS `_symbolic_reference_down_guard` (`probe` INTEGER);

CREATE TRIGGER `_symbolic_reference_down_guard_trig`
BEFORE INSERT ON `_symbolic_reference_down_guard`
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
        'refusing to drop symbolic_reference: non-empty rows exist; install a Libra version >= SY-01 or restore from backup instead of rolling back'
    );
END;

INSERT INTO `_symbolic_reference_down_guard` (`probe`) VALUES (1);
DROP TRIGGER `_symbolic_reference_down_guard_trig`;
DROP TABLE `_symbolic_reference_down_guard`;

DROP INDEX IF EXISTS `idx_symbolic_reference_name_scope`;
DROP TABLE IF EXISTS `symbolic_reference`;
