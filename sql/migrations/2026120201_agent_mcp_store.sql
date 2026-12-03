-- 2026120201_agent_mcp_store: Repository-only durable store for `libra agent mcp`
-- (plan-20261019 MC-03 / ADR-MC-05 / ADR-MC-06).
--
-- Creates seven MCP-dedicated tables so MCP sessions, operations, checkpoints,
-- association links, intents, leases, and quota usage have a completely
-- independent key space from the DeepSeek Harness `agent_bridge_*` tables.
-- Does not create an event table (MCP has no ingress). Does not modify any
-- `agent_bridge_*` table.
--
-- Idempotency: every DDL statement uses `IF NOT EXISTS`.

CREATE TABLE IF NOT EXISTS `agent_mcp_session` (
    `bridge_session_id`  TEXT PRIMARY KEY,
    -- Fixed source (ADR-MC-05). Never accepts `deepseek-harness`.
    `source`             TEXT NOT NULL CHECK(`source` = 'mcp'),
    `repository_id`      TEXT NOT NULL,
    `worktree_id`        TEXT,
    `workspace_id`       TEXT,
    `parent_session_id`  TEXT,
    `agent_id`           TEXT,
    `session_state`      TEXT NOT NULL CHECK(`session_state` IN ('open','flushing','closed','quarantined')),
    `schema_version`     INTEGER NOT NULL DEFAULT 1,
    `last_event_seq`     INTEGER NOT NULL DEFAULT 0,
    `last_acked_seq`     INTEGER NOT NULL DEFAULT 0,
    `created_at`         INTEGER NOT NULL,
    `updated_at`         INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS `agent_mcp_operation` (
    `operation_id`      TEXT PRIMARY KEY,
    `bridge_session_id` TEXT NOT NULL REFERENCES `agent_mcp_session`(`bridge_session_id`) ON DELETE CASCADE,
    `method`            TEXT NOT NULL,
    `params_digest`     TEXT NOT NULL,
    `repository_id`     TEXT NOT NULL,
    `workspace_id`      TEXT,
    `status`            TEXT NOT NULL CHECK(`status` IN ('pending','applied','failed','quarantined')),
    `result_digest`     TEXT,
    `created_at`        INTEGER NOT NULL,
    `completed_at`      INTEGER
);

CREATE TABLE IF NOT EXISTS `agent_mcp_checkpoint` (
    `checkpoint_id`       TEXT PRIMARY KEY,
    `bridge_session_id`   TEXT NOT NULL REFERENCES `agent_mcp_session`(`bridge_session_id`) ON DELETE CASCADE,
    `agent_checkpoint_id` TEXT,
    `target_oid`          TEXT,
    `created_at`          INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS `idx_agent_mcp_checkpoint_session`
    ON `agent_mcp_checkpoint`(`bridge_session_id`, `created_at`);

-- Relation graph matching `agent_bridge_link` after 2026082401_agent_bridge_link_relations.
CREATE TABLE IF NOT EXISTS `agent_mcp_link` (
    `link_id`           INTEGER PRIMARY KEY AUTOINCREMENT,
    `bridge_session_id` TEXT NOT NULL REFERENCES `agent_mcp_session`(`bridge_session_id`) ON DELETE CASCADE,
    `source_type`       TEXT NOT NULL CHECK(`source_type` IN (
        'event','operation','checkpoint','evidence','provenance',
        'commit','restore','review'
    )),
    `source_id`         TEXT NOT NULL,
    `target_type`       TEXT NOT NULL,
    `target_id`         TEXT NOT NULL,
    `created_at`        INTEGER NOT NULL,
    UNIQUE(`source_type`, `source_id`, `target_type`, `target_id`)
);

CREATE INDEX IF NOT EXISTS `idx_agent_mcp_link_target`
    ON `agent_mcp_link`(`target_type`, `target_id`);
CREATE INDEX IF NOT EXISTS `idx_agent_mcp_link_source`
    ON `agent_mcp_link`(`source_type`, `source_id`);

-- Canonicalized MCP write intents and cached applied results (ADR-MC-06).
CREATE TABLE IF NOT EXISTS `agent_mcp_intent` (
    `operation_id` TEXT PRIMARY KEY,
    `tool`         TEXT NOT NULL,
    `request_json` TEXT NOT NULL CHECK(length(CAST(`request_json` AS BLOB)) <= 262144),
    `created_at`   INTEGER NOT NULL,
    `result_json`  TEXT NULL CHECK(`result_json` IS NULL OR length(CAST(`result_json` AS BLOB)) <= 262144)
);

-- Single-row repository-wide MCP write quota usage ledger (MC-03 / MC-06).
CREATE TABLE IF NOT EXISTS `agent_mcp_usage` (
    `id`            INTEGER PRIMARY KEY CHECK(`id` = 1),
    `groups`        INTEGER NOT NULL,
    `payload_bytes` INTEGER NOT NULL
);

-- Active MCP workspace lease TTL metadata (MC-03 / MC-11 / MC-38).
CREATE TABLE IF NOT EXISTS `agent_mcp_lease` (
    `workspace_id`       TEXT PRIMARY KEY,
    `actor`              TEXT NOT NULL,
    `claim_operation_id` TEXT NOT NULL,
    `lease_ttl_ms`       INTEGER NOT NULL CHECK(`lease_ttl_ms` BETWEEN 1000 AND 3600000),
    `created_at`         INTEGER NOT NULL
);
