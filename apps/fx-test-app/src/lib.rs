use {
    std::{time::Duration, collections::HashMap, sync::Mutex, convert::Infallible},
    tracing::info,
    axum::{Router, routing::{get, post}, Extension, response::{IntoResponse, sse::{Sse, Event}}, extract::Json},
    lazy_static::lazy_static,
    futures::stream::{self, Stream, StreamExt},
    serde::Deserialize,
    stream_reduce::Reduce,
    sha2::{Sha256, Digest},
    base64::prelude::*,
    fx_types::{capnp, abi_kv_capnp},
    fx_sdk::{
        self as fx,
        handler,
        SqlQuery,
        sleep,
        HttpRequest,
        HttpResponse,
        io::{http::{fetch, FetchError, HttpBody}, blob::{BlobGetError, BlobPutError, BlobDeleteError}, kv::{self, KvSetError, KvSetNxPxError}, env, tasks},
        StatusCode,
        utils::{axum::handle_request, migrations::{Migrations, Migration, SqlMigrationError}},
        random,
        blob,
        metrics::{Counter, with_label_values::CounterRegisterError},
        sql::{SqlBatchError, SqlError, SqlValue},
        SqlDatabase,
    },
};

mod unknown_import;

lazy_static! {
    static ref COUNTER: Mutex<u64> = Mutex::new(0);
    static ref INVOCATION_COUNT: Mutex<HashMap<String, u64>> = Mutex::new(HashMap::new());
}

static mut PANIC_RESTORE_COUNTER: u32 = 0;

#[handler]
pub async fn http(mut req: HttpRequest) -> HttpResponse {
    let req = if req.uri().path().starts_with("/test/http/header-get-simple") {
        return if let Some(header_value) = req.headers().get("x-test-header").and_then(|v| v.to_str().ok()) {
            HttpResponse::new().with_body(format!("ok: {header_value}\n"))
        } else {
            HttpResponse::new().with_status(StatusCode::BAD_REQUEST).with_body("failed to parse header value provided in request.\n")
        }
    } else if req.uri().path().starts_with("/test/http/uri-overwrite") {
        req.with_uri("http://localhost:8080/test/http/uri-overwritten".parse().unwrap())
    } else if req.uri().path().starts_with("/test/fetch/body-passthrough") {
        let body = req.body().unwrap();
        return match fetch(
            req
                .with_uri("https://fxruntime.com/test/post".parse().unwrap())
                .without_header(&axum::http::header::HOST)
                .with_header("x-fx-test".parse().unwrap(), "/test/fetch/body-passthrough".parse().unwrap())
                .with_body(body)
        ).await {
            Ok(v) => v,
            Err(FetchError::ResponseTimeout) => HttpResponse::new().with_status(StatusCode::INTERNAL_SERVER_ERROR).with_body("upstream test endpoint response timeout.\n"),
            Err(other) => panic!("fetch request failed: {other:?}"),
        };
    } else {
        req
    };

    handle_request(
        Router::new()
            .route("/test/status-code", get(test_status_code))
            .route("/test/http/uri-overwritten", get(test_uri_overwritten))
            .route("/test/http/response-header", get(test_response_header))
            .route("/test/http/large-response-header", get(test_large_response_header))
            .route("/test/http/body", post(test_http_body))
            .route("/test/http/pending-forever", get(test_pending_forever))
            .route("/test/sql/simple", get(test_sql_simple))
            .route("/test/sql/large-blob", get(test_sql_large_blob))
            .route("/test/sql/attach-isolation", get(test_sql_attach_isolation))
            .route("/test/sql/pragma-isolation", get(test_sql_pragma_isolation))
            .route("/test/sql/migrate", get(test_sql_migrate))
            .route("/test/sql/slow", get(test_sql_slow))
            .route("/test/sql/quick", get(test_sql_quick))
            .route("/test/sql/runaway", get(test_sql_runaway))
            .route("/test/sql/runaway-batch", get(test_sql_runaway_batch))
            .route("/test/sql/runaway-migrate", get(test_sql_runaway_migrate))
            .route("/test/sql/contention/setup", get(test_sql_contention_setup))
            .route("/test/sql/contention/expensive-write", get(test_sql_contention_expensive_write))
            .route("/test/sql/contention/read", get(test_sql_contention_read))
            .route("/test/sql/contention-busy", get(test_sql_contention_busy))
            .route("/test/sql/wrong-binding-name", get(test_sql_wrong_binding_name))
            .route("/test/sql/wrong-binding-name/migrations", get(test_sql_wrong_binding_name_migrations))
            .route("/test/sql/migration-sql-error", get(test_sql_migration_sql_error))
            .route("/test/sql/nonexistent-db", get(test_sql_nonexistent_db))
            .route("/test/sql/batch", get(test_sql_batch))
            .route("/test/sql/batch-rollback", get(test_sql_batch_rollback))
            .route("/test/panic", get(test_panic_page))
            .route("/test/panic-restore", get(test_panic_restore))
            .route("/test/panic-restore/test", get(test_panic_restore_test))
            .route("/test/sleep", get(test_sleep))
            .route("/test/random", get(test_random))
            .route("/test/time", get(test_time))
            .route("/test/blob", get(test_blob_get).post(test_blob_put).delete(test_blob_delete))
            .route("/test/blob/wrong-binding-name", get(test_blob_wrong_binding_name).post(test_blob_wrong_binding_name_put).delete(test_blob_wrong_binding_name_delete))
            .route("/test/fetch", get(test_fetch))
            .route("/test/fetch/url", get(test_fetch_url))
            .route("/test/fetch/post", get(test_fetch_post))
            .route("/test/fetch/json", get(test_fetch_json))
            .route("/test/fetch/query", get(test_fetch_query))
            .route("/test/fetch/with-header", get(test_fetch_with_header))
            .route("/test/fetch/body-read-all", get(test_fetch_body_read_all))
            .route("/test/fetch/timeout", get(test_fetch_timeout))
            .route("/test/fetch/private-ip", get(test_fetch_private_ip))
            .route("/test/fetch/loopback-metrics", get(test_fetch_loopback_metrics))
            .route("/test/fetch/stream/{seconds}", get(test_fetch_stream))
            .route("/test/fetch/stream-forwarded/{seconds}", get(test_fetch_stream_forwarded))
            .route("/test/fetch/delay/{seconds}", get(test_fetch_delay))
            .route("/test/fetch/body-unread", get(test_fetch_body_unread))
            .route("/test/log", get(test_log))
            .route("/test/log/span", get(test_log_span))
            .route("/test/metrics/counter-increment", get(test_metrics_counter_increment))
            .route("/test/metrics/counter-with-labels-increment", get(test_metrics_counter_with_labels_increment))
            .route("/test/metrics/invalid-id", get(test_metrics_invalid_id))
            .route("/test/metrics/memory-limit", get(test_metrics_memory_limit))
            .route("/test/unknown-import", get(test_unknown_import))
            .route("/test/cron", get(read_cron_status))
            .route("/test/cron/custom-endpoint", get(read_cron_custom_endpoint_status))
            .route("/test/cron/timeout-read-state", get(read_cron_timeout_status))
            .route("/test/rpc/simple", get(rpc_simple))
            .route("/test/stream/sse", get(test_stream_sse))
            .route("/test/env/simple", get(env_simple))
            .route("/test/env/missing-file", get(env_missing_file))
            .route("/test/kv/simple", get(kv_simple))
            .route("/test/kv/distributed-lock", get(kv_distributed_lock))
            .route("/test/kv/pubsub/subscribe", get(kv_pubsub_subscribe))
            .route("/test/kv/pubsub/publish", post(kv_pubsub_publish))
            .route("/test/kv/invalid-request/{endpoint}", get(kv_invalid_request))
            .route("/test/kv/memory-limits", get(kv_memory_limits))
            .route("/test/tasks/background/start", post(kv_tasks_background_start))
            .route("/test/tasks/background/status", get(kv_tasks_background_status))
            .route("/test/tasks/background/complete", post(tasks_background_complete))
            .route("/test/limits/memory", get(test_limits_memory))
            .route("/test/limits/host-memory", get(test_limits_host_memory))
            .route("/test/limits/cpu-preemption", get(test_cpu_preemption))
            .route("/test/limits/cpu-with-lock", get(test_cpu_with_lock))
            .route("/test/sql/migrations-batch", get(test_sql_migrations_batch))
            .route("/_fx/cron", get(handle_cron))
            .route("/_fx/cron/custom-endpoint-for-task", get(handle_cron_custom_endpoint_for_task))
            .route("/_fx/cron/slow", get(handle_cron_slow))
            .route("/_fx/cron/timeout", get(handle_cron_timeout))
            .route("/", get(home))
            .layer(Extension(Metrics::new())),
        req
    ).await
}

async fn home() -> &'static str {
    "hello fx!"
}

async fn test_status_code() -> (StatusCode, &'static str) {
    (StatusCode::IM_A_TEAPOT, "this returns custom status code.\n")
}

async fn test_uri_overwritten() -> &'static str {
    "hello from overwritten uri"
}

async fn test_response_header() -> (axum::http::StatusCode, axum::http::HeaderMap, &'static str) {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::HeaderName::from_static("x-custom-header"),
        axum::http::HeaderValue::from_static("test-value"),
    );
    (axum::http::StatusCode::OK, headers, "response with custom header")
}

async fn test_large_response_header() -> (axum::http::StatusCode, axum::http::HeaderMap, &'static str) {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::HeaderName::from_static("x-padding"),
        axum::http::HeaderValue::from_str(&"a".repeat(64 * 1024)).unwrap(),
    );
    (axum::http::StatusCode::OK, headers, "ok")
}

async fn test_http_body(body_text: String) -> String {
    body_text.chars().rev().collect()
}

async fn test_pending_forever() -> (StatusCode, &'static str) {
    std::future::pending::<()>().await;
    (StatusCode::INTERNAL_SERVER_ERROR, "this request is not expected to complete")
}

async fn test_sql_simple() -> String {
    let database = fx::sql("app");
    database.exec(SqlQuery::new("create table test_sql_simple (v integer not null)")).await.unwrap();
    database.exec(SqlQuery::new("insert into test_sql_simple (v) values (42)")).await.unwrap();
    database.exec(SqlQuery::new("insert into test_sql_simple (v) values (10)")).await.unwrap();
    let res: u64 = database.exec(SqlQuery::new("select sum(v) from test_sql_simple")).await.unwrap().into_rows().first().unwrap().columns.first().unwrap().try_into().unwrap();
    database.exec(SqlQuery::new("drop table test_sql_simple")).await.unwrap();
    res.to_string()
}

async fn test_sql_large_blob() -> (StatusCode, String) {
    let database = fx::sql("app");
    for query in [
        "select zeroblob(600000000)",
        "select hex(zeroblob(20000000))",
        "with recursive cnt(x) as (values(1) union all select x + 1 from cnt where x < 48) select zeroblob(1048576) from cnt",
    ] {
        match database.exec(SqlQuery::new(query)).await {
            Ok(_) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("expected oversized sql query to fail: {query}")),
            Err(SqlError::ResultTooLarge) => {}
            Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected sql error for {query}: {err:?}")),
        }
    }
    (StatusCode::OK, "ok".to_owned())
}

async fn test_sql_attach_isolation() -> (StatusCode, String) {
    let target = fx::sql("attach-target");
    target.exec(SqlQuery::new("create table if not exists secrets (id integer primary key, val text not null)")).await.unwrap();
    target.exec(SqlQuery::new("insert or replace into secrets (id, val) values (1, 'tenant-a-secret')")).await.unwrap();

    let source = fx::sql("attach-source");
    match source.exec(SqlQuery::new("attach database '/tmp/fx/sql/attach-target.sqlite' as other")).await {
        Err(SqlError::StatementError(msg)) if msg.contains("not authorized") => (StatusCode::OK, "blocked".to_owned()),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected error: {err:?}")),
        Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "attach succeeded".to_owned()),
    }
}

async fn test_sql_pragma_isolation() -> (StatusCode, String) {
    let database = fx::sql("attach-source");
    for query in [
        "PRAGMA hard_heap_limit=1",
        "PRAGMA SOFT_HEAP_LIMIT=1",
        "PRAGMA temp_store_directory='/tmp'",
        "PRAGMA data_store_directory='/tmp'",
        "PRAGMA writable_schema=ON",
        "PRAGMA trusted_schema=ON",
        "PRAGMA threads=4",
        "PRAGMA journal_mode=OFF",
        "PRAGMA page_size=8192",
    ] {
        match database.exec(SqlQuery::new(query)).await {
            Err(SqlError::StatementError(msg)) if msg.contains("not authorized") => {}
            Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected error for {query}: {err:?}")),
            Ok(_) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("pragma succeeded: {query}")),
        }
    }
    for query in [
        "PRAGMA foreign_keys=ON",
        "PRAGMA table_list",
        "PRAGMA user_version=7",
    ] {
        if let Err(err) = database.exec(SqlQuery::new(query)).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("allowed pragma failed {query}: {err:?}"));
        }
    }
    match database.exec(SqlQuery::new("select 1")).await {
        Ok(_) => (StatusCode::OK, "blocked".to_owned()),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, format!("sql broken after pragma attempts: {err:?}")),
    }
}

async fn test_sql_migrate() -> String {
    let database = fx::sql("app");

    Migrations::new()
        .with_migration(Migration::new("create table test_sql_table_migrations (v integer not null)"))
        .with_migration(Migration::new("insert into test_sql_table_migrations (v) values (67)"))
        .run(&database)
        .await
        .unwrap();

    let res: u64 = database.exec(SqlQuery::new("select v from test_sql_table_migrations")).await.unwrap().into_rows().first().unwrap().columns.first().unwrap().try_into().unwrap();
    res.to_string()
}

async fn test_sql_slow() -> &'static str {
    let database = fx::sql("app");

    database.exec(SqlQuery::new("with recursive cnt(x) AS (select 1 union all select x + 1 from cnt where x < 5000000) select count(*) from cnt")).await.unwrap();

    "ok.\n"
}

async fn test_sql_quick() -> &'static str {
    let database = fx::sql("app");
    database.exec(SqlQuery::new("select 1")).await.unwrap();
    "ok.\n"
}

async fn test_sql_runaway() -> &'static str {
    let database = fx::sql("app");
    match database.exec(SqlQuery::new("with recursive cnt(x) as (values(0) union all select x + 1 from cnt where x < 1000000000000) select count(*) from cnt")).await {
        Ok(_) => "ok.\n",
        Err(SqlError::QueryTimeout) => "timeout.\n",
        Err(other) => panic!("unexpected sql error: {other:?}"),
    }
}

async fn test_sql_runaway_batch() -> &'static str {
    let database = fx::sql("app");
    match database.batch(vec![SqlQuery::new("with recursive cnt(x) as (values(0) union all select x + 1 from cnt where x < 1000000000000) select count(*) from cnt")]).await {
        Ok(()) => "ok.\n",
        Err(SqlBatchError::QueryTimeout) => "timeout.\n",
        Err(other) => panic!("unexpected sql batch error: {other:?}"),
    }
}

async fn test_sql_runaway_migrate() -> &'static str {
    let database = fx::sql("app");
    match Migrations::new()
        .with_migration(Migration::new("with recursive cnt(x) as (values(0) union all select x + 1 from cnt where x < 1000000000000) select count(*) from cnt"))
        .run(&database)
        .await
    {
        Ok(()) => "ok.\n",
        Err(SqlMigrationError::QueryTimeout) => "timeout.\n",
        Err(other) => panic!("unexpected sql migration error: {other:?}"),
    }
}

async fn test_sql_contention_setup() -> &'static str {
    let database = fx::sql("contention-test");

    Migrations::new()
        .with_migration(Migration::new("create table simple_contention (v blob not null)"))
        .run(&database)
        .await
        .unwrap();

    "ok.\n"
}

async fn test_sql_contention_expensive_write() -> &'static str {
    let database = fx::sql("contention-test");

    database.exec(SqlQuery::new("with recursive cnt(x) AS (select 1 union all select x + 1 from cnt where x < 1000) insert into simple_contention (v) select randomblob(10000) from cnt")).await.unwrap();
    database.exec(SqlQuery::new("delete from simple_contention where 1")).await.unwrap();

    "ok.\n"
}

async fn test_sql_contention_read() -> String {
    let database = fx::sql("contention-test");

    let rows = database.exec(SqlQuery::new("select v from simple_contention limit 1")).await.unwrap().into_rows();
    if rows.is_empty() {
        return "ok.\nempty".to_owned();
    }

    let v = match &rows[0].columns[0] {
        fx_sdk::SqlValue::Blob(v) => v.len(),
        _other => panic!("unexpected sql value"),
    };

    format!("ok.\n{v}")
}

async fn test_sql_contention_busy() -> &'static str {
    let database = fx::sql("contention-busy");

    let result = Migrations::new()
        .with_migration(Migration::new("create table contention_busy (v blob not null)"))
        .run(&database)
        .await;
    if let Err(err) = result {
        match err {
            SqlMigrationError::DatabaseBusy => return "busy.\n",
            SqlMigrationError::MigrationExecutionError { message: _ } => return "migration execution error.\n",
            other => panic!("unexpected error: {other:?}"),
        }
    }

    let result = database.exec(SqlQuery::new("with recursive cnt(x) AS (select 1 union all select x + 1 from cnt where x < 8000) insert into contention_busy (v) select randomblob(10000) from cnt")).await;
    if let Err(err) = result {
        match err {
            SqlError::DatabaseBusy => return "busy.\n",
            other => panic!("unexpected error: {other:?}"),
        }
    }
    let result = database.exec(SqlQuery::new("delete from contention_busy where 1")).await;
    if let Err(err) = result {
        match err {
            SqlError::DatabaseBusy => return "busy.\n",
            other => panic!("unexpected error: {other:?}"),
        }
    }

    "ok.\n"
}

async fn test_sql_wrong_binding_name() -> (StatusCode, &'static str) {
    let database = fx::sql("wrong-binding-name");

    match database.exec(SqlQuery::new("select 1")).await {
        Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "didn't expect sql query not to fail."),
        Err(err) => match err {
            SqlError::BindingNotFound => (StatusCode::OK, "ok: binding not found.\n"),
            other => panic!("unexpected error type: {other:?}"),
        }
    }
}

async fn test_sql_migration_sql_error() -> (StatusCode, String) {
    let database = fx::sql("migration-sql-error");

    // to trigger "table already exists" error below
    database.exec(SqlQuery::new("create table test_migration_sql_error (v integer not null)")).await.unwrap();

    let result = Migrations::new()
        .with_migration(Migration::new("create table test_migration_sql_error (v integer not null)"))
        .run(&database)
        .await;

    match result {
        Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "didn't expect migration to succeed.".to_owned()),
        Err(err) => match err {
            SqlMigrationError::SqlError { message } => (StatusCode::OK, format!("ok: migration sql error: {message}\n")),
            other => panic!("unexpected error type: {other:?}"),
        }
    }
}

async fn test_sql_wrong_binding_name_migrations() -> (StatusCode, &'static str) {
    let database = fx::sql("wrong-binding-name");


    let result = Migrations::new()
        .with_migration(Migration::new("create table test_table (v integer not null)"))
        .run(&database)
        .await;

    match result {
        Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "didn't expect sql query not to fail."),
        Err(err) => match err {
            SqlMigrationError::BindingNotFound => (StatusCode::OK, "ok: binding not found.\n"),
            other => panic!("unexpected error type: {other:?}"),
        }
    }
}

async fn test_sql_nonexistent_db() -> (StatusCode, String) {
    let database = fx::sql("nonexistent-db");
    let result = database.exec(SqlQuery::new("SELECT 1")).await;
    match result {
        Ok(rows) => {
            match rows.into_rows().first().unwrap().columns.first().unwrap() {
                SqlValue::Integer(v) => (StatusCode::OK, format!("ok: {}", v)),
                _ => (StatusCode::INTERNAL_SERVER_ERROR, "error: unexpected type".to_owned()),
            }
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, format!("error: {:?}", err)),
    }
}

async fn test_sql_batch() -> (StatusCode, String) {
    let database = fx::sql("app");

    database.exec(SqlQuery::new("drop table if exists test_batch_table")).await.unwrap();

    let queries = vec![
        SqlQuery::new("create table test_batch_table (id integer primary key, value integer not null)"),
        SqlQuery::new("insert into test_batch_table (value) values (100)"),
        SqlQuery::new("insert into test_batch_table (value) values (200)"),
        SqlQuery::new("insert into test_batch_table (value) values (300)"),
    ];

    match database.batch(queries).await {
        Ok(()) => {
            match database.exec(SqlQuery::new("select sum(value) from test_batch_table")).await {
                Ok(result) => {
                    let sum: i64 = result.into_rows().first().unwrap().columns.first().unwrap().try_into().unwrap();
                    let _ = database.exec(SqlQuery::new("drop table test_batch_table")).await;
                    if sum == 600 {
                        (StatusCode::OK, format!("sum={}", sum))
                    } else {
                        (StatusCode::INTERNAL_SERVER_ERROR, format!("expected sum=600 but got {}", sum))
                    }
                }
                Err(err) => {
                    let _ = database.exec(SqlQuery::new("drop table test_batch_table")).await;
                    (StatusCode::INTERNAL_SERVER_ERROR, format!("verify error: {:?}", err))
                }
            }
        }
        Err(err) => {
            let _ = database.exec(SqlQuery::new("drop table test_batch_table")).await;
            (StatusCode::INTERNAL_SERVER_ERROR, format!("batch error: {:?}", err))
        }
    }
}

async fn test_sql_batch_rollback() -> (StatusCode, String) {
    let database = fx::sql("app");

    database.exec(SqlQuery::new("drop table if exists test_rollback_table")).await.unwrap();
    database.exec(SqlQuery::new("create table test_rollback_table (id integer primary key, value integer not null)")).await.unwrap();
    database.exec(SqlQuery::new("insert into test_rollback_table (value) values (42)")).await.unwrap();

    let queries = vec![
        SqlQuery::new("update test_rollback_table set value = 999"),
        SqlQuery::new("insert into nonexistent_table (value) values (1)"),
    ];

    match database.batch(queries).await {
        Ok(()) => {
            let _ = database.exec(SqlQuery::new("drop table test_rollback_table")).await;
            (StatusCode::INTERNAL_SERVER_ERROR, "expected batch to fail".to_owned())
        }
        Err(_) => {
            let result = database.exec(SqlQuery::new("select value from test_rollback_table")).await.unwrap();
            let value: i64 = result.into_rows().first().unwrap().columns.first().unwrap().try_into().unwrap();
            let _ = database.exec(SqlQuery::new("drop table test_rollback_table")).await;

            if value == 42 {
                (StatusCode::OK, "rollback verified".to_owned())
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, format!("expected 0 but got {}", value))
            }
        }
    }
}

async fn test_panic_page() -> String {
    panic!("test function panic")
}

async fn test_panic_restore() -> &'static str {
    unsafe {
        PANIC_RESTORE_COUNTER+=1;
    }

    panic!("test restore after panic");
}

async fn test_panic_restore_test() -> String {
    let counter_value = unsafe { PANIC_RESTORE_COUNTER };
    format!("panic counter: {counter_value}")
}

async fn test_sleep() -> &'static str {
    sleep(Duration::from_secs(3)).await.unwrap();
    "slept for a few seconds"
}

async fn test_random() -> String {
    use base64::prelude::*;
    BASE64_STANDARD.encode(random(32).unwrap())
}

async fn test_time() -> String {
    let started_at = fx::now();
    sleep(Duration::from_secs(1)).await.unwrap();
    (fx::now() - started_at).as_millis().to_string()
}

async fn test_blob_get() -> (StatusCode, String) {
    match blob("test-blob").get("test-key".to_owned()).await.unwrap() {
        None => (StatusCode::NOT_FOUND, "key not set".to_owned()),
        Some(v) => (StatusCode::OK, String::from_utf8(v).unwrap())
    }
}

async fn test_blob_put() {
    blob("test-blob").put("test-key".to_owned(), "test-value".as_bytes().to_vec()).await.unwrap();
}

async fn test_blob_delete() {
    blob("test-blob").delete("test-key".to_owned()).await.unwrap();
}

async fn test_blob_wrong_binding_name() -> (StatusCode, String) {
    match blob("test-blob-wrong-binding-name").get("test-key".to_owned()).await {
        Err(BlobGetError::BindingNotExists) => (StatusCode::OK, "got BindingNotExists, as expected".to_owned()),
        other => (StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected result when getting key from binding that does not exist: {other:?}"))
    }
}

async fn test_blob_wrong_binding_name_put() -> (StatusCode, String) {
    match blob("test-blob-wrong-binding-name").put("test-key".to_owned(), b"test-value".to_vec()).await {
        Err(BlobPutError::BindingNotExists) => (StatusCode::OK, "got BindingNotExists, as expected".to_owned()),
        other => (StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected result when putting key to binding that does not exist: {other:?}")),
    }
}

async fn test_blob_wrong_binding_name_delete() -> (StatusCode, String) {
    match blob("test-blob-wrong-binding-name").delete("test-key".to_owned()).await {
        Err(BlobDeleteError::BindingNotExists) => (StatusCode::OK, "got BindingNotExists, as expected".to_owned()),
        other => (StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected result when deleting key from binding that does not exist: {other:?}")),
    }
}

async fn test_fetch(headers: axum::http::HeaderMap) -> impl IntoResponse {
    fetch(
        HttpRequest::get("https://fxruntime.com/test/get").unwrap()
            .with_header("x-request-id".parse().unwrap(), headers.get("x-request-id").unwrap().clone())
    ).await.unwrap().into_body().into_response()
}

async fn test_fetch_url(headers: axum::http::HeaderMap) -> impl IntoResponse {
    let url = headers.get("x-target-url").unwrap().to_str().unwrap();
    fetch(HttpRequest::get(url).unwrap()).await.unwrap().into_body().into_response()
}

async fn test_fetch_post(headers: axum::http::HeaderMap) -> impl IntoResponse {
    fetch(
        HttpRequest::post("https://fxruntime.com/test/post").unwrap()
            .with_header("x-test-request-id".parse().unwrap(), headers.get("x-test-request-id").unwrap().clone())
            .with_body("test fx request body")
    ).await.unwrap().into_body().into_response()
}

async fn test_fetch_json(headers: axum::http::HeaderMap) -> impl IntoResponse {
    fetch(
        HttpRequest::post("https://fxruntime.com/test/post").unwrap()
            .with_header("x-test-request-id".parse().unwrap(), headers.get("x-test-request-id").unwrap().clone())
            .with_json(&serde_json::json!({"key": "value"}))
    ).await.unwrap().into_body().into_response()
}

async fn test_fetch_query() -> HttpBody {
    let response = fetch(
        HttpRequest::get("https://fxruntime.com/test/get").unwrap()
            .with_query(&[("param1", "value1"), ("param2", "value2")])
    ).await.unwrap();

    response.into_body()
}

async fn test_fetch_with_header(headers: axum::http::HeaderMap) -> HttpBody {
    fetch(
        HttpRequest::get("https://fxruntime.com/test/headers").unwrap()
            .with_header("x-custom-header".parse().unwrap(), "custom-value".parse().unwrap())
            .with_header("x-request-id".parse().unwrap(), headers.get("x-request-id").unwrap().clone())
    ).await.unwrap().into_body()
}

async fn test_fetch_body_read_all(headers: axum::http::HeaderMap) -> impl IntoResponse {
    let response = fetch(
        HttpRequest::get("https://fxruntime.com/test/get").unwrap()
            .with_header("x-request-id".parse().unwrap(), headers.get("x-request-id").unwrap().clone())
    ).await.unwrap();

    String::from_utf8(response.into_body().read_all().await.unwrap()).unwrap().into_response()
}

async fn test_fetch_timeout() -> &'static str {
    match fetch(HttpRequest::get("http://fxruntime.com:81").unwrap()).await {
        Ok(_) => "unexpected success",
        Err(FetchError::ConnectionFailed) => "connection failed",
        Err(FetchError::NetworkPolicyDenied) => "network policy denied",
        Err(FetchError::MemoryLimitExceeded) => "memory limit exceeded",
        Err(FetchError::ConnectionTimeout) => "connection timeout",
        Err(FetchError::ResponseTimeout) => "response timeout",
        Err(FetchError::InternalSdkError) => "internal sdk error",
        Err(FetchError::FunctionNotFound)
        | Err(FetchError::FunctionPanicked)
        | Err(FetchError::FunctionBusy)
        | Err(FetchError::FunctionCrashed)
        | Err(FetchError::FunctionInstantiationError) => "rpc call error",
        Err(FetchError::RuntimeShutdown) => "runtime shutdown",
        Err(FetchError::FunctionIncorrectResponse) => "incorrect response",
        Err(FetchError::RuntimeInternalError) => "internal runtime error",
    }
}

async fn test_fetch_private_ip() -> (StatusCode, String) {
    for url in [
        "http://127.0.0.1:9000/metrics",
        "http://localhost:9000/metrics",
        "http://127.0.0.1:8080/",
        "http://[::ffff:127.0.0.1]:9000/metrics",
    ] {
        match fetch(HttpRequest::get(url).unwrap()).await {
            Err(FetchError::NetworkPolicyDenied) => {}
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("fetch to {url} returned unexpected error: {err:?}"),
                );
            }
            Ok(resp) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("fetch to {url} succeeded with status {}", resp.status()),
                );
            }
        }
    }
    (StatusCode::OK, "blocked".to_owned())
}

async fn test_fetch_loopback_metrics() -> &'static str {
    match fetch(HttpRequest::get("http://127.0.0.1:9000/metrics").unwrap()).await {
        Ok(resp) if resp.status().is_success() => "ok",
        Ok(_) => "unexpected status",
        Err(FetchError::NetworkPolicyDenied) => "blocked",
        Err(_) => "unexpected error",
    }
}

async fn test_fetch_delay(axum::extract::Path(seconds): axum::extract::Path<u64>) -> impl IntoResponse {
    fetch(HttpRequest::get(format!("https://fxruntime.com/test/delay/{}", seconds.min(10))).unwrap())
        .await.unwrap().into_body().into_response()
}

async fn test_fetch_stream(axum::extract::Path(seconds): axum::extract::Path<u64>) -> impl IntoResponse {
    fetch(HttpRequest::get(format!("https://fxruntime.com/test/stream/{}", seconds.min(10))).unwrap())
        .await
        .unwrap()
        .into_body()
        .into_response()
}

async fn test_fetch_stream_forwarded(axum::extract::Path(seconds): axum::extract::Path<u64>) -> impl IntoResponse {
    let body = fetch(HttpRequest::get(format!("https://fxruntime.com/test/stream/{}", seconds.min(10))).unwrap()).await.unwrap().into_body();

    let stream = body
        .map(|chunk| chunk.map_err(|err| std::io::Error::other(format!("{err:?}"))))
        .then(|chunk| futures::future::ready(chunk));

    axum::response::Response::builder().body(axum::body::Body::from_stream(stream)).unwrap()
}

async fn test_fetch_body_unread() -> impl IntoResponse {
    let response = fetch(
        HttpRequest::get("https://fxruntime.com/test/get").unwrap()
    ).await.unwrap();

    format!("status: {}", response.status())
}

async fn test_log() -> &'static str {
    info!("this is a test log");
    "ok.\n"
}

async fn test_log_span() -> &'static str {
    let span = tracing::info_span!("test_log_span", request_id="some-request-id");
    let _guard = span.enter();

    info!("first message");
    info!("second message");

    "ok.\n"
}

async fn test_metrics_counter_increment(Extension(metrics): Extension<Metrics>) -> &'static str {
    metrics.test_counter.increment();
    "ok.\n"
}

async fn test_metrics_counter_with_labels_increment(Extension(metrics): Extension<Metrics>) -> &'static str {
    metrics.test_counter_with_label1.increment();
    metrics.test_counter_with_label2.increment_by(2);
    "ok.\n"
}

async fn test_metrics_invalid_id() -> &'static str {
    #[link(wasm_import_module = "fx")]
    unsafe extern "C" {
        fn fx_metrics_counter_increment(metric_id: u64, delta: u64);
        fn fx_metrics_gauge_update(metric_id: u64, value: i64);
    }
    unsafe {
        fx_metrics_counter_increment(999, 1);
        fx_metrics_gauge_update(999, 1);
    }
    "ok.\n"
}

async fn test_metrics_memory_limit() -> (StatusCode, &'static str) {
    match Counter::new("a".repeat(8 * 1024 * 1024)) {
        Err(CounterRegisterError::MemoryLimitExceeded) => (StatusCode::OK, "ok"),
        Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpectedly registered oversized metric"),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "unexpected error"),
    }
}

async fn test_unknown_import() -> &'static str {
    unsafe { crate::unknown_import::_test_unknown_import(-1) };
    "ok.\n"
}

async fn handle_cron() -> String {
    let database = cron_database().await;
    database.exec(SqlQuery::new("insert into test_cron_state (v) values (1)")).await.unwrap();
    let result = database.exec(SqlQuery::new("select sum(v) from test_cron_state")).await.unwrap().into_rows()
        .into_iter().next().unwrap();
    match &result.columns[0] {
        SqlValue::Integer(v) => v.to_string(),
        other => panic!("unexpected result type: {other:?}"),
    }
}

async fn handle_cron_slow() -> &'static str {
    sleep(Duration::from_secs(1)).await.unwrap();
    "slow cron done"
}

async fn handle_cron_timeout() -> &'static str {
    sleep(Duration::from_secs(2)).await.unwrap();

    // timeout should stop function execution before sleep is done.

    let database = cron_database().await;
    database.exec(SqlQuery::new("insert into test_cron_timeout_state (v) values (1)")).await.unwrap();

    "this should never be reached.\n"
}

async fn read_cron_timeout_status() -> String {
    let database = cron_database().await;
    match database.exec(SqlQuery::new("select sum(v) from test_cron_timeout_state")).await.unwrap().into_rows()[0].columns.first().unwrap() {
        SqlValue::Integer(v) => v.to_string(),
        SqlValue::Null => "0".to_owned(),
        other => panic!("expected sum to be an integer, got: {other:?}"),
    }
}

async fn handle_cron_custom_endpoint_for_task() -> String {
    let database = cron_database().await;
    database.exec(SqlQuery::new("insert into test_cron_custom_endpoint_state (v) values (1)")).await.unwrap();
    let result = database.exec(SqlQuery::new("select sum(v) from test_cron_custom_endpoint_state")).await.unwrap().into_rows()
        .into_iter().next().unwrap();
    match &result.columns[0] {
        SqlValue::Integer(v) => v.to_string(),
        other => panic!("unexpected result type: {other:?}"),
    }
}

async fn read_cron_status() -> String {
    let database = cron_database().await;
    let result = database.exec(SqlQuery::new("select sum(v) from test_cron_state")).await.unwrap().into_rows()
        .into_iter().next().unwrap();
    match &result.columns[0] {
        SqlValue::Integer(v) => v.to_string(),
        other => panic!("unexpected result type: {other:?}"),
    }
}

async fn read_cron_custom_endpoint_status() -> String {
    let database = cron_database().await;
    let result = database.exec(SqlQuery::new("select sum(v) from test_cron_custom_endpoint_state")).await.unwrap().into_rows()
        .into_iter().next().unwrap();
    match &result.columns[0] {
        SqlValue::Integer(v) => format!("cron with custom endpoint: {}", v),
        other => panic!("unexpected result type: {other:?}"),
    }
}

async fn cron_database() -> SqlDatabase {
    let database = fx_sdk::sql("cron-test");
    Migrations::new()
        .with_migration(Migration::new("create table test_cron_state (v integer not null)"))
        .with_migration(Migration::new("create table test_cron_custom_endpoint_state (v integer not null)"))
        .with_migration(Migration::new("create table test_cron_timeout_state (v integer not null)"))
        .run(&database)
        .await
        .unwrap();
    database
}

async fn rpc_simple() -> String {
    info!("sending rpc request");
    let response = fetch(HttpRequest::get("http://function-rpc.fx.local/").unwrap()).await.unwrap();
    assert!(response.status().is_success());

    format!("rpc test: {}", response.text().await)
}

async fn test_stream_sse() -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = stream::iter(1..=5)
        .then(|i| async move {
            sleep(Duration::from_secs(1)).await.unwrap();
            let event = Event::default().data(format!("Message {i}"));
            Ok::<_, Infallible>(event)
        });

    Sse::new(stream)
}

async fn env_simple() -> &'static str {
    let value = env::get("test-env-var").unwrap().unwrap();
    assert_eq!("test value", value);
    "ok."
}

async fn env_missing_file() -> (StatusCode, String) {
    match env::get("TEST_FILE_ENV_VAR").unwrap() {
        None => (StatusCode::OK, "ok.".to_owned()),
        Some(v) => (StatusCode::INTERNAL_SERVER_ERROR, format!("expected env var to NOT be set in this variable, got: {v}"))
    }
}

async fn kv_simple() -> &'static str {
    let kv = kv::Kv::new("test-namespace");

    kv.set("some-key", "hello kv!").await.unwrap();

    let result = kv.get("some-key").await.unwrap().unwrap();
    let result = String::from_utf8(result).unwrap();

    assert_eq!(result, "hello kv!");

    "ok."
}

async fn kv_memory_limits() -> &'static str {
    let ns_a = kv::Kv::new("ns-a");
    let ns_b = kv::Kv::new("ns-b");
    let ns_c = kv::Kv::new("ns-c");

    ns_a.set("k1", vec![b'a'; 1800 * 1024]).await.unwrap();
    assert!(matches!(ns_a.set("k2", vec![b'a'; 1800 * 1024]).await, Err(KvSetError::MemoryLimitExceeded)));

    ns_a.set("k1", vec![b'a'; 1800 * 1024]).await.unwrap();

    ns_a.delex_ifeq("k1", vec![b'a'; 1800 * 1024]).await;
    ns_a.set("k2", vec![b'a'; 1800 * 1024]).await.unwrap();

    ns_b.set("b1", vec![b'a'; 2400 * 1024]).await.unwrap();
    assert!(matches!(ns_c.set("c1", vec![b'a'; 2400 * 1024]).await, Err(KvSetError::MemoryLimitExceeded)));

    ns_a.set_nx_px("k2", vec![b'a'; 1800 * 1024], false, Some(Duration::from_millis(50))).await.unwrap();
    assert!(matches!(ns_c.set("c1", vec![b'a'; 2400 * 1024]).await, Err(KvSetError::MemoryLimitExceeded)));
    sleep(Duration::from_millis(200)).await.unwrap();
    ns_c.set("c1", vec![b'a'; 2400 * 1024]).await.unwrap();

    ns_a.set("k3", vec![b'a'; 1200 * 1024]).await.unwrap();
    assert!(matches!(ns_a.set("k4", vec![b'a'; 300 * 1024]).await, Err(KvSetError::MemoryLimitExceeded)));

    "ok.\n"
}

async fn kv_invalid_request(axum::extract::Path(endpoint): axum::extract::Path<String>) -> (StatusCode, String) {
    let response = match fetch(HttpRequest::post(format!("http://kv.fx.internal/{endpoint}")).unwrap().with_body("not-valid-capnp")).await {
        Ok(v) => v,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{endpoint} failed: {err:?}")),
    };
    let status = *response.status();
    let body = response.bytes().await;
    let reader = match capnp::serialize::read_message(&mut body.as_slice(), capnp::message::ReaderOptions::default()) {
        Ok(v) => v,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{endpoint} invalid capnp response: {err:?}")),
    };

    let is_bad_request = match endpoint.as_str() {
        "get" => status == StatusCode::OK && matches!(
            reader.get_root::<abi_kv_capnp::kv_get_response::Reader>().ok().and_then(|r| r.get_response().which().ok()),
            Some(abi_kv_capnp::kv_get_response::response::Which::BadRequest(()))
        ),
        "set" => status == StatusCode::OK && matches!(
            reader.get_root::<abi_kv_capnp::kv_set_response::Reader>().ok().and_then(|r| r.get_response().which().ok()),
            Some(abi_kv_capnp::kv_set_response::response::Which::BadRequest(()))
        ),
        "publish" => status == StatusCode::OK && matches!(
            reader.get_root::<abi_kv_capnp::kv_publish_result::Reader>().ok().and_then(|r| r.get_result().which().ok()),
            Some(abi_kv_capnp::kv_publish_result::result::Which::BadRequest(()))
        ),
        "delex_ifeq" => status == StatusCode::OK && matches!(
            reader.get_root::<abi_kv_capnp::kv_delex_result::Reader>().ok().and_then(|r| r.get_result().which().ok()),
            Some(abi_kv_capnp::kv_delex_result::result::Which::BadRequest(()))
        ),
        "subscribe" => status == StatusCode::BAD_REQUEST && matches!(
            reader.get_root::<abi_kv_capnp::kv_subscribe_error::Reader>().ok().and_then(|r| r.get_error().which().ok()),
            Some(abi_kv_capnp::kv_subscribe_error::error::Which::BadRequest(()))
        ),
        other => return (StatusCode::BAD_REQUEST, format!("unknown endpoint: {other}")),
    };

    if is_bad_request {
        (StatusCode::OK, "ok.".to_owned())
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, format!("{endpoint} did not return BadRequest (status={status})"))
    }
}

async fn kv_distributed_lock() -> &'static str {
    let kv = kv::Kv::new("test-namespace");

    let lock_value = fx::random(8).unwrap();
    match kv.set_nx_px("test-distributed-lock", &lock_value, true, Some(Duration::from_secs(10))).await {
        Ok(_) => {},
        Err(KvSetNxPxError::AlreadyExists) => return "already locked.\n",
        Err(_) => return "unexpected error.\n",
    };

    sleep(Duration::from_secs(3)).await.unwrap();

    kv.delex_ifeq("test-distributed-lock", lock_value).await;

    "ok.\n"
}

async fn kv_pubsub_subscribe() -> String {
    let kv = kv::Kv::new("test-namespace");

    let sum = kv.subscribe("test-channel").await.unwrap()
        .take(3)
        .map(|v| String::from_utf8(v.unwrap()).unwrap().parse::<u64>().unwrap())
        .reduce(|a, b| async move { a + b}).await
        .unwrap();

    format!("result: {sum}")
}

#[derive(Deserialize)]
struct KvPubsubPublishRequest {
    value: u64,
}

async fn kv_pubsub_publish(Json(req): Json<KvPubsubPublishRequest>) -> &'static str {
    let kv = kv::Kv::new("test-namespace");

    kv.publish("test-channel", req.value.to_string().into_bytes()).await.unwrap();

    "ok.\n"
}

async fn kv_tasks_background_start() -> &'static str {
    tasks::run_in_background(async {
        sleep(Duration::from_secs(1)).await.unwrap();
        kv::Kv::new("test-namespace").set("background_task_status", "done").await.unwrap();
    });

    "ok.\n"
}

async fn kv_tasks_background_status() -> (StatusCode, &'static str) {
    match kv::Kv::new("test-namespace").get("background_task_status").await.unwrap() {
        Some(_) => (StatusCode::OK, "done."),
        None => (StatusCode::NOT_FOUND, "not done yet.")
    }
}

async fn tasks_background_complete() -> &'static str {
    let data = [0u8; 128 * 1024];
    tasks::run_in_background(async move {
        std::hint::black_box(&data);
    });

    "ok.\n"
}

async fn test_limits_memory() -> String {
    let mut data: Vec<u8> = Vec::new();
    data.resize(1024 * 1024 * 1024, 0xA5); // try to make vec very large to trigger memory limits, 1GB in this case (remember that wasm32 has 4GB size limit)
    format!("large allocation worked (unexpectedly): {:?}", data.len())
}

async fn test_limits_host_memory() -> (StatusCode, String) {
    let kv = kv::Kv::new("test-namespace");
    if let Err(err) = kv.set("host-mem-blob", vec![b'x'; 2 * 1024 * 1024]).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("kv set failed: {err:?}"));
    }

    let get_request = {
        let mut message = capnp::message::Builder::new_default();
        let mut req = message.init_root::<abi_kv_capnp::kv_get_request::Builder>();
        req.set_binding("test-namespace");
        req.set_key(b"host-mem-blob");
        capnp::serialize::write_message_to_words(&message)
    };

    let mut held = Vec::new();
    let mut hit_limit = false;
    for _ in 0..24 {
        match fetch(
            HttpRequest::post("http://kv.fx.internal/get")
                .unwrap()
                .with_body(get_request.clone()),
        )
        .await
        {
            Ok(resp) => held.push(resp),
            Err(FetchError::MemoryLimitExceeded) => {
                hit_limit = true;
                break;
            }
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("unexpected fetch error: {err:?}"),
                );
            }
        }
    }

    if !hit_limit {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("expected memory limit error, but retained {} responses", held.len()),
        );
    }

    drop(held);

    match fetch(
        HttpRequest::post("http://kv.fx.internal/get")
            .unwrap()
            .with_body(get_request),
    )
    .await
    {
        Ok(_) => (StatusCode::OK, "ok".to_owned()),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("fetch failed after releasing host resources: {err:?}"),
        ),
    }
}

async fn test_cpu_preemption() -> String {
    let mut data = fx::random(1024).unwrap();

    // simulate very CPU heavy request (takes around 500ms):
    for _ in 0..1_500_000 {
        let mut hasher = Sha256::new();
        hasher.update(&data);
        data = hasher.finalize().to_vec();
    }

    format!("result: {}", BASE64_STANDARD.encode(data))
}

static CPU_LOCK_STATE: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

async fn test_cpu_with_lock() -> String {
    let mut data = CPU_LOCK_STATE.lock().unwrap();
    if data.is_empty() {
        *data = fx::random(1024).unwrap();
    }

    for _ in 0..500_000 {
        let mut hasher = Sha256::new();
        hasher.update(&*data);
        *data = hasher.finalize().to_vec();
    }

    format!("result: {}", BASE64_STANDARD.encode(&*data))
}

async fn test_sql_migrations_batch() -> &'static str {
    let database = fx::sql("sql-migrations-hang-test");

    Migrations::new()
        .with_migration(Migration::new("create table if not exists t (v integer not null)"))
        .run(&database)
        .await
        .unwrap();

    database.batch(vec![
        SqlQuery::new("delete from t"),
        SqlQuery::new("insert into t (v) values (1)"),
    ]).await.unwrap();

    "ok"
}

#[derive(Clone)]
struct Metrics {
    test_counter: Counter,
    test_counter_with_label1: Counter,
    test_counter_with_label2: Counter,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            test_counter: Counter::new("test_counter").unwrap(),
            test_counter_with_label1: Counter::new_with_labels(
                "test_counter_with_label",
                vec!["label_name".to_owned()]
            ).with_label_values(vec!["value1".to_owned()]).unwrap(),
            test_counter_with_label2: Counter::new_with_labels(
                "test_counter_with_label",
                vec!["label_name".to_owned()]
            ).with_label_values(vec!["value2".to_owned()]).unwrap(),
        }
    }
}
