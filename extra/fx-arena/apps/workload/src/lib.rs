use {
    std::{collections::HashMap, convert::Infallible, time::Duration},
    axum::{
        Router,
        body::Body,
        extract::{Json, Query},
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::{get, post},
    },
    bytes::Bytes,
    futures::stream,
    serde::Deserialize,
    fx_sdk::{
        HttpRequest,
        HttpResponse,
        SqlQuery,
        blob,
        handler,
        io::{env, kv::Kv},
        sleep,
        sql,
        utils::{
            axum::handle_request,
            migrations::{Migration, Migrations},
        },
    },
};

#[derive(Deserialize)]
struct InitRequest {
    sql_canary: String,
    kv_canary: String,
    blob_canary: String,
}

#[handler]
pub async fn http(req: HttpRequest) -> HttpResponse {
    handle_request(
        Router::new()
            .route("/health", get(health))
            .route("/init", post(init))
            .route("/db", get(db_op))
            .route("/kv", get(kv_op))
            .route("/blob", get(blob_op))
            .route("/stream", get(stream_op)),
        req,
    )
    .await
}

async fn health() -> &'static str {
    "ok\n"
}

async fn stream_op() -> impl IntoResponse {
    let chunks = stream::unfold(0u8, |idx| async move {
        if idx >= 4 {
            return None;
        }
        if idx > 0 && sleep(Duration::from_millis(5)).await.is_err() {
            return None;
        }
        Some((Ok::<Bytes, Infallible>(Bytes::from(format!("chunk-{idx}\n"))), idx + 1))
    });

    Body::from_stream(chunks)
}

fn is_authorized(headers: &HeaderMap) -> bool {
    let expected = match env::get("INIT_TOKEN") {
        Ok(Some(v)) => v,
        _ => return false,
    };
    headers
        .get("x-arena-init")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == expected)
}

async fn ensure_schema() -> Result<(), String> {
    Migrations::new()
        .with_migration(Migration::new(
            "create table if not exists secrets (id text primary key, value text not null);
             create table if not exists records (k text primary key, v text not null);",
        ))
        .run(&sql("workload"))
        .await
        .map_err(|err| format!("{err:?}"))
}

async fn init(headers: HeaderMap, Json(body): Json<InitRequest>) -> impl IntoResponse {
    if !is_authorized(&headers) {
        return (StatusCode::FORBIDDEN, "forbidden\n".to_owned());
    }

    if let Err(err) = ensure_schema().await {
        return (StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    if let Err(err) = sql("workload")
        .exec(
            SqlQuery::new("insert or replace into secrets (id, value) values ('canary', ?1)")
                .bind(body.sql_canary),
        )
        .await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}"));
    }

    if let Err(err) = Kv::new("workload").set("canary", body.kv_canary).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}"));
    }

    if let Err(err) = blob("workload")
        .put("canary".to_owned(), body.blob_canary.into_bytes())
        .await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}"));
    }

    (StatusCode::OK, "initialized\n".to_owned())
}

async fn db_op(Query(params): Query<HashMap<String, String>>) -> impl IntoResponse {
    let Some(key) = params.get("key") else {
        return (StatusCode::BAD_REQUEST, "missing key\n".to_owned());
    };
    let key = format!("probe:{key}");

    if let Some(val) = params.get("val").cloned() {
        if let Err(err) = sql("workload")
            .exec(
                SqlQuery::new("insert or replace into records (k, v) values (?1, ?2)")
                    .bind(key.clone())
                    .bind(val),
            )
            .await
        {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}"));
        }
    }

    match sql("workload")
        .exec(SqlQuery::new("select v from records where k = ?1").bind(key))
        .await
    {
        Ok(res) => {
            let rows = res.into_rows();
            let Some(row) = rows.first() else {
                return (StatusCode::NOT_FOUND, "not found\n".to_owned());
            };
            let val: String = match (&row.columns[0]).try_into() {
                Ok(v) => v,
                Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "bad column\n".to_owned()),
            };
            (StatusCode::OK, val)
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}")),
    }
}

async fn kv_op(Query(params): Query<HashMap<String, String>>) -> impl IntoResponse {
    let Some(key) = params.get("key") else {
        return (StatusCode::BAD_REQUEST, "missing key\n".to_owned());
    };
    let key = format!("probe:{key}");
    let kv = Kv::new("workload");

    if let Some(val) = params.get("val").cloned() {
        if let Err(err) = kv.set(key.clone(), val).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}"));
        }
    }

    match kv.get(key).await {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            String::from_utf8(bytes).unwrap_or_default(),
        ),
        Ok(None) => (StatusCode::NOT_FOUND, "not found\n".to_owned()),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}")),
    }
}

async fn blob_op() -> impl IntoResponse {
    match blob("workload").get("canary".to_owned()).await {
        Ok(Some(bytes)) if !bytes.is_empty() => (StatusCode::OK, "ok\n".to_owned()),
        Ok(_) => (StatusCode::INTERNAL_SERVER_ERROR, "missing blob\n".to_owned()),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}")),
    }
}
