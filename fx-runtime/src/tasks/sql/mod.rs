use {
    std::{
        collections::{HashMap, HashSet, VecDeque},
        path::{Path, PathBuf},
        rc::Rc,
        time::{Duration, Instant},
    },
    tokio::sync::oneshot,
    tracing::{debug, error},
    thiserror::Error,
    send_wrapper::SendWrapper,
    rusqlite::{
        hooks::{AuthAction, AuthContext, Authorization},
        limits::Limit,
    },
    crate::{
        definitions::bindings::{SqlBindingConfig, SqlBindingConfigLocation},
        effects::sql::{SqlValue, SqlQueryExecutionError, SqlRow},
        function::{FunctionId, memory_budget::EstimateMemoryUsage},
    },
};

pub(crate) use self::controller::SqlController;

mod controller;

const MAX_SQL_RESULT_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum SqlMessage {
    Migrate(SqlMigrateMessage),
    Exec(SqlExecMessage),
    Batch(SqlBatchMessage),
    Close {
        connection_id: String,
    },
}

#[derive(Debug)]
pub(crate) struct SqlExecMessage {
    pub(crate) function_id: FunctionId,
    pub(crate) tenant_id: String,
    pub(crate) binding: SqlBindingConfig,
    pub(crate) statement: String,
    pub(crate) params: Vec<SqlValue>,
    pub(crate) response: oneshot::Sender<Result<Vec<SqlRow>, SqlQueryExecutionError>>,
}

#[derive(Debug)]
pub(crate) struct SqlMigrateMessage {
    pub(crate) function_id: FunctionId,
    pub(crate) tenant_id: String,
    pub(crate) binding: SqlBindingConfig,
    pub(crate) migrations: Vec<String>,
    pub(crate) response: oneshot::Sender<Result<(), SqlTaskMigrationError>>,
}

#[derive(Debug)]
pub(crate) struct SqlBatchMessage {
    pub(crate) function_id: FunctionId,
    pub(crate) tenant_id: String,
    pub(crate) binding: SqlBindingConfig,
    pub(crate) queries: Vec<(String, Vec<SqlValue>)>,
    pub(crate) response: oneshot::Sender<Result<(), SqlTaskBatchError>>,
}

pub(crate) struct SqlWorkerQueryDoneMessage {
    worker_id: usize,
    tenant_id: String,
    function_id: FunctionId,
    migration_connection_id: Option<String>,
}

#[derive(Debug, Error)]
pub(crate) enum SqlConnectionInitError {
    #[error("database is locked")]
    DatabaseBusy,
    #[error("failed to init sql connection for unknown reasons")]
    UnknownError,
    #[error("failed to init sql connection because of error in sql task implementation")]
    RuntimeError,
}

#[derive(Debug, Error)]
pub(crate) enum SqlTaskMigrationError {
    #[error("database is locked")]
    DatabaseBusy,
    #[error("query timed out")]
    QueryTimeout,
    #[error("value is too large")]
    ValueTooLarge,
    #[error("migration execution error: {message:?}")]
    MigrationExecutionError {
        message: Option<String>,
    },
    #[error("sql error: {message:?}")]
    SqlError {
        message: String,
    },
    #[error("unknown error in sql task")]
    UnknownError,
    #[error("error in sql task implementation")]
    RuntimeError,
}

#[derive(Debug, Error)]
pub(crate) enum SqlTaskBatchError {
    #[error("database is locked")]
    DatabaseBusy,
    #[error("query timed out")]
    QueryTimeout,
    #[error("value is too large")]
    ValueTooLarge,
    #[error("statement failed: {reason:?}")]
    StatementFailed { reason: String },
    #[error("unknown error in sql task")]
    UnknownError,
    #[error("error in sql task implementation")]
    RuntimeError,
}

pub(crate) fn run_sql_coordinator(
    worker_count: usize,
    max_per_tenant: usize,
    max_per_function: usize,
    sql_rx: flume::Receiver<SqlMessage>,
    worker_txs: Vec<flume::Sender<SqlMessage>>,
    done_rx: flume::Receiver<SqlWorkerQueryDoneMessage>,
) {
    let tokio_runtime = match tokio::runtime::Builder::new_current_thread().build() {
        Ok(v) => v,
        Err(err) => {
            error!("failed to create tokio runtime for sql coordinator: {err:?}");
            return;
        },
    };

    let mut scheduler = SqlScheduler::new(worker_txs.len(), max_per_tenant, max_per_function);
    let mut pending_closes = HashMap::<String, usize>::new();
    let mut sql_rx_closed = false;

    tokio_runtime.block_on(async {
        loop {
            if sql_rx_closed {
                if scheduler.in_flight_total == 0 {
                    break;
                }
                match done_rx.recv_async().await {
                    Ok(done) => scheduler.finish(done),
                    Err(_) => break,
                }
                continue;
            }

            tokio::select! {
                msg = sql_rx.recv_async() => match msg {
                    Ok(SqlMessage::Close { connection_id }) => {
                        let closes = pending_closes.entry(connection_id.clone()).or_insert(0);
                        *closes += 1;
                        if *closes >= worker_count {
                            pending_closes.remove(&connection_id);
                            for tx in &worker_txs {
                                let _ = tx.send(SqlMessage::Close { connection_id: connection_id.clone() });
                            }
                        }
                    },
                    Ok(msg) => {
                        if !msg.is_cancelled() {
                            scheduler.enqueue(msg);
                            scheduler.dispatch(&worker_txs);
                        }
                    },
                    Err(_) => {
                        sql_rx_closed = true;
                    },
                },
                done = done_rx.recv_async() => match done {
                    Ok(done) => {
                        scheduler.finish(done);
                        scheduler.dispatch(&worker_txs);
                    },
                    Err(_) => break,
                },
            }
        }
    });
}

pub(crate) fn run_sql_task(
    worker_id: usize,
    databases_path: PathBuf,
    query_timeout: Option<Duration>,
    worker_rx: flume::Receiver<SqlMessage>,
    done_tx: flume::Sender<SqlWorkerQueryDoneMessage>,
) {
    let mut connections = HashMap::<String, rusqlite::Connection>::new();

    if !databases_path.exists() && let Err(err) = std::fs::create_dir_all(&databases_path) {
        error!("failed to create directory for databases: {err:?}. Stopping sql task.");
        return;
    }

    while let Ok(msg) = worker_rx.recv() {
        let done = match &msg {
            SqlMessage::Close { connection_id } => {
                connections.remove(connection_id);
                continue;
            },
            SqlMessage::Exec(v) => SqlWorkerQueryDoneMessage {
                worker_id,
                tenant_id: v.tenant_id.clone(),
                function_id: v.function_id.clone(),
                migration_connection_id: None,
            },
            SqlMessage::Batch(v) => SqlWorkerQueryDoneMessage {
                worker_id,
                tenant_id: v.tenant_id.clone(),
                function_id: v.function_id.clone(),
                migration_connection_id: None,
            },
            SqlMessage::Migrate(v) => SqlWorkerQueryDoneMessage {
                worker_id,
                tenant_id: v.tenant_id.clone(),
                function_id: v.function_id.clone(),
                migration_connection_id: Some(v.binding.connection_id.clone()),
            },
        };

        handle_sql_message(&databases_path, query_timeout, &mut connections, msg);

        if done_tx.send(done).is_err() {
            break;
        }
    }
}

fn handle_sql_message(
    databases_path: &Path,
    query_timeout: Option<Duration>,
    connections: &mut HashMap<String, rusqlite::Connection>,
    msg: SqlMessage,
) {
    use rusqlite::types::ValueRef;

    if msg.is_cancelled() {
        return;
    }

    let binding = match &msg {
        SqlMessage::Exec(v) => &v.binding,
        SqlMessage::Batch(v) => &v.binding,
        SqlMessage::Migrate(v) => &v.binding,
        SqlMessage::Close { .. } => return,
    };
    let connection_id = binding.connection_id.clone();
    let busy_timeout = binding.busy_timeout;

    let connection = match connections.entry(binding.connection_id.clone()) {
        std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
        std::collections::hash_map::Entry::Vacant(entry) => {
            debug!(database=connection_id, "creating new connection");
            let connection = match &binding.location {
                SqlBindingConfigLocation::InMemory(v) => rusqlite::Connection::open_with_flags(
                    format!("file:/{v}?vfs=memdb"),
                    rusqlite::OpenFlags::default()
                ).map_err(|err| {
                    error!("failed to open in-memory sqlite connection: {err:?}");
                    SqlConnectionInitError::RuntimeError
                }),
                SqlBindingConfigLocation::DatabaseId(database_id) => {
                    let mut database_path = databases_path.join(database_id);
                    database_path.add_extension("sqlite");
                    rusqlite::Connection::open(database_path).map_err(|err| {
                        error!("failed to open sqlite connection: {err:?}");
                        SqlConnectionInitError::RuntimeError
                    })
                },
            };

            debug!(database=connection_id, "created connection");
            let connection = connection
                .and_then(|connection| {
                    if let Some(busy_timeout) = binding.busy_timeout {
                        connection.busy_timeout(busy_timeout)
                            .map_err(|err| {
                                error!("failed to set busy timeout for connection: {err:?}");
                                SqlConnectionInitError::UnknownError
                            })?
                    }

                    Ok(connection)
                })
                .and_then(|connection| {
                    try_pragma_update(&connection, "journal_mode", "WAL")?;
                    Ok(connection)
                })
                .and_then(|connection| {
                    try_pragma_update(&connection, "synchronous", "NORMAL")?;
                    Ok(connection)
                })
                .and_then(|connection| {
                    connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_SQL_RESULT_BYTES as i32).map_err(|err| {
                        error!("failed to set sqlite length limit: {err:?}");
                        SqlConnectionInitError::RuntimeError
                    })?;
                    connection.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0).map_err(|err| {
                        error!("failed to set sqlite attach limit: {err:?}");
                        SqlConnectionInitError::RuntimeError
                    })?;
                    connection
                        .authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                            AuthAction::Pragma { pragma_name, pragma_value }
                                if is_allowed_pragma(pragma_name, pragma_value) => Authorization::Allow,
                            AuthAction::Attach { .. }
                            | AuthAction::Detach { .. }
                            | AuthAction::Pragma { .. } => Authorization::Deny,
                            _ => Authorization::Allow,
                        }))
                        .map_err(|err| {
                            error!("failed to set sqlite authorizer: {err:?}");
                            SqlConnectionInitError::RuntimeError
                        })?;
                    Ok(connection)
                });

            let result = match connection {
                Ok(connection) => Ok(entry.insert(connection)),
                Err(err) => Err(err),
            };

            debug!(database=connection_id, "connection setup finished");
            result
        }
    };

    match msg {
        SqlMessage::Exec(msg) => {
            debug!(database=connection_id, "running sql exec");
            let connection = match connection {
                Ok(v) => v,
                Err(err) => {
                    let _ = msg.response.send(Err(match err {
                        SqlConnectionInitError::DatabaseBusy => SqlQueryExecutionError::DatabaseBusy,
                        SqlConnectionInitError::UnknownError => SqlQueryExecutionError::UnknownError,
                        SqlConnectionInitError::RuntimeError => SqlQueryExecutionError::RuntimeError,
                    }));
                    return;
                }
            };

            with_progress_handler(connection, query_timeout, msg.response, |connection| {
                let mut stmt = match connection.prepare(&msg.statement) {
                    Ok(v) => v,
                    Err(err) => {
                        return Err(if is_interrupted_error(&err) {
                            SqlQueryExecutionError::QueryTimeout
                        } else if is_database_busy_error(&err) {
                            SqlQueryExecutionError::DatabaseBusy
                        } else if is_too_big_error(&err) {
                            SqlQueryExecutionError::ResultTooLarge
                        } else if let Some(statement_error) = is_statement_error(&err) {
                            SqlQueryExecutionError::StatementError(statement_error.clone())
                        } else {
                            error!("unknown sqlite error when preparing connection: {err:?}");
                            SqlQueryExecutionError::UnknownError
                        });
                    }
                };
                let result_columns = stmt.column_count();

                let mut rows = match stmt.query(rusqlite::params_from_iter(msg.params)) {
                    Ok(v) => v,
                    Err(err) => {
                        return Err(if is_interrupted_error(&err) {
                            SqlQueryExecutionError::QueryTimeout
                        } else if is_database_busy_error(&err) {
                            SqlQueryExecutionError::DatabaseBusy
                        } else if is_too_big_error(&err) {
                            SqlQueryExecutionError::ResultTooLarge
                        } else {
                            error!("failed to create sql query: {err:?}");
                            SqlQueryExecutionError::UnknownError
                        });
                    }
                };

                let mut total_result_bytes = 0usize;
                let mut result_rows = Vec::new();
                'rows_loop: loop {
                    let row = match rows.next() {
                        Ok(Some(v)) => v,
                        Ok(None) => break Ok(result_rows),
                        Err(err) => {
                            break Err(if is_interrupted_error(&err) {
                                SqlQueryExecutionError::QueryTimeout
                            } else if is_database_busy_error(&err) {
                                SqlQueryExecutionError::DatabaseBusy
                            } else if is_too_big_error(&err) {
                                SqlQueryExecutionError::ResultTooLarge
                            } else {
                                error!("unexpected error when reading rows from query response: {err:?}");
                                SqlQueryExecutionError::UnknownError
                            });
                        }
                    };

                    total_result_bytes = total_result_bytes.saturating_add(std::mem::size_of::<SqlRow>());
                    if total_result_bytes > MAX_SQL_RESULT_BYTES {
                        break 'rows_loop Err(SqlQueryExecutionError::ResultTooLarge);
                    }

                    let mut row_columns = Vec::with_capacity(result_columns);
                    for column in 0..result_columns {
                        let column = match row.get_ref(column) {
                            Ok(v) => v,
                            Err(err) => {
                                error!("unexpected error when getting column value: {err:?}");
                                break 'rows_loop Err(SqlQueryExecutionError::UnknownError);
                            },
                        };

                        total_result_bytes = total_result_bytes.saturating_add(column.estimated_memory_bytes());
                        if total_result_bytes > MAX_SQL_RESULT_BYTES {
                            break 'rows_loop Err(SqlQueryExecutionError::ResultTooLarge);
                        }

                        row_columns.push(match column {
                            ValueRef::Null => SqlValue::Null,
                            ValueRef::Integer(v) => SqlValue::Integer(v),
                            ValueRef::Real(v) => SqlValue::Real(v),
                            ValueRef::Text(v) => SqlValue::Text(
                                match String::from_utf8(v.to_owned()) {
                                    Ok(v) => v,
                                    Err(_) => {
                                        break 'rows_loop Err(SqlQueryExecutionError::TextValueDecodeError);
                                    }
                                },
                            ),
                            ValueRef::Blob(v) => SqlValue::Blob(v.to_owned()),
                        });
                    }
                    result_rows.push(SqlRow { columns: row_columns });
                }
            });

            debug!(database=connection_id, "running sql exec - done");
        },
        SqlMessage::Batch(msg) => {
            debug!(database=connection_id, "running sql batch");
            let connection = match connection {
                Ok(v) => v,
                Err(err) => {
                    let _ = msg.response.send(Err(match err {
                        SqlConnectionInitError::DatabaseBusy => SqlTaskBatchError::DatabaseBusy,
                        SqlConnectionInitError::UnknownError => SqlTaskBatchError::UnknownError,
                        SqlConnectionInitError::RuntimeError => SqlTaskBatchError::RuntimeError,
                    }));
                    return;
                },
            };

            with_progress_handler(connection, query_timeout, msg.response, |connection| {
                let txn = match connection.transaction() {
                    Ok(v) => v,
                    Err(err) => {
                        return Err(if is_interrupted_error(&err) {
                            SqlTaskBatchError::QueryTimeout
                        } else if is_database_busy_error(&err) {
                            SqlTaskBatchError::DatabaseBusy
                        } else {
                            error!("unexpected sqlite error when initializing transaction: {err:?}");
                            SqlTaskBatchError::UnknownError
                        });
                    }
                };

                let mut execution_result = Ok(());
                for (statement, params) in msg.queries {
                    match txn.execute(&statement, rusqlite::params_from_iter(params)) {
                        Ok(_) => {},
                        Err(err) if is_interrupted_error(&err) => {
                            execution_result = Err(SqlTaskBatchError::QueryTimeout);
                            break;
                        },
                        Err(err) if is_database_busy_error(&err) => {
                            execution_result = Err(SqlTaskBatchError::DatabaseBusy);
                            break;
                        },
                        Err(err) if is_too_big_error(&err) => {
                            execution_result = Err(SqlTaskBatchError::ValueTooLarge);
                            break;
                        },
                        Err(rusqlite::Error::SqliteFailure(_, Some(reason))) => {
                            execution_result = Err(SqlTaskBatchError::StatementFailed { reason });
                            break;
                        },
                        Err(rusqlite::Error::SqlInputError { error: _, msg: reason, sql: _, offset: _ }) => {
                            execution_result = Err(SqlTaskBatchError::StatementFailed { reason });
                            break;
                        },
                        Err(err) => {
                            error!("unexpected sqlite error when executing transaction statement: {err:?}");
                            execution_result = Err(SqlTaskBatchError::UnknownError);
                            break;
                        },
                    }
                }

                execution_result.and_then(|_| txn.commit().map_err(|err| {
                    if is_interrupted_error(&err) {
                        SqlTaskBatchError::QueryTimeout
                    } else if is_database_busy_error(&err) {
                        SqlTaskBatchError::DatabaseBusy
                    } else {
                        error!("unexpected sqlite error when committing transaction: {err:?}");
                        SqlTaskBatchError::UnknownError
                    }
                }))
            });

            debug!(database=connection_id, "running sql batch - done.");
        },
        SqlMessage::Migrate(msg) => {
            debug!(database=connection_id, "running migration, busy timeout: {busy_timeout:?}");
            let connection = match connection {
                Ok(v) => v,
                Err(err) => {
                    let _ = msg.response.send(Err(match err {
                        SqlConnectionInitError::DatabaseBusy => {
                            debug!("database busy when getting connection to run migration");
                            SqlTaskMigrationError::DatabaseBusy
                        },
                        SqlConnectionInitError::UnknownError => SqlTaskMigrationError::UnknownError,
                        SqlConnectionInitError::RuntimeError => SqlTaskMigrationError::RuntimeError,
                    }));
                    return;
                }
            };

            let rusqlite_migrations = msg.migrations.iter()
                .map(|migration| rusqlite_migration::M::up(migration))
                .collect();
            let migrations = rusqlite_migration::Migrations::new(rusqlite_migrations);

            with_progress_handler(connection, query_timeout, msg.response, |connection| {
                match migrations.to_latest(connection) {
                    Ok(_) => Ok(()),
                    Err(err) => match err {
                        rusqlite_migration::Error::RusqliteError { query: _, err } => match err {
                            rusqlite::Error::SqliteFailure(error, message) => match error.code {
                                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => {
                                    debug!("database busy when running migration");
                                    Err(SqlTaskMigrationError::DatabaseBusy)
                                },
                                rusqlite::ErrorCode::OperationInterrupted => Err(SqlTaskMigrationError::QueryTimeout),
                                rusqlite::ErrorCode::TooBig => Err(SqlTaskMigrationError::ValueTooLarge),
                                rusqlite::ErrorCode::Unknown => Err(SqlTaskMigrationError::MigrationExecutionError {
                                    message,
                                }),
                                other => {
                                    error!("unexpected rusqlite error code: {other:?}");
                                    Err(SqlTaskMigrationError::UnknownError)
                                },
                            },
                            rusqlite::Error::SqlInputError { error: _, msg, sql: _, offset: _ } => Err(SqlTaskMigrationError::SqlError {
                                message: msg,
                            }),
                            other => {
                                error!("unexpected rusqlite error: {other:?}");
                                Err(SqlTaskMigrationError::UnknownError)
                            },
                        },
                        other => {
                            error!("unexpected sqlite error: {other:?}");
                            Err(SqlTaskMigrationError::UnknownError)
                        },
                    }
                }
            });

            debug!(database=connection_id, "running migration - done.");
        },
        SqlMessage::Close { .. } => {},
    }
}

impl SqlMessage {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Exec(v) => v.response.is_closed(),
            Self::Batch(v) => v.response.is_closed(),
            Self::Migrate(v) => v.response.is_closed(),
            Self::Close { .. } => false,
        }
    }

    fn tenant_id(&self) -> Option<&str> {
        match self {
            Self::Exec(v) => Some(&v.tenant_id),
            Self::Batch(v) => Some(&v.tenant_id),
            Self::Migrate(v) => Some(&v.tenant_id),
            Self::Close { .. } => None,
        }
    }

    fn function_id(&self) -> Option<&FunctionId> {
        match self {
            Self::Exec(v) => Some(&v.function_id),
            Self::Batch(v) => Some(&v.function_id),
            Self::Migrate(v) => Some(&v.function_id),
            Self::Close { .. } => None,
        }
    }

    fn migration_connection_id(&self) -> Option<&str> {
        match self {
            Self::Migrate(v) => Some(&v.binding.connection_id),
            Self::Exec(_) | Self::Batch(_) | Self::Close { .. } => None,
        }
    }
}

struct SqlScheduler {
    max_per_tenant: usize,
    max_per_function: usize,
    idle_workers: Vec<usize>,
    tenants: HashMap<String, TenantQueueState>,
    tenant_order: VecDeque<String>,
    active_migrations: HashSet<String>,
    in_flight_total: usize,
}

#[derive(Default)]
struct TenantQueueState {
    in_flight: usize,
    functions: HashMap<FunctionId, FunctionQueueState>,
    function_order: VecDeque<FunctionId>,
    in_order: bool,
}

#[derive(Default)]
struct FunctionQueueState {
    in_flight: usize,
    queue: VecDeque<SqlMessage>,
    in_order: bool,
}

impl SqlScheduler {
    fn new(worker_count: usize, max_per_tenant: usize, max_per_function: usize) -> Self {
        Self {
            max_per_tenant,
            max_per_function,
            idle_workers: (0..worker_count).collect(),
            tenants: HashMap::new(),
            tenant_order: VecDeque::new(),
            active_migrations: HashSet::new(),
            in_flight_total: 0,
        }
    }

    fn enqueue(&mut self, msg: SqlMessage) {
        let Some(tenant_id) = msg.tenant_id().map(str::to_owned) else {
            return;
        };
        let Some(function_id) = msg.function_id().cloned() else {
            return;
        };

        let tenant = self.tenants.entry(tenant_id.clone()).or_default();
        let function = tenant.functions.entry(function_id.clone()).or_default();
        function.queue.push_back(msg);
        if !function.in_order {
            function.in_order = true;
            tenant.function_order.push_back(function_id);
        }
        if !tenant.in_order {
            tenant.in_order = true;
            self.tenant_order.push_back(tenant_id);
        }
    }

    fn dispatch(&mut self, worker_txs: &[flume::Sender<SqlMessage>]) {
        while !self.idle_workers.is_empty() {
            let mut dispatched = false;
            let tenant_count = self.tenant_order.len();

            for _ in 0..tenant_count {
                let Some(tenant_id) = self.tenant_order.pop_front() else {
                    break;
                };
                let Some(tenant) = self.tenants.get_mut(&tenant_id) else {
                    continue;
                };
                tenant.in_order = false;

                let mut picked = None;
                if tenant.in_flight < self.max_per_tenant {
                    let function_count = tenant.function_order.len();
                    for _ in 0..function_count {
                        let Some(function_id) = tenant.function_order.pop_front() else {
                            break;
                        };
                        let Some(function) = tenant.functions.get_mut(&function_id) else {
                            continue;
                        };
                        function.in_order = false;

                        while function.queue.front().is_some_and(SqlMessage::is_cancelled) {
                            function.queue.pop_front();
                        }
                        if function.queue.is_empty() {
                            if function.in_flight == 0 {
                                tenant.functions.remove(&function_id);
                            }
                            continue;
                        }

                        if function.in_flight < self.max_per_function {
                            let mut pos = 0;
                            while pos < function.queue.len() {
                                if function.queue[pos].is_cancelled() {
                                    function.queue.remove(pos);
                                    continue;
                                }
                                if function.queue[pos]
                                    .migration_connection_id()
                                    .is_none_or(|id| !self.active_migrations.contains(id))
                                {
                                    break;
                                }
                                pos += 1;
                            }

                            if pos < function.queue.len()
                                && let Some(msg) = function.queue.remove(pos)
                            {
                                function.in_flight += 1;
                                if !function.queue.is_empty() {
                                    function.in_order = true;
                                    tenant.function_order.push_back(function_id.clone());
                                }
                                picked = Some((function_id, msg));
                                break;
                            }
                        }

                        if !function.queue.is_empty() {
                            function.in_order = true;
                            tenant.function_order.push_back(function_id);
                        } else if function.in_flight == 0 {
                            tenant.functions.remove(&function_id);
                        }
                    }
                }

                if let Some((function_id, msg)) = picked {
                    let migration_conn = msg.migration_connection_id().map(str::to_owned);
                    let Some(worker_id) = self.idle_workers.pop() else {
                        break;
                    };
                    if worker_txs[worker_id].send(msg).is_ok() {
                        tenant.in_flight += 1;
                        self.in_flight_total += 1;
                        if let Some(conn_id) = migration_conn {
                            self.active_migrations.insert(conn_id);
                        }
                        if !tenant.function_order.is_empty() {
                            tenant.in_order = true;
                            self.tenant_order.push_back(tenant_id);
                        }
                        dispatched = true;
                        break;
                    } else if let Some(function) = tenant.functions.get_mut(&function_id) {
                        function.in_flight = function.in_flight.saturating_sub(1);
                    }
                } else if !tenant.function_order.is_empty() {
                    tenant.in_order = true;
                    self.tenant_order.push_back(tenant_id);
                } else if tenant.in_flight == 0 {
                    self.tenants.remove(&tenant_id);
                }
            }

            if !dispatched {
                break;
            }
        }
    }

    fn finish(&mut self, done: SqlWorkerQueryDoneMessage) {
        self.in_flight_total = self.in_flight_total.saturating_sub(1);
        if let Some(conn_id) = done.migration_connection_id {
            self.active_migrations.remove(&conn_id);
        }
        if let Some(tenant) = self.tenants.get_mut(&done.tenant_id) {
            tenant.in_flight = tenant.in_flight.saturating_sub(1);
            if let Some(function) = tenant.functions.get_mut(&done.function_id) {
                function.in_flight = function.in_flight.saturating_sub(1);
                if function.in_flight == 0 && function.queue.is_empty() {
                    tenant.functions.remove(&done.function_id);
                }
            }
            if tenant.in_flight == 0 && tenant.functions.is_empty() {
                self.tenants.remove(&done.tenant_id);
            }
        }
        self.idle_workers.push(done.worker_id);
    }
}

fn with_progress_handler<T: 'static>(
    connection: &mut rusqlite::Connection,
    query_timeout: Option<Duration>,
    response: oneshot::Sender<T>,
    f: impl FnOnce(&mut rusqlite::Connection) -> T,
) {
    let response = Rc::new(response);
    let response_for_handler = SendWrapper::new(Rc::clone(&response));
    let deadline = query_timeout.map(|timeout| Instant::now() + timeout);
    let _ = connection.progress_handler(10_000, Some(move || {
        response_for_handler.is_closed()
            || deadline.is_some_and(|deadline| Instant::now() >= deadline)
    }));
    let result = f(connection);
    let _ = connection.progress_handler(0, None::<fn() -> bool>);
    if let Ok(response) = Rc::try_unwrap(response) {
        let _ = response.send(result);
    }
}

fn is_allowed_pragma(name: &str, value: Option<&str>) -> bool {
    match name.to_ascii_lowercase().as_str() {
        "data_version" | "page_size" | "encoding" | "table_list" => value.is_none(),
        "case_sensitive_like"
        | "foreign_keys"
        | "defer_foreign_keys"
        | "ignore_check_constraints"
        | "legacy_alter_table"
        | "recursive_triggers"
        | "reverse_unordered_selects" => value.is_none_or(|v| {
            ["true", "false", "yes", "no", "on", "off", "1", "0"]
                .iter()
                .any(|boolean| v.eq_ignore_ascii_case(boolean))
        }),
        "table_info" | "table_xinfo" | "foreign_key_list" | "index_info" | "index_list" | "index_xinfo" => {
            value.is_some()
        }
        "foreign_key_check" | "quick_check" => true,
        "optimize" | "user_version" => value.is_none_or(|v| v.parse::<i64>().is_ok()),
        _ => false,
    }
}

fn try_pragma_update(connection: &rusqlite::Connection, pragma_name: &str, pragma_value: &str) -> Result<(), SqlConnectionInitError> {
    connection.pragma_update(None, pragma_name, pragma_value)
        .map_err(|err| {
            if is_database_busy_error(&err) {
                SqlConnectionInitError::DatabaseBusy
            } else {
                error!("unknown sqlite error when updating pragma for {pragma_name:?}: {err:?}");
                SqlConnectionInitError::UnknownError
            }
        })
}

fn is_interrupted_error(err: &rusqlite::Error) -> bool {
    err.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted)
}

fn is_database_busy_error(err: &rusqlite::Error) -> bool {
    let error_code = match err.sqlite_error() {
        Some(v) => v.code,
        None => return false,
    };
    error_code == rusqlite::ErrorCode::DatabaseBusy || error_code == rusqlite::ErrorCode::DatabaseLocked
}

fn is_too_big_error(err: &rusqlite::Error) -> bool {
    err.sqlite_error_code() == Some(rusqlite::ErrorCode::TooBig)
}

fn is_statement_error(err: &rusqlite::Error) -> Option<&String> {
    match err {
        rusqlite::Error::SqliteFailure(_, err) => err.as_ref(),
        _ => None,
    }
}
