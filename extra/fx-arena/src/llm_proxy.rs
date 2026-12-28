use {
    std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::Arc,
        time::Duration,
    },
    tokio::{
        io::copy_bidirectional,
        net::{TcpListener, UnixListener, UnixStream},
        sync::watch,
        task::JoinHandle,
    },
    anyhow::{Context, Result},
    axum::{
        Router,
        body::Body,
        extract::{DefaultBodyLimit, State},
        http::{HeaderMap, StatusCode, header},
        response::{IntoResponse, Response},
        routing::post,
    },
    bytes::Bytes,
    reqwest::Client,
};

#[derive(Clone)]
struct ProxyState {
    client: Client,
    upstream_url: Arc<String>,
    api_key: Arc<String>,
}

pub fn spawn_llm_proxy(
    socket_path: PathBuf,
    upstream_base: String,
    api_key: String,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<JoinHandle<()>> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("failed to bind llm proxy socket {}", socket_path.display()))?;
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o666))?;

    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()?;
    let upstream_url = format!("{}/v1/chat/completions", upstream_base.trim_end_matches('/'));
    let state = ProxyState {
        client,
        upstream_url: Arc::new(upstream_url),
        api_key: Arc::new(api_key),
    };

    let app = Router::new()
        .route("/v1/chat/completions", post(proxy_completions))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(state);

    Ok(tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop_rx.wait_for(|&v| v).await;
            })
            .await;
        let _ = fs::remove_file(&socket_path);
    }))
}

async fn proxy_completions(
    State(state): State<ProxyState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut req = state
        .client
        .post(state.upstream_url.as_str())
        .bearer_auth(state.api_key.as_str())
        .body(body);

    for name in [header::CONTENT_TYPE, header::ACCEPT] {
        if let Some(val) = headers.get(&name) {
            req = req.header(name, val);
        }
    }

    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("upstream request failed: {err}\n"),
            )
                .into_response();
        }
    };

    let mut builder = Response::builder().status(resp.status());
    for name in [header::CONTENT_TYPE, header::CACHE_CONTROL] {
        if let Some(val) = resp.headers().get(&name) {
            builder = builder.header(name, val);
        }
    }

    builder
        .body(Body::from_stream(resp.bytes_stream()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub async fn spawn_tcp_to_unix_bridge(
    unix_sock: PathBuf,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<(u16, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.wait_for(|&v| v) => break,
                accepted = listener.accept() => {
                    let Ok((mut tcp, _)) = accepted else { break };
                    let sock = unix_sock.clone();
                    tokio::spawn(async move {
                        if let Ok(mut unix) = UnixStream::connect(&sock).await {
                            let _ = copy_bidirectional(&mut tcp, &mut unix).await;
                        }
                    });
                }
            }
        }
    });

    Ok((port, handle))
}

pub fn set_socket_world_rw(path: &Path) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o666))?;
    Ok(())
}
