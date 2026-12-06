-- RBT-02 guarded down (issues/541): cleanly drop `pseudo_reference` and
-- `generic_reference` ONLY when both tables are empty; fail closed if any row
-- exists so rolling back never silently discards writable pseudo-refs or
-- arbitrary `refs/*` generic references.

CREATE TABLE IF NOT EXISTS `_pseudo_reference_down_guard` (`probe` INTEGER);

CREATE TRIGGER `_pseudo_reference_down_guard_trig`
BEFORE INSERT ON `_pseudo_reference_down_guard`
WHEN EXISTS (
    SELECT 1 FROM `sqlite_master`
    WHERE `type` = 'table' AND `name` = 'pseudo_reference'
)
AND EXISTS (
    SELECT 1 FROM `pseudo_reference`
)
BEGIN
    SELECT RAISE(
        ABORT,
        'refusing to drop pseudo_reference: non-empty rows exist; install a Libra version >= RBT-02 or clear pseudo-refs before rolling back'
    );
END;

INSERT INTO `_pseudo_reference_down_guard` (`probe`) VALUES (1);
DROP TRIGGER `_pseudo_reference_down_guard_trig`;
DROP TABLE `_pseudo_reference_down_guard`;

CREATE TABLE IF NOT EXISTS `_generic_reference_down_guard` (`probe` INTEGER);

CREATE TRIGGER `_generic_reference_down_guard_trig`
BEFORE INSERT ON `_generic_reference_down_guard`
WHEN EXISTS (
    SELECT 1 FROM `sqlite_master`
    WHERE `type` = 'table' AND `name` = 'generic_reference'
)
AND EXISTS (
    SELECT 1 FROM `generic_reference`
)
BEGIN
    SELECT RAISE(
        ABORT,
        'refusing to drop generic_reference: non-empty rows exist; install a Libra version >= RBT-02 or delete generic refs before rolling back'
    );
END;

INSERT INTO `_generic_reference_down_guard` (`probe`) VALUES (1);
DROP TRIGGER `_generic_reference_down_guard_trig`;
DROP TABLE `_generic_reference_down_guard`;

DROP TABLE IF EXISTS `generic_reference`;
DROP INDEX IF EXISTS `idx_pseudo_reference_name_scope`;
DROP TABLE IF EXISTS `pseudo_reference`;
