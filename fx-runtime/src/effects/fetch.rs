use {
    std::{cell::RefCell, rc::Rc, time::Instant},
    hyper::body::Bytes,
    futures::{future::LocalBoxFuture, stream::BoxStream, StreamExt},
    send_wrapper::SendWrapper,
    thiserror::Error,
    tracing::warn,
    crate::{
        function::FunctionId,
        resources::resource::HttpBodyResourceKey,
        tasks::{
            worker::FunctionInvokeError,
            management::{ManagementMessage, FetchEventMessage, FetchEvent},
        },
        triggers::http::HttpBody,
    },
};

#[derive(Error, Debug, Clone)]
pub(crate) enum FetchResultError {
    #[error("failed to read request")]
    FailedToReadRequest,
    #[error("bad request")]
    BadRequest,
    #[error("bad request: body host resource for this id not found")]
    BodyHostResourceIdNotFound,

    #[error("connection failed")]
    ConnectionFailed,
    #[error("request denied by network policy")]
    NetworkPolicyDenied,
    #[error("connection timeout")]
    ConnectionTimeout,
    #[error("response timeout")]
    ResponseTimeout,

    #[error("rpc target function not found")]
    FunctionNotFound,
    #[error("failed to create instance of rpc target function")]
    FunctionInstantiationError,
    #[error("rpc target function panicked")]
    FunctionPanicked,
    #[error("rpc target function stopped execution with unknown wasm error")]
    FunctionCrashed,
    #[error("rpc target function is busy handling other requests and cannot accept a new one")]
    FunctionBusy,
    #[error("rpc target function returned incorrect response")]
    FunctionIncorrectResponse,
    #[error("runtime is being shut down, new requests are not accepted")]
    RuntimeShutdown,
    #[error("internal runtime assertion error")]
    InternalRuntimeAssertionError,
    #[error("internal runtime timeout error")]
    InternalRuntimeTimeoutError,
}

pub(crate) type FetchResultResource = Result<http::Response<HttpBody>, FetchResultError>;

#[allow(dead_code)] // fields are read by debugging helpers only
pub(crate) struct FetchResultFuture {
    pub(crate) future: SendWrapper<LocalBoxFuture<'static, FetchResultResource>>,
    pub(crate) uri: Result<http::Uri, FetchResultError>,
    pub(crate) started_at: Instant,
    pub(crate) progress: SendWrapper<Rc<RefCell<FetchProgress>>>,
    pub(crate) management: flume::Sender<ManagementMessage>,
    pub(crate) function_id: FunctionId,
    pub(crate) fetch_request_id: String,
    pub(crate) completed: bool,
}

impl Drop for FetchResultFuture {
    fn drop(&mut self) {
        if !self.completed {
            fetch_finished(&self.management, &self.function_id, &self.fetch_request_id);
        }
    }
}

#[derive(Debug)]
pub(crate) enum FetchProgress {
    Init,
    TaskStarted,
    BodyCollected,
    MessageEnqueued,
    ResponseReceived,
}

impl From<FunctionInvokeError> for FetchResultError {
    fn from(err: FunctionInvokeError) -> Self {
        match err {
            FunctionInvokeError::NotFound => Self::FunctionNotFound,
            FunctionInvokeError::FunctionPanicked => Self::FunctionPanicked,
            FunctionInvokeError::FunctionCrashed => Self::FunctionCrashed,
            FunctionInvokeError::FunctionBusy => Self::FunctionBusy,
            FunctionInvokeError::FunctionIncorrectResponse => Self::FunctionIncorrectResponse,
            FunctionInvokeError::FunctionInstantiationError => Self::FunctionInstantiationError,
            FunctionInvokeError::InternalRuntimeAssertionError => Self::InternalRuntimeAssertionError,
            FunctionInvokeError::InternalRuntimeTimeoutError => Self::InternalRuntimeTimeoutError,
        }
    }
}

impl From<crate::tasks::worker::local_worker_controller::invoke_function::FunctionInvokeError> for FetchResultError {
    fn from(err: crate::tasks::worker::local_worker_controller::invoke_function::FunctionInvokeError) -> Self {
        use crate::tasks::worker::local_worker_controller::invoke_function::FunctionInvokeError as SourceError;
        match err {
            SourceError::NotFound => Self::FunctionNotFound,
            SourceError::FunctionPanicked => Self::FunctionPanicked,
            SourceError::FunctionCrashed => Self::FunctionCrashed,
            SourceError::FunctionBusy => Self::FunctionBusy,
            SourceError::RuntimeShutdown => Self::RuntimeShutdown,
            SourceError::FunctionIncorrectResponse => Self::FunctionIncorrectResponse,
            SourceError::InternalRuntimeAssertionError => Self::InternalRuntimeAssertionError,
            SourceError::InternalRuntimeTimeoutError => Self::InternalRuntimeTimeoutError,
            SourceError::FunctionInstantiationError => Self::FunctionInstantiationError,
        }
    }
}

pub(crate) struct FetchResultWithBodyResource {
    pub(crate) parts: http::response::Parts,
    pub(crate) body: HttpBodyResourceKey,
}

impl FetchResultWithBodyResource {
    pub fn new(parts: http::response::Parts, body: HttpBodyResourceKey) -> Self {
        Self { parts, body }
    }
}

#[derive(Error, Debug)]
pub enum HttpStreamError {
    #[error("failed to read fetch response stream")]
    FetchResponseStreamError(reqwest::Error),
    #[error("failed to read http request body stream")]
    RequestBodyStreamError,
    #[error("failed to read http request body stream owned by function")]
    FunctionRequestBodyStreamError,
    #[error("failed to read response body stream")]
    ResponseBodyStreamError,
}

pub(crate) fn fetch_finished(management: &flume::Sender<ManagementMessage>, function_id: &FunctionId, fetch_request_id: &str) {
    if management.send(ManagementMessage::FetchEvent(FetchEventMessage {
        function_id: function_id.clone(),
        fetch_request_id: fetch_request_id.to_owned(),
        event: FetchEvent::Finished,
    })).is_err() {
        warn!("failed to send fetch finished event to management thread.");
    }
}

pub(crate) struct FetchBodyStream {
    inner: BoxStream<'static, Result<Bytes, HttpStreamError>>,
    management_tx: flume::Sender<ManagementMessage>,
    function_id: FunctionId,
    fetch_request_id: String,
    finished: bool,
}

impl FetchBodyStream {
    pub(crate) fn new(inner: BoxStream<'static, Result<Bytes, HttpStreamError>>, management_tx: flume::Sender<ManagementMessage>, function_id: FunctionId, fetch_request_id: String) -> Self {
        Self { inner, management_tx, function_id, fetch_request_id, finished: false }
    }

    fn finish(&mut self) {
        if !self.finished {
            self.finished = true;
            fetch_finished(&self.management_tx, &self.function_id, &self.fetch_request_id);
        }
    }
}

impl Drop for FetchBodyStream {
    fn drop(&mut self) {
        self.finish();
    }
}

impl futures::Stream for FetchBodyStream {
    type Item = Result<Bytes, HttpStreamError>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        let result = self.inner.poll_next_unpin(cx);
        if let std::task::Poll::Ready(None) = &result {
            self.finish();
        }

        result
    }
}
