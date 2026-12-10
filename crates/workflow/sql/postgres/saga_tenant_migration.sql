ALTER TABLE rume_sagas ADD COLUMN IF NOT EXISTS tenant_id TEXT;
CREATE INDEX IF NOT EXISTS idx_rume_sagas_tenant ON rume_sagas (tenant_id, is_terminal, updated_at);
