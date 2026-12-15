-- Memory path / search-document projection schema down (plan-20260926 DM-10 migration B + DM-08).
--
-- `forward-only` (ADR-DM-13): this down is a controlled test/ops tool, not the
-- published rollback path. Drop the FTS5 virtual table (which automatically
-- removes its shadow tables) BEFORE dropping its external-content table, then
-- drop the remaining child tables in FK-reverse order (DM-08, ADR-DM-06).
DROP TABLE IF EXISTS `memory_episode_fts`;
DROP TABLE IF EXISTS `memory_episode_search_doc`;
DROP TABLE IF EXISTS `memory_episode_path`;
