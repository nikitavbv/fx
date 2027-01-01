use {
    std::{
        cell::RefCell,
        collections::{HashMap, HashSet},
        path::{Path, PathBuf},
        rc::Rc,
        str::FromStr,
        time::Duration,
    },
    notify::Watcher,
    thiserror::Error,
    tokio::{fs, sync::oneshot},
    tracing::{error, info, warn},
    walkdir::WalkDir,
    crate::{
        tasks::{
            worker::{WorkerMessage, FunctionDeployMessage},
            compiler::CompilerMessage,
            cron::CronMessage,
            management::runtime_state::{RuntimeState, CronTaskInfo},
        },
        definitions::{
            config::{ServerConfig, FunctionConfig, FunctionCodeConfig, EnvValueSource},
            network::NetworkPolicy,
            triggers::{FunctionHttpListener, CronTrigger},
            bindings::{SqlBindingConfig, SqlBindingConfigLocation, BlobBindingConfig, KvBindingConfig, FunctionBindingConfig},
        },
        effects::metrics::{DEFAULT_MAX_FUNCTION_METRICS_BYTES, MetricsRegistry},
        function::{FunctionId, FunctionDeploymentId},
    },
};

const DEFINITION_FILE_SUFFIX: &str = ".fx.yaml";

pub(crate) struct DefinitionsMonitor {
    functions_directory: PathBuf,
    workers_tx: Vec<flume::Sender<WorkerMessage>>,
    compiler_tx: flume::Sender<CompilerMessage>,
    cron_tx: flume::Sender<CronMessage>,
    runtime_state: RuntimeState,
    metrics: Rc<MetricsRegistry>,
    ready_tx: tokio::sync::watch::Sender<bool>,

    // DefinitionsMonitor requests FunctionDeployment creation and assigns IDs to them.
    deployment_id_counter: RefCell<u64>,
    deployed_state: RefCell<HashMap<FunctionId, (FunctionConfig, blake3::Hash)>>,
}

impl DefinitionsMonitor {
    pub(crate) fn new(
        config: &ServerConfig,
        workers_tx: Vec<flume::Sender<WorkerMessage>>,
        compiler_tx: flume::Sender<CompilerMessage>,
        cron_tx: flume::Sender<CronMessage>,
        runtime_state: RuntimeState,
        metrics: Rc<MetricsRegistry>,
        ready_tx: tokio::sync::watch::Sender<bool>,
    ) -> Self {
        Self {
            functions_directory: config.config_path.as_ref().unwrap().parent().unwrap()
                .join(&config.functions_dir),
            workers_tx,
            compiler_tx,
            cron_tx,
            runtime_state,
            metrics,
            ready_tx,
            deployment_id_counter: RefCell::new(0),
            deployed_state: RefCell::new(HashMap::new()),
        }
    }

    pub(crate) async fn scan_definitions(&self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        info!("will scan definitions in: {:?}", self.functions_directory);

        let root = self.functions_directory.clone();
        self.reconcile_definitions().await;

        if self.ready_tx.send(true).is_err() {
            error!("failed to signal runtime readiness");
        }

        if *shutdown.borrow() {
            return;
        }

        info!("listening for definition changes");
        let (dirty_tx, mut dirty_rx) = tokio::sync::watch::channel(());
        let event_fn = {
            move |res: notify::Result<notify::Event>| {
                let res = match res {
                    Ok(v) => v,
                    Err(err) => {
                        error!("failed to watch definitions directory: {err:?}");
                        return;
                    }
                };

                match res.kind {
                    notify::EventKind::Access(_) => {},
                    _other => {
                        dirty_tx.send_replace(());
                    }
                }
            }
        };
        let mut watcher = notify::recommended_watcher(event_fn).unwrap();
        if let Err(err) = watcher.watch(&root, notify::RecursiveMode::Recursive) {
            error!("failed to start watching functions directory: {err:?}");
            return;
        }

        loop {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|&v| v) => {
                    break;
                }
                res = dirty_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    dirty_rx.borrow_and_update();
                    self.reconcile_definitions().await;
                }
            }
        }
    }

    async fn reconcile_definitions(&self) {
        let root = self.functions_directory.clone();
        let prev_state = self.deployed_state.borrow().clone();
        let mut seen_functions = HashSet::new();

        for entry in WalkDir::new(&root) {
            let entry = match entry {
                Ok(v) => v,
                Err(err) => {
                    warn!("failed to scan definitions in dir: {err:?}");
                    continue;
                }
            };

            if !entry.file_type().is_file() {
                continue;
            }

            let entry_path = entry.path();
            let function_id = match self.path_to_function_id(entry_path) {
                Ok(v) => v,
                Err(err) => {
                    warn!("failed to detect function id for path: {entry_path:?}, error: {err:?}");
                    continue;
                },
            };
            seen_functions.insert(function_id.clone());

            let function_config = match FunctionConfig::load(entry_path.to_path_buf()).await {
                Ok(v) => v,
                Err(err) => {
                    error!("failed to load function config: {err:?}");
                    continue;
                }
            };

            let module_code = match self.read_function_code(&function_id, &function_config).await {
                Ok(v) => v,
                Err(ApplyConfigError::FunctionCodeNotFound) => {
                    warn!("failed to apply config for {function_id:?} because function code was not found");
                    continue;
                },
                Err(_) => {
                    warn!("failed to apply config for {function_id:?} because failed to load function code");
                    continue;
                },
            };

            let code_hash = blake3::hash(&module_code);
            if prev_state.get(&function_id).is_some_and(|(prev_config, prev_hash)| prev_config == &function_config && *prev_hash == code_hash) {
                continue;
            }

            match self.apply_config_with_code(function_id.clone(), function_config.clone(), module_code).await {
                Ok(()) => {
                    self.deployed_state.borrow_mut().insert(function_id, (function_config, code_hash));
                    continue;
                },
                Err(ApplyConfigError::CronTaskShutdown) => {
                    info!("shutting down definitions monitor because cron task shutdown.");
                    return;
                },
                Err(ApplyConfigError::WorkerShutdown) => {
                    info!("shutting down definitions monitor because a worker shut down.");
                    return;
                },
                Err(ApplyConfigError::CompilerError) => {
                    warn!("failed to apply config for {function_id:?} because of compiler error");
                    continue;
                },
                Err(ApplyConfigError::FunctionCodeNotFound) => {
                    warn!("failed to apply config for {function_id:?} because function code was not found");
                    continue;
                },
                Err(ApplyConfigError::FunctionCodeFailedToRead) => {
                    warn!("failed to apply config for {function_id:?} because failed to load function code");
                    continue;
                },
                Err(ApplyConfigError::InvalidCronSchedule) => {
                    warn!("failed to apply config for {function_id:?} because of invalid cron schedule");
                    continue;
                },
                Err(ApplyConfigError::InvalidNetworkConfig) => {
                    warn!("failed to apply config for {function_id:?} because of invalid network config");
                    continue;
                },
            };
        }

        for (function_id, _) in prev_state {
            if seen_functions.contains(&function_id) {
                continue;
            }

            self.deployed_state.borrow_mut().remove(&function_id);
            self.remove_function(function_id);
        }
    }

    fn path_to_function_id(&self, path: &Path) -> Result<FunctionId, FunctionIdDetectionError> {
        let path = path.canonicalize().map_err(|_| FunctionIdDetectionError::FunctionPathResolutionFailed)?;
        let function_id = path.strip_prefix(&self.functions_directory.canonicalize().map_err(|_| FunctionIdDetectionError::FunctionsDirectoryPathResolutionFailed)?)
            .map_err(|_| FunctionIdDetectionError::OutsideOfFunctionsDirectory)?
            .to_str().unwrap();
        if !function_id.ends_with(DEFINITION_FILE_SUFFIX) {
            return Err(FunctionIdDetectionError::PathMissingExtension);
        }
        let function_id = &function_id[0..function_id.len() - DEFINITION_FILE_SUFFIX.len()];
        Ok(FunctionId::new(function_id))
    }

    fn function_id_to_path(&self, function_id: &FunctionId) -> PathBuf {
        self.functions_directory.join(function_id.as_string())
    }

    pub(crate) fn remove_function(&self, function_id: FunctionId) {
        info!("removing function: {:?}", function_id.as_string());
        self.runtime_state.remove_function(&function_id);
        if self.cron_tx.send(CronMessage::ScheduleSet {
            function_id: function_id.clone(),
            schedule: Vec::new(),
        }).is_err() {
            warn!("failed to remove cron schedule for {:?} because cron task shut down", function_id.as_string());
        }
        for worker in self.workers_tx.iter() {
            if worker.send(WorkerMessage::RemoveFunction { function_id: function_id.clone(), on_ready: None }).is_err() {
                warn!("failed to remove function {:?} because worker shut down", function_id.as_string());
                break;
            }
        }
    }

    async fn read_function_code(&self, function_id: &FunctionId, config: &FunctionConfig) -> Result<Vec<u8>, ApplyConfigError> {
        let path = match &config.code {
            Some(FunctionCodeConfig::Inline(v)) => return Ok(v.clone()),
            Some(FunctionCodeConfig::Path(v)) => PathBuf::from(v),
            None => self.function_id_to_path(function_id).with_added_extension("wasm"),
        };

        fs::read(&path).await
            .map_err(|err| if err.kind() == std::io::ErrorKind::NotFound {
                ApplyConfigError::FunctionCodeNotFound
            } else {
                ApplyConfigError::FunctionCodeFailedToRead
            })
    }

    pub(crate) async fn apply_config(&self, function_id: FunctionId, config: FunctionConfig) -> Result<(), ApplyConfigError> {
        let module_code = self.read_function_code(&function_id, &config).await?;
        self.apply_config_with_code(function_id, config, module_code).await
    }

    async fn apply_config_with_code(&self, function_id: FunctionId, config: FunctionConfig, module_code: Vec<u8>) -> Result<(), ApplyConfigError> {
        info!("applying config for: {:?}", function_id.as_string());

        let cron_triggers = config.triggers.iter()
            .flat_map(|v| v.cron.iter())
            .flat_map(|v| v.iter())
            .map(|v| Ok(CronTrigger {
                id: format!("{}::{}", function_id.as_str(), v.id),
                name: v.id.clone(),
                schedule: cron::Schedule::from_str(&v.schedule)
                    .map_err(|err| {
                        warn!("invalid cron schedule {:?} for function {:?}: {err:?}", v.schedule, function_id.as_string());
                        ApplyConfigError::InvalidCronSchedule
                    })?,
                endpoint: v.endpoint.clone(),
                timeout: v.timeout_ms.map(Duration::from_millis),
            }))
            .collect::<Result<Vec<_>, ApplyConfigError>>()?;

        self.runtime_state.add_function(function_id.clone());

        let (compiler_response_tx, compiler_response_rx) = oneshot::channel();
        self.compiler_tx.send_async(CompilerMessage {
            function_id: function_id.clone(),
            code: module_code,
            response: compiler_response_tx,
        }).await.unwrap();

        let deployment_id = self.next_deployment_id();
        let module = match compiler_response_rx.await.unwrap() {
            Ok(v) => v,
            Err(err) => {
                error!("skipping applying config for function id={function_id:?} because of compiler error: {err:?}");
                return Err(ApplyConfigError::CompilerError);
            }
        };

        let limit_memory_bytes = config.limits.as_ref().and_then(|v| v.memory_bytes);
        let limit_metrics_memory_bytes = config.limits.as_ref()
            .and_then(|v| v.metrics_memory_bytes)
            .unwrap_or_else(|| {
                limit_memory_bytes
                    .map(|v| v.min(DEFAULT_MAX_FUNCTION_METRICS_BYTES))
                    .unwrap_or(DEFAULT_MAX_FUNCTION_METRICS_BYTES)
            });
        let network = NetworkPolicy::from_config(config.network.as_ref())
            .map_err(|_| ApplyConfigError::InvalidNetworkConfig)?;

        self.metrics.set_function_limit(function_id.clone(), limit_metrics_memory_bytes);

        let http_listeners = config.triggers.iter()
            .flat_map(|v| v.http.iter())
            .flat_map(|v| v.iter())
            .map(|v| FunctionHttpListener {
                host: v.host.clone(),
            })
            .collect::<Vec<_>>();

        let env = {
            let mut env = HashMap::new();
            for var in config.env.into_iter().flatten() {
                env.insert(var.id, match var.source {
                    EnvValueSource::Value(v) => v,
                    EnvValueSource::File(v) => match fs::read_to_string(v).await {
                        Ok(v) => v,
                        Err(err) => if err.kind() == std::io::ErrorKind::NotFound {
                            continue;
                        } else {
                            todo!()
                        },
                    },
                });
            }

            env
        };

        let tenant_id = config.tenant_id.unwrap_or_else(|| function_id.as_string());

        let bindings_sql = config.bindings.iter()
            .flat_map(|v| v.sql.iter())
            .flat_map(|v| v.iter())
            .map(|v| (v.id.clone(), SqlBindingConfig {
                connection_id: uuid::Uuid::new_v4().to_string(),
                location: if v.in_memory.unwrap_or(false) {
                    SqlBindingConfigLocation::InMemory(uuid::Uuid::new_v4().to_string())
                } else {
                    SqlBindingConfigLocation::DatabaseId(v.database_id.clone())
                },
                busy_timeout: v.busy_timeout_ms.map(|v| Duration::from_millis(v)),
            }))
            .collect::<HashMap<_, _>>();

        let bindings_blob = config.bindings.iter()
            .flat_map(|v| v.blob.iter())
            .flat_map(|v| v.iter())
            .map(|v| (v.id.clone(), BlobBindingConfig {
                bucket: v.bucket.clone(),
            }))
            .collect::<HashMap<_, _>>();

        let bindings_kv = config.bindings.iter()
            .flat_map(|v| v.kv.iter())
            .flat_map(|v| v.iter())
            .map(|v| (v.id.clone(), KvBindingConfig {
                namespace: v.namespace.clone(),
            }))
            .collect::<HashMap<_, _>>();

        let bindings_functions = config.bindings.iter()
            .flat_map(|v| v.functions.iter())
            .flat_map(|v| v.iter())
            .map(|v| (
                v.host.clone().unwrap_or(v.function_id.clone()).to_lowercase(),
                FunctionBindingConfig {
                    function_id: FunctionId::new(&v.function_id),
                }
            ))
            .collect::<HashMap<_, _>>();

        let mut on_ready_rxs = Vec::new();

        for worker in self.workers_tx.iter() {
            let (on_ready, on_ready_rx) = oneshot::channel();
            on_ready_rxs.push(on_ready_rx);

            worker.send_async(WorkerMessage::FunctionDeploy(Box::new(FunctionDeployMessage {
                function_id: function_id.clone(),
                tenant_id: tenant_id.clone(),
                deployment_id: deployment_id.clone(),
                module: module.clone(),

                limit_memory_bytes: limit_memory_bytes.clone(),

                http_listeners: http_listeners.clone(),
                network: network.clone(),
                env: env.clone(),
                bindings_sql: bindings_sql.clone(),
                bindings_blob: bindings_blob.clone(),
                bindings_kv: bindings_kv.clone(),
                bindings_functions: bindings_functions.clone(),
                on_ready,
            }))).await.map_err(|_| ApplyConfigError::WorkerShutdown)?;
        }

        for on_ready_rx in on_ready_rxs {
            if on_ready_rx.await.is_err() {
                return Err(ApplyConfigError::WorkerShutdown);
            }
        }

        let cron_task_infos = config.triggers.iter()
            .flat_map(|v| v.cron.iter())
            .flat_map(|v| v.iter())
            .map(|v| CronTaskInfo {
                name: v.id.clone(),
                function_id: function_id.clone(),
                schedule: v.schedule.clone(),
            })
            .collect();
        self.runtime_state.set_cron_tasks(function_id.clone(), cron_task_infos);

        self.cron_tx.send_async(CronMessage::ScheduleSet {
            function_id,
            schedule: cron_triggers,
        }).await.map_err(|_| ApplyConfigError::CronTaskShutdown)
    }

    fn next_deployment_id(&self) -> FunctionDeploymentId {
        let deployment_id = FunctionDeploymentId::new(*self.deployment_id_counter.borrow());
        *self.deployment_id_counter.borrow_mut() += 1;
        deployment_id
    }
}

#[derive(Error, Debug)]
enum FunctionIdDetectionError {
    #[error("config path missing .fx.yaml extension")]
    PathMissingExtension,
    #[error("expected function path to be inside functions directory")]
    OutsideOfFunctionsDirectory,
    #[error("failed to resolve path of functions directory")]
    FunctionsDirectoryPathResolutionFailed,
    #[error("failed to resolve path of function")]
    FunctionPathResolutionFailed,
}

#[derive(Error, Debug)]
pub(crate) enum ApplyConfigError {
    #[error("failed to apply config. Cannot apply updated cron config because cron task shutdown")]
    CronTaskShutdown,
    #[error("failed to apply config because a worker is shut down")]
    WorkerShutdown,
    #[error("failed to apply config because failed to compile module")]
    CompilerError,
    #[error("function code not found")]
    FunctionCodeNotFound,
    #[error("failed to read function code")]
    FunctionCodeFailedToRead,
    #[error("invalid cron schedule")]
    InvalidCronSchedule,
    #[error("invalid network config")]
    InvalidNetworkConfig,
}
