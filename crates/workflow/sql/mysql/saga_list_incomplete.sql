SELECT saga_id, saga_name, status_json, completed_steps_json, compensated_steps_json, updated_at, version, tenant_id
FROM rume_sagas
WHERE is_terminal = 0
ORDER BY updated_at ASC;
