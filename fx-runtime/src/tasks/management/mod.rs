use {
    std::{collections::HashMap, rc::Rc, time::Duration, path::Path},
    tracing::error,
    send_wrapper::SendWrapper,
    tokio::{sync::oneshot, io::AsyncWriteExt},
    tracing::info,
    serde::Serialize,
    thiserror::Error,
    crate::{
        function::FunctionId,
        definitions::{config::{FunctionConfig, ServerConfig}, monitor::{DefinitionsMonitor, ApplyConfigError}},
        effects::metrics::{FunctionMetricsDelta, MetricsRegistry, MetricKey, MetricUpdateError},
        tasks::{
            worker::{WorkerMessage, WorkersController},
            compiler::CompilerMessage,
            cron::{CronMessage, CronTaskEvent},
        },
        introspection::run_introspection_server,
    },
    self::runtime_state::{FunctionResponsePollState, RuntimeState},
};

pub(crate) mod runtime_state;
mod system_metrics;

pub(crate) enum ManagementMessage {
    DeployFunction(Box<DeployFunctionMessage>),
    WorkerMetrics(MetricsFlushMessage),
    FunctionInvoked(FunctionInvokedMessage),
    RequestEvent(RequestEventMessage),
    FetchEvent(FetchEventMessage),
}

pub(crate) struct DeployFunctionMessage {
    pub(crate) function_id: FunctionId,
    pub(crate) function_config: FunctionConfig,
    pub(crate) on_ready: oneshot::Sender<Result<(), DeployFunctionError>>,
}

#[derive(Debug, Error)]
pub(crate) enum DeployFunctionError {
    #[error("failed to deploy function: failed to compile wasm module")]
    CompileError,
    #[error("failed to deploy function: function code not found")]
    FunctionCodeNotFound,
    #[error("failed to deploy function: failed to read function code")]
    FunctionCodeFailedToRead,
    #[error("failed to deploy function: invalid cron schedule")]
    InvalidCronSchedule,
    #[error("failed to deploy function: invalid network config")]
    InvalidNetworkConfig,
}

#[derive(Debug, Default)]
pub(crate) struct ResourceCounts {
    pub(crate) bytes: u64,
    pub(crate) fetch_request_headers: u64,
    pub(crate) unit_futures: u64,
    pub(crate) fetch_result_futures: u64,
    pub(crate) fetch_results: u64,
    pub(crate) http_bodies: u64,
    pub(crate) http_frames: u64,
}

impl ResourceCounts {
    fn entries(&self) -> [(&'static str, u64); 7] {
        [
            ("bytes", self.bytes),
            ("fetch_request_headers", self.fetch_request_headers),
            ("unit_futures", self.unit_futures),
            ("fetch_result_futures", self.fetch_result_futures),
            ("fetch_results", self.fetch_results),
            ("http_bodies", self.http_bodies),
            ("http_frames", self.http_frames),
        ]
    }
}

#[derive(Debug)]
pub(crate) struct MetricsFlushMessage {
    pub(crate) worker_id: usize,
    pub(crate) function_metrics: HashMap<FunctionId, FunctionMetricsDelta>,
    pub(crate) resource_counts: HashMap<FunctionId, ResourceCounts>,
    pub(crate) connections: ConnectionMetrics,
}

#[derive(Debug, Default)]
pub(crate) struct ConnectionMetrics {
    pub(crate) active: usize,
    pub(crate) rejected_max_connections: u64,
    pub(crate) rejected_max_connections_per_ip: u64,
}

#[derive(Serialize)]
pub(crate) struct FunctionInvokedMessage {
    pub(crate) request_id: String,
    pub(crate) total_duration: Duration,
}

pub(crate) struct RequestEventMessage {
    pub(crate) request_id: String,
    pub(crate) function_id: FunctionId,
    pub(crate) event: RequestEvent,
}

pub(crate) enum RequestEvent {
    Started,
    Polled(FunctionResponsePollState),
    Woken { resource: String },
    Finished,
}

pub(crate) struct FetchEventMessage {
    pub(crate) function_id: FunctionId,
    pub(crate) fetch_request_id: String,
    pub(crate) event: FetchEvent,
}

pub(crate) enum FetchEvent {
    Started { uri: Option<String> },
    Finished,
}

pub(crate) fn run_management_task(
    config: ServerConfig,
    any_worker_tx: flume::Sender<WorkerMessage>,
    workers_tx: Vec<flume::Sender<WorkerMessage>>,
    compiler_tx: flume::Sender<CompilerMessage>,
    cron_tx: flume::Sender<CronMessage>,
    cron_event_rx: flume::Receiver<CronTaskEvent>,
    management_rx: flume::Receiver<ManagementMessage>,
    ready_tx: tokio::sync::watch::Sender<bool>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let tokio_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let tokio_runtime = match tokio_runtime {
        Ok(v) => v,
        Err(err) => {
            error!("failed to create tokio runtime: {err:?}");
            return;
        },
    };
    let local_set = tokio::task::LocalSet::new();

    let runtime_state = RuntimeState::new();
    let metrics = Rc::new(MetricsRegistry::new());
    let definitions_monitor = DefinitionsMonitor::new(&config, workers_tx.clone(), compiler_tx, cron_tx.clone(), runtime_state.clone(), metrics.clone(), ready_tx);

    let (introspection_enabled, introspection_port) = config.introspection
        .map(|v| (v.enabled, v.port))
        .unwrap_or((true, 9000));

    let invocations_log_enabled = config.management.and_then(|v| v.function_invocations_log_enabled).unwrap_or(false);
    let invocations_log_path = std::path::Path::new("../local/logs/function_invocations.jsonl");

    tokio_runtime.block_on(local_set.run_until(async {
        tokio::join!(
            definitions_monitor.scan_definitions(shutdown.clone()),
            async {
                let mut invocations_log_file = if invocations_log_enabled {
                    open_invocations_log_file(invocations_log_path).await
                } else {
                    None
                };

                let system_metrics_collector = system_metrics::SystemMetricsCollector::new();
                let mut system_metrics_interval = tokio::time::interval(system_metrics::COLLECT_INTERVAL);

                loop {
                    tokio::select! {
                        msg = management_rx.recv_async() => {
                            let msg = match msg {
                                Ok(v) => v,
                                Err(_) => {
                                    info!("stopping management task, because management channel is dropped");
                                    break;
                                },
                            };
                            match msg {
                                ManagementMessage::DeployFunction(msg) => {
                                    let result = definitions_monitor.apply_config(msg.function_id, msg.function_config).await;
                                    let result = match result {
                                        Ok(()) => Ok(()),
                                        Err(ApplyConfigError::CronTaskShutdown) => {
                                            info!("stopping management task, because cron task is stopped");
                                            break;
                                        },
                                        Err(ApplyConfigError::WorkerShutdown) => {
                                            info!("stopping management task, because a worker is shut down");
                                            break;
                                        },
                                        Err(ApplyConfigError::CompilerError) => Err(DeployFunctionError::CompileError),
                                        Err(ApplyConfigError::FunctionCodeNotFound) => Err(DeployFunctionError::FunctionCodeNotFound),
                                        Err(ApplyConfigError::FunctionCodeFailedToRead) => Err(DeployFunctionError::FunctionCodeFailedToRead),
                                        Err(ApplyConfigError::InvalidCronSchedule) => Err(DeployFunctionError::InvalidCronSchedule),
                                        Err(ApplyConfigError::InvalidNetworkConfig) => Err(DeployFunctionError::InvalidNetworkConfig),
                                    };
                                    // error can be ignored here because it means that request was cancelled
                                    let _ = msg.on_ready.send(result);
                                },
                                ManagementMessage::WorkerMetrics(msg) => {
                                    if let Err(err) = handle_worker_metrics_message(&metrics, msg) {
                                        error!("failed to handle worker metrics message: {err:?}");
                                    }
                                },
                                ManagementMessage::FunctionInvoked(msg) => {
                                    if let Some(invocations_log_file) = invocations_log_file.as_mut() {
                                        match serde_json::to_string(&msg) {
                                            Ok(mut event_line) => {
                                                event_line.push('\n');
                                                if let Err(err) = invocations_log_file.write_all(event_line.as_bytes()).await {
                                                    error!("failed to write even to invocations log: {err:?}");
                                                }
                                            },
                                            Err(err) => {
                                                error!("failed to serialize function invocation event for invocation log: {err:?}");
                                            }
                                        }
                                    }
                                    metrics.counter_increment(MetricKey::new("function_invoked"), 1);
                                },
                                ManagementMessage::RequestEvent(msg) => {
                                    match msg.event {
                                        RequestEvent::Started => runtime_state.request_started(msg.request_id, msg.function_id),
                                        RequestEvent::Polled(state) => runtime_state.request_polled(&msg.request_id, state),
                                        RequestEvent::Woken { resource } => {
                                            if !runtime_state.request_woken(&msg.request_id, resource) {
                                                tracing::warn!(request_id = msg.request_id.as_str(), "wake fired for a request that is no longer in flight");
                                            }
                                        },
                                        RequestEvent::Finished => runtime_state.request_finished(&msg.request_id),
                                    }
                                },
                                ManagementMessage::FetchEvent(msg) => {
                                    match msg.event {
                                        FetchEvent::Started { uri } => runtime_state.fetch_started(msg.fetch_request_id, msg.function_id, uri),
                                        FetchEvent::Finished => runtime_state.fetch_finished(&msg.fetch_request_id),
                                    }
                                },
                            }
                        }
                        event = cron_event_rx.recv_async() => {
                            let event = match event {
                                Ok(v) => v,
                                Err(_) => {
                                    info!("stopping management task, because cron event channel is dropped");
                                    break;
                                },
                            };
                            match event {
                                CronTaskEvent::Start { name, function_id } => {
                                    runtime_state.mark_cron_running(name, function_id);
                                },
                                CronTaskEvent::Run { name, function_id, run_at, delay, iteration_delay } => {
                                    runtime_state.record_cron_run(name.clone(), function_id.clone(), run_at);
                                    let task_tag_value = format!("{}::{name}", function_id.as_str());
                                    if let Some(delay) = delay {
                                        let result = metrics.counter_float_increment(MetricKey::new("cron_task_delay_seconds").with_label("task", &task_tag_value), delay.as_seconds_f64());
                                        if let Err(err) = result {
                                            error!("failed to record cron delay metric: {err:?}");
                                        }
                                    }
                                    let result = metrics.counter_float_increment(MetricKey::new("cron_task_iteration_delay_seconds").with_label("task", task_tag_value), iteration_delay.as_secs_f64());
                                    if let Err(err) = result {
                                        error!("failed to record task iteration delay metric: {err:?}");
                                    }
                                },
                            }
                        }
                        _ = system_metrics_interval.tick() => {
                            if let Err(err) = system_metrics_collector.collect(metrics.as_ref()).await {
                                error!("failed to collect system metrics: {err:?}");
                            }
                        }
                    }
                }
            },
            async {
                if introspection_enabled {
                    run_introspection_server(SendWrapper::new(metrics.clone()), WorkersController::new(any_worker_tx, workers_tx), SendWrapper::new(runtime_state.clone()), introspection_port, shutdown).await;
                }
            },
        )
    }));
}

fn handle_worker_metrics_message(metrics: &MetricsRegistry, msg: MetricsFlushMessage) -> Result<(), MetricUpdateError> {
    metrics.update(msg.function_metrics);

    let worker_id = msg.worker_id.to_string();
    for (function_id, counts) in msg.resource_counts {
        for (resource_type, count) in counts.entries() {
            metrics.gauge_update(
                MetricKey::new("resources")
                    .with_label("function_id", function_id.as_str())
                    .with_label("resource_type", resource_type)
                    .with_label("worker_id", worker_id.as_str()),
                count as i64
            )?;
        }
    }

    metrics.gauge_update(
        MetricKey::new("http_connections_active")
            .with_label("worker_id", worker_id.as_str()),
        msg.connections.active as i64,
    )?;
    metrics.counter_increment(
        MetricKey::new("http_connections_rejected")
            .with_label("reason", "max_connections")
            .with_label("worker_id", worker_id.as_str()),
        msg.connections.rejected_max_connections,
    );
    metrics.counter_increment(
        MetricKey::new("http_connections_rejected")
            .with_label("reason", "max_connections_per_ip")
            .with_label("worker_id", worker_id.as_str()),
        msg.connections.rejected_max_connections_per_ip,
    );

    Ok(())
}

async fn open_invocations_log_file(invocations_log_path: &Path) -> Option<tokio::fs::File> {
    let logs_dir = match invocations_log_path.parent() {
        Some(v) => v,
        None => {
            error!("failed to get parent dir of invocations log file path");
            return None;
        }
    };

    let logs_dir_exists = tokio::fs::try_exists(logs_dir)
        .await
        .map_err(|err| error!("failed to check if logs dir exists: {err:?}"))
        .ok()?;

    if !logs_dir_exists {
        tokio::fs::create_dir_all(logs_dir)
            .await
            .map_err(|err| error!("failed to create logs dir: {err:?}"))
            .ok()?;
    }

    tokio::fs::OpenOptions::new().append(true).create(true).open(invocations_log_path)
        .await
        .map_err(|err| error!("failed to open invocations log file: {err:?}"))
        .ok()
}
