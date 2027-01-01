use {
    std::{path::PathBuf, sync::Arc, time::Duration},
    serde::Deserialize,
    thiserror::Error,
    tokio::{io, fs},
    crate::effects::logs::BoxLogger,
};

#[derive(Deserialize, Clone)]
pub struct ServerConfig {
    #[serde(skip_deserializing)]
    pub config_path: Option<PathBuf>,

    #[serde(default)]
    pub server: HttpServerConfig,
    pub workers: Option<usize>,

    pub functions_dir: String,
    pub cron_data_path: Option<String>,
    pub sql: Option<SqlConfig>,
    pub blob: Option<BlobConfig>,
    pub kv: Option<KvConfig>,

    pub management: Option<ManagementConfig>,

    pub logger: Option<LoggerConfig>,
    pub introspection: Option<IntrospectionConfig>,
}

impl ServerConfig {
    pub fn load(file_path: PathBuf) -> Self {
        let mut config: Self = serde_yml::from_slice(&std::fs::read(&file_path).unwrap()).unwrap();
        config.config_path = Some(file_path);
        config
    }
}

const DEFAULT_MAX_CONNECTIONS: usize = 512;
const DEFAULT_MAX_CONNECTIONS_PER_IP: usize = 256;

fn default_max_connections() -> Option<usize> {
    Some(DEFAULT_MAX_CONNECTIONS)
}

fn default_max_connections_per_ip() -> Option<usize> {
    Some(DEFAULT_MAX_CONNECTIONS_PER_IP)
}

#[derive(Deserialize, Clone)]
pub struct HttpServerConfig {
    #[serde(default)]
    pub port: ServerPort,
    #[serde(default = "default_max_connections")]
    pub max_connections: Option<usize>,
    #[serde(default = "default_max_connections_per_ip")]
    pub max_connections_per_ip: Option<usize>,
}

impl Default for HttpServerConfig {
    fn default() -> Self {
        Self {
            port: ServerPort::default(),
            max_connections: default_max_connections(),
            max_connections_per_ip: default_max_connections_per_ip(),
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct ServerPort {
    pub value: u16,
}

impl Default for ServerPort {
    fn default() -> Self {
        Self { value: 8080 }
    }
}

#[derive(Deserialize, Clone)]
pub struct SqlConfig {
    pub path: PathBuf,
    #[serde(default = "default_sql_query_timeout_ms")]
    pub query_timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_concurrent_queries_per_tenant: Option<usize>,
    #[serde(default)]
    pub max_concurrent_queries_per_function: Option<usize>,
}

impl Default for SqlConfig {
    fn default() -> Self {
        Self {
            path: "/var/lib/fx/sql".parse().unwrap(),
            query_timeout_ms: default_sql_query_timeout_ms(),
            max_concurrent_queries_per_tenant: None,
            max_concurrent_queries_per_function: None,
        }
    }
}

fn default_sql_query_timeout_ms() -> Option<u64> {
    Some(5_000)
}

#[derive(Deserialize, Clone)]
pub struct BlobConfig {
    pub path: PathBuf,
}

impl Default for BlobConfig {
    fn default() -> Self {
        Self {
            path: "/var/lib/fx/blob".parse().unwrap(),
        }
    }
}

#[derive(Deserialize, Clone)]
pub struct KvConfig {
    #[serde(default = "default_kv_max_memory_bytes_per_namespace")]
    pub max_memory_bytes_per_namespace: Option<usize>,
    #[serde(default = "default_kv_max_memory_bytes_per_tenant")]
    pub max_memory_bytes_per_tenant: Option<usize>,
}

impl Default for KvConfig {
    fn default() -> Self {
        Self {
            max_memory_bytes_per_namespace: default_kv_max_memory_bytes_per_namespace(),
            max_memory_bytes_per_tenant: default_kv_max_memory_bytes_per_tenant(),
        }
    }
}

fn default_kv_max_memory_bytes_per_namespace() -> Option<usize> {
    Some(32 * 1024 * 1024)
}

fn default_kv_max_memory_bytes_per_tenant() -> Option<usize> {
    Some(64 * 1024 * 1024)
}

#[derive(Deserialize, Clone)]
pub struct ManagementConfig {
    pub function_invocations_log_enabled: Option<bool>,
}

#[derive(Deserialize, Clone)]
#[serde(tag = "type")]
pub enum LoggerConfig {
    #[serde(rename = "stdout")]
    Stdout,
    #[serde(rename = "noop")]
    Noop,
    #[serde(rename = "http")]
    HttpLogger {
        endpoint: String,
    },
    #[serde(skip)]
    Custom(Arc<BoxLogger>),
}

impl PartialEq for LoggerConfig {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Stdout, Self::Stdout) => true,
            (Self::Noop, Self::Noop) => true,
            (Self::HttpLogger { endpoint }, Self::HttpLogger { endpoint: other_endpoint }) => endpoint == other_endpoint,
            (Self::Custom(_), Self::Custom(_)) => true,
            _other => false,
        }
    }
}

impl Eq for LoggerConfig {}

#[derive(Deserialize, Clone)]
pub struct IntrospectionConfig {
    pub enabled: bool,
    #[serde(default = "default_introspection_port")]
    pub port: u16,
}

fn default_introspection_port() -> u16 {
    9000
}

#[derive(Deserialize, Clone, Eq, PartialEq)]
pub struct FunctionConfig {
    #[serde(skip_deserializing)]
    pub config_path: Option<PathBuf>,
    pub tenant_id: Option<String>,
    pub logger: Option<LoggerConfig>,
    pub limits: Option<LimitsConfig>,
    pub network: Option<NetworkConfig>,
    pub code: Option<FunctionCodeConfig>,
    pub env: Option<Vec<EnvVariableConfig>>,
    pub triggers: Option<FunctionTriggersConfig>,
    pub bindings: Option<FunctionBindingsConfig>,
}

impl FunctionConfig {
    pub fn new(config_path: PathBuf) -> Self {
        Self {
            config_path: Some(config_path),
            tenant_id: None,
            logger: None,
            limits: None,
            network: None,
            code: None,
            env: None,
            triggers: None,
            bindings: None,
        }
    }

    pub fn with_tenant_id(mut self, tenant_id: String) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn with_limits(mut self, limits: LimitsConfig) -> Self {
        self.limits = Some(limits);
        self
    }

    pub fn with_network(mut self, network: NetworkConfig) -> Self {
        self.network = Some(network);
        self
    }

    pub fn with_code_inline(mut self, code: Vec<u8>) -> Self {
        self.code = Some(FunctionCodeConfig::Inline(code));
        self
    }

    pub fn with_env(self, id: String, value: String) -> Self {
        self.with_env_config(EnvVariableConfig {
            id,
            source: EnvValueSource::Value(value),
        })
    }

    pub fn with_env_config(mut self, config: EnvVariableConfig) -> Self {
        if self.env.is_none() {
            self.env = Some(Vec::new());
        }

        self.env.as_mut().unwrap().push(config);

        self
    }

    pub fn with_trigger_http(mut self, host: Option<String>) -> Self {
        if self.triggers.is_none() {
            self.triggers = Some(FunctionTriggersConfig::new());
        }

        self.triggers = self.triggers.map(|v| v.with_http(host));

        self
    }

    pub fn with_trigger_cron(mut self, id: String, schedule: String) -> Self {
        if self.triggers.is_none() {
            self.triggers = Some(FunctionTriggersConfig::new());
        }

        self.triggers = self.triggers.map(|v| v.with_cron(id, schedule));

        self
    }

    pub fn with_trigger_cron_config(mut self, config: FunctionCronTriggerConfig) -> Self {
        if self.triggers.is_none() {
            self.triggers = Some(FunctionTriggersConfig::new());
        }

        self.triggers = self.triggers.map(|v| v.with_cron_config(config));

        self
    }

    /// Used to configure server externally, for example, in integration tests.
    #[allow(dead_code)]
    pub fn with_binding_blob(mut self, id: String, bucket: String) -> Self {
        if self.bindings.is_none() {
            self.bindings = Some(FunctionBindingsConfig::new());
        }

        self.bindings = self.bindings.map(|v| v.with_blob(id, bucket));

        self
    }

    pub fn with_binding_sql(self, id: String, database_id: String) -> Self {
        self.with_binding_sql_config(SqlBindingConfig { id, database_id, in_memory: Some(false), busy_timeout_ms: None })
    }

    pub fn with_binding_sql_config(mut self, config: SqlBindingConfig) -> Self {
        if self.bindings.is_none() {
            self.bindings = Some(FunctionBindingsConfig::new());
        }

        self.bindings = self.bindings.map(|v| v.with_sql(config));

        self
    }

    pub fn with_binding_kv(mut self, id: String, namespace: String) -> Self {
        if self.bindings.is_none() {
            self.bindings = Some(FunctionBindingsConfig::new());
        }

        self.bindings = self.bindings.map(|v| v.with_kv(id, namespace));

        self
    }

    pub fn with_binding_function(mut self, config: FunctionBindingConfig) -> Self {
        if self.bindings.is_none() {
            self.bindings = Some(FunctionBindingsConfig::new());
        }

        self.bindings = self.bindings.map(|v| v.with_function(config));

        self
    }

    pub fn with_logger(mut self, logger: LoggerConfig) -> Self {
        self.logger = Some(logger);
        self
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct LimitsConfig {
    pub memory_bytes: Option<usize>,
    pub metrics_memory_bytes: Option<usize>,
}

impl LimitsConfig {
    pub fn new() -> Self {
        Self {
            memory_bytes: None,
            metrics_memory_bytes: None,
        }
    }

    pub fn with_memory_bytes(mut self, memory_bytes: usize) -> Self {
        self.memory_bytes = Some(memory_bytes);
        self
    }

    pub fn with_metrics_memory_bytes(mut self, metrics_memory_bytes: usize) -> Self {
        self.metrics_memory_bytes = Some(metrics_memory_bytes);
        self
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct NetworkConfig {
    pub allow: Option<Vec<String>>,
    pub deny: Option<Vec<String>>,
}

impl NetworkConfig {
    pub fn new() -> Self {
        Self {
            allow: None,
            deny: None,
        }
    }

    pub fn with_allow(mut self, allow: Vec<String>) -> Self {
        self.allow = Some(allow);
        self
    }

    pub fn with_deny(mut self, deny: Vec<String>) -> Self {
        self.deny = Some(deny);
        self
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
#[serde(untagged)]
pub enum FunctionCodeConfig {
    Path(String),
    Inline(Vec<u8>),
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct FunctionTriggersConfig {
    pub http: Option<Vec<FunctionHttpEndpointConfig>>,
    pub cron: Option<Vec<FunctionCronTriggerConfig>>,
}

impl FunctionTriggersConfig {
    pub fn new() -> Self {
        Self {
            http: None,
            cron: None,
        }
    }

    pub fn with_http(mut self, host: Option<String>) -> Self {
        self.http = Some(vec![FunctionHttpEndpointConfig::new(host)]);
        self
    }

    pub fn with_cron(self, id: String, schedule: String) -> Self {
        self.with_cron_config(FunctionCronTriggerConfig::new(id, schedule))
    }

    pub fn with_cron_config(mut self, config: FunctionCronTriggerConfig) -> Self {
        self.cron.get_or_insert(Vec::new()).push(config);
        self
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct FunctionHttpEndpointConfig {
    pub host: Option<String>,
}

impl FunctionHttpEndpointConfig {
    pub fn new(host: Option<String>) -> Self {
        Self {
            host,
        }
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct FunctionCronTriggerConfig {
    pub id: String,
    pub schedule: String,
    pub endpoint: Option<String>,
    pub timeout_ms: Option<u64>,
}

impl FunctionCronTriggerConfig {
    pub fn new(id: String, schedule: String) -> Self {
        Self {
            id,
            schedule,
            endpoint: None,
            timeout_ms: None,
        }
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout_ms = Some(timeout.as_millis() as u64);
        self
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct FunctionRabbitmqTriggerConfig {
    pub handler: String,
    pub queue: String,
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct FunctionBindingsConfig {
    pub sql: Option<Vec<SqlBindingConfig>>,
    pub blob: Option<Vec<BlobBindingConfig>>,
    pub kv: Option<Vec<KvBindingConfig>>,
    pub functions: Option<Vec<FunctionBindingConfig>>,
}

impl FunctionBindingsConfig {
    pub fn new() -> Self {
        Self {
            sql: None,
            blob: None,
            kv: None,
            functions: None,
        }
    }

    pub fn with_blob(mut self, id: String, bucket: String) -> Self {
        if self.blob.is_none() {
            self.blob = Some(Vec::new());
        }

        self.blob.as_mut().unwrap().push(BlobBindingConfig {
            id,
            bucket,
        });

        self
    }

    pub fn with_sql(mut self, config: SqlBindingConfig) -> Self {
        if self.sql.is_none() {
            self.sql = Some(Vec::new());
        }

        self.sql.as_mut().unwrap().push(config);

        self
    }

    pub fn with_kv(mut self, id: String, namespace: String) -> Self {
        if self.kv.is_none() {
            self.kv = Some(Vec::new());
        }

        self.kv.as_mut().unwrap().push(KvBindingConfig { id, namespace });

        self
    }

    pub fn with_function(mut self, config: FunctionBindingConfig) -> Self {
        if self.functions.is_none() {
            self.functions = Some(Vec::new());
        }

        self.functions.as_mut().unwrap().push(config);

        self
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct SqlBindingConfig {
    pub id: String,
    pub database_id: String,
    pub in_memory: Option<bool>,
    #[serde(skip)]
    pub busy_timeout_ms: Option<u64>,
}

impl SqlBindingConfig {
    pub fn new(id: String, database_id: String, in_memory: bool) -> Self {
        Self {
            id,
            database_id,
            in_memory: Some(in_memory),
            busy_timeout_ms: None,
        }
    }

    pub fn with_busy_timeout_ms(mut self, busy_timeout_ms: u64) -> Self {
        self.busy_timeout_ms = Some(busy_timeout_ms);
        self
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct BlobBindingConfig {
    pub id: String,
    pub bucket: String,
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct KvBindingConfig {
    pub id: String,
    pub namespace: String,
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct FunctionBindingConfig {
    pub id: String,
    pub function_id: String,
    pub host: Option<String>,
}

impl FunctionBindingConfig {
    pub fn new(id: String, function_id: String, host: Option<String>) -> Self {
        Self {
            id,
            function_id,
            host,
        }
    }
}

#[derive(Error, Debug)]
pub(crate) enum FunctionConfigLoadError {
    #[error("failed to read config file: {0:?}")]
    FailedToRead(io::Error),
    #[error("failed to parse config file: {0:?}")]
    FailedToParse(serde_yml::Error),
}

impl FunctionConfig {
    pub(crate) async fn load(file_path: PathBuf) -> Result<Self, FunctionConfigLoadError> {
        let mut config: Self = serde_yml::from_slice(
            &fs::read(&file_path).await
                .map_err(|err| FunctionConfigLoadError::FailedToRead(err))?
        ).map_err(|err| FunctionConfigLoadError::FailedToParse(err))?;
        config.config_path = Some(file_path);
        Ok(config)
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct EnvVariableConfig {
    pub id: String,
    #[serde(flatten)]
    pub source: EnvValueSource,
}

impl EnvVariableConfig {
    pub fn file(id: impl Into<String>, file_path: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            source: EnvValueSource::File(file_path.into().parse().unwrap()),
        }
    }
}

#[derive(Deserialize, Debug, Clone, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum EnvValueSource {
    Value(String),
    File(PathBuf),
}
