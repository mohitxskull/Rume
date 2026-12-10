UPDATE rume_webhook_deliveries
SET status = $1,
    attempt = $2,
    next_attempt_at = $3::text::timestamptz,
    last_response = $4,
    lease_token = NULL,
    lease_expires_at = NULL,
    updated_at = $5::text::timestamptz
WHERE id = $6
  AND lease_token = $7
  AND status = 'in_flight'
  AND next_attempt_at = COALESCE($8::text::timestamptz, next_attempt_at);
