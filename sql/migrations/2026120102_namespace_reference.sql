-- I1048-05 / GC-13 (issues/1048): Repository-only namespace reference table.
-- Forward-only migration storing namespaced references keyed uniquely by
-- (namespace, refname) -> target_oid. The default (empty) namespace continues
-- to use the `reference` table.

CREATE TABLE IF NOT EXISTS `namespace_reference` (
    `id` INTEGER PRIMARY KEY AUTOINCREMENT,
    `namespace` TEXT NOT NULL,
    `refname` TEXT NOT NULL,
    `target_oid` TEXT NOT NULL,
    CHECK (`namespace` <> ''),
    CHECK (`refname` <> ''),
    CHECK (`target_oid` <> '')
);

CREATE UNIQUE INDEX IF NOT EXISTS `idx_namespace_reference_ns_ref`
ON `namespace_reference` (`namespace`, `refname`);
