SELECT CASE
    WHEN DATABASE() IS NULL THEN 'rume_migration_lock: no database selected'
    ELSE CAST(GET_LOCK(CONCAT('rume_mig:', SUBSTRING(SHA2(DATABASE(), 224), 1, 55)), 60) AS CHAR)
END;
