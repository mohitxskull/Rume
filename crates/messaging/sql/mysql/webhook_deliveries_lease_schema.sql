ALTER TABLE rume_webhook_deliveries ADD COLUMN lease_token VARCHAR(64);
ALTER TABLE rume_webhook_deliveries ADD COLUMN lease_expires_at DATETIME(6);
CREATE INDEX rume_webhook_deliveries_endpoint
    ON rume_webhook_deliveries (endpoint_id);
