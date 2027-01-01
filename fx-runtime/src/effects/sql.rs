use {
    std::{collections::HashMap, rc::Rc, cell::RefCell},
    thiserror::Error,
    futures::FutureExt,
    rusqlite::{Connection, params_from_iter, types::{ValueRef, ToSqlOutput}, ToSql},
    tokio::sync::oneshot,
    fx_types::{capnp, abi_sql_capnp},
    crate::{
        tasks::sql::{SqlTaskBatchError, SqlTaskMigrationError, SqlMessage, SqlExecMessage, SqlBatchMessage, SqlMigrateMessage, SqlController},
        function::{FunctionId, instance::FunctionInstanceState, memory_budget::{MemoryBudget, MemoryBudgeted}},
        effects::fetch::FetchProgress,
        triggers::http::{HttpBody, HttpBodyCollectError},
        definitions::bindings::SqlBindingConfig,
    },
};

#[derive(Debug)]
pub struct SqlRow {
    pub columns: Vec<SqlValue>,
}

#[derive(Clone, Debug)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

#[derive(Debug, Error, Clone)]
pub(crate) enum SqlMigrationError {
    #[error("binding with this name is not found")]
    BindingNotFound,
    #[error("database is locked")]
    DatabaseBusy,
    #[error("query timed out")]
    QueryTimeout,
    #[error("request is too large")]
    RequestTooLarge,
    #[error("value is too large")]
    ValueTooLarge,
    #[error("failed to read request")]
    FailedToReadRequest,
    #[error("failed to run migration because of incorrect request")]
    BadRequest,
    #[error("migration execution error: {message:?}")]
    MigrationExecutionError {
        message: Option<String>,
    },
    /// SqlError is very similar to MigrationExecutionError, but with more information available
    #[error("sql error: {message:?}")]
    SqlError {
        message: String,
    },
    #[error("runtime is being shut down")]
    RuntimeShutdown,
    #[error("unknown error in sql task")]
    UnknownError,
    #[error("error in runtime implementation of sql task")]
    RuntimeError,
}

impl From<SqlTaskMigrationError> for SqlMigrationError {
    fn from(err: SqlTaskMigrationError) -> Self {
        match err {
            SqlTaskMigrationError::DatabaseBusy => Self::DatabaseBusy,
            SqlTaskMigrationError::QueryTimeout => Self::QueryTimeout,
            SqlTaskMigrationError::ValueTooLarge => Self::ValueTooLarge,
            SqlTaskMigrationError::MigrationExecutionError { message } => Self::MigrationExecutionError { message },
            SqlTaskMigrationError::SqlError { message } => Self::SqlError { message },
            SqlTaskMigrationError::UnknownError => Self::UnknownError,
            SqlTaskMigrationError::RuntimeError => Self::RuntimeError,
        }
    }
}

#[derive(Debug, Error, Clone)]
pub(crate) enum SqlBatchError {
    #[error("binding with this name is not found")]
    BindingNotFound,
    #[error("database is locked")]
    DatabaseBusy,
    #[error("query timed out")]
    QueryTimeout,
    #[error("value is too large")]
    ValueTooLarge,
    #[error("statement failed: {reason:?}")]
    StatementFailed { reason: String },
    #[error("runtime is being shut down")]
    RuntimeShutdown,
    #[error("unknown error in sql task")]
    UnknownError,
    #[error("error in sql task runtime implementation")]
    RuntimeError,
    #[error("request is too large")]
    RequestTooLarge,
    #[error("failed to read request")]
    FailedToReadRequest,
}

impl From<SqlTaskBatchError> for SqlBatchError {
    fn from(err: SqlTaskBatchError) -> Self {
        match err {
            SqlTaskBatchError::DatabaseBusy => Self::DatabaseBusy,
            SqlTaskBatchError::QueryTimeout => Self::QueryTimeout,
            SqlTaskBatchError::ValueTooLarge => Self::ValueTooLarge,
            SqlTaskBatchError::StatementFailed { reason } => Self::StatementFailed { reason },
            SqlTaskBatchError::UnknownError => Self::UnknownError,
            SqlTaskBatchError::RuntimeError => Self::RuntimeError,
        }
    }
}

#[derive(Debug)]
pub struct Query {
    query: String,
    params: Vec<SqlValue>,
}

impl Query {
    pub fn new(query: String) -> Self {
        Self { query, params: Vec::new() }
    }

    pub fn with_param(mut self, param: SqlValue) -> Self {
        self.params.push(param);
        self
    }
}

#[derive(Debug)]
pub struct QueryResult {
    pub rows: Vec<Row>,
}

#[derive(Debug)]
pub struct Row {
    pub columns: Vec<SqlValue>,
}

pub struct SqlDatabase {
    connection: Connection,
}

impl SqlDatabase {
    #[allow(dead_code)]
    pub fn new(path: impl AsRef<std::path::Path>) -> Result<Self, SqlError> {
        Ok(Self::from_connection(
            Connection::open(path)
                .map_err(|err| SqlError::ConnectionOpen {
                    reason: err.to_string(),
                })?
        ))
    }

    pub fn in_memory() -> Result<Self, SqlError> {
        Ok(Self::from_connection(
            Connection::open_in_memory()
                .map_err(|err| SqlError::ConnectionOpen { reason: err.to_string() })?
        ))
    }

    fn from_connection(connection: Connection) -> Self {
        Self { connection }
    }

    pub fn exec(&self, query: Query) -> Result<QueryResult, SqlError> {
        let mut stmt = self.connection.prepare(&query.query)
            .map_err(|err| SqlError::QueryRun { reason: err.to_string() })?;
        let result_columns = stmt.column_count();

        let mut rows = stmt.query(params_from_iter(query.params))
            .map_err(|err| SqlError::QueryRun { reason: err.to_string() })?;

        let mut result_rows = Vec::new();

        while let Some(row) = rows.next().map_err(|err| SqlError::RowRead { reason: err.to_string() } )? {
            let mut row_columns = Vec::new();
            for column in 0..result_columns {
                let column = match row.get_ref(column) {
                    Ok(v) => v,
                    Err(err) => return Err(SqlError::ColumnGet { reason: err.to_string() }),
                };

                row_columns.push(match column {
                    ValueRef::Null => SqlValue::Null,
                    ValueRef::Integer(v) => SqlValue::Integer(v),
                    ValueRef::Real(v) => SqlValue::Real(v),
                    ValueRef::Text(v) => SqlValue::Text(
                        String::from_utf8(v.to_owned())
                            .map_err(|err| SqlError::FieldDecode { reason: err.to_string() })?,
                    ),
                    ValueRef::Blob(v) => SqlValue::Blob(v.to_owned()),
                });
            }
            result_rows.push(Row { columns: row_columns });
        }

        Ok(QueryResult { rows: result_rows })
    }
}

impl ToSql for SqlValue {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        match self {
            Self::Null => None::<i64>.to_sql(),
            Self::Integer(v) => v.to_sql(),
            Self::Real(v) => v.to_sql(),
            Self::Text(v) => v.to_sql(),
            Self::Blob(v) => v.to_sql(),
        }
    }
}

impl TryInto<i64> for SqlValue {
    type Error = SqlMappingError;
    fn try_into(self) -> Result<i64, Self::Error> {
        match self {
            Self::Integer(v) => Ok(v),
            _ => Err(SqlMappingError::WrongType),
        }
    }
}

impl TryInto<String> for SqlValue {
    type Error = SqlMappingError;
    fn try_into(self) -> Result<String, Self::Error> {
        match self {
            Self::Text(v) => Ok(v),
            _ => Err(SqlMappingError::WrongType),
        }
    }
}

impl TryFrom<&SqlValue> for i64 {
    type Error = SqlMappingError;
    fn try_from(value: &SqlValue) -> Result<Self, Self::Error> {
        match value {
            SqlValue::Integer(v) => Ok(*v),
            _ => Err(SqlMappingError::WrongType),
        }
    }
}

impl TryFrom<&SqlValue> for String {
    type Error = SqlMappingError;
    fn try_from(value: &SqlValue) -> Result<Self, Self::Error> {
        match value {
            SqlValue::Text(v) => Ok(v.clone()),
            _ => Err(SqlMappingError::WrongType),
        }
    }
}

#[derive(Error, Debug)]
pub enum SqlError {
    #[error("failed to decode field")]
    FieldDecode { reason: String },

    #[error("failed to get column")]
    ColumnGet { reason: String },

    #[error("failed to read row")]
    RowRead { reason: String },

    #[error("failed to run query: {reason}")]
    QueryRun { reason: String },

    #[error("failed to open database connection")]
    ConnectionOpen { reason: String },
}

#[derive(Error, Debug)]
pub enum SqlMappingError {
    #[error("wrong type")]
    WrongType,
}

/// Error produced by sql_query api call
#[derive(Debug, Error)]
pub(crate) enum SqlQueryError {
    #[error("binding with this name is not found")]
    BindingNotFound,
    #[error("database is locked")]
    DatabaseBusy,
    #[error("query timed out")]
    QueryTimeout,
    #[error("query result is too large")]
    ResultTooLarge,
    #[error("request is too large")]
    RequestTooLarge,
    #[error("runtime is being shutdown")]
    RuntimeShutdown,
    #[error("failed to read request")]
    FailedToReadRequest,
    #[error("bad sql query request")]
    BadRequest,
    #[error("sql statement error: {0:?}")]
    StatementError(String),
    #[error("failed to convert database text value to utf8 string")]
    TextValueDecodeError,
    #[error("unknown error in sql task")]
    UnknownError,
    #[error("error in runtime implementation of sql task")]
    RuntimeError,
}

/// SqlQueryExecutionError is a subset of SqlQueryError
impl From<SqlQueryExecutionError> for SqlQueryError {
    fn from(value: SqlQueryExecutionError) -> Self {
        match value {
            SqlQueryExecutionError::DatabaseBusy => Self::DatabaseBusy,
            SqlQueryExecutionError::QueryTimeout => Self::QueryTimeout,
            SqlQueryExecutionError::ResultTooLarge => Self::ResultTooLarge,
            SqlQueryExecutionError::StatementError(reason) => Self::StatementError(reason),
            SqlQueryExecutionError::TextValueDecodeError => Self::TextValueDecodeError,
            SqlQueryExecutionError::UnknownError => Self::UnknownError,
            SqlQueryExecutionError::RuntimeError => Self::RuntimeError,
        }
    }
}

/// Error that occured while executing sql query
#[derive(Debug, Error)]
pub(crate) enum SqlQueryExecutionError {
    #[error("database is locked")]
    DatabaseBusy,
    #[error("query timed out")]
    QueryTimeout,
    #[error("query result is too large")]
    ResultTooLarge,
    #[error("sql statement error: {0:?}")]
    StatementError(String),
    #[error("failed to convert database text value to utf8 string")]
    TextValueDecodeError,
    #[error("unknown error in sql task")]
    UnknownError,
    #[error("error in implementation of sql task")]
    RuntimeError,
}

pub(crate) fn handle_sql_request(state: &FunctionInstanceState, req: http::Request<MemoryBudgeted<HttpBody>>, fetch_progress: Rc<RefCell<FetchProgress>>) -> futures::future::LocalBoxFuture<'static, http::Response<HttpBody>> {
    match req.uri().path() {
        "/exec" => {
            let function_id = state.function_id.clone();
            let tenant_id = state.tenant_id.clone();
            let bindings = state.bindings.sql.clone();
            let sql_tx = state.runtime_services.sql.clone();
            let memory_budget = state.memory_budget.clone();

            async move {
                let exec_result = match handle_exec_request(function_id, tenant_id, bindings, sql_tx, memory_budget, req).await {
                    Ok(rows) if !rows_fit_in_capnp(&rows) => Err(SqlQueryError::ResultTooLarge),
                    other => other,
                };

                let mut message = capnp::message::Builder::new_default();
                let sql_exec_result_message = message.init_root::<abi_sql_capnp::sql_exec_result::Builder>();
                let sql_exec_result_message = sql_exec_result_message.init_result();

                match exec_result {
                    Ok(rows) => {
                        let mut response_rows = sql_exec_result_message.init_rows(rows.len() as u32);
                        for (index, result_row) in rows.into_iter().enumerate() {
                            let mut response_row_columns = response_rows.reborrow().get(index as u32).init_columns(result_row.columns.len() as u32);
                            for (column_index, value) in result_row.columns.into_iter().enumerate() {
                                let mut response_value = response_row_columns.reborrow().get(column_index as u32).init_value();
                                match value {
                                    SqlValue::Null => response_value.set_null(()),
                                    SqlValue::Integer(v) => response_value.set_integer(v),
                                    SqlValue::Real(v) => response_value.set_real(v),
                                    SqlValue::Text(v) => response_value.set_text(v),
                                    SqlValue::Blob(v) => response_value.set_blob(&v),
                                }
                            }
                        }
                    },
                    Err(err) => {
                        let mut response_error = sql_exec_result_message.init_error().init_error();
                        match err {
                            SqlQueryError::BindingNotFound => response_error.set_binding_not_found(()),
                            SqlQueryError::DatabaseBusy => response_error.set_database_busy(()),
                            SqlQueryError::QueryTimeout => response_error.set_query_timeout(()),
                            SqlQueryError::ResultTooLarge => response_error.set_result_too_large(()),
                            SqlQueryError::RequestTooLarge => response_error.set_request_too_large(()),
                            SqlQueryError::RuntimeShutdown => response_error.set_runtime_shutdown(()),
                            SqlQueryError::FailedToReadRequest => response_error.set_failed_to_read_request(()),
                            SqlQueryError::BadRequest => response_error.set_bad_request(()),
                            SqlQueryError::StatementError(reason) => response_error.set_statement_error(reason),
                            SqlQueryError::TextValueDecodeError => response_error.set_text_value_decode_error(()),
                            SqlQueryError::UnknownError => response_error.set_unknown_error(()),
                            SqlQueryError::RuntimeError => response_error.set_runtime_error(()),
                        }
                    }
                }

                let bytes = capnp::serialize::write_message_to_words(&message);

                http::Response::new(HttpBody::for_bytes(bytes.into()))
            }.boxed_local()
        },
        "/migrate" => {
            let function_id = state.function_id.clone();
            let tenant_id = state.tenant_id.clone();
            let bindings = state.bindings.sql.clone();
            let sql_controller = state.runtime_services.sql.clone();
            let memory_budget = state.memory_budget.clone();

            async move {
                *fetch_progress.borrow_mut() = FetchProgress::TaskStarted;

                let migrate_result = handle_migrate_request(function_id, tenant_id, bindings, sql_controller, memory_budget, req, fetch_progress).await;

                let mut message = capnp::message::Builder::new_default();

                let sql_migrate_result = message.init_root::<abi_sql_capnp::sql_migrate_result::Builder>();
                let mut sql_migrate_result = sql_migrate_result.init_result();

                match migrate_result {
                    Ok(_) => {
                        sql_migrate_result.set_ok(());
                    },
                    Err(err) => {
                        let mut response_error = sql_migrate_result.init_error().init_error();
                        match err {
                            SqlMigrationError::DatabaseBusy => response_error.set_database_busy(()),
                            SqlMigrationError::QueryTimeout => response_error.set_query_timeout(()),
                            SqlMigrationError::RequestTooLarge => response_error.set_request_too_large(()),
                            SqlMigrationError::ValueTooLarge => response_error.set_value_too_large(()),
                            SqlMigrationError::FailedToReadRequest => response_error.set_failed_to_read_request(()),
                            SqlMigrationError::BadRequest => response_error.set_bad_request(()),
                            SqlMigrationError::BindingNotFound => response_error.set_binding_not_found(()),
                            SqlMigrationError::MigrationExecutionError { message } => {
                                let mut execution_error = response_error.init_execution_error();
                                if let Some(message) = message {
                                    execution_error.set_message(message);
                                }
                            },
                            SqlMigrationError::SqlError { message } => response_error.set_sql_error(message),
                            SqlMigrationError::RuntimeShutdown => response_error.set_runtime_shutdown(()),
                            SqlMigrationError::UnknownError => response_error.set_unknown_error(()),
                            SqlMigrationError::RuntimeError => response_error.set_runtime_error(()),
                        }
                    }
                }

                let bytes = capnp::serialize::write_message_to_words(&message);

                http::Response::new(HttpBody::for_bytes(bytes.into()))
            }.boxed_local()
        },
        "/batch" => {
            let function_id = state.function_id.clone();
            let tenant_id = state.tenant_id.clone();
            let bindings = state.bindings.sql.clone();
            let sql_tx = state.runtime_services.sql.clone();
            let memory_budget = state.memory_budget.clone();

            async move {
                let bytes = HttpBody::collect_budgeted(req.into_body(), &memory_budget).await.map_err(|err| match err {
                    HttpBodyCollectError::MemoryLimitExceeded => SqlBatchError::RequestTooLarge,
                    HttpBodyCollectError::ReadFailed => SqlBatchError::FailedToReadRequest,
                });

                let request_reader = bytes.as_ref()
                    .map_err(|err| err.clone())
                    .and_then(|bytes| capnp::serialize::read_message_from_flat_slice(&mut bytes.as_ref(), capnp::message::ReaderOptions::default())
                        .map_err(|_| SqlBatchError::FailedToReadRequest)
                    );
                let message = request_reader.as_ref()
                    .map_err(|err| err.clone())
                    .and_then(|reader| reader.get_root::<abi_sql_capnp::sql_batch_request::Reader>().map_err(|_| SqlBatchError::FailedToReadRequest));

                let binding = message.as_ref()
                    .map_err(|err| err.clone())
                    .and_then(|v| v.get_binding().map_err(|_| SqlBatchError::FailedToReadRequest))
                    .and_then(|v| v.to_str().map_err(|_| SqlBatchError::FailedToReadRequest));
                let binding = binding.map(|binding| bindings.get(binding));

                let queries: Result<Vec<(String, Vec<SqlValue>)>, SqlBatchError> = message.as_ref()
                    .map_err(|err| err.clone())
                    .and_then(|v| v.get_queries().map_err(|_| SqlBatchError::FailedToReadRequest))
                    .and_then(|queries| {
                        queries.into_iter()
                            .map(|query| {
                                let statement = query.get_statement().map_err(|_| SqlBatchError::FailedToReadRequest)
                                    .and_then(|v| v.to_string().map_err(|_| SqlBatchError::FailedToReadRequest));

                                query.get_params()
                                    .map_err(|_| SqlBatchError::FailedToReadRequest)
                                    .and_then(|v| v.into_iter()
                                        .map(|v| v.get_value().which().map_err(|_| SqlBatchError::FailedToReadRequest).and_then(|v| match v {
                                            abi_sql_capnp::sql_value::value::Null(_) => Ok(SqlValue::Null),
                                            abi_sql_capnp::sql_value::value::Integer(v) => Ok(SqlValue::Integer(v)),
                                            abi_sql_capnp::sql_value::value::Real(v) => Ok(SqlValue::Real(v)),
                                            abi_sql_capnp::sql_value::value::Which::Text(v) => v.map_err(|_| SqlBatchError::FailedToReadRequest)
                                                .and_then(|v| v.to_string().map_err(|_| SqlBatchError::FailedToReadRequest))
                                                .map(SqlValue::Text),
                                            abi_sql_capnp::sql_value::value::Which::Blob(v) => v.map_err(|_| SqlBatchError::FailedToReadRequest).map(|v| SqlValue::Blob(v.to_vec())),
                                        }))
                                        .collect::<Result<_, _>>()
                                        .and_then(|params| statement.map(|statement| (statement, params)))
                                    )
                            })
                            .collect()
                    });

                let sql_batch_result = match queries.and_then(|v| binding.map(|t| (v, t))) {
                    Ok((queries, binding)) => match binding {
                        Some(binding) => {
                            let (response_tx, response_rx) = oneshot::channel();
                            match sql_tx.send_message(SqlMessage::Batch(SqlBatchMessage {
                                function_id,
                                tenant_id,
                                binding: binding.clone(),
                                queries,
                                response: response_tx,
                            })) {
                                Ok(()) => response_rx.await
                                    .map_err(|_| SqlBatchError::RuntimeShutdown)
                                    .and_then(|v| v.map_err(SqlBatchError::from)),
                                Err(()) => Err(SqlBatchError::RuntimeShutdown),
                            }
                        },
                        None => Err(SqlBatchError::BindingNotFound),
                    },
                    Err(err) => Err(err),
                };

                let mut message = capnp::message::Builder::new_default();
                let sql_batch_result_message = message.init_root::<abi_sql_capnp::sql_batch_result::Builder>();
                let mut sql_batch_result_message = sql_batch_result_message.init_result();

                match sql_batch_result {
                    Ok(_) => {
                        sql_batch_result_message.set_ok(());
                    },
                    Err(err) => {
                        let mut response_error = sql_batch_result_message.init_error().init_error();
                        match err {
                            SqlBatchError::DatabaseBusy => response_error.set_database_busy(()),
                            SqlBatchError::QueryTimeout => response_error.set_query_timeout(()),
                            SqlBatchError::BindingNotFound => response_error.set_binding_not_found(()),
                            SqlBatchError::StatementFailed { reason } => response_error.set_statement_failed(&reason),
                            SqlBatchError::RuntimeShutdown => response_error.set_runtime_shutdown(()),
                            SqlBatchError::UnknownError => response_error.set_unknown_error(()),
                            SqlBatchError::RuntimeError => response_error.set_runtime_error(()),
                            SqlBatchError::RequestTooLarge => response_error.set_request_too_large(()),
                            SqlBatchError::ValueTooLarge => response_error.set_value_too_large(()),
                            SqlBatchError::FailedToReadRequest => response_error.set_bad_request(()),
                        }
                    }
                }

                let bytes = capnp::serialize::write_message_to_words(&message);

                http::Response::new(HttpBody::for_bytes(bytes.into()))
            }.boxed_local()
        },
        _other => {
            let mut response = http::Response::new(HttpBody::for_bytes("not found.\n".into()));
            *response.status_mut() = http::StatusCode::NOT_FOUND;
            std::future::ready(response).boxed_local()
        }
    }
}

async fn handle_exec_request(function_id: FunctionId, tenant_id: String, bindings: HashMap<String, SqlBindingConfig>, sql_tx: SqlController, memory_budget: MemoryBudget, req: http::Request<MemoryBudgeted<HttpBody>>) -> Result<Vec<SqlRow>, SqlQueryError> {
    let bytes = HttpBody::collect_budgeted(req.into_body(), &memory_budget).await.map_err(|err| match err {
        HttpBodyCollectError::MemoryLimitExceeded => SqlQueryError::RequestTooLarge,
        HttpBodyCollectError::ReadFailed => SqlQueryError::FailedToReadRequest,
    })?;

    let request_reader = capnp::serialize::read_message_from_flat_slice(&mut bytes.as_ref(), capnp::message::ReaderOptions::default())
        .map_err(|_| SqlQueryError::FailedToReadRequest)?;
    let message = request_reader.get_root::<abi_sql_capnp::sql_exec_request::Reader>().map_err(|_| SqlQueryError::BadRequest)?;

    let binding = message.get_binding()
        .map_err(|_| SqlQueryError::BadRequest)?
        .to_str()
        .map_err(|_| SqlQueryError::BadRequest)?;
    let binding = bindings.get(binding);

    let params: Vec<SqlValue> = message.get_params()
        .map_err(|_| SqlQueryError::BadRequest)?
        .into_iter()
        .map(|v| v.get_value().which()
            .map_err(|_| SqlQueryError::BadRequest)
            .and_then(|v| match v {
                abi_sql_capnp::sql_value::value::Null(_) => Ok(SqlValue::Null),
                abi_sql_capnp::sql_value::value::Integer(v) => Ok(SqlValue::Integer(v)),
                abi_sql_capnp::sql_value::value::Real(v) => Ok(SqlValue::Real(v)),
                abi_sql_capnp::sql_value::value::Which::Text(v) => v.map_err(|_| SqlQueryError::BadRequest)
                    .and_then(|v| v.to_string().map_err(|_| SqlQueryError::BadRequest))
                    .map(SqlValue::Text),
                abi_sql_capnp::sql_value::value::Which::Blob(v) => v.map_err(|_| SqlQueryError::BadRequest).map(|v| SqlValue::Blob(v.to_vec())),
            })
        )
        .collect::<Result<Vec<_>, SqlQueryError>>()?;

    match binding {
        Some(binding) => {
            let (response_tx, response_rx) = oneshot::channel();
            sql_tx.send_message(SqlMessage::Exec(SqlExecMessage {
                function_id,
                tenant_id,
                binding: binding.clone(),
                statement: message.get_statement()
                    .map_err(|_| SqlQueryError::BadRequest)?
                    .to_string()
                    .map_err(|_| SqlQueryError::BadRequest)?,
                params,
                response: response_tx,
            })).map_err(|_| SqlQueryError::RuntimeShutdown)?;

            response_rx.await
                .map_err(|_| SqlQueryError::RuntimeShutdown)
                .and_then(|v| v.map_err(SqlQueryError::from))
        },
        None => Err(SqlQueryError::BindingNotFound),
    }
}

async fn handle_migrate_request(function_id: FunctionId, tenant_id: String, bindings: HashMap<String, SqlBindingConfig>, sql_controller: SqlController, memory_budget: MemoryBudget, req: http::Request<MemoryBudgeted<HttpBody>>, fetch_progress: Rc<RefCell<FetchProgress>>) -> Result<(), SqlMigrationError> {
    let bytes = HttpBody::collect_budgeted(req.into_body(), &memory_budget).await.map_err(|err| match err {
        HttpBodyCollectError::MemoryLimitExceeded => SqlMigrationError::RequestTooLarge,
        HttpBodyCollectError::ReadFailed => SqlMigrationError::FailedToReadRequest,
    })?;

    *fetch_progress.borrow_mut() = FetchProgress::BodyCollected;

    let message_reader = capnp::serialize::read_message_from_flat_slice(&mut bytes.as_ref(), capnp::message::ReaderOptions::default())
        .map_err(|_| SqlMigrationError::BadRequest);
    let message = message_reader.as_ref()
        .map_err(|err| err.clone())
        .and_then(|v| v.get_root::<abi_sql_capnp::sql_migrate_request::Reader>().map_err(|_| SqlMigrationError::BadRequest));

    // TODO: extract into helper function and use ? operator instead of and_then
    let binding = message.as_ref()
        .map_err(|err| err.clone())
        .and_then(|v| v.get_binding().map_err(|_| SqlMigrationError::BadRequest))
        .and_then(|v| v.to_str().map_err(|_| SqlMigrationError::BadRequest));
    let binding = binding.map(|v| bindings.get(v));

    match binding {
        Ok(Some(binding)) => {
            let (response_tx, response_rx) = oneshot::channel();

            let migrations: Result<Vec<String>, SqlMigrationError> = message
                .and_then(|v| v.get_migrations().map_err(|_| SqlMigrationError::BadRequest))
                .and_then(|v| v.into_iter()
                    .map(|v| v.map_err(|_| SqlMigrationError::BadRequest)
                        .and_then(|v| v.to_string().map_err(|_| SqlMigrationError::BadRequest)))
                    .collect());

            match migrations {
                Ok(migrations) => {
                    let send_result = sql_controller.send_message(SqlMessage::Migrate(SqlMigrateMessage {
                        function_id,
                        tenant_id,
                        binding: binding.clone(),
                        migrations,
                        response: response_tx,
                    }));

                    match send_result {
                        Ok(_) => {
                            *fetch_progress.borrow_mut() = FetchProgress::MessageEnqueued;

                            let response = match response_rx.await {
                                Ok(v) => v.map_err(SqlMigrationError::from),
                                Err(_) => Err(SqlMigrationError::RuntimeShutdown),
                            };

                            *fetch_progress.borrow_mut() = FetchProgress::ResponseReceived;

                            response
                        },
                        Err(_) => Err(SqlMigrationError::RuntimeShutdown),
                    }
                },
                Err(err) => Err(err),
            }
        },
        Ok(None) => Err(SqlMigrationError::BindingNotFound),
        Err(err) => Err(err),
    }
}

fn rows_fit_in_capnp(rows: &[SqlRow]) -> bool {
    const CAPNP_MAX_LIST_ELEMENTS: usize = (1 << 29) - 1;
    const CAPNP_MAX_TEXT_BYTES: usize = CAPNP_MAX_LIST_ELEMENTS - 1;
    const CAPNP_SQL_VALUE_WORDS: usize = 3;

    if rows.len() > CAPNP_MAX_LIST_ELEMENTS {
        return false;
    }
    for row in rows {
        if row.columns.len().saturating_mul(CAPNP_SQL_VALUE_WORDS) > CAPNP_MAX_LIST_ELEMENTS {
            return false;
        }
        for value in &row.columns {
            match value {
                SqlValue::Text(v) if v.len() > CAPNP_MAX_TEXT_BYTES => return false,
                SqlValue::Blob(v) if v.len() > CAPNP_MAX_LIST_ELEMENTS => return false,
                _ => {}
            }
        }
    }
    true
}
