use {
    std::{collections::HashMap, task::{Poll, Waker}, cell::{Cell, RefCell}, rc::{Rc, Weak}, time::Duration},
    tracing::{error, warn},
    thiserror::Error,
    futures_intrusive::sync::LocalMutex,
    futures::{FutureExt, future::LocalBoxFuture},
    wasmtime::{AsContextMut, AsContext},
    send_wrapper::SendWrapper,
    fx_types::{abi::{FunctionHttpBodyFramePollResult, FunctionResponsePollResult}, capnp, abi_http_capnp},
    crate::{
        function::{abi::function_memory::FunctionMemory, resource::FunctionStreamResourceId},
        effects::{
            logs::LogMessageEvent,
            metrics::FunctionMetricsState,
        },
        tasks::{sql::SqlController, worker::{LocalWorkerController, CpuScheduler, CpuPermit}, kv::KvMessage, blob::BlobMessage, management::ManagementMessage},
        definitions::{
            bindings::{SqlBindingConfig, BlobBindingConfig, FunctionBindingConfig, KvBindingConfig},
            network::NetworkPolicy,
        },
        resources::{
            FunctionResourceId,
            FunctionResources,
        },
        triggers::http::HttpBody,
    },
    super::{
        FunctionId,
        deployment::DeploymentDropGuard,
        memory_budget::{InstanceMemoryLimiter, MemoryBudget, MemoryBudgeted, MemoryLimitExceeded},
    },
    self::store_lock::StoreLockAcquireError,
};

const SCHEDULING_YIELD_INTERVALS: u64 = 5;

pub(crate) struct FunctionInstance {
    // lifecycle flags:
    pub(crate) has_panicked: RefCell<bool>,
    // wasm instance:
    pub(crate) store: LocalMutex<wasmtime::Store<FunctionInstanceState>>,
    memory: wasmtime::Memory,
    // fx apis:
    fn_http_body_frame_poll: wasmtime::TypedFunc<u64, u64>,
    fn_http_body_drop: wasmtime::TypedFunc<u64, ()>,
    fn_bytes_drop: wasmtime::TypedFunc<u64, ()>,
    fn_background_task_poll: wasmtime::TypedFunc<u64, u64>,
    fn_function_response_poll: wasmtime::TypedFunc<u64, u64>,
    fn_function_response_drop: wasmtime::TypedFunc<u64, ()>,
    // triggers:
    fn_handler: wasmtime::TypedFunc<u64, u64>,
    _deployment_guard: Rc<DeploymentDropGuard>,
}

impl FunctionInstance {
    pub async fn new(
        wasmtime: &wasmtime::Engine,
        runtime_services: RuntimeServices,
        limit_memory_bytes: Option<usize>,
        function_id: FunctionId,
        tenant_id: String,
        instance_template: &wasmtime::InstancePre<FunctionInstanceState>,
        bindings: InstanceBindings,
        deployment_guard: Rc<DeploymentDropGuard>,
    ) -> Result<Rc<Self>, FunctionInstanceInitError> {
        let mut store = wasmtime::Store::new(wasmtime, FunctionInstanceState::new(
            runtime_services,
            limit_memory_bytes,
            function_id,
            tenant_id,
            bindings,
        ).map_err(FunctionInstanceInitError::from)?);
        store.limiter(|state| &mut state.limits);
        store.epoch_deadline_callback(|mut store_ctx| {
            let data = store_ctx.data_mut();
            data.preempted = true;
            let nested = data.active_cpu_permit.borrow().as_ref().is_some_and(|permit| permit.is_nested());
            if let Some(permit) = data.active_cpu_permit.borrow_mut().take() {
                permit.release_preempted();
            }
            let cpu_scheduler = data.runtime_services.cpu_scheduler.clone();
            let tenant_id = data.tenant_id.clone();
            let active_cpu_permit = data.active_cpu_permit.clone();
            Ok(wasmtime::UpdateDeadline::YieldCustom(SCHEDULING_YIELD_INTERVALS, async move {
                if nested {
                    tokio::time::sleep(Duration::ZERO).await;
                    tokio::task::yield_now().await;
                }
                let permit = cpu_scheduler.acquire(&tenant_id).await;
                *active_cpu_permit.borrow_mut() = Some(permit);
            }.boxed()))
        });

        let instance = {
            let _cpu_guard = prepare_wasm_call(&mut store).await;
            instance_template.instantiate_async(&mut store).await
        }
            .map_err(|err| {
                error!("failed to instantiate instance template: {err:?}");
                FunctionInstanceInitError::UnknownError
            })?;

        let memory = instance.get_memory(store.as_context_mut(), "memory")
            .ok_or(FunctionInstanceInitError::MissingMemory)?;

        let fn_http_body_frame_poll = instance.get_typed_func(store.as_context_mut(), "_fx_http_body_frame_poll")
            .map_err(|_| FunctionInstanceInitError::MissingExport)?;
        let fn_http_body_drop = instance.get_typed_func(store.as_context_mut(), "_fx_http_body_drop")
            .map_err(|_| FunctionInstanceInitError::MissingExport)?;

        let fn_bytes_drop = instance.get_typed_func(store.as_context_mut(), "_fx_bytes_drop")
            .map_err(|_| FunctionInstanceInitError::MissingExport)?;
        let fn_background_task_poll = instance.get_typed_func(store.as_context_mut(), "_fx_background_task_poll")
            .map_err(|_| FunctionInstanceInitError::MissingExport)?;
        let fn_function_response_poll = instance.get_typed_func(store.as_context_mut(), "_fx_function_response_poll")
            .map_err(|_| FunctionInstanceInitError::MissingExport)?;
        let fn_function_response_drop = instance.get_typed_func(store.as_context_mut(), "_fx_function_response_drop")
            .map_err(|_| FunctionInstanceInitError::MissingExport)?;

        let fn_handler = instance.get_typed_func(store.as_context_mut(), "__fx_handler")
            .map_err(|_| FunctionInstanceInitError::MissingExport)?;

        // We are using async calls to exported functions to enable epoch-based preemption.
        // We also allow functions to handle concurrent requests. That introduces an interesting
        // edge case: once preempted, function has to resume execution for the same future and
        // request that triggered it. You cannot just resume execution with a different function call.
        // That means that while we use call_async, we need somehow to guarantee that each function
        // call will be executed to completion before fx function does anything else.
        // Using tokio::sync::Mutex would go against the idea of having no sync between threads and atomics,
        // so given this is a single-threaded runtime, we can use LocalMutex instead.
        let store = LocalMutex::new(store, false);

        let instance = Rc::new(Self {
            has_panicked: RefCell::new(false),
            store,
            memory,
            fn_http_body_frame_poll,
            fn_http_body_drop,
            fn_bytes_drop,
            fn_background_task_poll,
            fn_function_response_poll,
            fn_function_response_drop,
            fn_handler,
            _deployment_guard: deployment_guard,
        });

        instance.store.lock().await.data_mut().self_instance = send_wrapper::SendWrapper::new(Rc::downgrade(&instance));

        Ok(instance)
    }

    fn handle_call_error(&self, err: wasmtime::Error) -> WasmFunctionCallError {
        *self.has_panicked.borrow_mut() = true;
        WasmFunctionCallError::from(err)
    }

    pub(crate) async fn http_body_drop(&self, resource_id: &FunctionStreamResourceId) -> Result<(), WasmFunctionCallError> {
        let mut store = self.store.lock().await;
        let _cpu_guard = prepare_wasm_call(&mut store).await;
        self.fn_http_body_drop.call_async(store.as_context_mut(), resource_id.as_u64()).await.map_err(|err| self.handle_call_error(err))
    }

    pub(crate) async fn bytes_drop(&self, resource_id: &FunctionResourceId) -> Result<(), WasmFunctionCallError> {
        let mut store = self.store.lock().await;
        let _cpu_guard = prepare_wasm_call(&mut store).await;
        self.fn_bytes_drop.call_async(store.as_context_mut(), resource_id.as_u64()).await.map_err(|err| self.handle_call_error(err))
    }

    pub(crate) async fn function_response_drop(&self, resource_id: &FunctionResourceId) -> Result<(), WasmFunctionCallError> {
        let mut store = self.store.lock().await;
        let _cpu_guard = prepare_wasm_call(&mut store).await;
        self.fn_function_response_drop.call_async(store.as_context_mut(), resource_id.as_u64()).await.map_err(|err| self.handle_call_error(err))
    }
}

pub(crate) mod store_lock {
    use {
        futures_intrusive::sync::LocalMutexGuard,
        super::*,
    };

    #[derive(Debug, Error)]
    pub(crate) enum StoreLockAcquireError {
        #[error("timeout when acquiring store lock")]
        LockAcquireTimeout,
    }

    impl FunctionInstance {
        pub(crate) async fn store_lock(&self) -> Result<LocalMutexGuard<'_, wasmtime::Store<FunctionInstanceState>>, StoreLockAcquireError> {
            tokio::select! {
                v = self.store.lock() => Ok(v),
                _ = tokio::time::sleep(Duration::from_secs(1)) => Err(StoreLockAcquireError::LockAcquireTimeout),
            }
        }
    }
}

pub(crate) mod http_body_frame_poll {
    use super::*;

    #[derive(Debug, Error)]
    pub(crate) enum HttpBodyFramePollError {
        #[error("function abi returned incorrect data when polling http body stream")]
        AbiError,
        #[error("an assertion failed when polling http body stream")]
        AssertionError,
        #[error("function panicked when polling http body stream")]
        FunctionPanicked,
        #[error("function crashed when polling http body stream")]
        FunctionCrashed,
        #[error("function is busy handling other requests and cannot handle this request right now")]
        FunctionBusy,
    }

    impl From<WasmFunctionCallError> for HttpBodyFramePollError {
        fn from(err: WasmFunctionCallError) -> Self {
            match err {
                WasmFunctionCallError::Panicked => Self::FunctionPanicked,
                WasmFunctionCallError::Crashed => Self::FunctionCrashed,
            }
        }
    }

    pub(crate) struct FunctionFrame {
        local_worker: LocalWorkerController,

        function_instance: SendWrapper<Rc<FunctionInstance>>,

        resource_id: FunctionResourceId,

        ptr: SendWrapper<*const u8>, // absolute pointer into guest linear memory
        len: usize,
    }

    impl Drop for FunctionFrame {
        fn drop(&mut self) {
            self.local_worker.bytes_drop((*self.function_instance).clone(), self.resource_id.clone());
        }
    }

    impl AsRef<[u8]> for FunctionFrame {
        fn as_ref(&self) -> &[u8] {
            // ptr points into instance's linear memory.
            // safe because wastime grows memory in place and base pointer cannot move.
            unsafe { std::slice::from_raw_parts(*self.ptr, self.len) }
        }
    }

    impl FunctionInstance {
        pub(crate) fn http_body_frame_poll(self: &Rc<Self>, resource_id: &FunctionStreamResourceId, waker: Waker, request_id: Option<String>) -> impl Future<Output = Poll<Result<Option<FunctionFrame>, HttpBodyFramePollError>>> + 'static {
            let instance = self.clone();
            let resource_id = resource_id.clone();
            UncancellableWasmCall::new(move |started, _cancelled| async move {
                instance.http_body_frame_poll_inner(&resource_id, waker, request_id, &started).await
            }.boxed_local())
        }

        async fn http_body_frame_poll_inner(&self, resource_id: &FunctionStreamResourceId, waker: Waker, request_id: Option<String>, started: &Cell<bool>) -> Poll<Result<Option<FunctionFrame>, HttpBodyFramePollError>> {
            let mut store = tokio::select! {
                store = self.store.lock() => store,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    error!("http_body_frame_poll: timeout when acquiring lock");
                    return Poll::Ready(Err(HttpBodyFramePollError::FunctionBusy));
                },
            };
            store.data_mut().waker = Some(waker);
            store.data_mut().preempted = false;
            store.data_mut().current_request_id = request_id;

            let async_operation_addr = {
                let _cpu_guard = prepare_wasm_call(&mut store).await;
                started.set(true);
                self.fn_http_body_frame_poll.call_async(store.as_context_mut(), resource_id.as_u64()).await
            }
                .map_err(|err| self.handle_call_error(err));
            let async_operation_addr = match async_operation_addr {
                Ok(v) => v,
                Err(err) => return Poll::Ready(Err(HttpBodyFramePollError::from(err))),
            };

            let memory = FunctionMemory::new(self.memory.clone());
            let context = store.as_context();
            let memory_view = memory.view(&context);

            let poll_result = memory_view.read::<FunctionHttpBodyFramePollResult>(async_operation_addr).map_err(|err| {
                warn!("failed to read FunctionHttpBodyFramePollResult: {err:?}");
                HttpBodyFramePollError::AbiError
            });

            let poll_result = match poll_result {
                Ok(v) => v,
                Err(err) => return Poll::Ready(Err(err)),
            };

            match poll_result.tag {
                2 => {
                    store.data().wake_if_preempted();
                    Poll::Pending
                },
                0 => Poll::Ready(Ok(None)),
                1 => Poll::Ready(Ok(Some({
                    let slice = match memory_view.slice(poll_result.frame_bytes_addr, poll_result.frame_bytes_len) {
                        Ok(slice) => slice,
                        Err(_) => return Poll::Ready(Err(HttpBodyFramePollError::AbiError)),
                    };
                    FunctionFrame {
                        local_worker: store.data().runtime_services.local_worker.clone(),

                        function_instance: SendWrapper::new(
                            match store.data().self_instance.upgrade() {
                                Some(v) => v,
                                None => {
                                    error!("assertion error: expected upgrade() on self_instance to always succeed because that pointer is pointing to self");
                                    return Poll::Ready(Err(HttpBodyFramePollError::AssertionError));
                                },
                            }
                        ),

                        resource_id: poll_result.frame_bytes_resource_id.into(),

                        ptr: send_wrapper::SendWrapper::new(slice.as_ptr()),
                        len: poll_result.frame_bytes_len as usize,
                    }
                }))),
                _other => Poll::Ready(Err(HttpBodyFramePollError::AbiError)),
            }
        }
    }
}
pub(crate) use http_body_frame_poll::FunctionFrame;

pub(crate) mod invoke_http_trigger {
    use super::*;

    #[derive(Debug, Error)]
    pub(crate) enum InvokeError {
        #[error("function is busy handling other requests and cannot accept new request")]
        Busy,
        #[error("function exceeded memory limit")]
        MemoryLimitExceeded,
        #[error("function panicked when invoked")]
        Panicked,
        #[error("function stopped with unknown wasm trap when invoked")]
        Crashed,
    }

    impl From<WasmFunctionCallError> for InvokeError {
        fn from(err: WasmFunctionCallError) -> Self {
            match err {
                WasmFunctionCallError::Panicked => Self::Panicked,
                WasmFunctionCallError::Crashed => Self::Crashed,
            }
        }
    }

    impl FunctionInstance {
        pub(crate) fn invoke_http_trigger(self: &Rc<Self>, header: http::Request<()>, body: Option<HttpBody>) -> impl Future<Output = Result<FunctionResourceId, InvokeError>> + 'static {
            let instance = self.clone();

            UncancellableWasmCall::new(move |started, cancelled| async move {
                let mut store = tokio::select! {
                    store = instance.store.lock() => store,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        error!("invoke_http_trigger: timeout when acquiring store lock");
                        return Err(InvokeError::Busy);
                    },
                };
                let _cpu_guard = prepare_wasm_call(&mut store).await;
                let resource_id = {
                    let data = store.data_mut();
                    let body_key = match body {
                        Some(v) => Some(data.resource_set.http_bodies.insert(
                            data.memory_budget.try_wrap(v).map_err(|MemoryLimitExceeded| InvokeError::MemoryLimitExceeded)?,
                        )),
                        None => None,
                    };
                    match data.memory_budget.try_wrap(http::Request::from_parts(header.into_parts().0, body_key.clone())) {
                        Ok(budgeted) => data.resource_set.fetch_request_headers.insert(budgeted),
                        Err(MemoryLimitExceeded) => {
                            if let Some(body_key) = body_key {
                                data.resource_set.http_bodies.remove(body_key);
                            }
                            return Err(InvokeError::MemoryLimitExceeded);
                        }
                    }
                };
                started.set(true);
                let result = instance.fn_handler.call_async(store.as_context_mut(), (&resource_id).into()).await
                    .map_err(|err| instance.handle_call_error(err))
                    .map_err(InvokeError::from)
                    .map(|v| FunctionResourceId::new(v as u64));
                drop(_cpu_guard);
                drop(store);

                if cancelled.get() && let Ok(response_resource_id) = &result {
                    if let Err(err) = instance.function_response_drop(response_resource_id).await {
                        warn!("failed to drop orphaned function response after cancelled invoke: {err:?}");
                    }
                }

                result
            }.boxed_local())
        }
    }
}

pub(crate) mod background_task_poll {
    use super::*;

    #[derive(Debug, Error, Eq, PartialEq)]
    pub(crate) enum BackgroundTaskPollError {
        #[error("function returned incorrect abi response when polling background task")]
        AbiError,
        #[error("function panicked when polling background task")]
        FunctionPanicked,
        #[error("function crashed when polling background task")]
        FunctionCrashed,
    }

    impl From<WasmFunctionCallError> for BackgroundTaskPollError {
        fn from(err: WasmFunctionCallError) -> Self {
            match err {
                WasmFunctionCallError::Panicked => Self::FunctionPanicked,
                WasmFunctionCallError::Crashed => Self::FunctionCrashed,
            }
        }
    }

    impl FunctionInstance {
        pub(crate) async fn background_task_poll(&self, resource_id: &FunctionResourceId, waker: Waker) -> Result<Poll<()>, BackgroundTaskPollError> {
            let mut store = self.store.lock().await;
            store.data_mut().waker = Some(waker);
            store.data_mut().preempted = false;
            store.data_mut().current_request_id = None;
            let result = {
                let _cpu_guard = prepare_wasm_call(&mut store).await;
                self.fn_background_task_poll.call_async(store.as_context_mut(), resource_id.as_u64()).await
            }
                .map_err(|err| self.handle_call_error(err))
                .map_err(BackgroundTaskPollError::from)
                .and_then(|v| match v {
                    1 => Ok(Poll::Pending),
                    0 => Ok(Poll::Ready(())),
                    _other => Err(BackgroundTaskPollError::AbiError),
                })?;
            if result.is_pending() {
                store.data().wake_if_preempted();
            }
            Ok(result)
        }
    }
}

pub(crate) mod function_response_poll {
    use super::*;

    #[derive(Debug, Error, Eq, PartialEq)]
    pub(crate) enum FunctionResponsePollError {
        #[error("internal runtime assertion error")]
        AssertionError,

        #[error("timeout when acquiring store lock")]
        StoreLockAcquireTimeout,

        #[error("function returned incorrect abi response when polling background task")]
        AbiError,
        #[error("function panicked when polling function response")]
        FunctionPanicked,
        #[error("function crashed when polling function response")]
        FunctionCrashed,

        #[error("failed to deserialize function response")]
        FailedToDeserialize,
        #[error("host resource referenced by function is not found")]
        HostResourceNotFound,
        #[error("function returned invalid status code")]
        InvalidStatusCode,
        #[error("function returned invalid headers")]
        InvalidHeaders,
    }

    impl From<WasmFunctionCallError> for FunctionResponsePollError {
        fn from(err: WasmFunctionCallError) -> Self {
            match err {
                WasmFunctionCallError::Panicked => Self::FunctionPanicked,
                WasmFunctionCallError::Crashed => Self::FunctionCrashed,
            }
        }
    }

    impl FunctionInstance {
        pub(crate) fn function_response_poll(
            self: &Rc<Self>,
            resource_id: &FunctionResourceId,
            waker: Waker,
            request_id: Option<String>,
        ) -> impl Future<Output = Poll<Result<http::Response<HttpBody>, FunctionResponsePollError>>> + 'static {
            let instance = self.clone();
            let resource_id = resource_id.clone();
            UncancellableWasmCall::new(move |started, _cancelled| async move {
                instance.function_response_poll_inner(&resource_id, waker, request_id, &started).await
            }.boxed_local())
        }

        async fn function_response_poll_inner(
            &self,
            resource_id: &FunctionResourceId,
            waker: Waker,
            request_id: Option<String>,
            started: &Cell<bool>,
        ) -> Poll<Result<http::Response<HttpBody>, FunctionResponsePollError>> {
            let mut store = match self.store_lock().await {
                Ok(v) => v,
                Err(StoreLockAcquireError::LockAcquireTimeout) => return Poll::Ready(Err(FunctionResponsePollError::StoreLockAcquireTimeout)),
            };
            {
                let data = store.data_mut();
                data.waker = Some(waker);
                data.preempted = false;
                data.current_request_id = request_id;
            }

            let result = {
                let _cpu_guard = prepare_wasm_call(&mut store).await;
                started.set(true);
                self.fn_function_response_poll.call_async(store.as_context_mut(), resource_id.as_u64()).await
            }
                .map_err(|err| self.handle_call_error(err))
                .map_err(FunctionResponsePollError::from);

            let async_operation_addr = match result {
                Ok(v) => v,
                Err(err) => return Poll::Ready(Err(err)),
            };

            let memory = FunctionMemory::new(self.memory.clone());
            let context = store.as_context();
            let memory_view = memory.view(&context);

            let result = memory_view.read::<FunctionResponsePollResult>(async_operation_addr).map_err(|err| {
                warn!("failed to read AsyncResourcePollResult when polling function response: {err:?}");
                FunctionResponsePollError::AbiError
            });

            let result = match result {
                Ok(v) => v,
                Err(err) => return Poll::Ready(Err(err)),
            };

            match result.tag {
                1 => {
                    store.data().wake_if_preempted();
                    Poll::Pending
                },
                0 => Poll::Ready({
                    let parsed = memory_view.slice(result.response_bytes_addr, result.response_bytes_len)
                        .map_err(|_| FunctionResponsePollError::AbiError)
                        .and_then(parse_response);

                    {
                        let _cpu_guard = prepare_wasm_call(&mut store).await;
                        self.fn_bytes_drop.call_async(store.as_context_mut(), result.response_bytes_resource_id).await
                    }
                        .map_err(|err| self.handle_call_error(err))?;

                    let (body, status, headers) = parsed?;

                    let body = match body {
                        abi_http_capnp::http_response::body::Which::FunctionResourceId(resource_id) => HttpBody::for_function_stream(
                            store.data().runtime_services.local_worker.clone(),
                            store.data().self_instance.upgrade().ok_or(FunctionResponsePollError::AssertionError)?,
                            resource_id.into(),
                            store.data().current_request_id.clone(),
                        ),
                        abi_http_capnp::http_response::body::Which::HostResourceId(resource_id) => store.data_mut().resource_set.http_bodies.remove(resource_id.into())
                            .map(MemoryBudgeted::into_inner)
                            .ok_or(FunctionResponsePollError::HostResourceNotFound)?,
                    };

                    let mut http_response = http::Response::new(body);
                    *http_response.status_mut() = status;

                    for (name, value) in headers {
                        http_response.headers_mut().insert(name, value);
                    }

                    Ok(http_response)
                }),
                _other => Poll::Ready(Err(FunctionResponsePollError::AbiError)),
            }
        }
    }

    fn parse_response(
        mut slice: &[u8],
    ) -> Result<(abi_http_capnp::http_response::body::Which, ::http::StatusCode, Vec<(::http::HeaderName, ::http::HeaderValue)>), FunctionResponsePollError> {
        let message_reader = capnp::serialize::read_message_from_flat_slice(&mut slice, capnp::message::ReaderOptions::default())
            .map_err(|_| FunctionResponsePollError::FailedToDeserialize)?;
        let response = message_reader.get_root::<abi_http_capnp::http_response::Reader>()
            .map_err(|_| FunctionResponsePollError::FailedToDeserialize)?;

        let body = response.get_body().which()
            .map_err(|_| FunctionResponsePollError::FailedToDeserialize)?;

        let status = ::http::StatusCode::from_u16(response.get_status())
            .map_err(|_| FunctionResponsePollError::InvalidStatusCode)?;

        let mut headers = Vec::new();
        for header in response.get_headers().map_err(|_| FunctionResponsePollError::InvalidHeaders)? {
            let name = header.get_name()
                .map_err(|_| FunctionResponsePollError::InvalidHeaders)?;
            let name = ::http::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| FunctionResponsePollError::InvalidHeaders)?;

            let value = header.get_value()
                .map_err(|_| FunctionResponsePollError::InvalidHeaders)?;
            let value = ::http::HeaderValue::from_bytes(value)
                .map_err(|_| FunctionResponsePollError::InvalidHeaders)?;

            headers.push((name, value));
        }

        Ok((body, status, headers))
    }
}

#[derive(Debug, Error)]
pub(crate) enum FunctionInstanceInitError {
    #[error("function does not provide export that fx runtime expects to be present")]
    MissingExport,
    #[error("function does not provide memory export that fx runtime expects to be present")]
    MissingMemory,
    #[error("failed to create function instance because of unknown error")]
    UnknownError,
    #[error("failed to create function instance because of internal runtime assertion error")]
    InternalRuntimeAssertionError,
}

impl From<function_instance_state_new::InitError> for FunctionInstanceInitError {
    fn from(err: function_instance_state_new::InitError) -> Self {
        use function_instance_state_new::InitError as SourceError;

        match err {
            SourceError::InternalRuntimeAssertionError => Self::InternalRuntimeAssertionError,
        }
    }
}

pub(crate) struct FunctionInstanceState {
    limits: InstanceMemoryLimiter,
    pub(crate) memory_budget: MemoryBudget,

    pub(crate) self_instance: send_wrapper::SendWrapper<Weak<FunctionInstance>>,

    pub(crate) waker: Option<Waker>,
    pub(crate) preempted: bool,
    pub(crate) active_cpu_permit: SendWrapper<Rc<RefCell<Option<CpuPermit>>>>,
    pub(crate) runtime_services: RuntimeServices,

    pub(crate) function_id: FunctionId,
    pub(crate) tenant_id: String,
    pub(crate) current_request_id: Option<String>,

    pub(crate) resource_set: FunctionResources,
    pub(crate) tasks_background: Vec<FunctionResourceId>,

    pub(crate) bindings: InstanceBindings,
    pub(crate) http_client: reqwest::Client,
    pub(crate) metrics: FunctionMetricsState,
}

impl FunctionInstanceState {
    // If Wasmtime preempted the call, a host wakeup fired while suspended was consumed
    // to resume preemption rather than starting a new poll; re-wake instead of parking.
    pub(crate) fn wake_if_preempted(&self) {
        if self.preempted && let Some(waker) = self.waker.as_ref() {
            waker.wake_by_ref();
        }
    }
}

pub mod function_instance_state_new {
    use super::*;

    #[derive(Debug, Error)]
    pub enum InitError {
        #[error("failed to init function instance state because of internal runtime error")]
        InternalRuntimeAssertionError,
    }

    impl FunctionInstanceState {
        pub fn new(
            runtime_services: RuntimeServices,
            limit_memory_bytes: Option<usize>,
            function_id: FunctionId,
            tenant_id: String,
            bindings: InstanceBindings,
        ) -> Result<Self, InitError> {
            let memory_budget = MemoryBudget::new(limit_memory_bytes);
            let limits = InstanceMemoryLimiter::new(memory_budget.clone(), limit_memory_bytes);

            let http_client = bindings
                .network
                .build_http_client()
                .map_err(|_| InitError::InternalRuntimeAssertionError)?;

            let metrics = FunctionMetricsState::new(memory_budget.clone());

            Ok(Self {
                limits,
                memory_budget,

                self_instance: send_wrapper::SendWrapper::new(Weak::new()),

                waker: None,
                preempted: false,
                active_cpu_permit: SendWrapper::new(Rc::new(RefCell::new(None))),
                runtime_services,

                function_id,
                tenant_id,
                current_request_id: None,

                resource_set: FunctionResources::new(),
                tasks_background: Vec::new(),

                bindings,

                http_client,
                metrics,
            })
        }
    }
}

#[derive(Clone)]
pub(crate) struct RuntimeServices {
    pub(crate) local_worker: LocalWorkerController,
    pub(crate) cpu_scheduler: CpuScheduler,
    pub(crate) logger: flume::Sender<LogMessageEvent>,
    pub(crate) sql: SqlController,
    pub(crate) kv: flume::Sender<KvMessage>,
    pub(crate) blob: flume::Sender<BlobMessage>,
    pub(crate) management: flume::Sender<ManagementMessage>,
}

impl RuntimeServices {
    pub fn new(
        local_worker: LocalWorkerController,
        cpu_scheduler: CpuScheduler,
        logger: flume::Sender<LogMessageEvent>,
        sql: SqlController,
        kv: flume::Sender<KvMessage>,
        blob: flume::Sender<BlobMessage>,
        management: flume::Sender<ManagementMessage>,
    ) -> Self {
        Self {
            local_worker,
            cpu_scheduler,
            logger,
            sql,
            kv,
            blob,
            management,
        }
    }
}

#[derive(Clone)]
pub(crate) struct InstanceBindings {
    pub(crate) network: NetworkPolicy,
    pub(crate) env: HashMap<String, String>,
    pub(crate) sql: HashMap<String, SqlBindingConfig>,
    pub(crate) blob: HashMap<String, BlobBindingConfig>,
    pub(crate) kv: HashMap<String, KvBindingConfig>,
    pub(crate) functions: HashMap<String, FunctionBindingConfig>,
}

impl InstanceBindings {
    pub fn new(
        network: NetworkPolicy,
        env: HashMap<String, String>,
        sql: HashMap<String, SqlBindingConfig>,
        blob: HashMap<String, BlobBindingConfig>,
        kv: HashMap<String, KvBindingConfig>,
        functions: HashMap<String, FunctionBindingConfig>,
    ) -> Self {
        Self {
            network,
            env,
            sql,
            blob,
            kv,
            functions,
        }
    }
}

pub(crate) struct FunctionFramePollFuture {
    instance: Rc<FunctionInstance>,
    resource_id: FunctionStreamResourceId,
    request_id: Option<String>,

    inner_poll_future: Option<LocalBoxFuture<'static, Poll<FunctionFramePollResult>>>,
}

type FunctionFramePollResult = Result<Option<FunctionFrame>, FunctionFramePollError>;

impl FunctionFramePollFuture {
    pub(crate) fn new(instance: Rc<FunctionInstance>, resource_id: FunctionStreamResourceId, request_id: Option<String>) -> Self {
        Self {
            instance,
            resource_id,
            request_id,
            inner_poll_future: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum FunctionFramePollError {
    #[error("failed to poll frame because of error in sdk on function side")]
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

impl From<http_body_frame_poll::HttpBodyFramePollError> for FunctionFramePollError {
    fn from(err: http_body_frame_poll::HttpBodyFramePollError) -> Self {
        use http_body_frame_poll::HttpBodyFramePollError as SourceError;
        match err {
            SourceError::AbiError => Self::InternalSdkError,
            SourceError::AssertionError => Self::AssertionError,
            SourceError::FunctionPanicked => Self::FunctionPanicked,
            SourceError::FunctionCrashed => Self::FunctionCrashed,
            SourceError::FunctionBusy => Self::FunctionBusy,
        }
    }
}

impl Future for FunctionFramePollFuture {
    type Output = FunctionFramePollResult;

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let instance = self.instance.clone();
        let resource_id = self.resource_id.clone();
        let request_id = self.request_id.clone();

        let result = self.inner_poll_future
            .get_or_insert_with(|| {
                async move {
                    let waker = std::future::poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;
                    match instance.http_body_frame_poll(&resource_id, waker, request_id).await {
                        Poll::Pending => Poll::Pending,
                        Poll::Ready(Err(err)) => Poll::Ready(Err(FunctionFramePollError::from(err))),
                        Poll::Ready(Ok(v)) => Poll::Ready(Ok(v)),
                    }
                }.boxed_local()
            })
            .poll_unpin(cx);

        match result {
            Poll::Pending => {
                Poll::Pending
            },
            Poll::Ready(v) => {
                self.inner_poll_future = None;
                v
            },
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum WasmFunctionCallError {
    #[error("function panicked when called")]
    Panicked,
    #[error("function crashed when called")]
    Crashed,
}

impl From<wasmtime::Error> for WasmFunctionCallError {
    fn from(err: wasmtime::Error) -> Self {
        // TODO: forward backtraces to management thread (or logger thread)
        let trap = err.downcast::<wasmtime::Trap>();
        match trap {
            Ok(wasmtime::Trap::UnreachableCodeReached) => WasmFunctionCallError::Panicked,
            other => {
                error!("unexpected wasm trap when calling function: {other:?}");
                WasmFunctionCallError::Crashed
            }
        }
    }
}

/// Runs a WASM `call_async` inline on the normal path, and only moves it onto
/// `tokio::task::spawn_local` if dropped after WASM execution has started so the
/// Wasmtime fiber always finishes and unwinds cleanly instead of corrupting the instance.
struct UncancellableWasmCall<T: 'static> {
    future: Option<LocalBoxFuture<'static, T>>,
    started: Rc<Cell<bool>>,
    cancelled: Rc<Cell<bool>>,
}

impl<T: 'static> UncancellableWasmCall<T> {
    fn new(f: impl FnOnce(Rc<Cell<bool>>, Rc<Cell<bool>>) -> LocalBoxFuture<'static, T>) -> Self {
        let started = Rc::new(Cell::new(false));
        let cancelled = Rc::new(Cell::new(false));
        let future = f(started.clone(), cancelled.clone());
        Self { future: Some(future), started, cancelled }
    }
}

impl<T: 'static> Future for UncancellableWasmCall<T> {
    type Output = T;

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let result = match self.future.as_mut() {
            Some(future) => future.poll_unpin(cx),
            None => unreachable!("UncancellableWasmCall polled after completion"),
        };
        if result.is_ready() {
            self.future = None;
        }
        result
    }
}

impl<T: 'static> Drop for UncancellableWasmCall<T> {
    fn drop(&mut self) {
        if self.started.get() && let Some(future) = self.future.take() {
            self.cancelled.set(true);
            tokio::task::spawn_local(async move {
                let _ = future.await;
            });
        }
    }
}

struct ActivePermitGuard {
    slot: SendWrapper<Rc<RefCell<Option<CpuPermit>>>>,
}

impl Drop for ActivePermitGuard {
    fn drop(&mut self) {
        self.slot.borrow_mut().take();
    }
}

async fn prepare_wasm_call(store: &mut wasmtime::Store<FunctionInstanceState>) -> ActivePermitGuard {
    let (cpu_scheduler, tenant_id, active_cpu_permit) = {
        let data = store.data();
        (
            data.runtime_services.cpu_scheduler.clone(),
            data.tenant_id.clone(),
            data.active_cpu_permit.clone(),
        )
    };
    let permit = cpu_scheduler.acquire(&tenant_id).await;
    *active_cpu_permit.borrow_mut() = Some(permit);
    store.set_epoch_deadline(SCHEDULING_YIELD_INTERVALS);
    ActivePermitGuard { slot: active_cpu_permit }
}
