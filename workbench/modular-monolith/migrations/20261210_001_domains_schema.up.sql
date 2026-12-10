CREATE TABLE IF NOT EXISTS products (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    stock INTEGER NOT NULL,
    price_cents INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS orders (
    id TEXT PRIMARY KEY,
    product_id TEXT NOT NULL,
    quantity INTEGER NOT NULL,
    status TEXT NOT NULL
);

INSERT INTO products (id, name, stock, price_cents) VALUES
    ('prod_laptop', 'Workstation Pro', 10, 199900),
    ('prod_mouse', 'Wireless Precision Mouse', 50, 4900);
