-- Rume SQL presence store: one row per (tenant, channel, member).
-- `expires_at` is milliseconds since the Unix epoch; expired rows are pruned lazily
-- by every presence operation, so no background sweeper is required.
CREATE TABLE IF NOT EXISTS rume_presence_members (
    tenant_id TEXT NOT NULL,
    channel TEXT NOT NULL,
    member_id TEXT NOT NULL,
    member_json TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    PRIMARY KEY (tenant_id, channel, member_id)
);

CREATE INDEX IF NOT EXISTS idx_rume_presence_members_expires_at
    ON rume_presence_members (expires_at);
