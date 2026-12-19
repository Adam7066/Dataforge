//! Table data and structure against the databases in `dev/docker-compose.yml`.
//! Like `connect.rs`, they only run when `DATAFORGE_TEST_DB=1` is set.

use dataforge_core::{ConnectionConfig, DbKind, SslMode};
use dataforge_driver::{Cell, FetchOptions, Session, SortOrder, TableKind, TableRef, order_by};

fn enabled() -> bool {
    std::env::var_os("DATAFORGE_TEST_DB").is_some()
}

async fn session(kind: DbKind, port: u16) -> Session {
    let mut config = ConnectionConfig::new(kind);
    config.host = "127.0.0.1".into();
    config.port = port;
    config.username = "dataforge".into();
    config.ssl_mode = SslMode::Prefer;
    Session::connect(&config, Some("dataforge"))
        .await
        .expect("connect")
}

fn pg_table(schema: &str, name: &str) -> TableRef {
    TableRef {
        database: "app_db".into(),
        schema: Some(schema.into()),
        name: name.into(),
    }
}

fn shop_table(name: &str) -> TableRef {
    TableRef {
        database: "shop".into(),
        schema: None,
        name: name.into(),
    }
}

fn text(cell: &Cell) -> &str {
    match cell {
        Cell::Text(text) => text,
        other => panic!("expected text, got {other:?}"),
    }
}

#[tokio::test]
async fn postgres_pages_sorts_and_filters_rows() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let users = pg_table("public", "users");

    let page = session
        .fetch_table(
            &users,
            &FetchOptions {
                limit: 3,
                offset: 1,
                order_by: Some(order_by(DbKind::Postgres, "id", SortOrder::Ascending)),
                filter: None,
            },
        )
        .await
        .unwrap();
    let names: Vec<_> = page.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "id",
            "name",
            "email",
            "profile",
            "tags",
            "avatar",
            "created_at"
        ]
    );
    assert!(page.columns[0].numeric && !page.columns[1].numeric);
    assert_eq!(page.columns[5].type_name, "bytea");
    assert_eq!(page.rows.len(), 3);
    assert_eq!(text(&page.rows[0][0]), "2");
    assert_eq!(text(&page.rows[0][3]), r#"{"n": 2}"#);
    assert_eq!(text(&page.rows[0][4]), "{a,b}");
    assert_eq!(page.rows[0][5], Cell::Null);

    let filter = Some("email IS NULL".to_owned());
    let page = session
        .fetch_table(
            &users,
            &FetchOptions {
                filter: filter.clone(),
                ..FetchOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(text(&page.rows[0][1]), "no email");
    assert_eq!(
        session.count_rows(&users, filter.as_deref()).await.unwrap(),
        1
    );
    assert_eq!(session.count_rows(&users, None).await.unwrap(), 50_001);

    let newest = session
        .fetch_table(
            &users,
            &FetchOptions {
                limit: 1,
                order_by: Some(order_by(DbKind::Postgres, "id", SortOrder::Descending)),
                ..FetchOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(text(&newest.rows[0][0]), "50001");

    let typed = session
        .fetch_table(
            &users,
            &FetchOptions {
                limit: 2,
                order_by: Some("email IS NULL DESC,\nid -- missing email first".into()),
                ..FetchOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(text(&typed.rows[0][1]), "no email");
    assert_eq!(text(&typed.rows[1][0]), "1");
}

#[tokio::test]
async fn a_filter_or_order_cannot_smuggle_in_a_second_statement() {
    if !enabled() {
        return;
    }
    for (kind, port, table) in [
        (DbKind::Postgres, 5432, pg_table("public", "orders")),
        (DbKind::MySql, 3306, shop_table("order_items")),
    ] {
        let session = session(kind, port).await;
        let evil = FetchOptions {
            filter: Some("1 = 1); DELETE FROM orders; SELECT (1".into()),
            ..FetchOptions::default()
        };
        assert!(
            session.fetch_table(&table, &evil).await.is_err(),
            "{kind:?}"
        );
        assert!(
            session
                .count_rows(&table, evil.filter.as_deref())
                .await
                .is_err()
        );
        let evil = FetchOptions {
            order_by: Some("1; DELETE FROM orders; SELECT 1".into()),
            ..FetchOptions::default()
        };
        assert!(
            session.fetch_table(&table, &evil).await.is_err(),
            "{kind:?}"
        );
    }
    let session = session(DbKind::Postgres, 5432).await;
    let orders = pg_table("public", "orders");
    assert_eq!(session.count_rows(&orders, None).await.unwrap(), 200_000);
}

#[tokio::test]
async fn postgres_describes_tables_and_views() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;

    let orders = session
        .table_structure(&pg_table("public", "orders"))
        .await
        .unwrap();
    assert_eq!(orders.kind, TableKind::Table);
    let columns: Vec<_> = orders
        .columns
        .iter()
        .map(|c| {
            (
                c.name.as_str(),
                c.data_type.as_str(),
                c.nullable,
                c.primary_key,
            )
        })
        .collect();
    assert_eq!(
        columns,
        [
            ("id", "bigint", false, true),
            ("user_id", "bigint", false, false),
            ("total", "numeric(12,2)", false, false),
            ("status", "order_status", false, false),
        ]
    );
    assert!(
        orders.columns[0]
            .default
            .as_deref()
            .unwrap()
            .starts_with("nextval")
    );
    assert_eq!(
        orders.columns[3].default.as_deref(),
        Some("'pending'::order_status")
    );
    let indexes: Vec<_> = orders
        .indexes
        .iter()
        .map(|i| (i.name.as_str(), i.columns.clone(), i.primary))
        .collect();
    assert_eq!(
        indexes,
        [
            ("orders_pkey", vec!["id".to_owned()], true),
            ("orders_user_id_idx", vec!["user_id".to_owned()], false),
        ]
    );
    assert_eq!(orders.foreign_keys.len(), 1);
    let fk = &orders.foreign_keys[0];
    assert_eq!(fk.columns, ["user_id"]);
    assert_eq!(fk.referenced_table, "users");
    assert_eq!(fk.referenced_columns, ["id"]);

    let ddl = session
        .table_ddl(&pg_table("public", "orders"))
        .await
        .unwrap();
    assert!(
        ddl.starts_with("CREATE TABLE \"public\".\"orders\" (\n    \"id\" bigint DEFAULT nextval"),
        "{ddl}"
    );
    assert!(
        ddl.contains("CONSTRAINT \"orders_pkey\" PRIMARY KEY (id)"),
        "{ddl}"
    );
    assert!(
        ddl.contains("FOREIGN KEY (user_id) REFERENCES users(id)"),
        "{ddl}"
    );
    assert!(
        ddl.contains("CREATE INDEX orders_user_id_idx ON public.orders USING btree (user_id);"),
        "{ddl}"
    );

    let view = pg_table("public", "paid_orders");
    assert_eq!(
        session.table_structure(&view).await.unwrap().kind,
        TableKind::View
    );
    let ddl = session.table_ddl(&view).await.unwrap();
    assert!(
        ddl.starts_with("CREATE OR REPLACE VIEW \"public\".\"paid_orders\" AS\n SELECT"),
        "{ddl}"
    );

    let missing = session.table_structure(&pg_table("public", "nope")).await;
    assert!(missing.unwrap_err().to_string().contains("nope"));
}

#[tokio::test]
async fn mysql_shows_data_and_structure() {
    if !enabled() {
        return;
    }
    shows_data_and_structure(DbKind::MySql, 3306).await;
}

#[tokio::test]
async fn mariadb_shows_data_and_structure() {
    if !enabled() {
        return;
    }
    shows_data_and_structure(DbKind::MariaDb, 3307).await;
}

async fn shows_data_and_structure(kind: DbKind, port: u16) {
    let session = session(kind, port).await;
    let products = shop_table("products");

    let page = session
        .fetch_table(
            &products,
            &FetchOptions {
                order_by: Some(order_by(kind, "sku", SortOrder::Ascending)),
                ..FetchOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 3, "{port}");
    let first = &page.rows[0];
    assert_eq!(text(&first[0]), "1");
    assert_eq!(text(&first[2]), "咖啡豆");
    assert_eq!(text(&first[3]), "450.00");
    assert!(text(&first[4]).contains("Ethiopia"), "{port}: json is text");
    assert_eq!(text(&first[5]), "active");
    assert_eq!(first[6], Cell::Null);
    // DATETIME without fractional seconds.
    assert_eq!(text(&first[7]).len(), 19, "{port}: {:?}", first[7]);
    assert!(page.columns[0].numeric && page.columns[3].numeric);
    assert_eq!(page.rows[2][3], Cell::Null);

    assert_eq!(
        session
            .count_rows(&products, Some("price IS NULL"))
            .await
            .unwrap(),
        1
    );

    let structure = session.table_structure(&products).await.unwrap();
    assert_eq!(structure.engine.as_deref(), Some("InnoDB"), "{port}");
    assert_eq!(structure.comment.as_deref(), Some("Catalog items"));
    let id = &structure.columns[0];
    assert!(id.primary_key && !id.nullable, "{port}: {id:?}");
    assert_eq!(id.extra.as_deref(), Some("auto_increment"));
    let status = &structure.columns[5];
    assert_eq!(status.data_type, "enum('draft','active','archived')");
    assert!(
        status.default.as_deref().unwrap().contains("draft"),
        "{port}"
    );
    let price = &structure.columns[3];
    assert!(
        price.nullable && price.default.is_none(),
        "{port}: {price:?}"
    );
    let indexes: Vec<_> = structure
        .indexes
        .iter()
        .map(|i| (i.name.as_str(), i.unique))
        .collect();
    assert_eq!(indexes, [("PRIMARY", true), ("sku", true)], "{port}");

    let items = session
        .table_structure(&shop_table("order_items"))
        .await
        .unwrap();
    let fk = &items.foreign_keys[0];
    assert_eq!(fk.name, "fk_order_items_product");
    assert_eq!(fk.referenced_table, "products");
    assert_eq!(
        (fk.columns.as_slice(), fk.referenced_columns.as_slice()),
        (&["product_id".to_owned()][..], &["id".to_owned()][..])
    );

    let ddl = session.table_ddl(&products).await.unwrap();
    assert!(ddl.starts_with("CREATE TABLE `products`"), "{port}: {ddl}");
    assert!(ddl.ends_with(';'));

    let view = shop_table("active_products");
    let structure = session.table_structure(&view).await.unwrap();
    assert_eq!(structure.kind, TableKind::View);
    assert_eq!(structure.comment, None);
    let ddl = session.table_ddl(&view).await.unwrap();
    assert!(
        ddl.contains(" VIEW ") && ddl.contains("active_products` AS select"),
        "{port}: {ddl:?}"
    );
    session.close().await;
}

/// Run `sql` on a query connection of its own, failing the test on error.
async fn execute(session: &Session, database: &str, sql: &str) {
    let conn = session.open_query(Some(database), false).await.unwrap();
    let (events, _received) = tokio::sync::mpsc::unbounded_channel();
    conn.run(sql, 10, &events).await.expect(sql);
}

#[tokio::test]
async fn a_postgres_filter_cannot_write() {
    if !enabled() {
        return;
    }
    let session = session(DbKind::Postgres, 5432).await;
    let users = pg_table("public", "users");
    let bump = "nextval(pg_get_serial_sequence('public.users', 'id')) > 0".to_owned();
    let error = session
        .fetch_table(
            &users,
            &FetchOptions {
                filter: Some(bump.clone()),
                ..FetchOptions::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("read-only"), "{error}");
    let error = session
        .count_rows(&users, Some(&bump))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("read-only"), "{error}");

    // The shared client is left as it was: reading still works, and outside
    // a table page the session is not read-only.
    let page = session
        .fetch_table(
            &users,
            &FetchOptions {
                limit: 1,
                filter: Some("current_setting('transaction_read_only') = 'on'".into()),
                ..FetchOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(session.count_rows(&users, None).await.unwrap(), 50_001);
    let ddl = session.table_ddl(&users).await.unwrap();
    assert!(ddl.contains("CREATE TABLE"));
}

#[tokio::test]
async fn a_mariadb_filter_cannot_write() {
    if !enabled() {
        return;
    }
    // MariaDB leaves binary logging off, so a plain user may create a
    // function that writes.
    let session = session(DbKind::MariaDb, 3307).await;
    execute(&session, "shop", "DROP FUNCTION IF EXISTS df_write").await;
    execute(&session, "shop", "DROP TABLE IF EXISTS df_written").await;
    execute(&session, "shop", "CREATE TABLE df_written (a INT)").await;
    execute(
        &session,
        "shop",
        "CREATE FUNCTION df_write() RETURNS INT MODIFIES SQL DATA \
         BEGIN INSERT INTO df_written VALUES (1); RETURN 1; END",
    )
    .await;

    let products = shop_table("products");
    let filter = "shop.df_write() = 1".to_owned();
    let fetched = session
        .fetch_table(
            &products,
            &FetchOptions {
                filter: Some(filter.clone()),
                ..FetchOptions::default()
            },
        )
        .await;
    let counted = session.count_rows(&products, Some(&filter)).await;
    let written = session
        .count_rows(&shop_table("df_written"), None)
        .await
        .unwrap();
    execute(&session, "shop", "DROP FUNCTION df_write").await;
    execute(&session, "shop", "DROP TABLE df_written").await;

    let error = fetched.unwrap_err().to_string();
    assert!(error.contains("READ ONLY"), "{error}");
    assert!(counted.is_err());
    assert_eq!(written, 0);
    // Pooled connections went back out of the transaction.
    for _ in 0..8 {
        assert_eq!(session.count_rows(&products, None).await.unwrap(), 3);
    }
}
