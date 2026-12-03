-- Rollback of 2026120201_agent_mcp_store (plan-20261019 MC-03).
--
-- FORWARD-ONLY: refuses while any `agent_mcp_*` row exists, preserving all
-- tables and rows intact inside the rolled-back migration transaction. Drops
-- all seven tables only when every `agent_mcp_*` table is empty.

CREATE TABLE IF NOT EXISTS `agent_mcp_store_down_guard` (
    `blocked` INTEGER NOT NULL CHECK (`blocked` = 0)
);

INSERT INTO `agent_mcp_store_down_guard` (`blocked`)
SELECT
    (SELECT COUNT(*) FROM `agent_mcp_session`)
    + (SELECT COUNT(*) FROM `agent_mcp_operation`)
    + (SELECT COUNT(*) FROM `agent_mcp_checkpoint`)
    + (SELECT COUNT(*) FROM `agent_mcp_link`)
    + (SELECT COUNT(*) FROM `agent_mcp_intent`)
    + (SELECT COUNT(*) FROM `agent_mcp_lease`)
    + (SELECT COUNT(*) FROM `agent_mcp_usage`);

DROP INDEX IF EXISTS `idx_agent_mcp_link_source`;
DROP INDEX IF EXISTS `idx_agent_mcp_link_target`;
DROP INDEX IF EXISTS `idx_agent_mcp_checkpoint_session`;
DROP TABLE IF EXISTS `agent_mcp_link`;
DROP TABLE IF EXISTS `agent_mcp_checkpoint`;
DROP TABLE IF EXISTS `agent_mcp_operation`;
DROP TABLE IF EXISTS `agent_mcp_intent`;
DROP TABLE IF EXISTS `agent_mcp_lease`;
DROP TABLE IF EXISTS `agent_mcp_usage`;
DROP TABLE IF EXISTS `agent_mcp_session`;
DROP TABLE IF EXISTS `agent_mcp_store_down_guard`;
