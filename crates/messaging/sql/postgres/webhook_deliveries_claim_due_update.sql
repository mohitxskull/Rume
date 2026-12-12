UPDATE rume_webhook_deliveries
SET status = 'in_flight',
    attempt = $2,
    lease_token = $3,
    next_attempt_at = clock_timestamp() + ($4 * interval '1 millisecond'),
    lease_expires_at = clock_timestamp() + ($4 * interval '1 millisecond'),
    updated_at = clock_timestamp()
WHERE id = $1;
