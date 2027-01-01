use {
    std::{net::SocketAddr, rc::Rc, collections::HashMap, cell::RefCell},
    tokio::time::Duration,
    tracing::{debug, info, warn, error},
    hyper_util::rt::{TokioIo, TokioTimer},
    hyper::server::conn::http1,
    thiserror::Error,
    crate::{
        tasks::{
            sql::SqlController,
            management::{ManagementMessage, MetricsFlushMessage, ResourceCounts},
            kv::KvMessage,
            blob::BlobMessage,
        },
        effects::{
            logs::LogMessageEvent,
            metrics::FunctionMetricsDelta,
        },
        function::{FunctionDeploymentId, FunctionId, deployment::{FunctionDeployment, DeploymentInitError}, instance::{RuntimeServices, InstanceBindings}},
        triggers::http::HttpHandler,
    },
    super::{WorkerMessage, WorkerLocalMessage, LocalWorkerController, CpuScheduler, messages::{FunctionInvokeError, FunctionDeployMessage}},
    self::worker_handle_metrics_flush::worker_handle_metrics_flush,
};

pub(crate) struct WorkerConfig {
    pub(crate) worker_id: usize,
    pub(crate) core_id: Option<usize>,
    pub(crate) port: u16,
    pub(crate) max_connections: Option<usize>,
    pub(crate) max_connections_per_ip: Option<usize>,
    pub(crate) messages_rx: flume::Receiver<WorkerMessage>,
    pub(crate) messages_shared_rx: flume::Receiver<WorkerMessage>,
    pub(crate) sql_controller: SqlController,
    pub(crate) kv_tx: flume::Sender<KvMessage>,
    pub(crate) blob_tx: flume::Sender<BlobMessage>,
    pub(crate) logger_tx: flume::Sender<LogMessageEvent>,
    pub(crate) management_tx: flume::Sender<ManagementMessage>,
    pub(crate) ready: tokio::sync::watch::Receiver<bool>,
    pub(crate) shutdown: tokio::sync::watch::Receiver<bool>,
}

#[derive(Clone)]
struct WorkerWorld {
    wasmtime: Rc<wasmtime::Engine>,
    cpu_scheduler: CpuScheduler,
    function_deployments: Rc<RefCell<HashMap<FunctionDeploymentId, Rc<FunctionDeployment>>>>,
    functions: Rc<RefCell<HashMap<FunctionId, FunctionDeploymentId>>>,
    http_hosts: Rc<RefCell<HashMap<String, FunctionId>>>,
    http_default: Rc<RefCell<Option<FunctionId>>>,
}

pub(crate) fn run_worker_task(worker: WorkerConfig, wasmtime: wasmtime::Engine) {
    // setup async runtime:
    let tokio_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let tokio_runtime = match tokio_runtime {
        Ok(v) => v,
        Err(err) => {
            error!("failed to create tokio runtime: {err:?}. Stopping worker");
            return;
        }
    };
    let local_set = tokio::task::LocalSet::new();

    // setup socket:
    let socket = match socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, Some(socket2::Protocol::TCP)) {
        Ok(v) => v,
        Err(err) => {
            error!("failed to create socket: {err:?}. Stopping worker");
            return;
        }
    };
    if let Err(err) = socket.set_reuse_port(true) {
        error!("failed to set_reuse_port for socket: {err:?}. Stopping worker");
        return;
    }
    if let Err(err) = socket.set_reuse_address(true) {
        error!("failed to set_reuse_address for socket: {err:?}. Stopping worker");
        return;
    }
    if let Err(err) = socket.set_nonblocking(true) {
        error!("failed to set socket into non-blocking mode: {err:?}. Stopping worker");
        return;
    }

    let addr: SocketAddr = ([0, 0, 0, 0], worker.port).into();
    if let Err(err) = socket.bind(&addr.into()) {
        error!("socket.bind failed: {err:?}. Stopping worker");
        return;
    }
    if let Err(err) = socket.listen(1024) {
        error!("socket.listen failed: {err:?}. Stopping worker");
        return;
    }

    // setup wasm runtime:
    let world = WorkerWorld {
        wasmtime: Rc::new(wasmtime),
        cpu_scheduler: CpuScheduler::new(),
        function_deployments: Rc::new(RefCell::new(HashMap::new())),
        functions: Rc::new(RefCell::new(HashMap::new())),
        http_hosts: Rc::new(RefCell::new(HashMap::new())),
        http_default: Rc::new(RefCell::new(None)),
    };

    // run worker:
    tokio_runtime.block_on(local_set.run_until(async {
        let listener = match tokio::net::TcpListener::from_std(socket.into()) {
            Ok(v) => v,
            Err(err) => {
                error!("failed to create tcp listener for worker task: {err:?}. Stopping worker");
                return;
            }
        };
        let graceful = hyper_util::server::graceful::GracefulShutdown::new();

        let mut metrics_flush_interval = tokio::time::interval(Duration::from_secs(2));
        let mut accept_error_backoff = accept_backoff::AcceptErrorBackoff::new();
        let connection_limits = connection_limits::ConnectionLimits::new(
            worker.max_connections,
            worker.max_connections_per_ip,
        );

        let (local_message_queue_tx, mut local_message_queue_rx) = async_unsync::unbounded::channel::<WorkerLocalMessage>().into_split();
        let local_controller = LocalWorkerController::new(local_message_queue_tx);
        let mut shutdown = worker.shutdown.clone();

        loop {
            tokio::select! {
                message = worker.messages_rx.recv_async() => match message {
                    Ok(message) => worker_handle_message(
                        &world,
                        &worker,
                        local_controller.clone(),
                        message,
                    ).await,
                    Err(_) => {
                        info!("stopping worker thread because worker controller was dropped.");
                        break;
                    }
                },

                message = local_message_queue_rx.recv() => match message {
                    Some(message) => worker_handle_local_message(
                        world.function_deployments.clone(),
                        world.functions.clone(),
                        message,
                    ),
                    None => {
                        info!("stopping worker thread because local worker message queue was dropped.");
                        break;
                    }
                },

                connection = listener.accept() => {
                    match connection {
                        Ok((tcp, peer_addr)) => {
                            accept_error_backoff.reset();
                            if let Some(connection_guard) = connection_limits.try_acquire(peer_addr.ip()) {
                                worker_handle_http_connection(
                                    &graceful,
                                    &worker,
                                    &world,
                                    tcp,
                                    connection_guard,
                                ).await;
                            }
                        },
                        Err(err) => {
                            let delay = accept_error_backoff.register_error(&err);
                            tokio::time::sleep(delay).await;
                        },
                    }
                },

                message = worker.messages_shared_rx.recv_async() => match message {
                    Ok(message) => worker_handle_message(
                        &world,
                        &worker,
                        local_controller.clone(),
                        message,
                    ).await,
                    Err(_) => {
                        info!("stopping worker thread because worker controller was dropped.");
                        break;
                    }
                },

                _ = metrics_flush_interval.tick() => {
                    if let Err(worker_handle_metrics_flush::MetricsFlushError::ManagementChannelClosed) = worker_handle_metrics_flush(&worker, world.function_deployments.clone(), &connection_limits) {
                        info!("stopping worker thread because management thread handle was dropped.");
                        break;
                    }
                },

                _ = shutdown.wait_for(|&v| v) => {
                    info!("stopping worker thread because shutdown was requested.");
                    break;
                },
            }
        }

        drop(listener);
        let graceful_shutdown = graceful.shutdown();
        tokio::pin!(graceful_shutdown);
        let shutdown_timeout = tokio::time::sleep(Duration::from_secs(30));
        tokio::pin!(shutdown_timeout);

        loop {
            tokio::select! {
                _ = &mut graceful_shutdown => break,
                _ = &mut shutdown_timeout => {
                    warn!("timed out waiting for in-flight http connections to finish during shutdown.");
                    break;
                }
                Some(message) = local_message_queue_rx.recv() => {
                    worker_handle_local_message(
                        world.function_deployments.clone(),
                        world.functions.clone(),
                        message,
                    );
                }
            }
        }

        local_message_queue_rx.close();
        while local_message_queue_rx.try_recv().is_ok() {}
    }));
}

async fn worker_handle_message(
    world: &WorkerWorld,
    worker: &WorkerConfig,
    local_controller: LocalWorkerController,
    message: WorkerMessage
) {
    match message {
        WorkerMessage::FunctionDeploy(message) => {
            let FunctionDeployMessage {
                function_id,
                tenant_id,
                deployment_id,
                module,
                limit_memory_bytes,
                http_listeners,
                network,
                env,
                bindings_sql,
                bindings_blob,
                bindings_kv,
                bindings_functions,
                on_ready,
            } = *message;

            let deployment = FunctionDeployment::new(
                world.wasmtime.clone(),
                RuntimeServices::new(
                    local_controller.clone(),
                    world.cpu_scheduler.clone(),
                    worker.logger_tx.clone(),
                    worker.sql_controller.clone(),
                    worker.kv_tx.clone(),
                    worker.blob_tx.clone(),
                    worker.management_tx.clone(),
                ),
                limit_memory_bytes,
                function_id.clone(),
                tenant_id,
                module,
                InstanceBindings::new(
                    network,
                    env,
                    bindings_sql,
                    bindings_blob,
                    bindings_kv,
                    bindings_functions,
                ),
            ).await;
            let deployment = match deployment {
                Ok(v) => v,
                Err(err) => {
                    match err {
                        // TODO: report issues with user function somewhere
                        DeploymentInitError::MissingImport { requested_import_name } => warn!(function_id=function_id.as_str(), requested_import_name, "failed to deploy because of function requested import that fx runtime does not provide"),
                        DeploymentInitError::IncompatibleImport { details } => warn!(function_id=function_id.as_str(), details=details, "failed to deploy because of incompatible import type - function may have been compiled with a different fx SDK version"),
                        DeploymentInitError::MissingExport => warn!(function_id=function_id.as_str(), "failed to deploy because function does not provide export that fx runtime expects"),
                        DeploymentInitError::MissingMemory => warn!(function_id=function_id.as_str(), "failed to deploy because function does not provide memory export that fx runtime expects"),
                        DeploymentInitError::UnknownInstantiationError => warn!(function_id=function_id.as_str(), "failed to create function instance because of unknown instantiation error"),
                        DeploymentInitError::AssertionError => warn!(function_id=function_id.as_str(), "failed to create function instance because of unexpected assertino error within runtime"),
                    };

                    if on_ready.send(()).is_err() {
                        warn!(function_id=function_id.as_str(), "failed to acknowledge function deployment because the requester is gone");
                    }

                    return;
                },
            };

            world.function_deployments.borrow_mut().insert(
                deployment_id.clone(),
                Rc::new(deployment)
            );
            if let Some(old_deployment_id) = world.functions.borrow_mut().insert(function_id.clone(), deployment_id) {
                world.function_deployments.borrow_mut().remove(&old_deployment_id);
            }

            {
                let mut http_hosts = world.http_hosts.borrow_mut();
                http_hosts.retain(|_k, v| v != &function_id);
                http_hosts.extend(http_listeners.iter().filter_map(|v| v.host.as_ref()).map(|v| (v.to_lowercase(), function_id.clone())));
            }

            if http_listeners.iter().any(|v| v.host.is_none()) {
                *world.http_default.borrow_mut() = Some(function_id.clone());
            }

            if on_ready.send(()).is_err() {
                warn!(function_id=function_id.as_str(), "failed to acknowledge function deployment because the requester is gone");
            }
        },
        WorkerMessage::RemoveFunction { function_id, on_ready } => {
            world.http_hosts.borrow_mut().retain(|_k, v| v != &function_id);
            {
                let mut http_default = world.http_default.borrow_mut();
                if http_default.as_ref() == Some(&function_id) {
                    *http_default = None;
                }
            }

            // removing function is an idempotent operation: requesting function to be removed multiple times consecutively
            // must result in the same behavior and response as the first. That's why we silently ignore if deployment does not
            // exist instead of returning an error via on_ready.
            if let Some(deployment) = world.functions.borrow_mut().remove(&function_id) {
                world.function_deployments.borrow_mut().remove(&deployment);
            }

            if let Some(on_ready) = on_ready {
                // ignore result because error means that request was cancelled
                let _ = on_ready.send(());
            }
        },
        WorkerMessage::FunctionInvoke(message) => {
            let function_id = message.function_id;
            let mut response_tx = message.response_tx;
            let header = message.header;

            debug!("function invoke: {function_id:?}");
            let deployment = match world.functions.borrow().get(&function_id) {
                Some(v) => v.clone(),
                None => {
                    // ignore result because error means that request was cancelled
                    let _ = response_tx.send(Err(FunctionInvokeError::NotFound));
                    return;
                }
            };

            let deployment = match world.function_deployments.borrow().get(&deployment) {
                Some(v) => v.clone(),
                None => {
                    // ignore result becaue error means that request was cancelled
                    let _ = response_tx.send(Err(FunctionInvokeError::NotFound));
                    return;
                }
            };

            let function_future = deployment.handle_request(None, header, None);
            tokio::task::spawn_local(async move {
                tokio::select! {
                    result = function_future => {
                        // ignore result here because error means that request was cancelled (by timeout or client disconnecting), so we can discard the result
                        let _result = response_tx.send(
                            result
                                .map(|_| ())
                                .map_err(FunctionInvokeError::from)
                        );
                        debug!("function invoke done");
                    },
                    _ = response_tx.closed() => {
                        // receiver dropped (timeout or disconnect) - can discard the result and cancel function invocation task
                        debug!("function invoke dropped");
                    }
                }
            });
        },
    }
}

fn worker_handle_local_message(
    function_deployments: Rc<RefCell<HashMap<FunctionDeploymentId, Rc<FunctionDeployment>>>>,
    functions: Rc<RefCell<HashMap<FunctionId, FunctionDeploymentId>>>,
    message: WorkerLocalMessage
) {
    match message {
        WorkerLocalMessage::FunctionInvoke(message) => {
            let function_id = message.function_id;
            let mut response_tx = message.response_tx;
            let header = message.header;
            let body = message.body;

            let deployment = match functions.borrow().get(&function_id) {
                Some(v) => v.clone(),
                None => {
                    // ignore result because error means that request was cancelled
                    let _ = response_tx.send(Err(FunctionInvokeError::NotFound));
                    return;
                },
            };

            let deployment = match function_deployments.borrow().get(&deployment) {
                Some(v) => v.clone(),
                None => {
                    // ignore result because error means that request was cancelled
                    let _ = response_tx.send(Err(FunctionInvokeError::NotFound));
                    return;
                },
            };
            let function_future = deployment.handle_request(None, header, body);
            tokio::task::spawn_local(async move {
                tokio::select! {
                    response = function_future => {
                        // ignore result here because error means that request was cancelled (by timeout or client disconnecting), so we can discard the result
                        let _result = response_tx.send(response.map_err(FunctionInvokeError::from));
                    },
                    _ = response_tx.closed() => {
                        // receiver dropped (timeout or disconnect) - can discard the result and cancel function invocation task
                    }
                }
            });
        },
        WorkerLocalMessage::FunctionBytesDrop { instance, bytes_resource_id } => {
            tokio::task::spawn_local(async move {
                if let Err(err) = instance.bytes_drop(&bytes_resource_id).await {
                    warn!("failed to async drop bytes: {err:?}");
                }
            });
        },
        WorkerLocalMessage::FunctionHttpBodyDrop { instance, resource_id } => {
            tokio::task::spawn_local(async move {
                if let Err(err) = instance.http_body_drop(&resource_id).await {
                    warn!("failed to async drop http body: {err:?}");
                }
            });
        }
    }
}

async fn worker_handle_http_connection(
    graceful: &hyper_util::server::graceful::GracefulShutdown,
    worker: &WorkerConfig,
    world: &WorkerWorld,
    tcp: tokio::net::TcpStream,
    connection_guard: connection_limits::ConnectionGuard,
) {
    let io = TokioIo::new(tcp);
    let conn = http1::Builder::new()
        .timer(TokioTimer::new())
        .serve_connection(io, HttpHandler::new(
            worker.management_tx.clone(),
            world.http_hosts.clone(),
            world.http_default.clone(),
            world.functions.clone(),
            world.function_deployments.clone(),
            worker.ready.clone(),
        ));
    let request_future = graceful.watch(conn);

    tokio::task::spawn_local(async move {
        let _connection_guard = connection_guard;
        if let Err(err) = request_future.await {
            if err.is_timeout() {
                // ignore timeouts, because those can be caused by client
            } else if err.is_incomplete_message() {
                // ignore incomplete messages, because those are caused by client
            } else {
                error!("error while handling http request: {err:?}"); // incomplete message should be fine
            }
        }
    });
}

mod connection_limits {
    use {
        std::{
            cell::RefCell,
            collections::HashMap,
            net::IpAddr,
            rc::Rc,
            time::{Duration, Instant},
        },
        tracing::warn,
        crate::tasks::management::ConnectionMetrics,
    };

    const LOG_INTERVAL: Duration = Duration::from_secs(10);

    pub(super) struct ConnectionLimits {
        max_connections: Option<usize>,
        max_connections_per_ip: Option<usize>,
        state: Rc<RefCell<ConnectionLimitsState>>,
    }

    #[derive(Default)]
    struct ConnectionLimitsState {
        active: usize,
        per_ip: HashMap<IpAddr, usize>,
        rejected_max_connections: u64,
        rejected_max_connections_per_ip: u64,
        last_logged_at: Option<Instant>,
        suppressed_logs: u64,
    }

    pub(super) struct ConnectionGuard {
        ip: Option<IpAddr>,
        state: Rc<RefCell<ConnectionLimitsState>>,
    }

    impl ConnectionLimits {
        pub(super) fn new(max_connections: Option<usize>, max_connections_per_ip: Option<usize>) -> Self {
            Self {
                max_connections,
                max_connections_per_ip,
                state: Rc::new(RefCell::new(ConnectionLimitsState::default())),
            }
        }

        pub(super) fn try_acquire(&self, ip: IpAddr) -> Option<ConnectionGuard> {
            let mut state = self.state.borrow_mut();

            if let Some(max) = self.max_connections
                && state.active >= max
            {
                state.rejected_max_connections += 1;
                Self::log_rejection(&mut state, "max_connections", ip);
                return None;
            }

            let tracked_ip = if let Some(max_per_ip) = self.max_connections_per_ip {
                let ip = ip.to_canonical();
                if state.per_ip.get(&ip).copied().unwrap_or(0) >= max_per_ip {
                    state.rejected_max_connections_per_ip += 1;
                    Self::log_rejection(&mut state, "max_connections_per_ip", ip);
                    return None;
                }
                *state.per_ip.entry(ip).or_insert(0) += 1;
                Some(ip)
            } else {
                None
            };

            state.active += 1;

            Some(ConnectionGuard {
                ip: tracked_ip,
                state: self.state.clone(),
            })
        }

        pub(super) fn flush_metrics(&self) -> ConnectionMetrics {
            let mut state = self.state.borrow_mut();
            ConnectionMetrics {
                active: state.active,
                rejected_max_connections: std::mem::take(&mut state.rejected_max_connections),
                rejected_max_connections_per_ip: std::mem::take(&mut state.rejected_max_connections_per_ip),
            }
        }

        fn log_rejection(state: &mut ConnectionLimitsState, reason: &'static str, peer_ip: IpAddr) {
            let now = Instant::now();
            let should_log = match state.last_logged_at {
                Some(last_logged_at) => now.duration_since(last_logged_at) >= LOG_INTERVAL,
                None => true,
            };

            if should_log {
                let suppressed = std::mem::take(&mut state.suppressed_logs);
                state.last_logged_at = Some(now);
                warn!(
                    reason,
                    %peer_ip,
                    active_connections = state.active,
                    suppressed,
                    "rejecting http connection: connection limit reached"
                );
            } else {
                state.suppressed_logs += 1;
            }
        }
    }

    impl Drop for ConnectionGuard {
        fn drop(&mut self) {
            let mut state = self.state.borrow_mut();
            state.active = state.active.saturating_sub(1);
            if let Some(ip) = self.ip
                && let Some(count) = state.per_ip.get_mut(&ip)
            {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.per_ip.remove(&ip);
                }
            }
        }
    }
}

mod accept_backoff {
    use {
        std::time::{Duration, Instant},
        tracing::{error, warn},
    };

    const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
    const MAX_BACKOFF: Duration = Duration::from_secs(5);
    const TRANSIENT_ERROR_BACKOFF: Duration = Duration::from_millis(10);
    const LOG_INTERVAL: Duration = Duration::from_secs(10);

    pub(super) struct AcceptErrorBackoff {
        delay: Duration,
        last_logged_at: Option<Instant>,
        suppressed_errors: u64,
    }

    impl AcceptErrorBackoff {
        pub(super) fn new() -> Self {
            Self {
                delay: INITIAL_BACKOFF,
                last_logged_at: None,
                suppressed_errors: 0,
            }
        }

        pub(super) fn reset(&mut self) {
            self.delay = INITIAL_BACKOFF;
            self.last_logged_at = None;
            self.suppressed_errors = 0;
        }

        pub(super) fn register_error(&mut self, err: &std::io::Error) -> Duration {
            let resource_exhausted = matches!(
                err.raw_os_error(),
                Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::ENOBUFS)
            );

            let now = Instant::now();
            let should_log = match self.last_logged_at {
                Some(last_logged_at) => now.duration_since(last_logged_at) >= LOG_INTERVAL,
                None => true,
            };

            if should_log {
                let suppressed_errors = std::mem::take(&mut self.suppressed_errors);
                self.last_logged_at = Some(now);

                if resource_exhausted {
                    error!(
                        err = ?err,
                        suppressed_errors,
                        "failed to accept http connection because of resource exhaustion, backing off"
                    );
                } else {
                    warn!(
                        err = ?err,
                        suppressed_errors,
                        "failed to accept http connection"
                    );
                }
            } else {
                self.suppressed_errors += 1;
            }

            if resource_exhausted {
                let delay = self.delay;
                self.delay = (self.delay * 2).min(MAX_BACKOFF);
                delay
            } else {
                TRANSIENT_ERROR_BACKOFF
            }
        }
    }
}

mod worker_handle_metrics_flush {
    use super::*;

    #[derive(Debug, Error)]
    pub(super) enum MetricsFlushError {
        #[error("management channel closed")]
        ManagementChannelClosed,
    }

    pub(super) fn worker_handle_metrics_flush(
        worker: &WorkerConfig,
        function_deployments: Rc<RefCell<HashMap<FunctionDeploymentId, Rc<FunctionDeployment>>>>,
        connection_limits: &connection_limits::ConnectionLimits,
    ) -> Result<(), MetricsFlushError> {
        // copying references to instances to avoid holding references to instances across store lock await point
        let instances = function_deployments
            .borrow()
            .values()
            .map(|deployment| (deployment.function_id.clone(), deployment.instance.clone()))
            .collect::<Vec<_>>();

        let mut function_metrics = HashMap::<FunctionId, FunctionMetricsDelta, _>::new();
        let mut resource_counts = HashMap::<FunctionId, ResourceCounts>::new();

        for (function_id, instance) in instances {
            let instance = instance.borrow();
            let mut store = match instance.store.try_lock() {
                Some(v) => v,
                None => continue,
            };
            let state = store.data_mut();

            let counts = resource_counts.entry(function_id.clone()).or_default();
            counts.bytes += state.resource_set.bytes.len() as u64;
            counts.fetch_request_headers += state.resource_set.fetch_request_headers.len() as u64;
            counts.unit_futures += state.resource_set.unit_futures.len() as u64;
            counts.fetch_result_futures += state.resource_set.fetch_result_futures.len() as u64;
            counts.fetch_results += state.resource_set.fetch_results.len() as u64;
            counts.http_bodies += state.resource_set.http_bodies.len() as u64;
            counts.http_frames += state.resource_set.http_frames.len() as u64;

            // collect function metrics
            let metrics_delta = state.metrics.flush_delta();
            if metrics_delta.is_empty() {
                continue;
            }

            if let Some(metrics) = function_metrics.get_mut(&function_id) {
                metrics.append(metrics_delta);
            } else {
                function_metrics.insert(function_id, metrics_delta);
            }
        }

        worker.management_tx.send(ManagementMessage::WorkerMetrics(MetricsFlushMessage {
            worker_id: worker.worker_id,
            function_metrics,
            resource_counts,
            connections: connection_limits.flush_metrics(),
        })).map_err(|_| MetricsFlushError::ManagementChannelClosed)?;

        Ok(())
    }
}
