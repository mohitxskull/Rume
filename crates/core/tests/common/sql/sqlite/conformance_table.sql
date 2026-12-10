
            CREATE TABLE IF NOT EXISTS rume_conformance (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                counter INTEGER,
                flag INTEGER NOT NULL,
                payload TEXT
            );
            