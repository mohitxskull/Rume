UPDATE rume_webhook_deliveries
SET lease_expires_at = (strftime('%Y-%m-%dT%H:%M:%f','now','+' || ?3 || ' seconds') || '000Z')
WHERE id = ?1
  AND lease_token = ?2
  AND status = 'in_flight';
