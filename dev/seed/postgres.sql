-- Sample schema covering the types the drivers must display.
CREATE TABLE users (
    id          bigserial PRIMARY KEY,
    name        text NOT NULL,
    email       text UNIQUE,
    profile     jsonb,
    tags        text[],
    avatar      bytea,
    created_at  timestamptz NOT NULL DEFAULT now()
);

CREATE TYPE order_status AS ENUM ('pending', 'paid', 'shipped');

CREATE TABLE orders (
    id       bigserial PRIMARY KEY,
    user_id  bigint NOT NULL REFERENCES users (id),
    total    numeric(12, 2) NOT NULL,
    status   order_status NOT NULL DEFAULT 'pending'
);
CREATE INDEX orders_user_id_idx ON orders (user_id);

CREATE VIEW paid_orders AS SELECT * FROM orders WHERE status = 'paid';

INSERT INTO users (name, email, profile, tags)
SELECT 'user ' || g, 'user' || g || '@example.com',
       jsonb_build_object('n', g), ARRAY['a', 'b']
FROM generate_series(1, 50000) AS g;

INSERT INTO users (name, email) VALUES ('no email', NULL);

INSERT INTO orders (user_id, total, status)
SELECT (g % 50000) + 1, (g % 1000) + 0.99,
       (ARRAY['pending', 'paid', 'shipped']::order_status[])[(g % 3) + 1]
FROM generate_series(1, 200000) AS g;

-- A second schema, so the navigator has more than `public` to show.
CREATE SCHEMA analytics;
CREATE TABLE analytics.daily_signups (day date PRIMARY KEY, signups integer NOT NULL);
CREATE MATERIALIZED VIEW analytics.signups_by_month AS
    SELECT date_trunc('month', day) AS month, sum(signups) AS signups
    FROM analytics.daily_signups GROUP BY 1;
