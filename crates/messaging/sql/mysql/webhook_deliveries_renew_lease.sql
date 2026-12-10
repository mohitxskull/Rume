UPDATE rume_webhook_deliveries
SET lease_expires_at = DATE_ADD(NOW(6), INTERVAL ? MICROSECOND)
WHERE id = ?
  AND lease_token = ?
  AND status = 'in_flight';
