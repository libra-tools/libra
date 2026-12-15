### MCP tools

#### `libra_workspace_claim`

Requires `operation_id` and optional `lease_ttl_ms` (default `600000` ms).

#### `libra_workspace_renew`

Requires `operation_id`, `workspace_id`, `lease_fence`, and optional `lease_ttl_ms`.
Canonical request size is capped at `1 KiB` (`LBR-AGENT-027`), and renew never shortens expiry.

### Upgrade notes

Token `OUTSIDE_HIGHER_SECTION_TOKEN` lives only in this higher-level `###` section, not in `libra_workspace_renew`.
