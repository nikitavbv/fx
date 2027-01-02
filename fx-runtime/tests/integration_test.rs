use {
    std::{fs, sync::{Arc, OnceLock}, time::Instant},
    once_cell::sync::Lazy,
    tracing_subscriber::FmtSubscriber,
    tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        join,
        sync::oneshot,
        time::{sleep, Duration},
    },
    futures::{StreamExt, stream::FuturesUnordered, FutureExt},
    fx_runtime::{
        FxServer,
        function::FunctionId,
        config::{
            ServerConfig,
            HttpServerConfig,
            ServerPort,
            FunctionConfig,
            LoggerConfig,
            SqlConfig,
            BlobConfig,
            KvConfig,
            SqlBindingConfig,
            FunctionBindingConfig,
            LimitsConfig,
            NetworkConfig,
            IntrospectionConfig,
            FunctionCronTriggerConfig,
            EnvVariableConfig,
            ManagementConfig,
        },
        effects::logs::{EventFieldValue, LogEventType, BoxLogger},
    },
    crate::common::{
        logger::TestLogger,
        utils::{TestClient, TestServer},
    },
};

mod common;

static LOGGER: Lazy<Arc<TestLogger>> = Lazy::new(|| Arc::new(TestLogger::new()));

#[tokio::test]
async fn simple() {
    let client = init_fx_server().await;
    let response = client.get("/").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("hello fx!", response.text().await.unwrap());
}

#[tokio::test]
async fn test_http_header() {
    let client = init_fx_server().await;
    let response = client
        .get("/test/http/header-get-simple")
        .header("x-test-header", "some header value")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert_eq!("ok: some header value\n", response.text().await.unwrap());
}

#[tokio::test]
async fn test_http_response_header() {
    let client = init_fx_server().await;
    let response = client.get("/test/http/response-header").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("test-value", response.headers().get("x-custom-header").unwrap().to_str().unwrap());
}

#[tokio::test]
async fn uri_overwrite() {
    let client = init_fx_server().await;
    let response = client.get("/test/http/uri-overwrite").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("hello from overwritten uri", response.text().await.unwrap());
}

#[tokio::test]
async fn status_code() {
    let client = init_fx_server().await;
    let response = client.get("/test/status-code").send().await.unwrap();
    assert_eq!(418, response.status().as_u16());
}

#[tokio::test]
async fn http_head() {
    let client = init_fx_server().await;
    let response = client.request(reqwest::Method::HEAD, "/").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("", response.text().await.unwrap());
}

#[tokio::test]
async fn http_body() {
    let client = init_fx_server().await;
    let response = client.post("/test/http/body").body("hello fx!".to_owned()).send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("!xf olleh", response.text().await.unwrap());
}

#[tokio::test]
async fn fetch_json() {
    let request_id = ulid::Ulid::new();
    let client = init_fx_server().await;
    let response = client.get("/test/fetch/json")
        .header("x-test-request-id", request_id.to_string())
        .send()
        .await
        .unwrap();
    let status = response.status();
    assert!(status.is_success(), "expected status code = 200, got: {status:?}, request id: {:?}", request_id.to_string());
    let text = response.text().await.unwrap();
    assert!(text.contains(r#""content-type": "application/json""#), "httpbin response should show application/json content-type, response body = {text:?}");
    assert!(text.contains(r#"\"key\":\"value\""#), "httpbin response should contain the json payload, response body = {text:?}");
}

#[tokio::test]
async fn http_reserved_namespace() {
    let client = init_fx_server().await;
    let response = client.get("/_fx/cron").send().await.unwrap();
    assert_eq!(404, response.status().as_u16());
    assert_eq!("not found.\n", response.text().await.unwrap());
}

#[tokio::test]
async fn http_header_non_utf8() {
    let client = init_fx_server().await;

    // when request contains bytes that are not valid utf-8
    let response = client
        .get("/test/http/header-get-simple")
        .header("x-test-header", http::HeaderValue::from_bytes(&[b'o', b'k', 0xff]).unwrap())
        .send()
        .await
        .unwrap();

    // then runtime should not crash, instead it should return bad request error
    assert_eq!(400, response.status().as_u16());

    // and runtime must still be alive and serving after the malformed request
    let response = client.get("/").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("hello fx!", response.text().await.unwrap());
}

#[tokio::test]
async fn http_nonstandard_method() {
    let client = init_fx_server().await;

    // hyper accepts any RFC 7230 token as an http method, so let's try using nonstandard method name in request
    let method: reqwest::Method = "FOO".parse().unwrap();
    let response = client
        .request(method, "/test/http/header-get-simple")
        .send()
        .await
        .unwrap();

    // then runtime should not crash, instead it should return bad request error
    assert_eq!(400, response.status().as_u16());

    // and runtime must still be alive and serving after the malformed request
    let response = client.get("/").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("hello fx!", response.text().await.unwrap());
}

#[tokio::test]
async fn sql_simple() {
    let client = init_fx_server().await;
    let response = client.get("/test/sql/simple").send().await.unwrap();
    assert_eq!("52", response.text().await.unwrap());
}

#[tokio::test]
async fn sql_migrate() {
    let client = init_fx_server().await;
    let response = client.get("/test/sql/migrate").send().await.unwrap();
    assert_eq!("67", response.text().await.unwrap());
}

#[tokio::test]
async fn sql_batch() {
    let client = init_fx_server().await;
    let response = client.get("/test/sql/batch").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("sum=600", response.text().await.unwrap());
}

#[tokio::test]
async fn sql_batch_rollback() {
    let client = init_fx_server().await;
    let response = client.get("/test/sql/batch-rollback").send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "Expected success but got: {}", text);
    assert_eq!("rollback verified", text);
}

#[tokio::test]
async fn sql_attach_isolation() {
    let client = init_fx_server().await;
    let response = client.get("/test/sql/attach-isolation").send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "Expected success but got: {}", text);
    assert_eq!("blocked", text);
}

#[tokio::test]
async fn sql_pragma_isolation() {
    let client = init_fx_server().await;
    let response = client.get("/test/sql/pragma-isolation").send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "Expected success but got: {}", text);
    assert_eq!("blocked", text);
}

#[tokio::test]
async fn sql_oversized_result_does_not_panic() {
    let client = init_fx_server().await;

    let response = client.get("/test/sql/large-blob").send().await.unwrap();
    let status = response.status().as_u16();
    let body = response.text().await.unwrap();
    assert_eq!(200, status, "expected oversized sql query to return a graceful error, got {status}: {body:?}");

    let quick = client.get("/test/sql/quick").send().await.unwrap();
    assert_eq!(200, quick.status().as_u16());
    assert_eq!("ok.\n", quick.text().await.unwrap());
}

/// This test verifies that database behaves correctly in a simple contention scenario:
/// - we have one expensive write query
/// - we have a lot of inexpensive reads
/// write query should not block reads.
/// In practice this means that this test can only pass if sqlite has WAL enabled.
#[tokio::test]
async fn sql_simple_contention() {
    let client = init_fx_server().await;

    let result = client.get("/test/sql/contention/setup").send().await.unwrap();
    assert!(result.status().is_success());

    let client_ref = &client;
    let futures: FuturesUnordered<_> = std::iter::once(client_ref.get("/test/sql/contention/expensive-write").send().boxed())
        .chain((0..20).map(|_| async move {
            sleep(Duration::from_millis(5)).await;
            client_ref.get("/test/sql/contention/read").send().await
        }.boxed()))
        .collect();
    let results: Vec<_> = futures.collect().await;

    for response in results {
        let response = response.unwrap();
        assert!(response.status().is_success());
        assert!(response.text().await.unwrap().starts_with("ok.\n"));
    }
}

/// It is still possible to lock database, because of slow disk for example.
/// In that case, DatabaseBusy error should propagate to application and be handled correctly.
#[tokio::test]
async fn sql_contention_busy() {
    let client = init_fx_server().await;

    // first, check that request passes normally
    let response = client.get("/test/sql/contention-busy").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.text().await.unwrap(), "ok.\n");

    // take the write lock from the test process and hold it across the request
    let conn = rusqlite::Connection::open("/tmp/fx/sql/contention-busy.sqlite").unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();

    let response = client.get("/test/sql/contention-busy").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(
        response.text().await.unwrap(),
        "busy.\n",
        "expected DatabaseBusy to propagate to the application while the write lock is held"
    );

    // release the lock and verify the happy path still works
    drop(conn);

    let response = client.get("/test/sql/contention-busy").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.text().await.unwrap(), "ok.\n");
}

#[tokio::test]
async fn sql_wrong_binding_name() {
    let client = init_fx_server().await;

    let response = client.get("/test/sql/wrong-binding-name").send().await.unwrap();
    assert!(response.status().is_success());
    assert!(response.text().await.unwrap().contains("ok: binding not found"));
}

#[tokio::test]
async fn sql_wrong_binding_name_migrations() {
    let client = init_fx_server().await;

    let response = client.get("/test/sql/wrong-binding-name/migrations").send().await.unwrap();
    assert!(response.status().is_success());
    assert!(response.text().await.unwrap().contains("ok: binding not found"));
}

#[tokio::test]
async fn sql_migration_sql_error() {
    let client = init_fx_server().await;

    let response = client.get("/test/sql/migration-sql-error").send().await.unwrap();
    assert!(response.status().is_success());
    assert!(response.text().await.unwrap().contains("ok: migration sql error"));
}

#[tokio::test]
async fn function_panic() {
    let client = init_fx_server().await;
    let response = client.get("/test/panic").header("Host", "panics.fx.local").send().await.unwrap();
    assert_eq!(502, response.status().as_u16());
    assert_eq!("function panicked while handling request.\n", response.text().await.unwrap());
}

#[tokio::test]
async fn function_panic_loop() {
    let client = init_fx_server().await;

    // check that everything will work correctly even if a lot of panics happen in the loop
    for _ in 0..50 {
        // check that function is actually functional between panics
        let response = client.get("/").header("Host", "panics.fx.local").send().await.unwrap();
        assert!(response.status().is_success());

        // trigger function panic
        let response = client.get("/test/panic").header("Host", "panics.fx.local").send().await.unwrap();
        assert_eq!(502, response.status().as_u16());
        assert_eq!("function panicked while handling request.\n", response.text().await.unwrap());
    }
}

#[tokio::test]
async fn panic_restore() {
    let client = init_fx_server().await;

    // check that everything will work correctly even if a lot of panics happen in the loop
    for _ in 0..50 {
        // check that function is actually functional between panics and it has "fresh state" with panic counter = 0
        let response = client.get("/test/panic-restore/test").header("Host", "panics.fx.local").send().await.unwrap();
        assert!(response.status().is_success());
        assert_eq!("panic counter: 0", response.text().await.unwrap());

        // trigger function panic
        let response = client.get("/test/panic-restore").header("Host", "panics.fx.local").send().await.unwrap();
        assert_eq!(502, response.status().as_u16());
        assert_eq!("function panicked while handling request.\n", response.text().await.unwrap());
    }
}

#[tokio::test]
async fn async_simple() {
    let client = init_fx_server().await;

    let started_at = Instant::now();
    let response = client.get("/test/sleep").send().await.unwrap();
    let total_time = (Instant::now() - started_at).as_secs();

    let status = response.status();
    assert!(status.is_success(), "received response: {status:?}. Response body: {:?}", response.text().await.unwrap());
    assert!(total_time >= 2);
    assert!(total_time <= 4);
}

#[tokio::test]
async fn async_concurrent() {
    let client = init_fx_server().await;

    let started_at = Instant::now();
    let client_ref = &client;
    let _ = join!(
        async move {
            let response = client_ref.get("/test/sleep").send().await.unwrap();
            assert!(response.status().is_success());
        },
        async move {
            let response = client_ref.get("/test/sleep").send().await.unwrap();
            assert!(response.status().is_success());
        },
    );
    let total_time = (Instant::now() - started_at).as_secs();
    assert!(total_time >= 2);
    assert!(total_time <= 4);
}

#[tokio::test]
async fn test_random() {
    let client = init_fx_server().await;

    let response1 = client.get("/test/random").send().await.unwrap().text().await.unwrap();
    let response2 = client.get("/test/random").send().await.unwrap().text().await.unwrap();
    assert!(response1 != response2);
    assert!((30..50).contains(&response1.len()));
    assert!((30..50).contains(&response2.len()));
}

#[tokio::test]
async fn test_time() {
    let client = init_fx_server().await;

    let response = client.get("/test/time").send().await.unwrap();
    let request_id = response.headers().get("x-request-id").unwrap().to_str().unwrap().to_owned();

    let millis: u64 = response
        .text().await.unwrap()
        .parse().unwrap();
    assert!(
        (950..=1500).contains(&millis), // upper bound is large because runtime can be slow because of other tests
        "got unexpected response from /test/time: {millis:?}, request_id: {request_id:?}"
    );
}

#[tokio::test]
async fn blob_simple() {
    let client = init_fx_server().await;

    let result = client.delete("/test/blob").send().await.unwrap();
    assert!(result.status().is_success());

    let result = client.get("/test/blob").send().await.unwrap();
    assert_eq!(404, result.status().as_u16());

    let result = client.post("/test/blob").send().await.unwrap();
    assert_eq!(200, result.status().as_u16());

    let result = client.get("/test/blob").send().await.unwrap();
    assert!(result.status().is_success());
    assert_eq!("test-value", result.text().await.unwrap());

    let result = client.delete("/test/blob").send().await.unwrap();
    assert!(result.status().is_success());
}

#[tokio::test]
async fn blob_wrong_binding_name() {
    let client = init_fx_server().await;

    let result = client.get("/test/blob/wrong-binding-name").send().await.unwrap();
    assert!(result.status().is_success());
}

#[tokio::test]
async fn blob_wrong_binding_name_put_and_delete() {
    let client = init_fx_server().await;

    let result = client.post("/test/blob/wrong-binding-name").send().await.unwrap();
    assert_eq!(200, result.status().as_u16(), "put with wrong binding name failed: {:?}", result.text().await.unwrap());

    let result = client.delete("/test/blob/wrong-binding-name").send().await.unwrap();
    assert_eq!(200, result.status().as_u16(), "delete with wrong binding name failed: {:?}", result.text().await.unwrap());
}

#[tokio::test]
async fn fetch() {
    let request_id = ulid::Ulid::new();
    let client = init_fx_server().await;

    let result = client.get("/test/fetch")
        .header("x-request-id", request_id.to_string())
        .send().await.unwrap();
    let status = result.status();

    assert!(status.is_success(), "expected status = 200, got: {status:?}");
    let response = result.text().await.unwrap();
    assert!(response.contains("fxruntime.com/test/get"), "response does not contain url: {response:?}");
}

#[tokio::test]
async fn fetch_post() {
    let request_id = ulid::Ulid::new();
    let client = init_fx_server().await;

    let result = client.get("/test/fetch/post")
        .header("x-test-request-id", request_id.to_string())
        .send()
        .await
        .unwrap();
    let status = result.status();

    assert!(status.is_success(), "expected status = 200, got: {status:?}, request id={:?}", request_id.to_string());
    let result = result.text().await.unwrap();
    assert!(result.contains("fxruntime.com/test/post"), "expected result to contain url: {result:?}");
    assert!(result.contains("test fx request body"));
}

#[tokio::test]
async fn fetch_body_passthrough() {
    let request_id = ulid::Ulid::new();
    let client = init_fx_server().await;

    let result = client.post("/test/fetch/body-passthrough")
        .header("x-request-id", request_id.to_string())
        .body("fx test: body passthrough")
        .send()
        .await
        .unwrap();
    let status = result.status();

    if !status.is_success() {
        let body = result.text().await.unwrap();
        panic!("expected status = 200, got: {status:?}, response body: {body:?}");
    }

    let result = result.text().await.unwrap();
    assert!(result.contains("fxruntime.com/test/post"), "expected result to contain url: {result:?}");
    assert!(result.contains("fx test: body passthrough"));
}

#[tokio::test]
async fn fetch_query() {
    let client = init_fx_server().await;

    let result = client.get("/test/fetch/query").send().await.unwrap();
    let status = result.status();
    let text = result.text().await.unwrap();

    assert!(status.is_success(), "query failed, response: {text:?}");
    assert!(text.contains("fxruntime.com/test/get?param1=value1&param2=value2"), "expected result to contain url: {text:?}");
}

#[tokio::test]
async fn fetch_with_header() {
    let request_id = ulid::Ulid::new();
    let client = init_fx_server().await;

    let result = client.get("/test/fetch/with-header").header("x-request-id", request_id.to_string()).send().await.unwrap();

    let status = result.status();
    assert!(status.is_success(), "request did not return success status code, instead got: {status:?}, request id={request_id}");

    let result = result.text().await.unwrap();
    if !result.contains("x-custom-header") {
        panic!("response body does not contain X-Custom-Header. full response body is {result:?}");
    }

    assert!(result.contains("custom-value"));
}


#[tokio::test]
async fn fetch_body_read_all() {
    let request_id = ulid::Ulid::new();
    let client = init_fx_server().await;

    let result = client.get("/test/fetch/body-read-all")
        .header("x-request-id", request_id.to_string())
        .send()
        .await;
    let result = match result {
        Ok(v) => v,
        Err(err) => panic!("request to test endpoint failed. request id={request_id:?}, err: {err:?}"),
    };
    assert!(result.status().is_success(), "request to test endpoint returned non-ok status code. request id={}", request_id.to_string());
    let result = result.text().await.unwrap();
    assert!(result.contains("\"url\": \"fxruntime.com/test/get\""), "expected result to contain url: {result:?}");
}

#[tokio::test]
async fn fetch_timeout() {
    let client = init_fx_server().await;

    let result = client.get("/test/fetch/timeout").send().await.unwrap();
    assert!(result.status().is_success());
    let body = result.text().await.unwrap();
    assert!(body == "connection failed" || body == "connection timeout" || body == "response timeout", "expected fetch error, got: {}", body);
}

#[tokio::test]
async fn fetch_private_ip_blocked() {
    let client = init_fx_server().await;
    let response = client.get("/test/fetch/private-ip").send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "Expected success but got: {}", text);
    assert_eq!("blocked", text);
}

#[tokio::test]
async fn fetch_network_config_allow_and_deny() {
    let client = init_fx_server().await;

    let allow_res = client
        .get("/test/fetch/loopback-metrics")
        .header("host", "network-allow.fx.local")
        .send()
        .await
        .unwrap();
    assert!(allow_res.status().is_success());
    assert_eq!("ok", allow_res.text().await.unwrap());

    let deny_res = client
        .get("/test/fetch/loopback-metrics")
        .header("host", "network-deny.fx.local")
        .send()
        .await
        .unwrap();
    assert!(deny_res.status().is_success());
    assert_eq!("blocked", deny_res.text().await.unwrap());
}

#[tokio::test]
async fn fetch_stream() {
    let client = init_fx_server().await;

    let started_at = Instant::now();
    let response = client.get("/test/fetch/stream/10").send().await.unwrap();
    assert!(response.status().is_success(), "streaming request failed: {}", response.status());

    let mut pending = String::new();
    let mut ticks = Vec::new();
    let mut first_chunk_at = None;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        first_chunk_at.get_or_insert_with(|| started_at.elapsed());
        pending.push_str(&String::from_utf8_lossy(&chunk.unwrap()));

        while let Some(newline_index) = pending.find('\n') {
            let line = pending.drain(..newline_index + 1).collect::<String>();
            if line.starts_with("tick") {
                ticks.push(started_at.elapsed());
            }
        }
    }

    let first_chunk_at = first_chunk_at.expect("expected at least one chunk");
    assert!(first_chunk_at < Duration::from_secs(2), "expected the first chunk to arrive quickly, got {first_chunk_at:?}, which means the response was buffered instead of streamed");
    assert_eq!(ticks.len(), 10, "expected 10 streamed ticks, got {}", ticks.len());

    for (index, tick) in ticks.iter().enumerate() {
        let expected = Duration::from_secs(index as u64);

        assert!(*tick + Duration::from_millis(200) >= expected, "expected tick {index} to arrive no earlier than {expected:?}, got {tick:?}, which means the ticks were sent in a burst instead of being spaced out");
    }

    assert!(ticks[9] >= Duration::from_secs(9), "expected the last tick to arrive after at least 9s, got {:?}", ticks[9]);
}

#[tokio::test]
async fn fetch_body_unread() {
    let client = init_fx_server().await;

    for _ in 0..100 {
        let result = client.get("/test/fetch/body-unread").send().await.unwrap();
        assert!(result.status().is_success());
    }

    let http_bodies: u64 = client.introspection_get("/metrics").send().await.unwrap().text().await.unwrap()
        .lines()
            .filter(|line| line.contains("function_id=\"test-app\"") && line.contains("resource_type=\"http_bodies\""))
            .filter_map(|line| line.rsplit_once(' ').and_then(|(_, value)| value.parse::<u64>().ok()))
            .sum();
    assert!(http_bodies < 10, "expected http bodies to be cleaned up");
}

#[tokio::test]
async fn log() {
    let client = init_fx_server().await;

    let result = client.get("/test/log").header("Host", "custom-logger.fx.local").send().await.unwrap();
    assert!(result.status().is_success());

    let mut events = Vec::new();
    for _ in 0..10 {
        events = LOGGER.events();
        let found_expected_event = events.iter()
            .find(|v| v.fields.get("message").map(|v| v == &EventFieldValue::Text("this is a test log".to_owned())).unwrap_or(false))
            .is_some();
        if found_expected_event {
            return;
        } else {
            // logs are processed asynchronously, so there can be a delay
            sleep(Duration::from_secs(1)).await;
            continue;
        }
    }

    panic!("didn't find expected event. All events: {events:?}");
}

#[tokio::test]
async fn log_span() {
    let client = init_fx_server().await;

    let result = client.get("/test/log/span").header("Host", "custom-logger.fx.local").send().await.unwrap();
    assert!(result.status().is_success());

    // both events include fields inherited from span
    let mut first_message = None;
    for _ in 0..10 {
        first_message = LOGGER.events()
            .into_iter()
            .find(|v| v.fields.get("message").map(|v| v == &EventFieldValue::Text("first message".to_owned())).unwrap_or(false));

        if first_message.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let first_message = first_message.expect("expected first message to be present");

    let second_message = LOGGER.events()
        .into_iter()
        .find(|v| v.fields.get("message").map(|v| v == &EventFieldValue::Text("second message".to_owned())).unwrap_or(false))
        .expect("expected second message to be present");
    assert!(first_message.fields.get("request_id").unwrap() == &EventFieldValue::Text("some-request-id".to_owned()));
    assert!(second_message.fields.get("request_id").unwrap() == &EventFieldValue::Text("some-request-id".to_owned()));

    // span begin and end are logged
    assert!(
        LOGGER.events()
            .into_iter()
            .find(|v| v.event_type == LogEventType::Begin && v.fields.get("name").map(|v| v == &EventFieldValue::Text("test_log_span".to_owned())).unwrap_or(false))
            .is_some()
    );
    assert!(
        LOGGER.events()
            .into_iter()
            .find(|v| v.event_type == LogEventType::End && v.fields.get("name").map(|v| v == &EventFieldValue::Text("test_log_span".to_owned())).unwrap_or(false))
            .is_some()
    );
}

#[tokio::test]
async fn metrics_counter_increment() {
    let client = init_fx_server().await;

    let result = client.get("/test/metrics/counter-increment").send().await.unwrap();
    assert!(result.status().is_success());

    for _ in 0..10 {
        let result = match reqwest::get("http://localhost:9000/metrics").await {
            Ok(v) => v,
            Err(err) => {
                if err.is_connect() {
                    sleep(Duration::from_secs(1)).await;
                    continue;
                }
                panic!("unexpected error when querying /metrics: {err:?}");
            }
        };

        assert!(result.status().is_success());

        let result = result.text().await.unwrap();
        if !result.contains("function_test_app_test_counter") {
            sleep(Duration::from_secs(1)).await;
            continue;
        }

        assert!(result.contains("# TYPE function_test_app_test_counter counter\n"));
        assert!(result.contains("function_test_app_test_counter 1\n"));
        return;
    }

    panic!("failed to check if counter value is present in /metrics");
}

#[tokio::test]
async fn metrics_counter_with_labels_increment() {
    let client = init_fx_server().await;

    let result = client.get("/test/metrics/counter-with-labels-increment").send().await.unwrap();
    assert!(result.status().is_success());

    for _ in 0..10 {
        let result = match reqwest::get("http://localhost:9000/metrics").await {
            Ok(v) => v,
            Err(err) => {
                if err.is_connect() {
                    sleep(Duration::from_secs(1)).await;
                    continue;
                }
                panic!("unexpected error when querying /metrics: {err:?}");
            }
        };

        assert!(result.status().is_success());

        let result = result.text().await.unwrap();
        if !result.contains("function_test_app_test_counter_with_label") {
            sleep(Duration::from_secs(1)).await;
            continue;
        }

        assert!(result.contains("function_test_app_test_counter_with_label{label_name=\"value1\"} 1\n"));
        assert!(result.contains("function_test_app_test_counter_with_label{label_name=\"value2\"} 2\n"));
    }
}

#[tokio::test]
async fn invalid_host_header() {
    let client = init_fx_server().await;

    // Send a request with invalid UTF-8 bytes in the Host header (0x80 is not valid UTF-8)
    let invalid_host = vec![104, 111, 115, 116, 46, 0x80, 46, 99, 111, 109]; // "host.<invalid>.com"
    let response = client.get("/")
        .header(reqwest::header::HOST, reqwest::header::HeaderValue::from_bytes(&invalid_host).unwrap())
        .send()
        .await
        .unwrap();

    assert_eq!(400, response.status().as_u16());
    assert_eq!("invalid Host header\n", response.text().await.unwrap());
}

#[tokio::test]
async fn function_remove() {
    let client = init_fx_server().await;

    // intially, function should be live
    let result = client.get("/")
        .header("Host", "for-remove.fx.local")
        .send()
        .await
        .unwrap();

    assert!(result.status().is_success());
    let result = result.text().await.unwrap();
    assert_eq!("hello from function to remove!", result);

    // remove function (uses management API on port 9000)
    let result = reqwest::Client::new().delete("http://localhost:9000/api/functions/test-app-for-remove")
        .send()
        .await
        .unwrap();
    assert!(result.status().is_success());

    // check that function is not available anymore
    let result = client.get("/")
        .header("Host", "for-remove.fx.local")
        .send()
        .await
        .unwrap();

    // response comes from default function now
    assert!(result.status().is_success());
    assert_eq!("hello fx!", result.text().await.unwrap());
}

#[tokio::test]
async fn function_remove_non_existent() {
    let _server = init_fx_server().await;

    let result = reqwest::Client::new().delete("http://localhost:9000/api/functions/test-app-for-remove-non-existent")
        .send()
        .await
        .unwrap();
    assert!(result.status().is_success());
}

#[tokio::test]
async fn cron_simple() {
    let client = init_fx_server().await;

    let result1 = client.get("/test/cron").send().await
        .unwrap()
        .text()
        .await
        .unwrap();

    let result1 = match result1.parse::<u64>() {
        Ok(v) => v,
        Err(err) => {
            panic!("failed to parse cron endpoint response: {err:?}, response: {result1:?}");
        }
    };

    sleep(Duration::from_secs(4)).await;

    let result2 = client.get("/test/cron").send().await
        .unwrap()
        .text()
        .await
        .unwrap()
        .parse::<u64>()
        .unwrap();

    assert!(result2 >= result1 + 3); // in 4 seconds we expect cron job to run three times
}

#[tokio::test]
async fn cron_custom_endpoint() {
    let client = init_fx_server().await;

    let result1 = client.get("/test/cron/custom-endpoint").send().await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(result1.contains("cron with custom endpoint:"), "didn't get expected response from /test/cron/custom-endpoint, got instead: {result1:?}");
    let result1 = result1
        .replace("cron with custom endpoint: ", "")
        .parse::<u64>()
        .unwrap();

    sleep(Duration::from_secs(4)).await;

    let result2 = client.get("/test/cron/custom-endpoint").send().await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(result2.contains("cron with custom endpoint:"));
    let result2 = result2
        .replace("cron with custom endpoint: ", "")
        .parse::<u64>()
        .unwrap();

    if result2 < result1 + 3 {
        let metrics = client.introspection_get("/metrics").send().await.unwrap().text().await.unwrap();
        panic!("expected cron job to run 3 times in 4 seconds, however that is NOT true: {result2} >= {result1} + 3, metrics:\n{metrics}");
    }
}

#[tokio::test]
async fn cron_timeout() {
    let client = init_fx_server().await;

    // job with timeout should always timeout and never reach state when it increases counter in database
    for _ in 0..5 {
        assert_eq!(
            client.get("/test/cron/timeout-read-state")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
                .parse::<u64>()
                .unwrap(),
            0
        );

        sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn rpc_simple() {
    let client = init_fx_server().await;

    let result = client.get("/test/rpc/simple").send().await.unwrap();

    assert!(result.status().is_success());
    assert_eq!("rpc test: hello from other function!", result.text().await.unwrap());
}

#[tokio::test]
async fn sql_binding_nonexistent_directory() {
    let client = init_fx_server().await;
    let response = client.get("/test/sql/nonexistent-db").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!("ok: 1", response.text().await.unwrap());
}

#[tokio::test]
async fn response_stream_simple() {
    let client = init_fx_server().await;

    let started_at = Instant::now();
    let response = client.get("/test/stream/sse").send().await.unwrap();
    assert!(response.status().is_success());

    let mut response = response.bytes_stream();
    let mut buffer = String::new();
    let mut events = Vec::new();

    while let Some(chunk) = response.next().await {
        buffer.push_str(&String::from_utf8(chunk.unwrap().into()).unwrap());

        while let Some(pos) = buffer.find("\n\n") {
            let event_str = buffer[..pos].to_string();
            buffer = buffer[pos + 2..].to_string();

            if event_str.starts_with("data: ") {
                let data = event_str[6..].to_string();
                events.push((Instant::now(), data));
            }
        }
    }

    assert_eq!(events.len(), 5, "Expected 5 events, got {}", events.len());
    for (i, (_, event)) in events.iter().enumerate() {
        assert_eq!(event, &format!("Message {}", i + 1));
    }

    let first_event_time = events[0].0.duration_since(started_at).as_millis();
    assert!(
        first_event_time >= 900 && first_event_time <= 1500,
        "first event should arrive after ~1 second, but took {}ms",
        first_event_time
    );

    for i in 1..events.len() {
        let interval = events[i].0.duration_since(events[i - 1].0).as_millis();
        assert!(
            interval >= 900 && interval <= 1500,
            "event {} should arrive ~1 second after event {}, but interval was {}ms",
            i + 1,
            i,
            interval
        );
    }

    let total_time = Instant::now().duration_since(started_at).as_secs();
    assert!(
        total_time >= 4 && total_time <= 7,
        "total streaming time should be around 5 seconds, but was {} seconds",
        total_time
    );
}

#[tokio::test]
async fn env_simple() {
    let client = init_fx_server().await;

    let result = client.get("/test/env/simple").send().await.unwrap();
    assert!(result.status().is_success());
    assert_eq!("ok.", result.text().await.unwrap());
}

#[tokio::test]
async fn env_missing_file() {
    assert!(init_fx_server().await.get("/test/env/missing-file").send().await.unwrap().status().is_success());
}

#[tokio::test]
async fn kv_simple() {
    let client = init_fx_server().await;

    let result = client.get("/test/kv/simple").send().await.unwrap();
    assert!(result.status().is_success());
    assert_eq!("ok.", result.text().await.unwrap());
}

#[tokio::test]
async fn kv_distributed_lock() {
    let client = init_fx_server().await;

    let (result1, result2) = join!(
        client.get("/test/kv/distributed-lock").send(),
        client.get("/test/kv/distributed-lock").send(),
    );
    let result1 = result1.unwrap();
    let result2 = result2.unwrap();

    assert!(result1.status().is_success());
    assert!(result2.status().is_success());

    let result1 = result1.text().await.unwrap();
    let result2 = result2.text().await.unwrap();

    assert!((result1 == "ok.\n" && result2 == "already locked.\n") || (result2 == "ok.\n" && result1 == "already locked.\n"));
}

#[tokio::test]
async fn kv_pubsub() {
    let client = init_fx_server().await;

    let (result, _, _, _) = join!(
        client.get("/test/kv/pubsub/subscribe").send(),
        async {
            sleep(Duration::from_millis(100)).await;
            client.post("/test/kv/pubsub/publish").json(&serde_json::json!({"value": 42})).send().await.unwrap();
        },
        async {
            sleep(Duration::from_millis(100)).await;
            client.post("/test/kv/pubsub/publish").json(&serde_json::json!({"value": 43})).send().await.unwrap();
        },
        async {
            sleep(Duration::from_millis(100)).await;
            client.post("/test/kv/pubsub/publish").json(&serde_json::json!({"value": 44})).send().await.unwrap();
        },
    );
    let result = result.unwrap();

    assert!(result.status().is_success(), "status = {}", result.status().as_u16());
    assert_eq!("result: 129", result.text().await.unwrap());
}

#[tokio::test]
async fn kv_invalid_request_returns_bad_request() {
    let client = init_fx_server().await;

    assert_eq!(200, client.get("/test/kv/invalid-request/get").send().await.unwrap().status().as_u16());
    assert_eq!(200, client.get("/test/kv/invalid-request/set").send().await.unwrap().status().as_u16());
    assert_eq!(200, client.get("/test/kv/invalid-request/publish").send().await.unwrap().status().as_u16());
    assert_eq!(200, client.get("/test/kv/invalid-request/delex_ifeq").send().await.unwrap().status().as_u16());
    assert_eq!(200, client.get("/test/kv/invalid-request/subscribe").send().await.unwrap().status().as_u16());
}

#[tokio::test]
async fn task_background() {
    let client = init_fx_server().await;

    // before task is started, kv key does not exist
    let status = client.get("/test/tasks/background/status").send().await.unwrap();
    assert!(status.status().as_u16() == 404);

    // start task
    let task = client.post("/test/tasks/background/start").send().await.unwrap();
    assert!(task.status().is_success());

    // after task is started, kv key does not exist immediately
    let status = client.get("/test/tasks/background/status").send().await.unwrap();
    assert!(status.status().as_u16() == 404);

    // but after some time, it should be present
    sleep(Duration::from_secs(2)).await;
    let status = client.get("/test/tasks/background/status").send().await.unwrap();
    assert!(status.status().is_success());
}

#[tokio::test]
async fn test_limits_memory() {
    let client = init_fx_server().await;

    let result = client.get("/test/limits/memory").header("Host", "limit-memory.fx.local").send().await.unwrap();
    assert!(result.status().is_server_error());
    assert_eq!("function panicked while handling request.\n", result.text().await.unwrap());
}

#[tokio::test]
async fn test_limits_host_memory() {
    let client = init_fx_server().await;

    let result = client.get("/test/limits/host-memory").header("Host", "host-memory-limit.fx.local").send().await.unwrap();
    let status = result.status();
    let body = result.text().await.unwrap();
    assert!(status.is_success(), "expected host memory limit error to be handled gracefully, got {status}: {body}");
    assert_eq!("ok", body);
}

#[tokio::test]
async fn metrics_registration_counts_towards_memory_limit() {
    let client = init_fx_server().await;

    let result = client.get("/test/metrics/memory-limit").header("Host", "metrics-memory-limit.fx.local").send().await.unwrap();
    let status = result.status();
    let body = result.text().await.unwrap();
    assert!(status.is_success(), "expected metrics memory limit check to succeed, got {status}: {body}");
    assert_eq!("ok", body);
}

#[tokio::test]
async fn test_limits_wasm_table_memory() {
    let client = init_fx_server().await;

    for host in ["table-single.fx.local", "table-multi.fx.local", "table-shared.fx.local"] {
        let response = client.get("/").header("Host", host).send().await.unwrap();
        assert_eq!(502, response.status().as_u16());
        assert_eq!(
            "function returned incorrect response.\n",
            response.text().await.unwrap(),
            "{host} unexpectedly allowed table/memory growth past limit"
        );
    }

    let response = client.get("/").header("Host", "table-too-many.fx.local").send().await.unwrap();
    assert_eq!(200, response.status().as_u16());
    assert_eq!("hello fx!", response.text().await.unwrap());
}

#[tokio::test]
async fn preemption() {
    let test_port = 8081;
    let introspection_port = 9000;

    // using separate server instance to avoid affecting other tests
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig {
            port: ServerPort { value: test_port },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: Some(SqlConfig {
            path: "/tmp/fx/sql".parse().unwrap(),
            ..Default::default()
        }),
        blob: Some(BlobConfig {
            path: "/tmp/fx/blob".parse().unwrap(),
        }),
        kv: None,
        management: Some(ManagementConfig {
            function_invocations_log_enabled: Some(true),
        }),
        logger: None,
        introspection: Some(IntrospectionConfig {
            enabled: false,
            port: introspection_port,
        }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
    ).await.unwrap();

    server.deploy_function(
        FunctionId::new("other-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(Some("other-app.fx.local".to_owned()))
    ).await.unwrap();
    server.deploy_function(
        FunctionId::new("other-app2"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(Some("other-app2.fx.local".to_owned()))
    ).await.unwrap();

    let client = TestClient::new(format!("http://localhost:{test_port}"), format!("http://localhost:{introspection_port}"));

    async fn make_slow_request(client: &TestClient) -> Duration {
        let started_at = Instant::now();
        let result = client.get("/test/limits/cpu-preemption").send().await.unwrap();

        if !result.status().is_success() {
            panic!( "/cpu-preemption request failed, got response: {:?}", result.text().await.unwrap());
        }

        assert!((Instant::now() - started_at).as_millis() > 200, "slow request should be slow enough to test cpu preemption");
        Instant::now() - started_at
    }

    async fn make_fast_request(client: &TestClient) -> Duration {
        sleep(Duration::from_millis(100)).await;
        let started_at = Instant::now();
        let result = client.get("/").header("Host", "other-app.fx.local").send().await.unwrap();
        assert!(result.status().is_success());
        Instant::now() - started_at
    }

    let normal_fast = make_fast_request(&client).await;

    let (slow1, fast1, fast2, fast3) = join!(
        make_slow_request(&client),
        make_fast_request(&client),
        make_fast_request(&client),
        make_fast_request(&client),
    );

    // verify that slow requests are in fact slow
    assert!(slow1.as_millis() >= 200);

    // verify that fast requests are consistently fast even though runtime is busy with slow requests
    assert!(fast1.as_millis() <= 25, "fast request1 took {} ms, while normal is {}ms", fast1.as_millis(), normal_fast.as_millis());
    assert!(fast2.as_millis() <= 25, "fast request2 took {} ms, while normal is {}ms", fast2.as_millis(), normal_fast.as_millis());
    assert!(fast3.as_millis() <= 25, "fast request3 took {} ms, while normal is {}ms", fast3.as_millis(), normal_fast.as_millis());
}

#[tokio::test]
async fn introspection_metrics_function_invoked() {
    let client = init_fx_server().await;

    let metrics = client.introspection_get("/metrics").send().await.unwrap().text().await.unwrap();
    let line = metrics.lines().find(|l| l.starts_with("function_invoked ")).unwrap();

    let value: u64 = line.strip_prefix("function_invoked ").unwrap().parse().unwrap();
    assert!(value >= 1, "function_invoked counter should be at least 1, but is {value}");
}

#[tokio::test]
async fn introspection_functions_table() {
    let _client = init_fx_server().await;

    let response = reqwest::Client::new()
        .get("http://localhost:9000/introspection")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let html = response.text().await.unwrap();

    assert!(html.contains("test-app"), "introspection page should contain test-app");
    assert!(html.contains("test-app-rpc"), "introspection page should contain test-app-rpc");

    // verify cron section shows real tasks
    assert!(html.contains("test-cron-job"), "introspection page should show cron task");
    assert!(html.contains("test-cron-job-custom-endpoint"), "introspection page should show custom endpoint cron task");
}

#[tokio::test]
async fn introspection_cron_running_state() {
    let _client = init_fx_server().await;

    let client = reqwest::Client::new();
    let mut found_running = false;
    for _ in 0..100 {
        let response = client
            .get("http://localhost:9000/introspection")
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let html = response.text().await.unwrap();

        let slow_cron_row = html.split("<tr>")
            .find(|row| row.contains("<td>slow-cron</td>"));
        if let Some(row) = slow_cron_row {
            if row.contains(r#"<span class="status running">running</span>"#) {
                found_running = true;
                break;
            }
        }

        sleep(Duration::from_millis(100)).await;
    }

    assert!(found_running, "slow-cron row should show 'running' state");
}

#[tokio::test]
async fn introspection_has_a_page_per_function() {
    let client = init_fx_server().await;

    let body = client.introspection_get("/functions/test-app").send().await.unwrap().text().await.unwrap();
    let document = scraper::Html::parse_document(&body);

    let title = scraper::Selector::parse("h1").unwrap();
    let heading = document.select(&title).next().expect("expected a heading on the function page");
    assert_eq!(heading.text().collect::<String>(), "function: test-app");

    let body = client.introspection_get("/introspection").send().await.unwrap().text().await.unwrap();
    let document = scraper::Html::parse_document(&body);

    let function_link = scraper::Selector::parse(r#"a[href="/functions/test-app"]"#).unwrap();
    assert!(document.select(&function_link).next().is_some(), "expected the functions table to link to the function page: {body}");
}

#[tokio::test]
async fn introspection_lists_in_flight_requests() {
    let client = init_fx_server().await;
    let request_id = "introspection_lists_in_flight_requests";

    let body = client.introspection_get("/fragments/functions/test-app/requests").send().await.unwrap().text().await.unwrap();
    assert!(!body.contains(request_id), "expected the request to not be listed before it is issued: {body}");

    let slow = tokio::spawn({
        let request = client.get("/test/sleep").header("x-request-id", request_id).send();
        async move { request.await.unwrap().text().await.unwrap() }
    });

    sleep(Duration::from_millis(100)).await;

    let body = client.introspection_get("/fragments/functions/test-app/requests").send().await.unwrap().text().await.unwrap();
    assert!(body.contains(request_id), "expected the in flight request to be listed: {body}");

    let body = slow.await.unwrap();
    assert!(!body.is_empty(), "expected the slow response to produce data");

    sleep(Duration::from_millis(100)).await;

    let body = client.introspection_get("/fragments/functions/test-app/requests").send().await.unwrap().text().await.unwrap();
    assert!(!body.contains(request_id), "expected the finished request to be removed: {body}");
}

#[tokio::test]
async fn introspection_keeps_streaming_requests_while_the_body_is_sent() {
    let client = init_fx_server().await;
    let request_id = "introspection_keeps_streaming_requests_while_the_body_is_sent";

    let response = client.get("/test/stream/sse").header("x-request-id", request_id).send().await.unwrap();
    assert!(response.status().is_success());

    let body = client.introspection_get("/fragments/functions/test-app/requests").send().await.unwrap().text().await.unwrap();
    assert!(body.contains(request_id), "expected the streaming request to still be listed while its body is being sent: {body}");

    let body = response.text().await.unwrap();
    assert!(!body.is_empty());

    sleep(Duration::from_millis(100)).await;

    let body = client.introspection_get("/fragments/functions/test-app/requests").send().await.unwrap().text().await.unwrap();
    assert!(!body.contains(request_id), "expected the request to be removed once its body was sent: {body}");
}

#[tokio::test]
async fn introspection_reports_internal_sql_requests() {
    let client = init_fx_server().await;

    let write = tokio::spawn({
        let request = client.get("/test/sql/slow").header("Host", "sql-introspection.fx.local").send();
        async move { request.await.unwrap().text().await.unwrap() }
    });

    sleep(Duration::from_millis(200)).await;

    let body = client.introspection_get("/fragments/functions/test-app-sql-introspection/network").send().await.unwrap().text().await.unwrap();
    assert!(body.contains("sql.fx.internal"), "expected the running sql request to be listed as outgoing: {body}");

    let body = client.introspection_get("/fragments/functions/test-app-sql-introspection/requests").send().await.unwrap().text().await.unwrap();
    assert!(body.contains("poll "), "expected the request to report its poll call state: {body}");

    let body = write.await.unwrap();
    assert!(body.contains("ok"), "expected the sql request to succeed: {body}");

    sleep(Duration::from_millis(200)).await;

    let body = client.introspection_get("/fragments/functions/test-app-sql-introspection/network").send().await.unwrap().text().await.unwrap();
    assert!(!body.contains("sql.fx.internal"), "expected the finished sql request to be removed from outgoing: {body}");
}

#[tokio::test]
async fn introspection_keeps_outgoing_requests_while_the_body_is_streamed() {
    let client = init_fx_server().await;
    let url = "fxruntime.com/test/stream/4";

    let response = client.get("/test/fetch/stream/4").send().await.unwrap();
    assert!(response.status().is_success());

    sleep(Duration::from_millis(300)).await;

    let body = client.introspection_get("/fragments/functions/test-app/network").send().await.unwrap().text().await.unwrap();
    assert!(body.contains(url), "expected the outgoing request to still be listed while its body is being streamed: {body}");

    let body = client.introspection_get("/fragments/functions/test-app/requests").send().await.unwrap().text().await.unwrap();
    assert!(body.contains(&format!("fetch https://{url}")), "expected the request to report that it was woken by its fetch: {body}");

    let body = response.text().await.unwrap();
    assert!(!body.is_empty(), "expected the streamed response to produce data");

    sleep(Duration::from_millis(100)).await;

    let body = client.introspection_get("/fragments/functions/test-app/network").send().await.unwrap().text().await.unwrap();
    assert!(!body.contains(url), "expected the outgoing request to be removed once its body was streamed: {body}");
}

#[tokio::test]
async fn introspection_lists_outgoing_requests() {
    let client = init_fx_server().await;
    let url = "fxruntime.com/test/delay/3";

    let body = client.introspection_get("/fragments/functions/test-app/network").send().await.unwrap().text().await.unwrap();
    assert!(!body.contains(url), "expected the outgoing request to not be listed before it is issued: {body}");

    let slow = tokio::spawn({
        let request = client.get("/test/fetch/delay/3").send();
        async move { request.await.unwrap().text().await.unwrap() }
    });

    sleep(Duration::from_millis(300)).await;

    let body = client.introspection_get("/fragments/functions/test-app/network").send().await.unwrap().text().await.unwrap();
    assert!(body.contains(url), "expected the running outgoing request to be listed: {body}");

    let body = slow.await.unwrap();
    assert!(!body.is_empty());

    sleep(Duration::from_millis(100)).await;

    let body = client.introspection_get("/fragments/functions/test-app/network").send().await.unwrap().text().await.unwrap();
    assert!(!body.contains(url), "expected the finished outgoing request to be removed: {body}");
}

#[tokio::test]
async fn sql_migrations_should_not_hang_under_concurrent_load() {
    let client = init_fx_server().await;

    let response = client.get("/test/sql/migrations-batch").send().await.unwrap();
    assert!(response.status().is_success(), "warmup failed: {:?}", response.status());
    let _ = response.text().await;

    const CONCURRENCY: usize = 32;

    for round in 0..4 {
        let deadline = Instant::now() + Duration::from_secs(5);
        let failures = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let client_ref = &client;

        let mut tasks: Vec<futures::future::LocalBoxFuture<'_, u64>> = Vec::new();
        for _ in 0..CONCURRENCY {
            let failures = failures.clone();
            tasks.push(async move {
                let mut count = 0u64;
                while Instant::now() < deadline {
                    let started_at = Instant::now();
                    match client_ref.get("/test/sql/migrations-batch").timeout(Duration::from_secs(5)).send().await {
                        Ok(response) if response.status().is_success() => {},
                        other => failures.borrow_mut().push(format!("status={:?} after {:?}", other.map(|v| v.status()), started_at.elapsed())),
                    }
                    count += 1;
                }
                count
            }.boxed_local());
        }

        let _total: u64 = futures::stream::iter(tasks)
            .buffer_unordered(CONCURRENCY)
            .fold(0u64, |acc, v| async move { acc + v })
            .await;

        assert!(
            failures.borrow().is_empty(),
            "round {round}: {} requests hung; first failures: {:?}",
            failures.borrow().len(),
            failures.borrow().iter().take(3).collect::<Vec<_>>()
        );
    }
}

#[tokio::test]
async fn requests_wait_for_the_first_definitions_scan_instead_of_failing() {
    let functions_directory = std::path::Path::new("/tmp/fx/startup-race/functions");

    let _ = fs::remove_dir_all(functions_directory);
    fs::create_dir_all(functions_directory).unwrap();

    for index in 0..3 {
        fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app.wasm", functions_directory.join(format!("slow-{index}.wasm"))).unwrap();
        fs::write(functions_directory.join(format!("slow-{index}.fx.yaml")), "triggers:\n  http:\n  - handler: 'http'\n").unwrap();
    }

    let _server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx/startup-race/fx.yaml".into()),
        server: HttpServerConfig {
            port: ServerPort { value: 8082 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9002 }),
    }).start().unwrap();

    let client = reqwest::Client::new();

    let response = loop {
        match client.get("http://127.0.0.1:8082/").send().await {
            Ok(response) => break response,
            Err(_) => sleep(Duration::from_millis(1)).await,
        }
    };

    assert_eq!(200, response.status().as_u16(), "expected the request to wait for the definitions instead of failing, got {:?}", response.text().await.unwrap());
    assert_eq!("hello fx!", response.text().await.unwrap());
}

#[tokio::test]
async fn updating_only_wasm_file_reloads_function() {
    let base_dir = std::path::Path::new("/tmp/fx/wasm-reload");
    let functions_dir = base_dir.join("functions");

    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&functions_dir).unwrap();

    fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app.wasm", functions_dir.join("app.wasm")).unwrap();
    fs::write(functions_dir.join("app.fx.yaml"), "triggers:\n  http:\n  - {}\n").unwrap();

    let _server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8090 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9010 }),
    }).start().unwrap();

    let client = reqwest::Client::new();

    let mut response = None;
    for _ in 0..500 {
        if let Ok(v) = client.get("http://127.0.0.1:8090/").send().await {
            response = Some(v);
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let response = response.expect("server did not start listening on port 8090");
    assert_eq!(200, response.status().as_u16());
    assert_eq!("hello fx!", response.text().await.unwrap());

    sleep(Duration::from_millis(200)).await;

    let staged_wasm = base_dir.join("app.wasm.new");
    fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app_rpc.wasm", &staged_wasm).unwrap();
    fs::rename(&staged_wasm, functions_dir.join("app.wasm")).unwrap();

    let mut body = String::new();
    for _ in 0..50 {
        sleep(Duration::from_millis(100)).await;
        body = client.get("http://127.0.0.1:8090/").send().await.unwrap().text().await.unwrap();
        if body == "hello from other function!" {
            break;
        }
    }

    assert_eq!("hello from other function!", body, "function did not reload after updating only its .wasm file");
}

#[tokio::test]
async fn deleting_definition_removes_function() {
    let base_dir = std::path::Path::new("/tmp/fx/hot-delete");
    let functions_dir = base_dir.join("functions");

    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&functions_dir).unwrap();

    fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app.wasm", functions_dir.join("app.wasm")).unwrap();
    fs::write(functions_dir.join("app.fx.yaml"), "triggers:\n  http:\n  - {}\n").unwrap();

    let _server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8091 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9011 }),
    }).start().unwrap();

    let client = reqwest::Client::new();

    let mut response = None;
    for _ in 0..500 {
        if let Ok(v) = client.get("http://127.0.0.1:8091/").send().await {
            response = Some(v);
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let response = response.expect("server did not start listening on port 8091");
    assert_eq!(200, response.status().as_u16());
    assert_eq!("hello fx!", response.text().await.unwrap());

    sleep(Duration::from_millis(200)).await;

    fs::remove_file(functions_dir.join("app.fx.yaml")).unwrap();

    let mut status = 0;
    for _ in 0..30 {
        sleep(Duration::from_millis(100)).await;
        status = client.get("http://127.0.0.1:8091/").send().await.unwrap().status().as_u16();
        if status == 502 {
            break;
        }
    }

    assert_eq!(502, status, "deleted function is still serving requests");
}

#[tokio::test]
async fn invalid_cron_schedule_does_not_crash_monitor() {
    let base_dir = std::path::Path::new("/tmp/fx/invalid-cron");
    let functions_dir = base_dir.join("functions");

    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&functions_dir).unwrap();

    fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app.wasm", functions_dir.join("bad.wasm")).unwrap();
    fs::write(functions_dir.join("bad.fx.yaml"), "triggers:\n  cron:\n  - id: broken\n    schedule: 'not a valid cron'\n").unwrap();

    let _server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8092 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9012 }),
    }).start().unwrap();

    let client = reqwest::Client::new();

    for _ in 0..500 {
        if client.get("http://127.0.0.1:8092/").send().await.is_ok() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    sleep(Duration::from_millis(200)).await;

    fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app.wasm", functions_dir.join("good.wasm")).unwrap();
    fs::write(functions_dir.join("good.fx.yaml"), "triggers:\n  http:\n  - {}\n").unwrap();

    let mut status = 0;
    let mut body = String::new();
    for _ in 0..30 {
        sleep(Duration::from_millis(100)).await;
        if let Ok(response) = client.get("http://127.0.0.1:8092/").send().await {
            status = response.status().as_u16();
            body = response.text().await.unwrap();
            if status == 200 {
                break;
            }
        }
    }

    assert_eq!(200, status, "monitor crashed on invalid cron schedule and failed to load subsequent valid function, body: {body:?}");
    assert_eq!("hello fx!", body);
}

#[tokio::test]
async fn client_disconnect_cancels_the_outgoing_fetch() {
    let client = init_fx_server().await;

    let response = client.get("/test/fetch/stream-forwarded/10").header("Host", "fetch-introspection.fx.local").send().await.unwrap();
    assert!(response.status().is_success(), "streaming request failed: {}", response.status());

    let mut stream = response.bytes_stream();
    let first_chunk = stream.next().await.expect("expected the first chunk").unwrap();
    assert!(!first_chunk.is_empty(), "expected the first chunk to have data");

    drop(stream);

    let mut cancelled = false;
    for _ in 0..100 {
        let body = client.introspection_get("/fragments/functions/test-app-fetch-introspection/network").send().await.unwrap().text().await.unwrap();

        if !body.contains("fxruntime.com") {
            cancelled = true;
            break;
        }

        sleep(Duration::from_millis(20)).await;
    }

    assert!(cancelled, "expected the outgoing fetch to be cancelled after the client disconnected");
}

#[tokio::test]
async fn client_disconnect_before_response_cancels_the_outgoing_fetch() {
    let client = init_fx_server().await;
    let request_id = "client_disconnect_before_response_cancels_the_outgoing_fetch";
    let url = "fxruntime.com/test/delay/10";

    let request = tokio::spawn({
        let request = client.get("/test/fetch/delay/10")
            .header("x-request-id", request_id)
            .send();
        async move { let _ = request.await; }
    });

    let mut started = false;
    for _ in 0..100 {
        let body = client.introspection_get("/fragments/functions/test-app/network").send().await.unwrap().text().await.unwrap();
        if body.contains(url) {
            started = true;
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert!(started, "expected the outgoing fetch to start");

    request.abort();
    let _ = request.await;

    let mut cancelled = false;
    let mut last_network = String::new();
    let mut last_requests = String::new();
    for _ in 0..100 {
        last_network = client.introspection_get("/fragments/functions/test-app/network").send().await.unwrap().text().await.unwrap();
        last_requests = client.introspection_get("/fragments/functions/test-app/requests").send().await.unwrap().text().await.unwrap();

        if !last_network.contains(url) && !last_requests.contains(request_id) {
            cancelled = true;
            break;
        }

        sleep(Duration::from_millis(20)).await;
    }

    assert!(
        cancelled,
        "expected the outgoing fetch and in-flight request to be cancelled after client disconnect\nnetwork:\n{last_network}\nrequests:\n{last_requests}"
    );
}

#[tokio::test]
async fn concurrent_requests_on_one_instance_are_not_serialized() {
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig { port: ServerPort { value: 8085 }, ..Default::default() },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9005 }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
    ).await.unwrap();

    let started_at = Instant::now();

    let requests = (0..4).map(|_| async {
        let response = reqwest::Client::new().get("http://127.0.0.1:8085/test/sleep").send().await.unwrap();

        response.status().as_u16()
    });

    for status in futures::future::join_all(requests).await {
        assert_eq!(200, status, "every concurrent request on the single instance should complete");
    }

    assert!(started_at.elapsed() < Duration::from_secs(6), "4 requests sleeping 3s on one instance took {:?}, which means they were serialized", started_at.elapsed());
}

#[tokio::test]
async fn completed_background_tasks_do_not_leak_memory() {
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig { port: ServerPort { value: 8086 }, ..Default::default() },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9006 }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
            .with_limits(LimitsConfig::new().with_memory_bytes(16 * 1024 * 1024))
    ).await.unwrap();

    let client = reqwest::Client::new();
    for i in 0..200 {
        let response = client.post("http://127.0.0.1:8086/test/tasks/background/complete").send().await.unwrap();
        assert_eq!(200, response.status().as_u16(), "request {i} failed (likely OOM from leaked background tasks): {:?}", response.text().await.unwrap());
    }
}

#[tokio::test]
async fn http_responses_do_not_leak_memory() {
    let client = init_fx_server().await;

    for i in 0..1100 {
        let response = client
            .get("/test/http/large-response-header")
            .header("Host", "memory-leak.fx.local")
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let body = response.text().await.unwrap();
        assert_eq!(200, status, "request {i} failed (likely OOM from leaked response bytes): {body:?}");
        assert_eq!("ok", body);
    }
}

#[tokio::test]
async fn busy_function_body_drop_does_not_block_worker_for_other_functions() {
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig { port: ServerPort { value: 8087 }, ..Default::default() },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9007 }),
    }).start().unwrap();

    let wasm = fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap();
    server.deploy_function(
        FunctionId::new("slow-app"),
        FunctionConfig::new("/tmp/fx/functions/slow-app.fx.yaml".into())
            .with_code_inline(wasm.clone())
            .with_trigger_http(None)
    ).await.unwrap();
    server.deploy_function(
        FunctionId::new("fast-app"),
        FunctionConfig::new("/tmp/fx/functions/fast-app.fx.yaml".into())
            .with_code_inline(wasm)
            .with_trigger_http(Some("fast-app.fx.local".to_owned()))
    ).await.unwrap();

    let mut stream = reqwest::Client::new()
        .get("http://127.0.0.1:8087/test/stream/sse")
        .send()
        .await
        .unwrap()
        .bytes_stream();
    stream.next().await.expect("expected first sse chunk").unwrap();

    let slow_started = Instant::now();
    let slow = tokio::spawn(async {
        reqwest::Client::new()
            .get("http://127.0.0.1:8087/test/limits/cpu-preemption")
            .send()
            .await
            .unwrap()
    });

    sleep(Duration::from_millis(50)).await;
    drop(stream);
    sleep(Duration::from_millis(20)).await;

    let fast_started = Instant::now();
    let fast = reqwest::Client::new()
        .get("http://127.0.0.1:8087/")
        .header("Host", "fast-app.fx.local")
        .send()
        .await
        .unwrap();
    let fast_elapsed = fast_started.elapsed();
    assert_eq!(200, fast.status().as_u16());
    assert_eq!("hello fx!", fast.text().await.unwrap());

    let slow_response = slow.await.unwrap();
    let slow_elapsed = slow_started.elapsed();
    assert_eq!(200, slow_response.status().as_u16());
    assert!(slow_elapsed >= Duration::from_millis(200), "expected cpu-preemption request to be slow, took {slow_elapsed:?}");

    assert!(
        fast_elapsed < Duration::from_millis(100),
        "fast-app request took {fast_elapsed:?} (while slow-app took {slow_elapsed:?}): worker accept loop was blocked by slow-app's body drop"
    );
}

#[tokio::test]
async fn client_disconnect_mid_execution_does_not_corrupt_instance() {
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig { port: ServerPort { value: 8088 }, ..Default::default() },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9008 }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
    ).await.unwrap();

    let in_flight = tokio::spawn(async {
        reqwest::Client::new()
            .get("http://127.0.0.1:8088/test/sleep")
            .send()
            .await
            .unwrap()
    });
    sleep(Duration::from_millis(20)).await;

    let request = tokio::spawn(async {
        let _ = reqwest::Client::new()
            .get("http://127.0.0.1:8088/test/limits/cpu-with-lock")
            .send()
            .await;
    });

    sleep(Duration::from_millis(50)).await;
    request.abort();
    let _ = request.await;
    sleep(Duration::from_millis(50)).await;

    let response = reqwest::Client::new()
        .get("http://127.0.0.1:8088/test/limits/cpu-with-lock")
        .send()
        .await
        .unwrap();
    assert_eq!(200, response.status().as_u16(), "instance was corrupted by earlier mid-execution disconnect: {:?}", response.text().await.unwrap());

    let in_flight_response = in_flight.await.unwrap();
    assert_eq!(200, in_flight_response.status().as_u16(), "concurrent in-flight request failed after another client disconnected: {:?}", in_flight_response.text().await.unwrap());
}

#[tokio::test]
async fn streaming_request_body_does_not_hang() {
    let client = init_fx_server().await;

    const CHUNKS: usize = 2000;
    const CHUNK_SIZE: usize = 512;

    let requests = (0..16).map(|worker| {
        let client = &client;
        async move {
            for round in 0..5 {
                let body = futures::stream::iter((0..CHUNKS).map(|_| {
                    Ok::<_, std::io::Error>(bytes::Bytes::from_static(&[b'a'; CHUNK_SIZE]))
                }));

                let response = client
                    .post("/test/http/body")
                    .body(reqwest::Body::wrap_stream(body))
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await
                    .unwrap_or_else(|err| panic!("worker {worker} round {round} failed: {err:?}"));

                assert_eq!(200, response.status().as_u16());
                assert_eq!(CHUNKS * CHUNK_SIZE, response.text().await.unwrap().len());
            }
        }
    });

    futures::future::join_all(requests).await;
}


#[tokio::test]
async fn broken_syscalls_out_of_bounds_poll_result_does_not_panic_runtime() {
    let client = init_fx_server().await;

    let response = client.get("/").header("Host", "broken-syscalls.fx.local").timeout(Duration::from_secs(10)).send().await
        .expect("runtime should not panic on broken guest syscall results");

    assert_eq!(502, response.status().as_u16(), "expected a 502 error response, got {}", response.status());
}

#[tokio::test]
async fn invalid_metric_id_does_not_panic_worker() {
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig { port: ServerPort { value: 8089 }, ..Default::default() },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9009 }),
    }).start().unwrap();

    let wasm = fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap();
    server.deploy_function(
        FunctionId::new("bad-metrics-app"),
        FunctionConfig::new("/tmp/fx/functions/bad-metrics-app.fx.yaml".into())
            .with_code_inline(wasm.clone())
            .with_trigger_http(None)
    ).await.unwrap();
    server.deploy_function(
        FunctionId::new("healthy-app"),
        FunctionConfig::new("/tmp/fx/functions/healthy-app.fx.yaml".into())
            .with_code_inline(wasm)
            .with_trigger_http(Some("healthy.fx.local".to_owned()))
    ).await.unwrap();

    let response = reqwest::Client::new()
        .get("http://127.0.0.1:8089/test/metrics/invalid-id")
        .send()
        .await
        .unwrap();
    assert_eq!(200, response.status().as_u16());

    sleep(Duration::from_millis(2500)).await;

    let response = reqwest::Client::new()
        .get("http://127.0.0.1:8089/")
        .header("Host", "healthy.fx.local")
        .send()
        .await
        .expect("worker thread should still be alive after metrics flush");
    assert_eq!(200, response.status().as_u16());
    assert_eq!("hello fx!", response.text().await.unwrap());
}

#[tokio::test]
async fn graceful_shutdown_stops_server_and_releases_ports() {
    let base_dir = std::path::Path::new("/tmp/fx/graceful-shutdown");
    let functions_dir = base_dir.join("functions");

    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&functions_dir).unwrap();

    fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app.wasm", functions_dir.join("app.wasm")).unwrap();
    fs::write(functions_dir.join("app.fx.yaml"), "triggers:\n  http:\n  - {}\n").unwrap();

    let server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8093 },
            ..Default::default()
        },
        workers: Some(2),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: true, port: 9013 }),
    }).start().unwrap();

    let client = reqwest::Client::new();

    let mut response = None;
    for _ in 0..500 {
        if let Ok(v) = client.get("http://127.0.0.1:8093/").send().await {
            response = Some(v);
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let response = response.expect("server did not start listening on port 8093");
    assert_eq!(200, response.status().as_u16());
    assert_eq!("hello fx!", response.text().await.unwrap());

    let mut introspection = None;
    for _ in 0..500 {
        if let Ok(v) = client.get("http://127.0.0.1:9013/metrics").send().await {
            introspection = Some(v);
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let introspection = introspection.expect("introspection server did not start listening on port 9013");
    assert_eq!(200, introspection.status().as_u16());
    assert!(!introspection.text().await.unwrap().is_empty());

    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || server.shutdown()),
    )
        .await
        .expect("server shutdown timed out")
        .unwrap();

    assert!(std::net::TcpListener::bind("0.0.0.0:8093").is_ok(), "http port 8093 is still bound after shutdown");
    assert!(std::net::TcpListener::bind("0.0.0.0:9013").is_ok(), "introspection port 9013 is still bound after shutdown");

    drop(client);
}

#[tokio::test]
async fn graceful_shutdown_waits_for_in_flight_requests() {
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig {
            port: ServerPort { value: 8094 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9014 }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
    ).await.unwrap();

    let ready = reqwest::Client::new()
        .get("http://127.0.0.1:8094/")
        .send()
        .await
        .unwrap();
    assert_eq!(200, ready.status().as_u16());
    assert_eq!("hello fx!", ready.text().await.unwrap());

    let in_flight = tokio::spawn(async {
        reqwest::Client::new()
            .get("http://127.0.0.1:8094/test/sleep")
            .send()
            .await
            .unwrap()
    });

    sleep(Duration::from_millis(300)).await;

    let shutdown_started = Instant::now();
    let shutdown = tokio::task::spawn_blocking(move || server.shutdown());

    sleep(Duration::from_millis(100)).await;
    let new_request = reqwest::Client::new()
        .get("http://127.0.0.1:8094/")
        .send()
        .await;
    assert!(new_request.is_err(), "server should stop accepting new connections once shutdown begins");

    let in_flight_response = in_flight.await.unwrap();
    assert_eq!(200, in_flight_response.status().as_u16());
    assert_eq!("slept for a few seconds", in_flight_response.text().await.unwrap());

    tokio::time::timeout(Duration::from_secs(10), shutdown)
        .await
        .expect("server shutdown timed out")
        .unwrap();
    assert!(
        shutdown_started.elapsed() >= Duration::from_secs(2),
        "shutdown returned after {:?}, before the 3s in-flight request could complete",
        shutdown_started.elapsed()
    );
}

#[tokio::test]
async fn redeploy_cleans_up_old_deployment() {
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let (closed_tx, mut closed_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        let (mut stream, _) = upstream.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok").await.unwrap();
        stream.flush().await.unwrap();
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = closed_tx.send(());
    });

    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig {
            port: ServerPort { value: 8095 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9015 }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
            .with_network(NetworkConfig::new().with_allow(vec!["127.0.0.1/32".to_owned()]))
    ).await.unwrap();

    let response = reqwest::Client::new()
        .get("http://127.0.0.1:8095/test/fetch/url")
        .header("x-target-url", format!("http://127.0.0.1:{upstream_port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(200, response.status().as_u16());
    assert_eq!("ok", response.text().await.unwrap());

    let in_flight = tokio::spawn(async {
        reqwest::Client::new()
            .get("http://127.0.0.1:8095/test/sleep")
            .send()
            .await
            .unwrap()
    });
    sleep(Duration::from_millis(300)).await;

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app_rpc.wasm").unwrap())
            .with_trigger_http(None)
    ).await.unwrap();

    let v2_response = reqwest::Client::new()
        .get("http://127.0.0.1:8095/")
        .send()
        .await
        .unwrap();
    assert_eq!(200, v2_response.status().as_u16());
    assert_eq!("hello from other function!", v2_response.text().await.unwrap());

    sleep(Duration::from_millis(200)).await;
    assert!(closed_rx.try_recv().is_err(), "old deployment should stay alive while an in-flight request is still using it");

    let in_flight_response = in_flight.await.unwrap();
    assert_eq!(200, in_flight_response.status().as_u16());
    assert_eq!("slept for a few seconds", in_flight_response.text().await.unwrap());

    tokio::time::timeout(Duration::from_secs(2), closed_rx)
        .await
        .expect("old deployment was leaked after redeploy and never dropped its pooled connection")
        .unwrap();
}

#[tokio::test]
async fn redeploying_function_replaces_cron_schedule() {
    let base_dir = std::path::Path::new("/tmp/fx/cron-redeploy");
    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(base_dir.join("sql")).unwrap();

    let server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8096 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: Some(SqlConfig {
            path: base_dir.join("sql"),
            ..Default::default()
        }),
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9016 }),
    }).start().unwrap();

    let wasm = fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new(base_dir.join("functions/test-app.fx.yaml"))
            .with_code_inline(wasm.clone())
            .with_trigger_http(None)
            .with_trigger_cron("job".to_owned(), "* * * * * *".to_owned())
            .with_binding_sql_config(SqlBindingConfig::new("cron-test".to_owned(), "cron-test".to_owned(), false))
    ).await.unwrap();

    let client = reqwest::Client::new();
    let mut initial_runs = 0u64;
    for _ in 0..50 {
        if let Ok(response) = client.get("http://127.0.0.1:8096/test/cron").send().await && response.status().is_success() {
            if let Ok(count) = response.text().await.unwrap().parse::<u64>() && count >= 1 {
                initial_runs = count;
                break;
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(initial_runs >= 1, "cron job never ran before redeploy");

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new(base_dir.join("functions/test-app.fx.yaml"))
            .with_code_inline(wasm)
            .with_trigger_http(None)
            .with_binding_sql_config(SqlBindingConfig::new("cron-test".to_owned(), "cron-test".to_owned(), false))
    ).await.unwrap();

    sleep(Duration::from_millis(300)).await;
    let count_after_redeploy: u64 = client
        .get("http://127.0.0.1:8096/test/cron")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
        .parse()
        .unwrap();

    sleep(Duration::from_millis(2500)).await;
    let count_later: u64 = client
        .get("http://127.0.0.1:8096/test/cron")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
        .parse()
        .unwrap();

    assert_eq!(
        count_after_redeploy,
        count_later,
        "cron job kept running after being removed on redeploy ({count_after_redeploy} -> {count_later})"
    );
}

#[tokio::test]
async fn deleting_definition_stops_cron_tasks() {
    let base_dir = std::path::Path::new("/tmp/fx/cron-delete");
    let functions_dir = base_dir.join("functions");

    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&functions_dir).unwrap();

    fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app.wasm", functions_dir.join("app.wasm")).unwrap();
    fs::write(
        functions_dir.join("app.fx.yaml"),
        "triggers:\n  http:\n  - {}\n  cron:\n  - id: job\n    schedule: '* * * * * *'\n    endpoint: '/'\n",
    ).unwrap();

    let _server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8097 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: true, port: 9017 }),
    }).start().unwrap();

    let client = reqwest::Client::new();
    let metric_prefix = "cron_task_iteration_delay_seconds{task=\"app::job\"} ";

    let mut ran = false;
    for _ in 0..50 {
        if let Ok(response) = client.get("http://127.0.0.1:9017/metrics").send().await && response.status().is_success() {
            let body = response.text().await.unwrap();
            if body.lines().any(|line| line.starts_with(metric_prefix)) {
                ran = true;
                break;
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert!(ran, "cron task never ran before definition was deleted");

    fs::remove_file(functions_dir.join("app.fx.yaml")).unwrap();

    let mut removed = false;
    for _ in 0..30 {
        sleep(Duration::from_millis(100)).await;
        if let Ok(response) = client.get("http://127.0.0.1:8097/").send().await && response.status().as_u16() == 502 {
            removed = true;
            break;
        }
    }
    assert!(removed, "deleted function was not removed");

    sleep(Duration::from_millis(300)).await;
    let metrics_before = client.get("http://127.0.0.1:9017/metrics").send().await.unwrap().text().await.unwrap();
    let value_before: f64 = metrics_before
        .lines()
        .find_map(|line| line.strip_prefix(metric_prefix))
        .unwrap()
        .parse()
        .unwrap();

    sleep(Duration::from_millis(2500)).await;
    let metrics_after = client.get("http://127.0.0.1:9017/metrics").send().await.unwrap().text().await.unwrap();
    let value_after: f64 = metrics_after
        .lines()
        .find_map(|line| line.strip_prefix(metric_prefix))
        .unwrap()
        .parse()
        .unwrap();

    assert_eq!(
        value_before,
        value_after,
        "cron task kept firing after function definition was deleted ({value_before} -> {value_after})"
    );
}

#[tokio::test]
async fn redeploying_function_closes_old_sql_connections() {
    let base_dir = std::path::Path::new("/tmp/fx/sql-redeploy-leak");
    let sql_dir = base_dir.join("sql");
    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&sql_dir).unwrap();

    let server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8098 },
            ..Default::default()
        },
        workers: Some(2),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: Some(SqlConfig {
            path: sql_dir.clone(),
            ..Default::default()
        }),
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9018 }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new(base_dir.join("functions/test-app.fx.yaml"))
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
            .with_binding_sql_config(SqlBindingConfig::new("app".to_owned(), "redeploy-old".to_owned(), false))
    ).await.unwrap();

    let client = reqwest::Client::new();
    let response = client.get("http://127.0.0.1:8098/test/sql/simple").send().await.unwrap();
    assert_eq!(200, response.status().as_u16());
    assert_eq!("52", response.text().await.unwrap());

    let db_path = sql_dir.join("redeploy-old.sqlite");
    assert!(is_sqlite_db_open(&db_path), "expected sqlite connection to be open");

    let slow1 = tokio::spawn(async {
        reqwest::Client::new().get("http://127.0.0.1:8098/test/sql/slow").send().await.unwrap()
    });
    let slow2 = tokio::spawn(async {
        reqwest::Client::new().get("http://127.0.0.1:8098/test/sql/slow").send().await.unwrap()
    });
    sleep(Duration::from_millis(100)).await;

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new(base_dir.join("functions/test-app.fx.yaml"))
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app_rpc.wasm").unwrap())
            .with_trigger_http(None)
    ).await.unwrap();

    let slow1_response = slow1.await.unwrap();
    assert_eq!(200, slow1_response.status().as_u16());
    assert_eq!("ok.\n", slow1_response.text().await.unwrap());

    let slow2_response = slow2.await.unwrap();
    assert_eq!(200, slow2_response.status().as_u16());
    assert_eq!("ok.\n", slow2_response.text().await.unwrap());

    let mut closed = false;
    for _ in 0..40 {
        if !is_sqlite_db_open(&db_path) {
            closed = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }

    assert!(closed, "old sqlite connections were leaked after redeploy ({db_path:?} still open)");
}

#[tokio::test]
async fn deleting_definition_closes_sql_connections() {
    let base_dir = std::path::Path::new("/tmp/fx/sql-delete-leak");
    let functions_dir = base_dir.join("functions");
    let sql_dir = base_dir.join("sql");

    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&functions_dir).unwrap();
    fs::create_dir_all(&sql_dir).unwrap();

    fs::copy("../target/wasm32-unknown-unknown/release/fx_test_app.wasm", functions_dir.join("app.wasm")).unwrap();
    fs::write(
        functions_dir.join("app.fx.yaml"),
        "triggers:\n  http:\n  - {}\nbindings:\n  sql:\n  - id: app\n    database_id: delete-old\n",
    ).unwrap();

    let _server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8099 },
            ..Default::default()
        },
        workers: Some(2),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: Some(SqlConfig {
            path: sql_dir.clone(),
            ..Default::default()
        }),
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9019 }),
    }).start().unwrap();

    let client = reqwest::Client::new();
    let mut response = None;
    for _ in 0..500 {
        if let Ok(v) = client.get("http://127.0.0.1:8099/test/sql/simple").send().await {
            response = Some(v);
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let response = response.expect("server did not start listening on port 8099");
    assert_eq!(200, response.status().as_u16());
    assert_eq!("52", response.text().await.unwrap());

    let db_path = sql_dir.join("delete-old.sqlite");
    assert!(is_sqlite_db_open(&db_path), "expected sqlite connection to be open");

    fs::remove_file(functions_dir.join("app.fx.yaml")).unwrap();

    let mut removed = false;
    for _ in 0..30 {
        sleep(Duration::from_millis(100)).await;
        if let Ok(response) = client.get("http://127.0.0.1:8099/").send().await && response.status().as_u16() == 502 {
            removed = true;
            break;
        }
    }
    assert!(removed, "deleted function was not removed");

    let mut closed = false;
    for _ in 0..40 {
        if !is_sqlite_db_open(&db_path) {
            closed = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }

    assert!(closed, "sqlite connections were leaked after deleting function definition ({db_path:?} still open)");
}

fn is_sqlite_db_open(path: &std::path::Path) -> bool {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row("pragma journal_mode = delete", [], |row| row.get::<_, String>(0))
        .map(|mode| mode != "delete")
        .unwrap_or(true)
}

#[tokio::test]
async fn unread_request_body_does_not_leak_http_bodies() {
    let client = init_fx_server().await;

    for _ in 0..20 {
        let response = client
            .get("/test/http/header-get-simple")
            .header("Host", "unread-body.fx.local")
            .header("x-test-header", "hello")
            .send()
            .await
            .unwrap();
        assert_eq!(200, response.status().as_u16());
        assert_eq!("ok: hello\n", response.text().await.unwrap());
    }

    sleep(Duration::from_millis(2500)).await;

    let metrics = client.introspection_get("/metrics").send().await.unwrap().text().await.unwrap();
    let http_bodies = parse_resource_metric(&metrics, "test-app-unread-body", "http_bodies")
        .expect("expected http_bodies resource metric to be present");
    assert_eq!(0, http_bodies, "expected host http_bodies to be cleaned up when handler does not read request body");
}

#[tokio::test]
async fn uninspected_request_does_not_leak_host_resources() {
    let client = init_fx_server().await;

    for _ in 0..20 {
        let response = client
            .get("/")
            .header("Host", "ignore-request.fx.local")
            .send()
            .await
            .unwrap();
        assert_eq!(200, response.status().as_u16());
        assert_eq!("ignored\n", response.text().await.unwrap());
    }

    sleep(Duration::from_millis(2500)).await;

    let metrics = client.introspection_get("/metrics").send().await.unwrap().text().await.unwrap();
    let http_bodies = parse_resource_metric(&metrics, "test-app-ignore-request", "http_bodies")
        .expect("expected http_bodies resource metric to be present");
    let fetch_request_headers = parse_resource_metric(&metrics, "test-app-ignore-request", "fetch_request_headers")
        .expect("expected fetch_request_headers resource metric to be present");
    assert_eq!(0, http_bodies, "expected host http_bodies to be cleaned up when handler ignores HttpRequest");
    assert_eq!(0, fetch_request_headers, "expected host fetch_request_headers to be cleaned up when handler ignores HttpRequest");
}

#[tokio::test]
async fn http_connection_limits_reject_excess_connections() {
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig {
            port: ServerPort { value: 8100 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9020 }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
    ).await.unwrap();

    let mut idle_connections = Vec::with_capacity(256);
    for _ in 0..256 {
        idle_connections.push(tokio::net::TcpStream::connect("127.0.0.1:8100").await.unwrap());
    }
    sleep(Duration::from_millis(100)).await;

    let mut extra = tokio::net::TcpStream::connect("127.0.0.1:8100").await.unwrap();
    let _ = extra.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
    let mut response = Vec::new();
    let read_result = tokio::time::timeout(Duration::from_secs(2), extra.read_to_end(&mut response)).await;
    assert!(
        matches!(read_result, Ok(Ok(0)) | Ok(Err(_))),
        "expected excess connection beyond default per-ip limit to be closed, got {read_result:?}: {:?}",
        String::from_utf8_lossy(&response),
    );

    drop(idle_connections);
    sleep(Duration::from_millis(100)).await;

    let response = reqwest::Client::new()
        .get("http://127.0.0.1:8100/")
        .send()
        .await
        .unwrap();
    assert_eq!(200, response.status().as_u16());
}

#[tokio::test]
async fn http_max_connections_enforced() {
    let server = FxServer::new(ServerConfig {
        config_path: Some("/tmp/fx".into()),
        server: HttpServerConfig {
            port: ServerPort { value: 8101 },
            max_connections: Some(3),
            max_connections_per_ip: None,
        },
        workers: Some(1),
        functions_dir: "/tmp/fx/functions".to_owned(),
        cron_data_path: None,
        sql: None,
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9021 }),
    }).start().unwrap();

    server.deploy_function(
        FunctionId::new("test-app"),
        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
            .with_trigger_http(None)
    ).await.unwrap();

    let mut idle_connections = Vec::new();
    for _ in 0..3 {
        idle_connections.push(tokio::net::TcpStream::connect("127.0.0.1:8101").await.unwrap());
    }
    sleep(Duration::from_millis(50)).await;

    let mut extra = tokio::net::TcpStream::connect("127.0.0.1:8101").await.unwrap();
    let _ = extra.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
    let mut response = Vec::new();
    let read_result = tokio::time::timeout(Duration::from_secs(2), extra.read_to_end(&mut response)).await;
    assert!(
        matches!(read_result, Ok(Ok(0)) | Ok(Err(_))),
        "expected excess connection beyond max_connections to be closed, got {read_result:?}: {:?}",
        String::from_utf8_lossy(&response),
    );

    idle_connections.pop();
    sleep(Duration::from_millis(50)).await;

    let response = reqwest::Client::new()
        .get("http://127.0.0.1:8101/")
        .send()
        .await
        .unwrap();
    assert_eq!(200, response.status().as_u16());
}

fn build_table_limit_test_wasm(
    table_types: &[wasm_encoder::TableType],
    handler_instructions: &[wasm_encoder::Instruction<'_>],
) -> Vec<u8> {
    use wasm_encoder::{
        CodeSection,
        ExportKind,
        ExportSection,
        Function,
        FunctionSection,
        Instruction,
        MemorySection,
        MemoryType,
        Module,
        TableSection,
        TypeSection,
        ValType,
    };

    let mut module = Module::new();

    let mut types = TypeSection::new();
    types.ty().function([ValType::I64], [ValType::I64]);
    types.ty().function([ValType::I64], []);
    module.section(&types);

    let mut functions = FunctionSection::new();
    functions.function(0);
    functions.function(0);
    functions.function(1);
    functions.function(0);
    functions.function(1);
    functions.function(1);
    functions.function(0);
    module.section(&functions);

    let mut tables = TableSection::new();
    for table_type in table_types {
        tables.table(*table_type);
    }
    module.section(&tables);

    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: 1,
        maximum: None,
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);

    let mut exports = ExportSection::new();
    exports.export("memory", ExportKind::Memory, 0);
    exports.export("__fx_handler", ExportKind::Func, 0);
    exports.export("_fx_function_response_poll", ExportKind::Func, 1);
    exports.export("_fx_function_response_drop", ExportKind::Func, 2);
    exports.export("_fx_http_body_frame_poll", ExportKind::Func, 3);
    exports.export("_fx_http_body_drop", ExportKind::Func, 4);
    exports.export("_fx_bytes_drop", ExportKind::Func, 5);
    exports.export("_fx_background_task_poll", ExportKind::Func, 6);
    module.section(&exports);

    let mut codes = CodeSection::new();

    let mut handler = Function::new([]);
    for instr in handler_instructions {
        handler.instruction(instr);
    }
    handler.instruction(&Instruction::I64Const(0));
    handler.instruction(&Instruction::End);
    codes.function(&handler);

    let mut invalid_poll = Function::new([]);
    invalid_poll.instruction(&Instruction::I64Const(0xFFFF_FFFF));
    invalid_poll.instruction(&Instruction::End);

    let mut noop = Function::new([]);
    noop.instruction(&Instruction::End);

    codes.function(&invalid_poll);
    codes.function(&noop);
    codes.function(&invalid_poll);
    codes.function(&noop);
    codes.function(&noop);
    codes.function(&invalid_poll);
    module.section(&codes);

    module.finish()
}

#[tokio::test]
async fn sql_tenant_isolation_and_query_timeout() {
    let base_dir = std::path::Path::new("/tmp/fx/sql-tenant-isolation");
    let sql_dir = base_dir.join("sql");
    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&sql_dir).unwrap();

    let server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8102 },
            ..Default::default()
        },
        workers: Some(2),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: Some(SqlConfig {
            path: sql_dir,
            query_timeout_ms: Some(400),
            ..Default::default()
        }),
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9022 }),
    }).start().unwrap();

    let wasm = fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap();

    for (name, tenant, host, db) in [
        ("attacker-a", "attacker", "attacker-a.fx.local", "attacker-a-db"),
        ("attacker-b", "attacker", "attacker-b.fx.local", "attacker-b-db"),
        ("victim", "victim", "victim.fx.local", "victim-db"),
    ] {
        server.deploy_function(
            FunctionId::new(name),
            FunctionConfig::new(base_dir.join(format!("functions/{name}.fx.yaml")))
                .with_tenant_id(tenant.to_owned())
                .with_code_inline(wasm.clone())
                .with_trigger_http(Some(host.to_owned()))
                .with_binding_sql("app".to_owned(), db.to_owned()),
        ).await.unwrap();
    }

    let client = reqwest::Client::new();
    let runaway_a = tokio::spawn({
        let client = client.clone();
        async move {
            client.get("http://127.0.0.1:8102/test/sql/runaway").header("Host", "attacker-a.fx.local").send().await.unwrap()
        }
    });
    let runaway_b = tokio::spawn({
        let client = client.clone();
        async move {
            client.get("http://127.0.0.1:8102/test/sql/runaway").header("Host", "attacker-b.fx.local").send().await.unwrap()
        }
    });
    sleep(Duration::from_millis(50)).await;

    for _ in 0..5 {
        let started = Instant::now();
        let victim_res = client.get("http://127.0.0.1:8102/test/sql/quick").header("Host", "victim.fx.local").send().await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(200, victim_res.status().as_u16());
        assert_eq!("ok.\n", victim_res.text().await.unwrap());
        assert!(elapsed < Duration::from_millis(200), "victim query was starved by attacker tenant: took {elapsed:?}");
    }

    for task in [runaway_a, runaway_b] {
        let res = task.await.unwrap();
        assert_eq!(200, res.status().as_u16());
        assert_eq!("timeout.\n", res.text().await.unwrap());
    }

    for path in ["/test/sql/runaway-batch", "/test/sql/runaway-migrate"] {
        let res = client.get(format!("http://127.0.0.1:8102{path}")).header("Host", "attacker-a.fx.local").send().await.unwrap();
        assert_eq!(200, res.status().as_u16());
        assert_eq!("timeout.\n", res.text().await.unwrap(), "expected timeout for {path}");
    }
}

#[tokio::test]
async fn sql_function_cap_and_disconnect_cancellation() {
    let base_dir = std::path::Path::new("/tmp/fx/sql-app-cap");
    let sql_dir = base_dir.join("sql");
    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&sql_dir).unwrap();

    let server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8103 },
            ..Default::default()
        },
        workers: Some(4),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: Some(SqlConfig {
            path: sql_dir,
            query_timeout_ms: Some(10_000),
            max_concurrent_queries_per_tenant: Some(3),
            max_concurrent_queries_per_function: Some(2),
        }),
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9023 }),
    }).start().unwrap();

    let wasm = fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap();

    for (name, host, db) in [
        ("org-noisy", "org-noisy.fx.local", "org-noisy-db"),
        ("org-healthy", "org-healthy.fx.local", "org-healthy-db"),
    ] {
        server.deploy_function(
            FunctionId::new(name),
            FunctionConfig::new(base_dir.join(format!("functions/{name}.fx.yaml")))
                .with_tenant_id("org".to_owned())
                .with_code_inline(wasm.clone())
                .with_trigger_http(Some(host.to_owned()))
                .with_binding_sql_config(SqlBindingConfig::new("app".to_owned(), db.to_owned(), false).with_busy_timeout_ms(100)),
        ).await.unwrap();
    }

    let client = reqwest::Client::new();
    let warmup = client.get("http://127.0.0.1:8103/test/sql/quick").header("Host", "org-noisy.fx.local").send().await.unwrap();
    assert_eq!(200, warmup.status().as_u16());

    let noisy_tasks: Vec<_> = (0..3)
        .map(|_| {
            tokio::spawn(async move {
                let _ = reqwest::Client::new()
                    .get("http://127.0.0.1:8103/test/sql/runaway")
                    .header("Host", "org-noisy.fx.local")
                    .send()
                    .await;
            })
        })
        .collect();
    sleep(Duration::from_millis(50)).await;

    let started = Instant::now();
    let sibling_res = client.get("http://127.0.0.1:8103/test/sql/quick").header("Host", "org-healthy.fx.local").send().await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(200, sibling_res.status().as_u16());
    assert_eq!("ok.\n", sibling_res.text().await.unwrap());
    assert!(elapsed < Duration::from_millis(200), "sibling app in same tenant was starved: took {elapsed:?}");

    for task in noisy_tasks {
        task.abort();
    }
    sleep(Duration::from_millis(100)).await;

    let started = Instant::now();
    let recovered = client.get("http://127.0.0.1:8103/test/sql/quick").header("Host", "org-noisy.fx.local").send().await.unwrap();
    let elapsed = started.elapsed();
    assert_eq!(200, recovered.status().as_u16());
    assert_eq!("ok.\n", recovered.text().await.unwrap());
    assert!(elapsed < Duration::from_millis(500), "disconnected runaway queries were not cancelled promptly: took {elapsed:?}");
}

#[tokio::test]
async fn kv_memory_limits_per_namespace_and_per_tenant() {
    assert_eq!(KvConfig::default().max_memory_bytes_per_namespace, Some(32 * 1024 * 1024));
    assert_eq!(KvConfig::default().max_memory_bytes_per_tenant, Some(64 * 1024 * 1024));

    let client = init_fx_server().await;

    let res = client.get("/test/kv/memory-limits").header("Host", "kv-limit-attacker.fx.local").send().await.unwrap();
    assert_eq!(200, res.status().as_u16());
    assert_eq!("ok.\n", res.text().await.unwrap());

    let res = client.get("/test/kv/simple").send().await.unwrap();
    assert_eq!(200, res.status().as_u16());
    assert_eq!("ok.", res.text().await.unwrap());
}

#[tokio::test]
async fn cpu_tenant_fairness() {
    let base_dir = std::path::Path::new("/tmp/fx/cpu-tenant-fairness");
    let sql_dir = base_dir.join("sql");
    let _ = fs::remove_dir_all(base_dir);
    fs::create_dir_all(&sql_dir).unwrap();

    let server = FxServer::new(ServerConfig {
        config_path: Some(base_dir.join("fx.yaml")),
        server: HttpServerConfig {
            port: ServerPort { value: 8104 },
            ..Default::default()
        },
        workers: Some(1),
        functions_dir: "functions".to_owned(),
        cron_data_path: None,
        sql: Some(SqlConfig {
            path: sql_dir,
            ..Default::default()
        }),
        blob: None,
        kv: None,
        management: None,
        logger: None,
        introspection: Some(IntrospectionConfig { enabled: false, port: 9024 }),
    }).start().unwrap();

    let wasm = fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap();

    for i in 0..4 {
        let name = format!("attacker-{i}");
        let host = format!("{name}.fx.local");
        server.deploy_function(
            FunctionId::new(name.clone()),
            FunctionConfig::new(base_dir.join(format!("functions/{name}.fx.yaml")))
                .with_tenant_id("attacker".to_owned())
                .with_code_inline(wasm.clone())
                .with_trigger_http(Some(host)),
        ).await.unwrap();
    }

    server.deploy_function(
        FunctionId::new("victim"),
        FunctionConfig::new(base_dir.join("functions/victim.fx.yaml"))
            .with_tenant_id("victim".to_owned())
            .with_code_inline(wasm)
            .with_trigger_http(Some("victim.fx.local".to_owned()))
            .with_binding_sql("app".to_owned(), "victim-db".to_owned()),
    ).await.unwrap();

    let client = reqwest::Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
    let warmup = client.get("http://127.0.0.1:8104/test/sql/quick").header("Host", "victim.fx.local").send().await.unwrap();
    assert_eq!(200, warmup.status().as_u16());

    let attacker_tasks: Vec<_> = (0..4)
        .map(|i| {
            let host = format!("attacker-{i}.fx.local");
            tokio::spawn(async move {
                let _ = reqwest::Client::new()
                    .get("http://127.0.0.1:8104/test/limits/cpu-preemption")
                    .header("Host", host)
                    .send()
                    .await;
            })
        })
        .collect();
    sleep(Duration::from_millis(50)).await;

    for i in 0..10 {
        let (path, expected) = if i % 2 == 0 {
            ("/", "hello fx!")
        } else {
            ("/test/sql/quick", "ok.\n")
        };
        let started = Instant::now();
        let res = client
            .get(format!("http://127.0.0.1:8104{path}"))
            .header("Host", "victim.fx.local")
            .send()
            .await
            .unwrap_or_else(|err| panic!("victim request {i} ({path}) failed: {err:?}"));
        let elapsed = started.elapsed();
        assert_eq!(200, res.status().as_u16(), "victim request {i} ({path}) returned {}", res.status());
        assert_eq!(expected, res.text().await.unwrap());
        assert!(elapsed < Duration::from_millis(100), "victim request {i} ({path}) was starved by attacker tenant: took {elapsed:?}");
    }

    let (fast_a, fast_b) = join!(
        async {
            let started = Instant::now();
            let res = client.get("http://127.0.0.1:8104/").header("Host", "victim.fx.local").send().await.unwrap();
            (res.status().as_u16(), res.text().await.unwrap(), started.elapsed())
        },
        async {
            let started = Instant::now();
            let res = client.get("http://127.0.0.1:8104/test/sql/quick").header("Host", "victim.fx.local").send().await.unwrap();
            (res.status().as_u16(), res.text().await.unwrap(), started.elapsed())
        },
    );
    assert_eq!(200, fast_a.0);
    assert_eq!("hello fx!", fast_a.1);
    assert!(fast_a.2 < Duration::from_millis(100), "concurrent victim / starved: took {:?}", fast_a.2);
    assert_eq!(200, fast_b.0);
    assert_eq!("ok.\n", fast_b.1);
    assert!(fast_b.2 < Duration::from_millis(100), "concurrent victim /test/sql/quick starved: took {:?}", fast_b.2);

    assert!(attacker_tasks.iter().any(|t| !t.is_finished()), "expected attacker cpu tasks to still be running during victim probes");

    for task in attacker_tasks {
        task.abort();
    }
}

fn parse_resource_metric(metrics: &str, function_id: &str, resource_type: &str) -> Option<u64> {
    let function_label = format!("function_id=\"{function_id}\"");
    let resource_label = format!("resource_type=\"{resource_type}\"");
    let mut found = false;
    let mut total = 0;
    for line in metrics.lines() {
        if line.starts_with("resources{") && line.contains(&function_label) && line.contains(&resource_label) {
            if let Some(value) = line.rsplit_once(' ').and_then(|(_, value)| value.parse::<u64>().ok()) {
                found = true;
                total += value;
            }
        }
    }
    found.then_some(total)
}

async fn init_fx_server() -> TestClient {
    static TEST_SERVER: OnceLock<TestServer> = OnceLock::new();

    let test_server = TEST_SERVER.get_or_init(|| {
        FmtSubscriber::builder()
            // .with_env_filter("fx_runtime=debug,info")
            .init();

        let test_port: u16 = 8080;
        let introspection_port: u16 = 9000;

        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let server = FxServer::new(ServerConfig {
                        config_path: Some("/tmp/fx".into()),
                        server: HttpServerConfig {
                            port: ServerPort { value: test_port },
                            ..Default::default()
                        },
                        workers: None,
                        functions_dir: "/tmp/fx/functions".to_owned(),
                        cron_data_path: None,
                        sql: Some(SqlConfig {
                            path: "/tmp/fx/sql".parse().unwrap(),
                            ..Default::default()
                        }),
                        blob: Some(BlobConfig {
                            path: "/tmp/fx/blob".parse().unwrap(),
                        }),
                        kv: Some(KvConfig {
                            max_memory_bytes_per_namespace: Some(3 * 1024 * 1024),
                            max_memory_bytes_per_tenant: Some(6 * 1024 * 1024),
                        }),
                        management: Some(ManagementConfig {
                            function_invocations_log_enabled: Some(true),
                        }),
                        logger: Some(LoggerConfig::Custom(Arc::new(BoxLogger::new(LOGGER.clone())))),
                        introspection: Some(IntrospectionConfig { enabled: true, port: introspection_port }),
                    }).start().unwrap();

                    server.deploy_function(
                        FunctionId::new("test-app"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_env("test-env-var".to_owned(), "test value".to_owned())
                            .with_trigger_http(None)
                            .with_trigger_cron("test-cron-job".to_owned(), "* * * * * *".to_owned())
                            .with_trigger_cron_config(FunctionCronTriggerConfig::new("test-cron-job-custom-endpoint".to_owned(),  "* * * * * *".to_owned()).with_endpoint("/_fx/cron/custom-endpoint-for-task"))
                            .with_trigger_cron_config(
                                FunctionCronTriggerConfig::new("test-cron-timeout".to_owned(), "* * * * * *".to_owned())
                                    .with_endpoint("/_fx/cron/timeout")
                                    .with_timeout(Duration::from_millis(500))
                            )
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                            .with_binding_blob("test-blob".to_owned(), "test-blob-bucket".to_owned())
                            .with_binding_sql_config(
                                SqlBindingConfig::new("app".to_owned(), "app".to_owned(), true)
                                    .with_busy_timeout_ms(100) // needed to prevent DATABASE_BUSY in some tests sometimes (without it, if database is used by other request it will fail instantly)
                            )
                            .with_binding_sql_config(SqlBindingConfig::new("cron-test".to_owned(), "cron-test".to_owned(), true).with_busy_timeout_ms(100))
                            .with_binding_sql_config(
                                SqlBindingConfig::new("contention-test".to_owned(), "contention".to_owned(), false)
                                    .with_busy_timeout_ms(10)
                            )
                            .with_binding_sql_config(
                                SqlBindingConfig::new("contention-busy".to_owned(), "contention-busy".to_owned(), false)
                                    .with_busy_timeout_ms(10)
                            )
                            .with_binding_sql_config(
                                SqlBindingConfig::new("nonexistent-db".to_owned(), "test".to_owned(), false)
                            )
                            .with_binding_sql_config(SqlBindingConfig::new("migration-sql-error".to_owned(), "migration-sql-error".to_owned(), true))
                            .with_binding_sql_config(SqlBindingConfig::new("sql-migrations-hang-test".to_owned(), "sql-migrations-hang-test".to_owned(), true))
                            .with_binding_sql_config(SqlBindingConfig::new("attach-target".to_owned(), "attach-target".to_owned(), false))
                            .with_binding_sql_config(SqlBindingConfig::new("attach-source".to_owned(), "attach-source".to_owned(), false))
                            .with_binding_function(FunctionBindingConfig::new(
                                "function-rpc".to_owned(),
                                "test-app-rpc".to_owned(),
                                Some("function-rpc.fx.local".to_owned())
                            ))
                            .with_binding_kv("test-namespace".to_owned(), "test-namespace".to_owned())
                            .with_env_config(EnvVariableConfig::file("TEST_FILE_ENV_VAR", "/tmp/fx/test-file-that-does-not-exist"))
                    ).await;

                    server.deploy_function(
                        FunctionId::new("js-demo"),
                        FunctionConfig::new("/tmp/fx/functions/js-demo.fx.yaml".into())
                            .with_trigger_http(Some("js-demo.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_app_demo_js.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-custom-logger"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_trigger_http(Some("custom-logger.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                            .with_logger(LoggerConfig::Custom(Arc::new(BoxLogger::new(LOGGER.clone()))))
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-sql-introspection"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-sql-introspection.fx.yaml".into())
                            .with_trigger_http(Some("sql-introspection.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                            .with_binding_sql("app".to_owned(), "slow-sql".to_owned())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-fetch-introspection"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-fetch-introspection.fx.yaml".into())
                            .with_trigger_http(Some("fetch-introspection.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-for-panics"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_trigger_http(Some("panics.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-wrong-import"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_wrong_import.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-missing-export"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_missing_export.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-for-remove"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-for-remove.fx.yaml".into())
                            .with_trigger_http(Some("for-remove.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_remove.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-rpc"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-rpc.fx.yaml".into())
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app_rpc.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-limit-memory"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_trigger_http(Some("limit-memory.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                            .with_limits(LimitsConfig::new().with_memory_bytes(128 * 1024 * 1024))
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-host-memory-limit"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-host-memory-limit.fx.yaml".into())
                            .with_trigger_http(Some("host-memory-limit.fx.local".to_owned()))
                            .with_binding_kv("test-namespace".to_owned(), "host-memory-limit-ns".to_owned())
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                            .with_limits(LimitsConfig::new().with_memory_bytes(32 * 1024 * 1024))
                    ).await.unwrap();

                    server.deploy_function(
                        FunctionId::new("test-app-metrics-memory-limit"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-metrics-memory-limit.fx.yaml".into())
                            .with_trigger_http(Some("metrics-memory-limit.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                            .with_limits(LimitsConfig::new().with_memory_bytes(32 * 1024 * 1024))
                    ).await.unwrap();

                    server.deploy_function(
                        FunctionId::new("test-app-memory-leak"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_trigger_http(Some("memory-leak.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                            .with_limits(LimitsConfig::new().with_memory_bytes(16 * 1024 * 1024))
                    ).await.unwrap();

                    server.deploy_function(
                        FunctionId::new("test-app-unread-body"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_trigger_http(Some("unread-body.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                    ).await.unwrap();

                    server.deploy_function(
                        FunctionId::new("test-app-ignore-request"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-ignore-request.fx.yaml".into())
                            .with_trigger_http(Some("ignore-request.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_ignore_request.wasm").unwrap())
                    ).await.unwrap();

                    server.deploy_function(
                        FunctionId::new("test-app-broken-syscalls"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-broken-syscalls.fx.yaml".into())
                            .with_trigger_http(Some("broken-syscalls.fx.local".to_owned()))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_broken_syscalls.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-slow-cron"),
                        FunctionConfig::new("/tmp/fx/functions/test-app.fx.yaml".into())
                            .with_trigger_cron_config(
                                FunctionCronTriggerConfig::new("slow-cron".to_owned(), "*/5 * * * * *".to_owned())
                                    .with_endpoint("/_fx/cron/slow")
                            )
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                    ).await;

                    server.deploy_function(
                        FunctionId::new("test-app-network-allow"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-network-allow.fx.yaml".into())
                            .with_trigger_http(Some("network-allow.fx.local".to_owned()))
                            .with_network(NetworkConfig::new().with_allow(vec!["public".to_owned(), "127.0.0.1/32".to_owned()]))
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                    ).await.unwrap();

                    server.deploy_function(
                        FunctionId::new("test-app-network-deny"),
                        FunctionConfig::new("/tmp/fx/functions/test-app-network-deny.fx.yaml".into())
                            .with_trigger_http(Some("network-deny.fx.local".to_owned()))
                            .with_network(
                                NetworkConfig::new()
                                    .with_allow(vec!["public".to_owned(), "private".to_owned()])
                                    .with_deny(vec!["127.0.0.0/8".to_owned()])
                            )
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                    ).await.unwrap();

                    {
                        use wasm_encoder::{BlockType, HeapType, Instruction, RefType, TableType};

                        let limit = LimitsConfig::new().with_memory_bytes(32 * 1024 * 1024);
                        let unbounded_table = TableType {
                            element_type: RefType::FUNCREF,
                            minimum: 0,
                            maximum: None,
                            table64: false,
                            shared: false,
                        };

                        server.deploy_function(
                            FunctionId::new("table-single"),
                            FunctionConfig::new("/tmp/fx/functions/table-single.fx.yaml".into())
                                .with_trigger_http(Some("table-single.fx.local".to_owned()))
                                .with_limits(limit.clone())
                                .with_code_inline(build_table_limit_test_wasm(&[unbounded_table], &[
                                    Instruction::RefNull(HeapType::FUNC),
                                    Instruction::I32Const(10_000_000),
                                    Instruction::TableGrow(0),
                                    Instruction::I32Const(-1),
                                    Instruction::I32Ne,
                                    Instruction::If(BlockType::Empty),
                                    Instruction::Unreachable,
                                    Instruction::End,
                                ])),
                        ).await.unwrap();

                        server.deploy_function(
                            FunctionId::new("table-multi"),
                            FunctionConfig::new("/tmp/fx/functions/table-multi.fx.yaml".into())
                                .with_trigger_http(Some("table-multi.fx.local".to_owned()))
                                .with_limits(limit.clone())
                                .with_code_inline(build_table_limit_test_wasm(&[unbounded_table; 4], &[
                                    Instruction::RefNull(HeapType::FUNC),
                                    Instruction::I32Const(1_500_000),
                                    Instruction::TableGrow(0),
                                    Instruction::I32Const(-1),
                                    Instruction::I32Eq,
                                    Instruction::If(BlockType::Empty),
                                    Instruction::Unreachable,
                                    Instruction::End,
                                    Instruction::RefNull(HeapType::FUNC),
                                    Instruction::I32Const(1_500_000),
                                    Instruction::TableGrow(1),
                                    Instruction::I32Const(-1),
                                    Instruction::I32Eq,
                                    Instruction::If(BlockType::Empty),
                                    Instruction::Unreachable,
                                    Instruction::End,
                                    Instruction::RefNull(HeapType::FUNC),
                                    Instruction::I32Const(1_500_000),
                                    Instruction::TableGrow(2),
                                    Instruction::I32Const(-1),
                                    Instruction::I32Ne,
                                    Instruction::If(BlockType::Empty),
                                    Instruction::Unreachable,
                                    Instruction::End,
                                ])),
                        ).await.unwrap();

                        server.deploy_function(
                            FunctionId::new("table-shared"),
                            FunctionConfig::new("/tmp/fx/functions/table-shared.fx.yaml".into())
                                .with_trigger_http(Some("table-shared.fx.local".to_owned()))
                                .with_limits(limit.clone())
                                .with_code_inline(build_table_limit_test_wasm(
                                    &[
                                        unbounded_table,
                                        TableType {
                                            element_type: RefType::FUNCREF,
                                            minimum: 1,
                                            maximum: None,
                                            table64: true,
                                            shared: false,
                                        },
                                    ],
                                    &[
                                        Instruction::RefNull(HeapType::FUNC),
                                        Instruction::I32Const(2_500_000),
                                        Instruction::TableGrow(0),
                                        Instruction::I32Const(-1),
                                        Instruction::I32Eq,
                                        Instruction::If(BlockType::Empty),
                                        Instruction::Unreachable,
                                        Instruction::End,
                                        Instruction::RefNull(HeapType::FUNC),
                                        Instruction::I64Const(-1),
                                        Instruction::TableGrow(1),
                                        Instruction::I64Const(-1),
                                        Instruction::I64Ne,
                                        Instruction::If(BlockType::Empty),
                                        Instruction::Unreachable,
                                        Instruction::End,
                                        Instruction::I32Const(256),
                                        Instruction::MemoryGrow(0),
                                        Instruction::I32Const(-1),
                                        Instruction::I32Ne,
                                        Instruction::If(BlockType::Empty),
                                        Instruction::Unreachable,
                                        Instruction::End,
                                        Instruction::I32Const(16),
                                        Instruction::MemoryGrow(0),
                                        Instruction::I32Const(-1),
                                        Instruction::I32Eq,
                                        Instruction::If(BlockType::Empty),
                                        Instruction::Unreachable,
                                        Instruction::End,
                                    ],
                                )),
                        ).await.unwrap();

                        server.deploy_function(
                            FunctionId::new("table-too-many"),
                            FunctionConfig::new("/tmp/fx/functions/table-too-many.fx.yaml".into())
                                .with_trigger_http(Some("table-too-many.fx.local".to_owned()))
                                .with_limits(limit)
                                .with_code_inline(build_table_limit_test_wasm(&[unbounded_table; 100], &[])),
                        ).await.unwrap();
                    }

                    server.deploy_function(
                        FunctionId::new("kv-limit-attacker"),
                        FunctionConfig::new("/tmp/fx/functions/kv-limit-attacker.fx.yaml".into())
                            .with_tenant_id("kv-limit-attacker".to_owned())
                            .with_code_inline(fs::read("../target/wasm32-unknown-unknown/release/fx_test_app.wasm").unwrap())
                            .with_trigger_http(Some("kv-limit-attacker.fx.local".to_owned()))
                            .with_binding_kv("ns-a".to_owned(), "kv-limit-attacker-a".to_owned())
                            .with_binding_kv("ns-b".to_owned(), "kv-limit-attacker-b".to_owned())
                            .with_binding_kv("ns-c".to_owned(), "kv-limit-attacker-c".to_owned()),
                    ).await.unwrap();

                    TestServer {
                        server,
                        base_url: format!("http://localhost:{test_port}"),
                        introspection_url: format!("http://localhost:{introspection_port}")
                    }
                })
        }).join().unwrap()
    });

    TestClient::new(test_server.base_url.clone(), test_server.introspection_url.clone())
}


#[tokio::test]
async fn demo_js_runtime() {
    let client = init_fx_server().await;
    let response = client
        .post("/js/eval")
        .header("Host", "js-demo.fx.local")
        .body("(() => { const xs = [1, 2, 3]; return xs.map(x => x * x); })()")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert_eq!("[1,4,9]", response.text().await.unwrap());

    let response = client
        .post("/js/eval")
        .header("Host", "js-demo.fx.local")
        .body("1 +")
        .send()
        .await
        .unwrap();
    assert_eq!(400, response.status().as_u16());

    let response = client
        .post("/js/eval")
        .header("Host", "js-demo.fx.local")
        .body("(() => ({ now: Date.now(), random: Math.random(), different: Math.random() !== Math.random() }))()")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let value: serde_json::Value = response.json().await.unwrap();
    assert!(value["now"].as_f64().unwrap() > 0.0);
    let random = value["random"].as_f64().unwrap();
    assert!((0.0..1.0).contains(&random));
    assert_eq!(value["different"], true);
}

// TODO: add test that verifies that counter metrics with labels are recorded correctly
// TODO: sql transactions
// TODO: test that database can only be accessed by correct binding name
// TODO: test sql with all types
// TODO: test sql with sqlx
// TODO: test sql with error
// TODO: test a lot of async calls in a loop with random response times to verify that multiple concurrent requests are handled correctly
// TODO: test what happens if function responds with incorrect type
// TODO: test compiler error
// TODO: test request bodies

