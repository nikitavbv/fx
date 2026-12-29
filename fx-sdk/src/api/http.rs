pub use http::{HeaderName, HeaderValue, Uri};
use zerocopy::IntoBytes;

use {
    std::{str::FromStr, cell::LazyCell, task::Poll},
    http::{Method, HeaderMap},
    serde::Serialize,
    thiserror::Error,
    futures::{StreamExt, TryStreamExt, stream::{BoxStream, Stream}},
    bytes::Bytes,
    fx_types::{
        capnp,
        abi_http_capnp,
        abi::{
            FetchResult,
            FetchResultCode,
            FetchResultFuturePollResult,
            FetchResultSerializeResult,
            HttpBodyPollFrameResult,
            HttpFrameSerializeResult,
            HttpFrameSerializeResultCode,
            AbiOperationResultCode,
            FetchResultSerializeResultCode,
            FetchResultPollResultCode,
            ResourceMoveFromHostResult,
            FetchRequestHeaderSerializeResult,
            FetchRequestHeaderSerializeResultCode,
        },
    },
    crate::sys::{
        RESOURCE_SET,
        FetchRequestHeaderResourceId,
        BytesResource,
        fx_fetch,
        fx_fetch_result_future_poll,
        fx_fetch_result_future_drop,
        fx_fetch_result_serialize,
        fx_bytes_move,
        fx_http_body_poll_frame,
        fx_http_frame_serialize,
        fx_http_body_drop,
    },
};

pub struct HttpRequest(HttpRequestInner);

/// http request can be owned by host or function
enum HttpRequestInner {
    Host(FetchRequestHeaderResource),
    Function(HttpRequestData),
}

impl HttpRequest {
    pub fn new(method: Method, url: Uri) -> Self {
        Self(HttpRequestInner::Function(HttpRequestData::new(method, url)))
    }

    pub fn get(url: impl Into<String>) -> Result<Self, ()> {
        Ok(Self::new(Method::GET, url.into().parse().unwrap()))
    }

    pub fn post(url: impl Into<String>) -> Result<Self, ()> {
        Ok(Self::new(Method::POST, url.into().parse().unwrap()))
    }

    fn request_data(&self) -> &HttpRequestData {
        match &self.0 {
            HttpRequestInner::Host(v) => v.get(),
            HttpRequestInner::Function(v) => v,
        }
    }

    fn request_data_mut(&mut self) -> &mut HttpRequestData {
        match &mut self.0 {
            HttpRequestInner::Host(v) => v.get_mut(),
            HttpRequestInner::Function(v) => v,
        }
    }

    pub fn method(&self) -> &Method {
        &self.request_data().method
    }

    pub fn uri(&self) -> &Uri {
        &self.request_data().url
    }

    pub fn with_uri(mut self, uri: Uri) -> Self {
        self.request_data_mut().url = uri;
        self
    }

    pub fn with_query(mut self, query: &impl Serialize) -> Self {
        let query_string = serde_urlencoded::to_string(query).unwrap();

        let uri = self.request_data().url.clone();
        let mut parts = uri.into_parts();

        let new_path_and_query = match parts.path_and_query {
            Some(ref pq) => {
                match pq.query() {
                    Some(existing) => format!("{}?{}&{}", pq.path(), existing, query_string),
                    None => format!("{}?{}", pq.path(), query_string),
                }
            },
            None => format!("/?{}", query_string),
        };

        parts.path_and_query = Some(new_path_and_query.parse().unwrap());
        self.request_data_mut().url = Uri::from_parts(parts).unwrap();
        self
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.request_data().headers
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.request_data_mut().headers.insert(name, value);
        self
    }

    pub fn without_header(mut self, name: &HeaderName) -> Self {
        self.request_data_mut().headers.remove(name);
        self
    }

    pub fn with_body(mut self, body: impl IntoHttpBody) -> Self {
        self.request_data_mut().body = Some(body.into_http_body());
        self
    }

    pub fn with_json(self, body: &impl Serialize) -> Self {
        self.with_header(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        ).with_body(serde_json::to_vec(body).unwrap())
    }

    pub fn body(&mut self) -> Option<HttpBody> {
        self.request_data_mut().read_body()
    }

    #[allow(dead_code)]
    async fn body_into_bytes(&mut self) -> Option<Vec<u8>> {
        if let Some(v) = self.body() {
            v.read_all().await
        } else {
            None
        }
    }
}

impl From<FetchRequestHeaderResourceId> for HttpRequest {
    fn from(id: FetchRequestHeaderResourceId) -> Self {
        Self(HttpRequestInner::Host(FetchRequestHeaderResource::new(id)))
    }
}

struct FetchRequestHeaderResource(LazyCell<HttpRequestData, Box<dyn FnOnce() -> HttpRequestData + Send>>);

impl FetchRequestHeaderResource {
    fn new(id: FetchRequestHeaderResourceId) -> Self {
        Self(LazyCell::new(Box::new(move || {
            let result = std::mem::MaybeUninit::<FetchRequestHeaderSerializeResult>::zeroed();

            match FetchRequestHeaderSerializeResultCode::try_from(unsafe { crate::sys::fx_fetch_request_header_serialize(id.consume_for_ffi(), result.as_ptr() as u64) }) {
                Ok(FetchRequestHeaderSerializeResultCode::Ok) => {},
                Ok(FetchRequestHeaderSerializeResultCode::MemoryLimitExceeded) => panic!("memory limit exceeded while serializing request headers"),
                Ok(FetchRequestHeaderSerializeResultCode::FailedToAccessMemory)
                | Ok(FetchRequestHeaderSerializeResultCode::ArgumentOutOfMemoryBounds)
                | Ok(FetchRequestHeaderSerializeResultCode::ResourceNotFound)
                | Err(_) => todo!(),
            }

            let bytes = BytesResource::from(unsafe { result.assume_init() }.resource_id);
            let data = bytes.into_vec().unwrap();

            let resource_reader = capnp::serialize::read_message_from_flat_slice(&mut data.as_slice(), capnp::message::ReaderOptions::default()).unwrap();
            let request = resource_reader.get_root::<fx_types::abi_http_capnp::http_request::Reader>().unwrap();

            HttpRequestData {
                method: Method::from_bytes(request.get_method().unwrap().as_bytes()).unwrap(),
                url: Uri::from_str(request.get_uri().unwrap().to_str().unwrap()).unwrap(),
                headers: request.get_headers().unwrap().into_iter()
                    .map(|header| (
                        HeaderName::from_bytes(header.get_name().unwrap().as_bytes()).unwrap(),
                        HeaderValue::from_bytes(header.get_value().unwrap()).unwrap()
                    ))
                    .collect(),
                body: match request.get_body().unwrap().get_body().which().unwrap() {
                    abi_http_capnp::http_body::body::Which::Empty(_) => None,
                    abi_http_capnp::http_body::body::Which::Bytes(v) => Some(HttpBody::bytes(v.unwrap().to_vec())),
                    abi_http_capnp::http_body::body::Which::HostResource(resource_id) => Some(HttpBody::host_resource(resource_id)),
                    abi_http_capnp::http_body::body::Which::FunctionStream(_) => todo!(),
                },
            }
        })))
    }

    fn get(&self) -> &HttpRequestData {
        &self.0
    }

    fn get_mut(&mut self) -> &mut HttpRequestData {
        &mut self.0
    }
}

pub(crate) struct HttpRequestData {
    method: Method,
    url: Uri,
    headers: HeaderMap,
    body: Option<HttpBody>,
}

impl HttpRequestData {
    pub fn new(method: Method, url: Uri) -> Self {
        Self {
            method,
            url,
            headers: HeaderMap::new(),
            body: None,
        }
    }

    fn read_body(&mut self) -> Option<HttpBody> {
        self.body.take()
    }
}

#[derive(Debug, Error)]
pub enum ReadBodyError {}

pub struct HttpResponse {
    parts: http::response::Parts,
    body: HttpBody,
}

impl HttpResponse {
    pub fn new() -> Self {
        Self::from_parts(http::Response::builder().body(()).unwrap().into_parts().0)
    }

    pub fn from_parts(parts: http::response::Parts) -> Self {
        Self {
            parts,
            body: HttpBody::empty(),
        }
    }

    pub fn status(&self) -> &http::StatusCode {
        &self.parts.status
    }

    pub fn with_status(mut self, status: http::StatusCode) -> Self {
        self.parts.status = status;
        self
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.parts.headers
    }

    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.parts.headers.insert(name, value);
        self
    }

    pub fn into_parts(self) -> (http::response::Parts, HttpBody) {
        (self.parts, self.body)
    }

    pub fn into_body(self) -> HttpBody {
        self.body
    }

    pub fn with_body(mut self, body: impl Into<HttpBody>) -> Self {
        self.body = body.into();
        self
    }

    pub async fn bytes(self) -> Vec<u8> {
        self.into_body().map(|v| v.map(|v| v.to_vec())).try_concat().await.unwrap()
    }

    pub async fn text(self) -> String {
        String::from_utf8(self.bytes().await).unwrap()
    }
}

pub struct HttpBody(pub(crate) HttpBodyInner);

impl Default for HttpBody {
    fn default() -> Self {
        Self::empty()
    }
}

impl Drop for HttpBody {
    fn drop(&mut self) {
        if let HttpBodyInner::HostResource(resource_id) = &self.0 {
            unsafe { fx_http_body_drop(*resource_id) };
        }
    }
}

impl HttpBody {
    pub fn empty() -> Self {
        Self(HttpBodyInner::Empty)
    }

    pub fn bytes(bytes: Vec<u8>) -> Self {
        Self::stream(futures::stream::once(async { Ok(Bytes::from(bytes)) }).boxed())
    }

    pub fn stream(stream: BoxStream<'static, Result<Bytes, HttpStreamError>>) -> Self {
        Self(HttpBodyInner::Stream(stream))
    }

    pub fn host_resource(resource_id: u64) -> Self {
        Self(HttpBodyInner::HostResource(resource_id))
    }

    pub async fn read_all(self) -> Option<Vec<u8>> {
        match self.0 {
            HttpBodyInner::Empty => None,
            _ => Some(self.map(|v| v.map(|v| v.to_vec()))
                .try_fold(Vec::new(), |mut acc, chunk| {
                    acc.extend_from_slice(&chunk);
                    futures::future::ok(acc)
                })
                .await
                .unwrap()),
        }
    }

    pub(crate) fn into_inner(mut self) -> HttpBodyInner {
        std::mem::replace(&mut self.0, HttpBodyInner::Empty)
    }
}

impl Stream for HttpBody {
    type Item = Result<Bytes, HttpBodyStreamError>;

    fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        match &mut self.0 {
            HttpBodyInner::Empty => std::task::Poll::Ready(None),
            HttpBodyInner::Stream(stream) => stream.poll_next_unpin(cx)
                .map_err(|_| todo!()),
            HttpBodyInner::HostResource(resource_id) => {
                let mut result = std::mem::MaybeUninit::<HttpBodyPollFrameResult>::zeroed();

                match AbiOperationResultCode::try_from(unsafe { fx_http_body_poll_frame(*resource_id, result.as_mut_ptr() as u64) }) {
                    Ok(AbiOperationResultCode::Ok) => {},
                    Ok(AbiOperationResultCode::MemoryLimitExceeded) => return std::task::Poll::Ready(Some(Err(HttpBodyStreamError::MemoryLimitExceeded))),
                    Ok(AbiOperationResultCode::InternalRuntimeAssertionError) => return std::task::Poll::Ready(Some(Err(HttpBodyStreamError::InternalRuntimeError))),
                    Ok(AbiOperationResultCode::FailedToAccessMemory) | Ok(AbiOperationResultCode::ResultAddrOutOfMemoryBounds) | Err(_) => return std::task::Poll::Ready(Some(Err(HttpBodyStreamError::InternalSdkError))),
                }

                let result = unsafe { result.assume_init() };

                match result.tag {
                    0 => std::task::Poll::Ready({
                        let resource_id = result.http_frame_resource_id;
                        let mut result = std::mem::MaybeUninit::<HttpFrameSerializeResult>::zeroed();

                        match HttpFrameSerializeResultCode::try_from(unsafe { fx_http_frame_serialize(resource_id, result.as_mut_ptr() as u64) }) {
                            Ok(HttpFrameSerializeResultCode::Ok) => {},
                            Ok(HttpFrameSerializeResultCode::MemoryLimitExceeded) => return std::task::Poll::Ready(Some(Err(HttpBodyStreamError::MemoryLimitExceeded))),
                            _other => return std::task::Poll::Ready(Some(Err(HttpBodyStreamError::InternalSdkError))),
                        }

                        let result = unsafe { result.assume_init() };
                        let mut result_vec = vec![0; result.bytes_length as usize];
                        let bytes_move_result = unsafe { fx_bytes_move(result.bytes_resource_id, result_vec.as_mut_ptr() as u64) };
                        match ResourceMoveFromHostResult::try_from(bytes_move_result) {
                            Ok(ResourceMoveFromHostResult::Ok) => {},
                            Ok(ResourceMoveFromHostResult::ArgumentOutOfMemoryBounds)
                            | Ok(ResourceMoveFromHostResult::FailedToAccessMemory)
                            | Ok(ResourceMoveFromHostResult::ResourceNotFound)
                            | Err(_) => return std::task::Poll::Ready(Some(Err(HttpBodyStreamError::InternalSdkError))),
                        }

                        let frame_reader = capnp::serialize::read_message_from_flat_slice(&mut result_vec.as_slice(), capnp::message::ReaderOptions::default()).unwrap();
                        let frame = frame_reader.get_root::<abi_http_capnp::http_body_frame::Reader>().unwrap();

                        match frame.get_result().which().unwrap() {
                            abi_http_capnp::http_body_frame::result::Which::StreamEnd(_) => None,
                            abi_http_capnp::http_body_frame::result::Which::Bytes(v) => Some(Ok(Bytes::from(v.unwrap().to_vec()))),
                            abi_http_capnp::http_body_frame::result::Which::ResponseStreamReadError(()) => Some(Err(HttpBodyStreamError::FailedToRead)),
                        }
                    }),
                    1 => std::task::Poll::Pending,
                    2 => std::task::Poll::Ready(Some(Err(HttpBodyStreamError::InternalSdkError))),
                    _other => std::task::Poll::Ready(Some(Err(HttpBodyStreamError::AbiAssertionError))),
                }
            },
        }
    }
}

impl http_body::Body for HttpBody {
    type Data = bytes::Bytes;
    type Error = ReadBodyError;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        self.poll_next(cx)
            .map(|v| v.map(|v| v.map(http_body::Frame::data).map_err(|_| todo!())))
    }
}

#[derive(Debug, Error)]
pub enum HttpBodyStreamError {
    #[error("assertion failed during abi call")]
    AbiAssertionError,
    #[error("failed to read http stream")]
    FailedToRead,
    #[error("memory limit exceeded")]
    MemoryLimitExceeded,
    #[error("internal sdk error while reading http stream")]
    InternalSdkError,
    #[error("internal error on runtime side")]
    InternalRuntimeError,
}

impl axum::response::IntoResponse for HttpBody {
    fn into_response(self) -> axum::response::Response {
        axum::response::Response::new(axum::body::Body::from_stream(self))
    }
}

pub(crate) enum HttpBodyInner {
    Empty,
    Stream(BoxStream<'static, Result<Bytes, HttpStreamError>>),
    HostResource(u64),
}

pub async fn fetch(mut request: HttpRequest) -> Result<HttpResponse, FetchError> {
    let fetch = {
        let mut message = capnp::message::Builder::new_default();
        let mut fetch = message.init_root::<abi_http_capnp::http_request::Builder>();
        fetch.set_method(request.method().as_str());
        fetch.set_uri(request.uri().to_string());

        let headers = request.headers();
        {
            let mut capnp_headers = fetch.reborrow().init_headers(headers.len() as u32);
            for (i, (name, value)) in headers.iter().enumerate() {
                let mut h = capnp_headers.reborrow().get(i as u32);
                h.set_name(name.as_str());
                h.set_value(value.as_bytes());
            }
        }

        let mut request_body = fetch.init_body().init_body();
        match request.body() {
            Some(body) => match body.into_inner() {
                HttpBodyInner::Empty => request_body.set_empty(()),
                HttpBodyInner::Stream(stream) => request_body.set_function_stream(RESOURCE_SET.with_borrow_mut(|v| v.http_bodies.insert(HttpBody::stream(stream))).into()),
                HttpBodyInner::HostResource(resource_id) => request_body.set_host_resource(resource_id),
            },
            None => request_body.set_empty(()),
        }

        capnp::serialize::write_message_to_words(&message)
    };

    let mut result = std::mem::MaybeUninit::<FetchResult>::zeroed();
    match FetchResultCode::try_from(unsafe { fx_fetch(fetch.as_ptr() as u64, fetch.len() as u64, result.as_mut_ptr() as u64) }) {
        Ok(FetchResultCode::Ok) => {}
        Ok(FetchResultCode::MemoryLimitExceeded) => return Err(FetchError::MemoryLimitExceeded),
        Ok(FetchResultCode::FailedToAccessMemory)
        | Ok(FetchResultCode::ResultAddrOutOfMemoryBounds)
        | Err(_) => return Err(FetchError::InternalSdkError),
    }

    let result = unsafe { result.assume_init() };
    FetchResultFuture(result.future_resource_id).await
}

struct FetchResultFuture(u64);

impl Drop for FetchResultFuture {
    fn drop(&mut self) {
        unsafe { fx_fetch_result_future_drop(self.0) };
    }
}

impl Future for FetchResultFuture {
    type Output = Result<HttpResponse, FetchError>;

    fn poll(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Self::Output> {
        let mut result = std::mem::MaybeUninit::<FetchResultFuturePollResult>::zeroed();

        match FetchResultPollResultCode::try_from(unsafe { fx_fetch_result_future_poll(self.0, result.as_mut_ptr() as u64) }) {
            Ok(FetchResultPollResultCode::Ok) => {},
            Ok(FetchResultPollResultCode::MemoryLimitExceeded) => return std::task::Poll::Ready(Err(FetchError::MemoryLimitExceeded)),
            Ok(FetchResultPollResultCode::InternalRuntimeAssertionError) => return std::task::Poll::Ready(Err(FetchError::RuntimeInternalError)),
            Ok(FetchResultPollResultCode::FailedToAccessMemory)
            | Ok(FetchResultPollResultCode::ResultAddrOutOfMemoryBounds)
            | Ok(FetchResultPollResultCode::ResourceNotFound)
            | Err(_) => return std::task::Poll::Ready(Err(FetchError::InternalSdkError)),
        }

        let result = unsafe { result.assume_init() };

        match result.tag {
            1 => std::task::Poll::Pending,
            0 => std::task::Poll::Ready({
                let mut serialization_result = std::mem::MaybeUninit::<FetchResultSerializeResult>::zeroed();

                match FetchResultSerializeResultCode::try_from(unsafe { fx_fetch_result_serialize(result.fetch_result_resource_id, serialization_result.as_mut_ptr() as u64) }) {
                    Ok(FetchResultSerializeResultCode::Ok) => {},
                    Ok(FetchResultSerializeResultCode::MemoryLimitExceeded) => return std::task::Poll::Ready(Err(FetchError::MemoryLimitExceeded)),
                    Ok(FetchResultSerializeResultCode::InternalRuntimeAssertionError) => return std::task::Poll::Ready(Err(FetchError::RuntimeInternalError)),
                    Ok(FetchResultSerializeResultCode::FailedToAccessMemory)
                    | Ok(FetchResultSerializeResultCode::ResultAddrOutOfMemoryBounds)
                    | Ok(FetchResultSerializeResultCode::ResourceNotFound)
                    | Err(_) => return std::task::Poll::Ready(Err(FetchError::InternalSdkError)),
                }

                let result = unsafe { serialization_result.assume_init() };
                let mut result_vec = vec![0; result.bytes_length as usize];
                unsafe { fx_bytes_move(result.bytes_resource_id, result_vec.as_mut_ptr() as u64) };

                let resource_reader = capnp::serialize::read_message_from_flat_slice(&mut result_vec.as_slice(), capnp::message::ReaderOptions::default()).unwrap();
                let result = resource_reader.get_root::<abi_http_capnp::fetch_result::Reader>().unwrap();

                match result.get_result().which().unwrap() {
                    abi_http_capnp::fetch_result::result::Which::Ok(response) => {
                        let response = response.unwrap();
                        let mut parts = http::response::Builder::new()
                            .status(http::StatusCode::from_u16(response.get_status()).unwrap())
                            .body(())
                            .unwrap()
                            .into_parts()
                            .0;

                        for header in response.get_headers().unwrap() {
                            let name = HeaderName::from_bytes(header.get_name().unwrap().as_bytes()).unwrap();
                            let value = HeaderValue::from_bytes(header.get_value().unwrap().as_bytes()).unwrap();
                            parts.headers.append(name, value);
                        }

                        Ok(HttpResponse {
                            parts,
                            body: HttpBody::host_resource(response.get_body_resource_id()),
                        })
                    }
                    abi_http_capnp::fetch_result::result::Which::Error(err) => {
                        Err(match err.unwrap().get_error().which().unwrap() {
                            abi_http_capnp::fetch_error::error::Which::FailedToReadRequest(())
                            | abi_http_capnp::fetch_error::error::Which::BadRequest(())
                            | abi_http_capnp::fetch_error::error::Which::BodyHostResourceIdNotFound(()) => FetchError::InternalSdkError,
                            abi_http_capnp::fetch_error::error::ConnectionFailed(()) => FetchError::ConnectionFailed,
                            abi_http_capnp::fetch_error::error::NetworkPolicyDenied(()) => FetchError::NetworkPolicyDenied,
                            abi_http_capnp::fetch_error::error::MemoryLimitExceeded(()) => FetchError::MemoryLimitExceeded,
                            abi_http_capnp::fetch_error::error::ConnectionTimeout(()) => FetchError::ConnectionTimeout,
                            abi_http_capnp::fetch_error::error::ResponseTimeout(()) => FetchError::ResponseTimeout,
                            abi_http_capnp::fetch_error::error::Which::FunctionNotFound(()) => FetchError::FunctionNotFound,
                            abi_http_capnp::fetch_error::error::Which::FunctionInstantiationError(()) => FetchError::FunctionInstantiationError,
                            abi_http_capnp::fetch_error::error::Which::FunctionPanicked(()) => FetchError::FunctionPanicked,
                            abi_http_capnp::fetch_error::error::Which::FunctionCrashed(()) => FetchError::FunctionCrashed,
                            abi_http_capnp::fetch_error::error::Which::FunctionBusy(()) => FetchError::FunctionBusy,
                            abi_http_capnp::fetch_error::error::Which::FunctionIncorrectResponse(()) => FetchError::FunctionIncorrectResponse,
                            abi_http_capnp::fetch_error::error::Which::RuntimeShutdown(()) => FetchError::RuntimeShutdown,
                            abi_http_capnp::fetch_error::error::Which::RuntimeInternalError(()) => FetchError::RuntimeInternalError,
                        })
                    }
                }
            }),
            _other => Poll::Ready(Err(FetchError::InternalSdkError)),
        }
    }
}

#[derive(Debug, Error)]
pub enum FetchError {
    #[error("connection failed")]
    ConnectionFailed,
    #[error("request denied by network policy")]
    NetworkPolicyDenied,
    #[error("memory limit exceeded")]
    MemoryLimitExceeded,
    #[error("connection timeout")]
    ConnectionTimeout,
    #[error("response timeout")]
    ResponseTimeout,
    #[error("internal sdk error")]
    InternalSdkError,

    #[error("target rpc function not found")]
    FunctionNotFound,
    #[error("failed to create instance of target rpc function")]
    FunctionInstantiationError,
    #[error("target rpc function panicked")]
    FunctionPanicked,
    #[error("target rpc function crashed with unknown wasm trap")]
    FunctionCrashed,
    #[error("target rpc function was busy handling other request and could not accept a new one")]
    FunctionBusy,
    #[error("target rpc function returned incorrect response")]
    FunctionIncorrectResponse,
    #[error("runtime is being shutdown, new requests are not accepted")]
    RuntimeShutdown,
    #[error("request failed because of internal runtime error")]
    RuntimeInternalError,
}

pub trait IntoHttpBody {
    fn into_http_body(self) -> HttpBody;
}

impl IntoHttpBody for Vec<u8> {
    fn into_http_body(self) -> HttpBody {
        HttpBody::bytes(self)
    }
}

impl IntoHttpBody for &str {
    fn into_http_body(self) -> HttpBody {
        HttpBody::bytes(self.as_bytes().to_vec())
    }
}

impl IntoHttpBody for String {
    fn into_http_body(self) -> HttpBody {
        HttpBody::bytes(self.as_bytes().to_vec())
    }
}

impl IntoHttpBody for HttpBody {
    fn into_http_body(self) -> HttpBody {
        self
    }
}

pub trait IntoHttpResponseBody {
    fn into_bytes(self) -> Vec<u8>;
}

impl IntoHttpResponseBody for Vec<u8> {
    fn into_bytes(self) -> Vec<u8> { self }
}

impl IntoHttpResponseBody for String {
    fn into_bytes(self) -> Vec<u8> { self.as_bytes().to_vec() }
}

impl IntoHttpResponseBody for &str {
    fn into_bytes(self) -> Vec<u8> { self.as_bytes().to_vec() }
}

impl From<BoxStream<'static, Result<Bytes, HttpStreamError>>> for HttpBody {
    fn from(stream: BoxStream<'static, Result<Bytes, HttpStreamError>>) -> Self {
        HttpBody::stream(stream)
    }
}

impl From<&str> for HttpBody {
    fn from(value: &str) -> Self {
        HttpBody::bytes(value.as_bytes().to_vec())
    }
}

impl From<String> for HttpBody {
    fn from(value: String) -> Self {
        HttpBody::bytes(value.into_bytes())
    }
}

#[derive(Debug, Error)]
pub enum HttpStreamError {
    #[error("failed to read axum stream: {0:?}")]
    AxumStreamRead(axum::Error),
}
