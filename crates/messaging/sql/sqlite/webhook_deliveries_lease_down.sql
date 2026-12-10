DROP INDEX IF EXISTS rume_webhook_deliveries_endpoint;
ALTER TABLE rume_webhook_deliveries DROP COLUMN lease_expires_at;
ALTER TABLE rume_webhook_deliveries DROP COLUMN lease_token;
