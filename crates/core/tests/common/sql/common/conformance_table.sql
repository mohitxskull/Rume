
            CREATE TABLE IF NOT EXISTS rume_conformance (
                id VARCHAR(64) PRIMARY KEY,
                title VARCHAR(255) NOT NULL,
                counter BIGINT,
                flag BOOLEAN NOT NULL,
                payload TEXT
            );
            
