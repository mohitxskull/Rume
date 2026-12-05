INSERT INTO rume_role_permissions (role_id, permission)
VALUES (?, ?)
ON DUPLICATE KEY UPDATE role_id = role_id;
