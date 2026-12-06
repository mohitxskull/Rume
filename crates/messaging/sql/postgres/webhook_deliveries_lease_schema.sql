ALTER TABLE rume_webhook_deliveries ADD COLUMN lease_token TEXT;
ALTER TABLE rume_webhook_deliveries ADD COLUMN lease_expires_at TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS rume_webhook_deliveries_endpoint
    ON rume_webhook_deliveries (endpoint_id);
