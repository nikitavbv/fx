use {
    std::{rc::Rc, cell::RefCell, collections::HashMap, convert::Infallible, pin::Pin, task::Poll, time::{Duration, Instant}},
    tracing::{warn, error},
    futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::BoxStream, Stream},
    hyper::{Response, body::Bytes},
    http::StatusCode,
    http_body_util::BodyExt,
    send_wrapper::SendWrapper,
    thiserror::Error,
    crate::{
        function::{
            FunctionId,
            FunctionDeploymentId,
            deployment::{FunctionDeployment, FunctionDeploymentHandleRequestError},
            instance::{FunctionInstance, FunctionFramePollFuture, FunctionFramePollError, FunctionFrame},
            memory_budget::{MemoryBudget, MemoryBudgeted},
            resource::FunctionStreamResourceId,
        },
        effects::fetch::{FetchTracker, HttpStreamError},
        tasks::{
            worker::LocalWorkerController,
            management::{ManagementMessage, FunctionInvokedMessage, RequestEvent, RequestEventMessage},
        },
    },
};

const HTTP_PATH_NAMESPACE_INTERNAL: &str = "/_fx/";
const HEADER_REQUEST_ID: &str = "x-request-id";

pub(crate) struct HttpHandler {
    management_tx: flume::Sender<ManagementMessage>,
    http_hosts: Rc<RefCell<HashMap<String, FunctionId>>>,
    http_default: Rc<RefCell<Option<FunctionId>>>,
    functions: Rc<RefCell<HashMap<FunctionId, FunctionDeploymentId>>>,
    function_deployments: Rc<RefCell<HashMap<FunctionDeploymentId, Rc<FunctionDeployment>>>>,
    ready: tokio::sync::watch::Receiver<bool>,
}

impl HttpHandler {
    pub fn new(
        management_tx: flume::Sender<ManagementMessage>,
        http_hosts: Rc<RefCell<HashMap<String, FunctionId>>>,
        http_default: Rc<RefCell<Option<FunctionId>>>,
        functions: Rc<RefCell<HashMap<FunctionId, FunctionDeploymentId>>>,
        function_deployments: Rc<RefCell<HashMap<FunctionDeploymentId, Rc<FunctionDeployment>>>>,
        ready: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        Self {
            management_tx,
            http_hosts,
            http_default,
            functions,
            function_deployments,
            ready,
        }
    }
}

impl hyper::service::Service<hyper::Request<hyper::body::Incoming>> for HttpHandler {
    type Response = Response<HttpBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>>>>;

    fn call(&self, req: hyper::Request<hyper::body::Incoming>) -> Self::Future {
        let request_received_at = Instant::now();

        let host_header = req.headers().get("Host");
        let host_str = match host_header {
            Some(header) => match header.to_str() {
                Ok(v) => Some(v.to_owned()),
                Err(_) => {
                    return Box::pin(async move {
                        let mut response = Response::new(HttpBody::for_bytes(Bytes::from("invalid Host header\n".as_bytes())));
                        *response.status_mut() = StatusCode::BAD_REQUEST;
                        Ok(response)
                    });
                }
            },
            None => None,
        };

        let management_tx = self.management_tx.clone();
        let http_hosts = self.http_hosts.clone();
        let http_default = self.http_default.clone();
        let functions = self.functions.clone();
        let function_deployments = self.function_deployments.clone();
        let mut ready = self.ready.clone();

        Box::pin(async move {
            while !*ready.borrow() {
                if ready.changed().await.is_err() {
                    break;
                }
            }

            let target_function = host_str
                .and_then(|v| http_hosts.borrow().get(&v.to_lowercase()).cloned())
                .or_else(|| http_default.borrow().clone());
            let target_function_deployment_id = target_function.clone().and_then(|function_id| functions.borrow().get(&function_id).cloned());
            let target_function_deployment = target_function_deployment_id.and_then(|instance_id| function_deployments.borrow().get(&instance_id).cloned());

            let (target_function, target_function_deployment) = match (target_function, target_function_deployment) {
                (Some(function_id), Some(deployment)) => (function_id, deployment),
                _ => {
                    let mut response = Response::new(HttpBody::for_bytes(Bytes::from("no fx function found to handle this request.\n".as_bytes())));
                    *response.status_mut() = StatusCode::BAD_GATEWAY;
                    return Ok(response);
                }
            };

            let (header, body) = req.into_parts();
            let request_id = header.headers.get(HEADER_REQUEST_ID)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_owned())
                .unwrap_or_else(|| ulid::Ulid::new().to_string());

            if management_tx.send(ManagementMessage::RequestEvent(RequestEventMessage {
                request_id: request_id.clone(),
                function_id: target_function.clone(),
                event: RequestEvent::Started,
            })).is_err() {
                warn!("failed to send request started event to management thread.");
            }
            let tracker = RequestTracker::new(
                management_tx.clone(),
                request_id.clone(),
                target_function.clone(),
            );

            if header.uri.path().starts_with(HTTP_PATH_NAMESPACE_INTERNAL) {
                let mut response = Response::new(HttpBody::for_bytes(Bytes::from("not found.\n".as_bytes())));
                *response.status_mut() = StatusCode::NOT_FOUND;

                let response = response.map(|body| body.with_tracker(tracker));

                return Ok(response);
            }

            let function_future = target_function_deployment
                .handle_request(
                    Some(request_id.clone()),
                    http::Request::from_parts(header, ()),
                    Some(HttpBody::for_stream(
                        body.into_data_stream()
                            .map(|v| v.map_err(|_| HttpStreamError::RequestBodyStreamError))
                            .boxed()
                    )),
                );
            // no request timeout: a request may take as long as the client stays connected (like in
            // cloudflare workers, where http requests have no duration limit)
            let response = function_future.await;

            let mut response = match response {
                Ok(function_response) => function_response,
                Err(err) => match err {
                    FunctionDeploymentHandleRequestError::FunctionInstantiationError => {
                        let mut response = http::Response::new(HttpBody::for_bytes(Bytes::from("failed to start function to handle the request.\n")));
                        *response.status_mut() = StatusCode::BAD_GATEWAY;
                        response
                    },
                    FunctionDeploymentHandleRequestError::FunctionPanicked => {
                        let mut response = http::Response::new(HttpBody::for_bytes(Bytes::from("function panicked while handling request.\n")));
                        *response.status_mut() = StatusCode::BAD_GATEWAY;
                        response
                    },
                    FunctionDeploymentHandleRequestError::FunctionCrashed => {
                        let mut response = http::Response::new(HttpBody::for_bytes(Bytes::from("function crashed while handling request.\n")));
                        *response.status_mut() = StatusCode::BAD_GATEWAY;
                        response
                    },
                    FunctionDeploymentHandleRequestError::FunctionBusy => {
                        let mut response = http::Response::new(HttpBody::for_bytes(Bytes::from("function is busy handling other requests and cannot accept a new one.\n")));
                        *response.status_mut() = StatusCode::GATEWAY_TIMEOUT;
                        response
                    },
                    FunctionDeploymentHandleRequestError::FunctionMemoryLimitExceeded => {
                        let mut response = http::Response::new(HttpBody::for_bytes(Bytes::from("function exceeded memory limit.\n")));
                        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                        response
                    },
                    FunctionDeploymentHandleRequestError::FunctionIncorrectResponse => {
                        let mut response = http::Response::new(HttpBody::for_bytes(Bytes::from("function returned incorrect response.\n")));
                        *response.status_mut() = StatusCode::BAD_GATEWAY;
                        response
                    },
                    FunctionDeploymentHandleRequestError::AssertionError
                    | FunctionDeploymentHandleRequestError::RuntimeTimeout => {
                        error!("internal runtime error when handling http request: {err:?}");
                        let mut response = http::Response::new(HttpBody::for_bytes(Bytes::from("internal runtime error.\n")));
                        *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                        response
                    }
                }
            };

            if !response.headers().contains_key(HEADER_REQUEST_ID) && let Ok(request_id) = request_id.parse() {
                response.headers_mut().insert(HEADER_REQUEST_ID, request_id);
            }

            let response = response.map(|body| body.with_tracker(tracker));

            let invoked_event = FunctionInvokedMessage {
                request_id,
                total_duration: Instant::now() - request_received_at,
            };
            if management_tx.send_async(ManagementMessage::FunctionInvoked(invoked_event)).await.is_err() {
                warn!("failed to send function invoked event to management thread.");
            }

            Ok(response)
        })
    }
}

#[allow(dead_code)] // kept as a debugging tool: prints what a function is waiting on
fn format_pending_fetches(deployment: &FunctionDeployment) -> String {
    let instance = deployment.instance.borrow().clone();
    let store = match instance.store.try_lock() {
        Some(v) => v,
        None => return "store lock held".to_owned(),
    };

    let data = store.data();
    let mut grouped = HashMap::<Option<&http::Uri>, (u64, Duration, HashMap<String, u64>)>::new();

    for fetch in data.resource_set.fetch_result_futures.values() {
        let age = fetch.started_at.elapsed();
        let state = format!("{:?}", *fetch.progress.borrow());
        let entry = grouped.entry(fetch.uri.as_ref().ok()).or_insert_with(|| (0, age, HashMap::new()));
        entry.0 += 1;

        if age < entry.1 {
            entry.1 = age;
        }

        *entry.2.entry(state).or_insert(0) += 1;
    }

    let mut result = grouped
        .into_iter()
        .map(|(uri, (count, newest, states))| {
            let uri = match uri {
                Some(uri) => uri.to_string(),
                None => "invalid request uri".to_owned(),
            };

            let mut states = states.into_iter()
                .map(|(state, count)| format!("{state}: {count}"))
                .collect::<Vec<_>>();
            states.sort();

            format!("{uri} x{count} (newest {newest:?} ago; {})", states.join(", "))
        })
        .collect::<Vec<_>>();
    result.sort();

    if result.is_empty() {
        "none".to_owned()
    } else {
        result.join(", ")
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum HttpBodyCollectError {
    MemoryLimitExceeded,
    ReadFailed,
}

pub(crate) struct HttpBody {
    pub(crate) inner: HttpBodyInner,
    buffered_bytes: usize,
    tracker: Option<RequestTracker>,
    fetch_tracker: Option<FetchTracker>,
}

pub(crate) struct RequestTracker {
    management_tx: flume::Sender<ManagementMessage>,
    request_id: String,
    function_id: FunctionId,
    finished: bool,
}

impl RequestTracker {
    fn new(management_tx: flume::Sender<ManagementMessage>, request_id: String, function_id: FunctionId) -> Self {
        Self { management_tx, request_id, function_id, finished: false }
    }

    fn finish(&mut self) {
        if !self.finished {
            self.finished = true;
            if self.management_tx.send(ManagementMessage::RequestEvent(RequestEventMessage {
                request_id: self.request_id.clone(),
                function_id: self.function_id.clone(),
                event: RequestEvent::Finished,
            })).is_err() {
                warn!("failed to send request finished event to management thread.");
            }
        }
    }
}

impl Drop for RequestTracker {
    fn drop(&mut self) {
        self.finish();
    }
}
impl HttpBody {
    pub fn for_bytes(bytes: Bytes) -> Self {
        let len = bytes.len();
        let mut body = Self::for_stream(futures::stream::once(async { Ok(bytes) }).boxed());
        body.buffered_bytes = len;
        body
    }

    pub(crate) async fn collect_budgeted(
        mut body: MemoryBudgeted<Self>,
        budget: &MemoryBudget,
    ) -> Result<Bytes, HttpBodyCollectError> {
        let mut collected: Option<MemoryBudgeted<Vec<u8>>> = None;
        while let Some(frame) = body.frame().await {
            body.shrink();
            let frame = frame.map_err(|_| HttpBodyCollectError::ReadFailed)?;
            if let Ok(data) = frame.into_data() {
                let buf = match collected.as_mut() {
                    Some(buf) => buf,
                    None => collected.insert(
                        budget.try_wrap(Vec::new()).map_err(|_| HttpBodyCollectError::MemoryLimitExceeded)?,
                    ),
                };
                buf.try_extend_from_slice(&data).map_err(|_| HttpBodyCollectError::MemoryLimitExceeded)?;
            }
        }
        Ok(match collected {
            Some(buf) => Bytes::from_owner(buf),
            None => Bytes::new(),
        })
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }

    pub(crate) fn clear_buffered_bytes(&mut self) {
        self.buffered_bytes = 0;
    }

    pub(crate) fn set_fetch_tracker(&mut self, tracker: FetchTracker) {
        self.fetch_tracker = Some(tracker);
    }

    pub(crate) fn finish_fetch_tracker(&mut self) {
        if let Some(tracker) = self.fetch_tracker.as_mut() {
            tracker.finish();
        }
    }

    pub fn with_tracker(mut self, tracker: RequestTracker) -> Self {
        self.tracker = Some(tracker);
        self
    }

    pub fn for_function_stream(local_worker: LocalWorkerController, instance: Rc<FunctionInstance>, resource: FunctionStreamResourceId, request_id: Option<String>) -> Self {
        Self {
            inner: HttpBodyInner::FunctionStream(SendWrapper::new(FunctionStreamReader::new(local_worker, instance, resource, request_id))),
            buffered_bytes: 0,
            tracker: None,
            fetch_tracker: None,
        }
    }

    pub fn for_stream(stream: BoxStream<'static, Result<Bytes, HttpStreamError>>) -> Self {
        Self {
            inner: HttpBodyInner::Stream(stream),
            buffered_bytes: 0,
            tracker: None,
            fetch_tracker: None,
        }
    }
}

impl hyper::body::Body for HttpBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let result = match &mut self.inner {
            HttpBodyInner::FunctionStream(resource) =>
                resource.poll_frame(cx)
                    .map(|v| v.map(|v| v.map(|v| hyper::body::Frame::data(Bytes::from_owner(v))))
                        .map_err(std::io::Error::other)
                        .transpose()
                    ),
            HttpBodyInner::Stream(stream) => stream.poll_next_unpin(cx)
                .map(|v| v.map(|v|
                    v
                        .map(hyper::body::Frame::data)
                        .map_err(std::io::Error::other)
                )),
        };

        if let Poll::Ready(Some(_)) = &result {
            self.buffered_bytes = 0;
        } else if let Poll::Ready(None) = &result {
            if let Some(tracker) = self.tracker.as_mut() {
                tracker.finish();
            }
            if let Some(tracker) = self.fetch_tracker.as_mut() {
                tracker.finish();
            }
        }

        result
    }
}

pub(crate) enum HttpBodyInner {
    FunctionStream(SendWrapper<FunctionStreamReader>),
    Stream(BoxStream<'static, Result<Bytes, HttpStreamError>>),
}

mod function_stream_reader {
    use super::*;

    pub(crate) struct FunctionStreamReader {
        local_worker: LocalWorkerController,
        function: Rc<FunctionInstance>,
        resource_id: FunctionStreamResourceId,
        request_id: Option<String>,
        poll_future: Option<LocalBoxFuture<'static, Result<Option<FunctionFrame>, PollFrameError>>>,
    }

    impl Drop for FunctionStreamReader {
        fn drop(&mut self) {
            self.local_worker.http_body_drop(self.function.clone(), self.resource_id.clone());
        }
    }

    impl FunctionStreamReader {
        pub(crate) fn new(local_worker: LocalWorkerController, function: Rc<FunctionInstance>, resource_id: FunctionStreamResourceId, request_id: Option<String>) -> Self {
            Self {
                local_worker,
                function,
                resource_id,
                request_id,
                poll_future: None,
            }
        }
    }

    #[derive(Debug, Error)]
    pub(crate) enum PollFrameError {
        #[error("failed to read function stream because of internal error in sdk on function side")]
        InternalSdkError,
        #[error("internal runtime assertion error")]
        AssertionError,
        #[error("function panicked when polling frame")]
        FunctionPanicked,
        #[error("function crashed when polling frame")]
        FunctionCrashed,
        #[error("function is busy handling other requests and cannot handle this request right now")]
        FunctionBusy,
    }

    impl From<FunctionFramePollError> for PollFrameError {
        fn from(err: FunctionFramePollError) -> Self {
            match err {
                FunctionFramePollError::InternalSdkError => PollFrameError::InternalSdkError,
                FunctionFramePollError::AssertionError => PollFrameError::AssertionError,
                FunctionFramePollError::FunctionPanicked => PollFrameError::FunctionPanicked,
                FunctionFramePollError::FunctionCrashed => PollFrameError::FunctionCrashed,
                FunctionFramePollError::FunctionBusy => PollFrameError::FunctionBusy,
            }
        }
    }

    impl FunctionStreamReader {
        pub(crate) fn poll_frame(&mut self, context: &mut std::task::Context<'_>) -> Poll<Result<Option<FunctionFrame>, PollFrameError>> {
            let mut poll_future: LocalBoxFuture<'_, Result<Option<FunctionFrame>, PollFrameError>> = match self.poll_future.take() {
                Some(v) => v,
                None => {
                    let function = self.function.clone();
                    let resource_id = self.resource_id.clone();
                    let request_id = self.request_id.clone();

                    FunctionFramePollFuture::new(function.clone(), resource_id.clone(), request_id).map(|v| v.map_err(PollFrameError::from)).boxed_local()
                },
            };

            let result = poll_future.poll_unpin(context);
            if result.is_pending() {
                self.poll_future = Some(poll_future);
            }

            result
        }
    }

    impl Stream for FunctionStreamReader {
        type Item = Result<Bytes, PollFrameError>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Option<Self::Item>> {
            self.poll_frame(cx).map(|v| v.transpose().map(|v| v.map(Bytes::from_owner)))
        }
    }
}
pub(crate) use function_stream_reader::FunctionStreamReader;
