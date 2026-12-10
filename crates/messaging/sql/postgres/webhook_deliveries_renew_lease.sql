UPDATE rume_webhook_deliveries
SET lease_expires_at = clock_timestamp() + ($3 * interval '1 millisecond')
WHERE id = $1
  AND lease_token = $2
  AND status = 'in_flight';
