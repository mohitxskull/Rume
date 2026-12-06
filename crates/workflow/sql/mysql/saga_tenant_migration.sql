ALTER TABLE rume_sagas ADD COLUMN tenant_id VARCHAR(255) NULL;
CREATE INDEX idx_rume_sagas_tenant ON rume_sagas (tenant_id, is_terminal, updated_at);
