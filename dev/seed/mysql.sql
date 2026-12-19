-- Sample schema covering the types the drivers must display.
-- The init scripts run through a client whose default charset is not UTF-8.
SET NAMES utf8mb4;

CREATE TABLE products (
    id          INT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
    sku         VARCHAR(64) NOT NULL UNIQUE,
    name        VARCHAR(255) NOT NULL,
    price       DECIMAL(10, 2),
    attributes  JSON,
    status      ENUM('draft', 'active', 'archived') NOT NULL DEFAULT 'draft',
    thumbnail   BLOB,
    created_at  DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4 COMMENT = 'Catalog items';

CREATE TABLE order_items (
    id          BIGINT AUTO_INCREMENT PRIMARY KEY,
    product_id  INT UNSIGNED NOT NULL,
    quantity    INT NOT NULL,
    CONSTRAINT fk_order_items_product FOREIGN KEY (product_id) REFERENCES products (id)
) ENGINE = InnoDB DEFAULT CHARSET = utf8mb4;

INSERT INTO products (sku, name, price, attributes, status) VALUES
    ('SKU-001', '咖啡豆', 450.00, '{"origin": "Ethiopia"}', 'active'),
    ('SKU-002', 'Mug', 320.00, NULL, 'active'),
    ('SKU-003', 'Grinder', NULL, '{"burr": "conical"}', 'draft');

CREATE VIEW active_products AS SELECT id, sku, name, price FROM products WHERE status = 'active';
