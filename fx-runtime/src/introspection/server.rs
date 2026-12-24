use {
    std::sync::Arc,
    chrono::{DateTime, Duration, Utc},
    tracing::{error, warn},
    serde::Deserialize,
    send_wrapper::SendWrapper,
    axum::{Router, routing::{get, delete}, response::Response, Extension, extract, http::StatusCode},
    leptos::prelude::*,
    crate::{
        tasks::{
            management::runtime_state::{FunctionResponsePollState, RequestStage, RuntimeState},
            worker::{WorkersController, FunctionRemoveError},
        },
        effects::metrics::MetricsRegistry,
        function::FunctionId,
    },
};

#[derive(Clone)]
struct IntrospectionWorkersController {
    controller: Arc<WorkersController>,
}

pub(crate) async fn run_introspection_server(
    metrics: Arc<MetricsRegistry>,
    workers_controller: WorkersController,
    runtime_state: SendWrapper<RuntimeState>,
    port: u16,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    if *shutdown.borrow() {
        return;
    }

    let app = Router::new()
        .route("/", get(introspection_home))
        .route("/metrics", get(introspection_metrics))
        .route("/api/functions/{function_id}", delete(management_api_function_remove))
        .route("/introspection", get(introspection))
        .route("/functions/{function_id}", get(function_page))
        .route("/fragments/functions/{function_id}/requests", get(function_requests_rows))
        .route("/fragments/functions/{function_id}/network", get(function_network_rows))
        .layer(Extension(metrics))
        .layer(Extension(IntrospectionWorkersController { controller: Arc::new(workers_controller) }))
        .layer(Extension(runtime_state));

    let listener = match tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await {
        Ok(v) => v,
        Err(err) => {
            error!("failed to bind tcp listener for introspection server: {err:?}");
            return;
        }
    };
    if let Err(err) = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            if shutdown.wait_for(|&v| v).await.is_err() {
                warn!("shutdown channel closed, stopping introspection server");
            }
        })
        .await
    {
        error!("failed to start introspection server: {err:?}");
    }
}

async fn introspection_home() -> Response {
    render_component(view! {
        <>
            <h2>"fx runtime"</h2>
            <br></br>
            <a href="/introspection">"/introspection"</a>" - realtime dashboard for troubleshooting and insights."<br></br>
            <a href="/metrics">"/metrics"</a>" - metrics exported in prometheus format."<br></br>
        </>
    })
}

async fn introspection_metrics(Extension(metrics): Extension<Arc<MetricsRegistry>>) -> String {
    metrics.encode()
}

fn render_component(component: impl IntoView + 'static) -> Response {
    let mut response = Response::new(component.to_html().into());
    response.headers_mut().insert("content-type", http::HeaderValue::from_static("text/html; charset=utf-8"));
    response
}

#[derive(Deserialize)]
struct FunctionIdPathArgument {
    function_id: String,
}

#[axum::debug_handler]
async fn management_api_function_remove(
    Extension(workers_controller): Extension<IntrospectionWorkersController>,
    extract::Path(function_id): extract::Path<FunctionIdPathArgument>
) -> (StatusCode, &'static str) {
    match workers_controller.controller.function_remove(&FunctionId::new(&function_id.function_id)).await {
        Ok(_) => (StatusCode::OK, "ok.\n"),
        Err(FunctionRemoveError::WorkerShutdown) => (StatusCode::SERVICE_UNAVAILABLE, "fx worker shutdown.\n")
    }
}

async fn introspection(Extension(runtime_state): Extension<SendWrapper<RuntimeState>>) -> Response {
    let functions = runtime_state.functions();
    let function_count = functions.len();

    let function_rows: Vec<leptos::prelude::AnyView> = if functions.is_empty() {
        vec![view! {
            <tr>
                <td colspan="6" class="empty-state">"no functions deployed"</td>
            </tr>
        }.into_any()]
    } else {
        functions.iter().map(|f| view! {
            <tr>
                <td><a href={format!("/functions/{}", f.as_str())}>{f.as_str()}</a></td>
                <td><span class="status ok">"ok"</span></td>
                <td class="number">"-"</td>
                <td class="number">"-"</td>
                <td class="number">"-"</td>
                <td class="number">"-"</td>
            </tr>
        }.into_any()).collect()
    };

    let in_flight = runtime_state.in_flight_requests();
    let in_flight_count = in_flight.len();

    let cron_tasks = runtime_state.cron_tasks();
    let cron_rows: Vec<leptos::prelude::AnyView> = if cron_tasks.is_empty() {
        vec![view! {
            <tr>
                <td colspan="6" class="empty-state">"no cron tasks configured"</td>
            </tr>
        }.into_any()]
    } else {
        cron_tasks.iter().map(|t| {
            let name = t.name.clone();
            let function_id = t.function_id.as_str().to_owned();
            let schedule = t.schedule.clone();
            let last_run = runtime_state.cron_last_run(&t.name, &t.function_id)
                .as_ref()
                .map(format_datetime)
                .unwrap_or_else(|| "never".to_owned());
            let status = if runtime_state.is_cron_running(&t.name, &t.function_id) {
                view! { <span class="status running">"running"</span> }.into_any()
            } else {
                view! { <span class="status idle">"idle"</span> }.into_any()
            };
            view! {
                <tr>
                    <td>{name}</td>
                    <td>{function_id}</td>
                    <td>{schedule}</td>
                    <td>{last_run}</td>
                    <td>"-"</td>
                    <td>{status}</td>
                </tr>
            }.into_any()
        }).collect()
    };

    render_component(view! {
        <!DOCTYPE html>
        <html>
        <head>
          <title>fx introspection</title>
          <meta charset="utf-8"></meta>
          <script src="https://unpkg.com/htmx.org@2.0.4"></script>
          <style>{ include_str!("./style.css") }</style>
          <script>{ include_str!("./script.js") }</script>
        </head>
        <body hx-select="#content" hx-target="#content" hx-swap="outerHTML">
          <div id="content">
            <header>
              <h1>fx introspection</h1>
              <div class="controls">
                polling every 2s
              </div>
            </header>

            <div class="summary">
              <div class="summary-item">
                <span class="label">uptime:</span>
                <span class="value">3d 4h 12m</span>
              </div>
              <div class="summary-item">
                <span class="label">functions:</span>
                <span class="value">{function_count}</span>
              </div>
              <div class="summary-item">
                <span class="label">in flight:</span>
                <span class="value">{in_flight_count}</span>
              </div>
              <div class="summary-item">
                <span class="label">pending futures:</span>
                <span class="value">847</span>
              </div>
            </div>

            <div class="alerts">
              <div class="alert alert-warn">"function 'notifier' error rate: 6.5%"</div>
            </div>

            <section>
              <h2>Functions</h2>
              <table>
                <thead>
                  <tr>
                    <th>name</th>
                    <th>state</th>
                    <th class="number">invocations</th>
                    <th class="number">errors</th>
                    <th class="number">last 1min</th>
                    <th class="number">avg latency</th>
                  </tr>
                </thead>
                <tbody>
                  {function_rows}
                </tbody>
              </table>
            </section>

            <section>
              <h2>HTTP</h2>
              <table>
                <thead>
                  <tr>
                    <th>port</th>
                    <th>function</th>
                    <th>state</th>
                    <th class="number">active connections</th>
                    <th class="number">total requests</th>
                  </tr>
                </thead>
                <tbody>
                  <tr>
                    <td>8080</td>
                    <td>api</td>
                    <td><span class="status listening">listening</span></td>
                    <td class="number">24</td>
                    <td class="number">184,729</td>
                  </tr>
                </tbody>
              </table>
            </section>

            <section>
              <h2>Cron</h2>
              <table>
                <thead>
                  <tr>
                    <th>task</th>
                    <th>function</th>
                    <th>schedule</th>
                    <th>last run</th>
                    <th>next run</th>
                    <th>state</th>
                  </tr>
                </thead>
                <tbody>
                  {cron_rows}
                </tbody>
              </table>
            </section>

            <footer>
              fx runtime
            </footer>
          </div>
        </body>
        </html>
    })
}

async fn function_requests_rows(
    Extension(runtime_state): Extension<SendWrapper<RuntimeState>>,
    extract::Path(argument): extract::Path<FunctionIdPathArgument>,
) -> Response {
    let function_id = argument.function_id;

    let now = Utc::now();

    let mut requests = runtime_state.in_flight_requests().into_iter()
        .filter(|request| request.function_id.as_str() == function_id)
        .collect::<Vec<_>>();

    requests.sort_by(|a, b| a.started_at.cmp(&b.started_at));

    let rows: Vec<leptos::prelude::AnyView> = requests.into_iter()
        .map(|request| {
            let age = now - request.started_at;
            let stage_age = now - request.stage_changed_at;
            let poll_state = match request.poll_state {
                Some(state) => format!("{} · {}", request.poll_calls, format_poll_state(state)),
                None => "-".to_owned(),
            };
            let poll_state_age = request.poll_state_changed_at.map(|changed_at| now - changed_at);
            let wakes = match (request.last_wake_at, &request.last_woken_resource) {
                (Some(at), Some(resource)) => format!("{} · {resource} for {}", request.wakes, format_age(now - at)),
                _ => format!("{}", request.wakes),
            };

            view! {
                <tr>
                    <td class="mono">{request.request_id}</td>
                    <td>{format_request_stage(request.stage)}<span class="empty-state">" for "</span>{format_age(stage_age)}</td>
                    <td>{poll_state}{poll_state_age.map(|age| view! { <span class="empty-state">" for "</span>{format_age(age)} })}</td>
                    <td>{wakes}</td>
                    <td class="number">{format_age(age)}</td>
                </tr>
            }.into_any()
        })
        .collect();

    let rows: Vec<leptos::prelude::AnyView> = if rows.is_empty() {
        vec![view! {
            <tr>
                <td colspan="5" class="empty-state">"no requests in flight"</td>
            </tr>
        }.into_any()]
    } else {
        rows
    };

    render_component(view! {
        <tbody hx-get={format!("/fragments/functions/{function_id}/requests")} hx-trigger="every 1s" hx-target="this" hx-swap="outerHTML">
            {rows}
        </tbody>
    })
}

async fn function_page(extract::Path(argument): extract::Path<FunctionIdPathArgument>) -> Response {
    let function_id = argument.function_id;

    render_component(view! {
        <!DOCTYPE html>
        <html>
        <head>
          <title>{format!("fx introspection - {function_id}")}</title>
          <meta charset="utf-8"></meta>
          <script src="https://unpkg.com/htmx.org@2.0.4"></script>
          <style>{ include_str!("./style.css") }</style>
          <script>{ include_str!("./script.js") }</script>
        </head>
        <body>
          <div id="content">
            <header>
              <h1>{format!("function: {function_id}")}</h1>
              <div class="controls"><a href="/introspection">"← all functions"</a></div>
            </header>

            <section>
              <h2>Requests</h2>
              <table>
                <thead>
                  <tr>
                    <th>request</th>
                    <th>stage</th>
                    <th>poll calls</th>
                    <th>wakes</th>
                    <th class="number">age</th>
                  </tr>
                </thead>
                <tbody hx-get={format!("/fragments/functions/{function_id}/requests")} hx-trigger="every 1s" hx-target="this" hx-swap="outerHTML">
                  <tr>
                    <td colspan="5" class="empty-state">"loading…"</td>
                  </tr>
                </tbody>
              </table>
            </section>

            <section>
              <h2>Outgoing</h2>
              <table>
                <thead>
                  <tr>
                    <th>url</th>
                    <th class="number">age</th>
                  </tr>
                </thead>
                <tbody hx-get={format!("/fragments/functions/{function_id}/network")} hx-trigger="every 1s" hx-target="this" hx-swap="outerHTML">
                  <tr>
                    <td colspan="2" class="empty-state">"loading…"</td>
                  </tr>
                </tbody>
              </table>
            </section>

            <footer>fx runtime</footer>
          </div>
        </body>
        </html>
    })
}

async fn function_network_rows(
    Extension(runtime_state): Extension<SendWrapper<RuntimeState>>,
    extract::Path(argument): extract::Path<FunctionIdPathArgument>,
) -> Response {
    let function_id = argument.function_id;
    let now = Utc::now();

    let mut fetches = runtime_state.outgoing_fetches().into_iter()
        .filter(|fetch| fetch.function_id.as_str() == function_id)
        .collect::<Vec<_>>();

    fetches.sort_by_key(|v| v.started_at);

    let rows: Vec<leptos::prelude::AnyView> = fetches.into_iter()
        .map(|fetch| {
            let age = format_age(now - fetch.started_at);
            let uri = fetch.uri.unwrap_or_else(|| "invalid request uri".to_owned());

            view! {
                <tr>
                    <td class="mono">{uri}</td>
                    <td class="number">{age}</td>
                </tr>
            }.into_any()
        })
        .collect();

    let rows: Vec<leptos::prelude::AnyView> = if rows.is_empty() {
        vec![view! {
            <tr>
                <td colspan="2" class="empty-state">"no outgoing requests"</td>
            </tr>
        }.into_any()]
    } else {
        rows
    };

    render_component(view! {
        <tbody hx-get={format!("/fragments/functions/{function_id}/network")} hx-trigger="every 1s" hx-target="this" hx-swap="outerHTML">
            {rows}
        </tbody>
    })
}

fn format_age(age: Duration) -> String {
    if age.num_milliseconds() < 1000 {
        format!("{}ms", age.num_milliseconds())
    } else {
        format!("{:.1}s", age.num_milliseconds() as f64 / 1000.0)
    }
}

fn format_datetime(dt: &DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn format_poll_state(state: FunctionResponsePollState) -> &'static str {
    match state {
        FunctionResponsePollState::NewPollCallCreated => "new poll call created",
        FunctionResponsePollState::PollStarted => "poll started",
        FunctionResponsePollState::PollDone => "poll done",
    }
}

fn format_request_stage(stage: RequestStage) -> &'static str {
    match stage {
        RequestStage::Started => "started",
        RequestStage::InstanceReady => "instance ready",
        RequestStage::HttpBodyReady => "http body ready",
        RequestStage::FunctionResponsePolling => "polling response",
        RequestStage::FunctionResponseReady => "response ready",
        RequestStage::BackgroundTasksSpawned => "background tasks spawned",
        RequestStage::ResultFutureCreated => "result future created",
    }
}
