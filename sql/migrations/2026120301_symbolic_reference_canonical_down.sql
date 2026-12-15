-- SY-09 guarded down (issues/556): cleanly drop `canonical_reference` view and
-- `idx_reference_remote_head_unique` ONLY when `symbolic_reference` is empty;
-- fail closed if any symbolic_reference row exists so rolling back never strips
-- canonical view / remote HEAD uniqueness protection while user symbolic refs exist.

CREATE TABLE IF NOT EXISTS `_symbolic_reference_canonical_down_guard` (`probe` INTEGER);

CREATE TRIGGER IF NOT EXISTS `_symbolic_reference_canonical_down_guard_trig`
BEFORE INSERT ON `_symbolic_reference_canonical_down_guard`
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
        'refusing to roll back SY-09 canonical view/index: non-empty symbolic_reference rows exist; install a Libra version >= SY-09 or restore from backup instead of rolling back'
    );
END;

INSERT INTO `_symbolic_reference_canonical_down_guard` (`probe`) VALUES (1);
DROP TRIGGER `_symbolic_reference_canonical_down_guard_trig`;
DROP TABLE `_symbolic_reference_canonical_down_guard`;

DROP VIEW IF EXISTS `canonical_reference`;
DROP INDEX IF EXISTS `idx_reference_remote_head_unique`;
