-- Rume SQL presence store (MySQL): one row per (tenant, channel, member).
-- `expires_at` is milliseconds since the Unix epoch; expired rows are pruned lazily
-- by every presence operation, so no background sweeper is required.
-- MySQL has no `CREATE INDEX IF NOT EXISTS`, and `TEXT` columns cannot be part of a
-- primary key without a prefix length, so the key columns are bounded `VARCHAR`s.
CREATE TABLE IF NOT EXISTS rume_presence_members (
    tenant_id VARCHAR(128) NOT NULL,
    channel VARCHAR(255) NOT NULL,
    member_id VARCHAR(255) NOT NULL,
    member_json TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    PRIMARY KEY (tenant_id, channel, member_id),
    INDEX idx_rume_presence_members_expires_at (expires_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
