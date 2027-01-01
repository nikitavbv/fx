pub(crate) use fx_types::{
    capnp,
    abi_log_capnp,
    abi_http_capnp,
    abi_metrics_capnp,
};

use {
    std::{task::{Poll, Wake, Waker}, sync::Arc, time::{SystemTime, UNIX_EPOCH, Instant}, str::FromStr, collections::HashMap, rc::Rc, cell::RefCell},
    tokio::time::Duration,
    tracing::{debug, error, warn},
    bytes::Bytes,
    http::Method,
    http_body_util::{BodyStream, BodyExt},
    wasmtime::{AsContext, AsContextMut},
    futures::{FutureExt, StreamExt, TryStreamExt},
    rand::TryRngCore,
    send_wrapper::SendWrapper,
    crate::{
        definitions::network::is_network_policy_denied,
        effects::fetch::{FetchTracker, fetch_finished},
        tasks::management::{ManagementMessage, FetchEventMessage, FetchEvent, RequestEvent, RequestEventMessage},
        function::FunctionId,
    },
    fx_types::abi::{
        ResourceMoveFromHostResult,
        UnitFuturePollResult,
        FetchResult,
        FetchResultCode,
        SleepResult,
        SleepResultCode,
        FetchResultFuturePollResult,
        FetchResultSerializeResult,
        HttpBodyPollFrameResult,
        HttpFrameSerializeResult,
        HttpFrameSerializeResultCode,
        EnvGetResult,
        EnvLenResult,
        EnvLenResultCode,
        MetricsCounterRegisterResult,
        MetricsCounterRegisterResultCode,
        RandomResultCode,
        AbiOperationResultCode,
        FetchResultSerializeResultCode,
        FetchResultPollResultCode,
        UnitFuturePollResultCode,
        BytesLenResultCode,
        BytesLenHandlerResult,
        FetchRequestHeaderSerializeResult,
        FetchRequestHeaderSerializeResultCode,
    },
    crate::{
        function::{
            instance::FunctionInstanceState,
            memory_budget::{MemoryBudgeted, MemoryLimitExceeded},
            abi::function_memory::FunctionMemoryAccessError
        },
        resources::{
            FunctionResourceId,
            resource::{
                FetchRequestHeaderResourceKey,
                UnitFutureResourceKey,
            },
        },
        effects::{
            logs::{LogMessageEvent, LogSource, LogEventType, LogEventLevel, EventFieldValue},
            sql::handle_sql_request,
            blob::handle_blob_request,
            kv::handle_kv_request,
            fetch::{FetchResultWithBodyResource, FetchResultError, HttpStreamError, FetchResultFuture, FetchProgress},
            metrics::{MetricKey, MetricId},
        },
        triggers::http::{HttpBody, HttpBodyInner},
    },
};

pub(crate) mod function_memory;

pub(super) fn fx_log_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, req_addr: u64, req_len: u64) {
    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(err) => {
            error!("failed to handle log message, failed to access function memory: {err:?}");
            return;
        },
    };
    let context = caller.as_context();
    let memory = memory.view(&context);

    let mut message_bytes = match memory.slice(req_addr, req_len) {
        Ok(v) => v,
        Err(err) => {
            error!("failed to handle log message, failed to read function memory: {err:?}");
            return;
        },
    };
    let message_reader = match capnp::serialize::read_message_from_flat_slice(&mut message_bytes, capnp::message::ReaderOptions::default()) {
        Ok(v) => v,
        Err(err) => {
            error!("failed to handle log message, failed to read message: {err:?}");
            return;
        }
    };
    let message = match message_reader.get_root::<abi_log_capnp::log_message::Reader>() {
        Ok(v) => v,
        Err(err) => {
            error!("failed to handle log message, failed to get message root: {err:?}");
            return;
        }
    };

    let message = LogMessageEvent::new(
        LogSource::function(&caller.data().function_id),
        message.get_event_type().map(|v| match v {
            abi_log_capnp::EventType::Begin => LogEventType::Begin,
            abi_log_capnp::EventType::End => LogEventType::End,
            abi_log_capnp::EventType::Instant => LogEventType::Instant,
        }).unwrap_or(LogEventType::Instant),
        message.get_level().map(|v| match v {
            abi_log_capnp::LogLevel::Trace => LogEventLevel::Trace,
            abi_log_capnp::LogLevel::Debug => LogEventLevel::Debug,
            abi_log_capnp::LogLevel::Info => LogEventLevel::Info,
            abi_log_capnp::LogLevel::Warn => LogEventLevel::Warn,
            abi_log_capnp::LogLevel::Error => LogEventLevel::Error,
        }).unwrap_or(LogEventLevel::Info),
        match message.get_fields() {
            Ok(fields) => fields
                .into_iter()
                .filter_map(|v| {
                    let name = match v.get_name().ok()?.to_string() {
                        Ok(v) => v,
                        Err(err) => {
                            error!("failed to decode log message field name: {err:?}");
                            return None;
                        }
                    };
                    let value = match v.get_value().ok()?.to_string() {
                        Ok(v) => v,
                        Err(err) => {
                            error!("failed to decode log message field value: {err:?}");
                            return None;
                        }
                    };

                    Some((name, EventFieldValue::Text(value)))
                })
                .collect(),
            Err(_) => HashMap::new(),
        }
    );

    if caller.data().runtime_services.logger.send(message).is_err() {
        warn!("failed to write log message to logger: log channel is closed.");
    }
}

pub(super) fn fx_fetch_request_header_serialize_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64, ptr: u64) -> u64 {
    let resource_set = &mut caller.data_mut().resource_set;
    let fetch_request_header = match resource_set.fetch_request_headers.remove(FetchRequestHeaderResourceKey::from(resource_id)) {
        Some(v) => v,
        None => return FetchRequestHeaderSerializeResultCode::ResourceNotFound as u64,
    };

    let mut message = capnp::message::Builder::new_default();
    let mut resource = message.init_root::<abi_http_capnp::http_request::Builder>();

    resource.set_uri(fetch_request_header.uri().to_string());
    resource.set_method(fetch_request_header.method());

    let mut request_headers = resource.reborrow().init_headers(fetch_request_header.headers().len() as u32);
    for (index, (header_name, header_value)) in fetch_request_header.headers().iter().enumerate() {
        let mut request_header = request_headers.reborrow().get(index as u32);
        request_header.set_name(header_name.as_str());
        request_header.set_value(header_value.as_bytes());
    }

    let body_resource_id = fetch_request_header.into_inner().into_body();
    let mut resource_body = resource.init_body().init_body();
    match &body_resource_id {
        None => resource_body.set_empty(()),
        Some(resource_id) => resource_body.set_host_resource(resource_id.into()),
    }

    let bytes_key = match caller.data().memory_budget.try_wrap(capnp::serialize::write_message_to_words(&message)) {
        Ok(v) => caller.data_mut().resource_set.bytes.insert(v),
        Err(MemoryLimitExceeded) => {
            if let Some(body_resource_id) = body_resource_id {
                caller.data_mut().resource_set.http_bodies.remove(body_resource_id);
            }
            return FetchRequestHeaderSerializeResultCode::MemoryLimitExceeded as u64;
        }
    };
    let result = FetchRequestHeaderSerializeResult {
        resource_id: (&bytes_key).into(),
    };

    (match write_result(&mut caller, ptr, result) {
        Ok(()) => FetchRequestHeaderSerializeResultCode::Ok,
        Err(err) => {
            let resource_set = &mut caller.data_mut().resource_set;
            resource_set.bytes.remove(bytes_key);
            if let Some(body_resource_id) = body_resource_id {
                resource_set.http_bodies.remove(body_resource_id);
            }
            match err {
                WriteResultError::FailedToAccessMemory => FetchRequestHeaderSerializeResultCode::FailedToAccessMemory,
                WriteResultError::OutOfBounds => FetchRequestHeaderSerializeResultCode::ArgumentOutOfMemoryBounds,
            }
        }
    }) as u64
}

pub(super) fn fx_fetch_request_header_drop_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64) {
    let resource_set = &mut caller.data_mut().resource_set;
    if let Some(fetch_request_header) = resource_set.fetch_request_headers.remove(FetchRequestHeaderResourceKey::from(resource_id))
        && let Some(body_resource_id) = fetch_request_header.into_inner().into_body()
    {
        resource_set.http_bodies.remove(body_resource_id);
    }
}

pub(super) fn fx_bytes_len_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64, ptr: u64) -> u64 {
    let len = match caller.data_mut().resource_set.bytes.get(resource_id.into()) {
        Some(v) => v.len(),
        None => return BytesLenResultCode::ResourceNotFound as u64,
    };

    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(err) => match err {
            function_memory::FunctionMemoryError::MemoryNotFound
            | function_memory::FunctionMemoryError::MemoryNotMemory => return BytesLenResultCode::ResourceNotFound as u64,
        }
    };
    let mut context = caller.as_context_mut();
    let mut view = memory.view_mut(&mut context);

    let result = BytesLenHandlerResult {
        len: len as u64,
    };

    (match view.write_struct(ptr, result) {
        Ok(_) => BytesLenResultCode::Ok,
        Err(err) => match err {
            function_memory::FunctionMemoryAccessError::OutOfBounds => BytesLenResultCode::ArgumentOutOfMemoryBounds,
        }
    }) as u64
}

pub(super) fn fx_bytes_move_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64, ptr: u64) -> u64 {
    let bytes = match caller.data_mut().resource_set.bytes.remove(resource_id.into()) {
        Some(v) => v,
        None => return ResourceMoveFromHostResult::ResourceNotFound as u64,
    };

    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(err) => match err {
            function_memory::FunctionMemoryError::MemoryNotFound
            | function_memory::FunctionMemoryError::MemoryNotMemory => return ResourceMoveFromHostResult::FailedToAccessMemory as u64,
        }
    };
    let mut context = caller.as_context_mut();
    let mut view = memory.view_mut(&mut context);

    (match view.copy_from_slice(ptr, bytes.len() as u64, &bytes) {
        Ok(_) => ResourceMoveFromHostResult::Ok,
        Err(err) => match err {
            function_memory::FunctionMemoryAccessError::OutOfBounds => ResourceMoveFromHostResult::ArgumentOutOfMemoryBounds,
        }
    }) as u64
}

struct TrackingWaker {
    request_id: String,
    function_id: FunctionId,
    resource: String,
    management_tx: flume::Sender<ManagementMessage>,
    inner: Waker,
}

impl Wake for TrackingWaker {
    fn wake(self: Arc<Self>) {
        TrackingWaker::wake_by_ref(&self);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if self.management_tx.send(ManagementMessage::RequestEvent(RequestEventMessage {
            request_id: self.request_id.clone(),
            function_id: self.function_id.clone(),
            event: RequestEvent::Woken { resource: self.resource.clone() },
        })).is_err() {
            warn!("failed to send request woken event to management thread.");
        }

        self.inner.wake_by_ref();
    }
}

fn track_waker(
    waker: Waker,
    request_id: Option<String>,
    function_id: FunctionId,
    management_tx: flume::Sender<ManagementMessage>,
    resource: String,
) -> Waker {
    let Some(request_id) = request_id else {
        return waker;
    };

    Waker::from(Arc::new(TrackingWaker {
        request_id,
        function_id,
        resource,
        management_tx,
        inner: waker,
    }))
}

pub(super) fn fx_unit_future_poll(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64, result_addr: u64) -> u64 {
    let result = {
        let key: UnitFutureResourceKey = resource_id.into();
        let function_state = caller.data_mut();

        let waker = match function_state.waker.as_ref() {
            Some(v) => v.clone(),
            None => return UnitFuturePollResultCode::InternalRuntimeAssertionError as u64,
        };
        let waker = track_waker(
            waker,
            function_state.current_request_id.clone(),
            function_state.function_id.clone(),
            function_state.runtime_services.management.clone(),
            "unit future".to_owned(),
        );

        let mut cx = std::task::Context::from_waker(&waker);
        let future = match function_state.resource_set.unit_futures.get_mut(key.clone()) {
            Some(v) => v,
            None => return UnitFuturePollResultCode::ResourceNotFound as u64,
        };
        match future.poll_unpin(&mut cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(_) => {
                std::mem::drop(match function_state.resource_set.unit_futures.remove(key) {
                    Some(v) => v,
                    None => {
                        warn!("fx_unit_future_poll: didn't expect resource to not be present in resource_set.unit_futures after it was previously read");
                        return UnitFuturePollResultCode::InternalRuntimeAssertionError as u64;
                    }
                });
                Poll::Ready(())
            }
        }
    };

    let result = match result {
        Poll::Pending => UnitFuturePollResult { tag: 1 },
        Poll::Ready(_) => UnitFuturePollResult { tag: 0 },
    };

    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(_) => return UnitFuturePollResultCode::FailedToAccessMemory as u64,
    };
    let mut context = caller.as_context_mut();
    let mut memory = memory.view_mut(&mut context);
    (match memory.write_struct(result_addr, result) {
        Ok(()) => UnitFuturePollResultCode::Ok,
        Err(FunctionMemoryAccessError::OutOfBounds) => UnitFuturePollResultCode::ResultAddrOutOfMemoryBounds,
    }) as u64
}

pub(super) fn fx_fetch_result_future_poll(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64, result_addr: u64) -> u64 {
    let result = {
        let function_state = caller.data_mut();

        let waker = match function_state.waker.clone() {
            Some(v) => v,
            None => return FetchResultPollResultCode::InternalRuntimeAssertionError as u64,
        };
        let request_id = function_state.current_request_id.clone();
        let function_id = function_state.function_id.clone();
        let management_tx = function_state.runtime_services.management.clone();

        let resource_table = &mut function_state.resource_set.fetch_result_futures;

        let future = match resource_table.get_mut(resource_id.into()) {
            Some(v) => v,
            None => return FetchResultPollResultCode::ResourceNotFound as u64,
        };

        let waker = track_waker(
            waker,
            request_id,
            function_id,
            management_tx,
            format!("fetch {}", future.uri.as_ref().map(|v| v.to_string()).unwrap_or_default()),
        );
        let mut cx = std::task::Context::from_waker(&waker);
        match future.future.poll_unpin(&mut cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                future.completed = true;
                std::mem::drop(match resource_table.remove(resource_id.into()) {
                    Some(v) => v,
                    None => {
                        warn!("fx_fetch_result_future_poll: didn't expect resource to be not present in resource_table after it was previously read");
                        return FetchResultPollResultCode::InternalRuntimeAssertionError as u64
                    },
                });
                match function_state.memory_budget.try_wrap(result) {
                    Ok(v) => Poll::Ready(function_state.resource_set.fetch_results.insert(v)),
                    Err(MemoryLimitExceeded) => return FetchResultPollResultCode::MemoryLimitExceeded as u64,
                }
            }
        }
    };

    let fetch_result_key = match &result {
        Poll::Ready(key) => Some(key.clone()),
        Poll::Pending => None,
    };
    let result = FetchResultFuturePollResult {
        tag: match &result { Poll::Pending => 1, Poll::Ready(_) => 0 },
        _pad: Default::default(),
        fetch_result_resource_id: match result { Poll::Ready(v) => v.into(), Poll::Pending => 0 },
    };

    (match write_result(&mut caller, result_addr, result) {
        Ok(()) => FetchResultPollResultCode::Ok,
        Err(err) => {
            if let Some(key) = fetch_result_key {
                caller.data_mut().resource_set.fetch_results.remove(key);
            }
            match err {
                WriteResultError::FailedToAccessMemory => FetchResultPollResultCode::FailedToAccessMemory,
                WriteResultError::OutOfBounds => FetchResultPollResultCode::ResultAddrOutOfMemoryBounds,
            }
        }
    }) as u64
}

pub(super) fn fx_fetch_result_future_drop(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64) {
    let _ = caller.data_mut().resource_set.fetch_result_futures.remove(resource_id.into());
}

pub(super) fn fx_fetch_result_serialize(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64, result_addr: u64) -> u64 {
    let fetch_result = match caller.data_mut().resource_set.fetch_results.remove(resource_id.into()) {
        Some(v) => v.into_inner(),
        None => return FetchResultSerializeResultCode::ResourceNotFound as u64,
    };

    let mut body_key = None;
    let resource = match fetch_result {
        Ok(budgeted_response) => {
            let (parts, body) = budgeted_response.into_inner().into_parts();
            let body = match caller.data().memory_budget.try_wrap(body) {
                Ok(v) => caller.data_mut().resource_set.http_bodies.insert(v),
                Err(MemoryLimitExceeded) => return FetchResultSerializeResultCode::MemoryLimitExceeded as u64,
            };
            body_key = Some(body.clone());
            Ok(FetchResultWithBodyResource::new(parts, body))
        },
        Err(err) => Err(err),
    };

    let mut message = capnp::message::Builder::new_default();
    let response = message.init_root::<abi_http_capnp::fetch_result::Builder>();
    let response = response.init_result();

    match resource {
        Ok(ok) => {
            let mut ok_builder = response.init_ok();
            ok_builder.set_status(ok.parts.status.as_u16());
            let mut headers = ok_builder.reborrow().init_headers(ok.parts.headers.len() as u32);
            for (index, (name, value)) in ok.parts.headers.iter().enumerate() {
                let mut header = headers.reborrow().get(index as u32);
                header.set_name(name.as_str());
                header.set_value(value.as_bytes());
            }
            ok_builder.reborrow().set_body_resource_id(ok.body.into());
        }
        Err(err) => {
            let mut error_builder = response.init_error().init_error();
            match err {
                FetchResultError::FailedToReadRequest => error_builder.set_failed_to_read_request(()),
                FetchResultError::BadRequest => error_builder.set_bad_request(()),
                FetchResultError::BodyHostResourceIdNotFound => error_builder.set_body_host_resource_id_not_found(()),
                FetchResultError::ConnectionFailed => error_builder.set_connection_failed(()),
                FetchResultError::NetworkPolicyDenied => error_builder.set_network_policy_denied(()),
                FetchResultError::MemoryLimitExceeded => error_builder.set_memory_limit_exceeded(()),
                FetchResultError::ConnectionTimeout => error_builder.set_connection_timeout(()),
                FetchResultError::ResponseTimeout => error_builder.set_response_timeout(()),
                FetchResultError::FunctionNotFound => error_builder.set_function_not_found(()),
                FetchResultError::FunctionPanicked => error_builder.set_function_panicked(()),
                FetchResultError::FunctionCrashed => error_builder.set_function_crashed(()),
                FetchResultError::FunctionBusy => error_builder.set_function_busy(()),
                FetchResultError::FunctionIncorrectResponse => error_builder.set_function_incorrect_response(()),
                FetchResultError::RuntimeShutdown => error_builder.set_runtime_shutdown(()),
                FetchResultError::FunctionInstantiationError => error_builder.set_function_instantiation_error(()),
                FetchResultError::InternalRuntimeAssertionError
                | FetchResultError::InternalRuntimeTimeoutError => error_builder.set_runtime_internal_error(()),
            }
        }
    }

    let bytes = capnp::serialize::write_message_to_words(&message);
    let bytes_length = bytes.len();
    let bytes_key = match caller.data().memory_budget.try_wrap(bytes) {
        Ok(v) => caller.data_mut().resource_set.bytes.insert(v),
        Err(MemoryLimitExceeded) => {
            if let Some(body_key) = body_key {
                caller.data_mut().resource_set.http_bodies.remove(body_key);
            }
            return FetchResultSerializeResultCode::MemoryLimitExceeded as u64;
        }
    };
    let result = FetchResultSerializeResult {
        bytes_resource_id: (&bytes_key).into(),
        bytes_length: bytes_length as u64,
    };

    (match write_result(&mut caller, result_addr, result) {
        Ok(()) => FetchResultSerializeResultCode::Ok,
        Err(err) => {
            let resource_set = &mut caller.data_mut().resource_set;
            resource_set.bytes.remove(bytes_key);
            if let Some(body_key) = body_key {
                resource_set.http_bodies.remove(body_key);
            }
            match err {
                WriteResultError::FailedToAccessMemory => FetchResultSerializeResultCode::FailedToAccessMemory,
                WriteResultError::OutOfBounds => FetchResultSerializeResultCode::ResultAddrOutOfMemoryBounds,
            }
        }
    }) as u64
}

pub(super) fn fx_http_body_poll_frame(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64, result_addr: u64) -> u64 {
    let waker = match caller.data_mut().waker.clone() {
        Some(v) => v,
        None => return AbiOperationResultCode::InternalRuntimeAssertionError as u64,
    };
    let waker = track_waker(
        waker,
        caller.data().current_request_id.clone(),
        caller.data().function_id.clone(),
        caller.data().runtime_services.management.clone(),
        "http body".to_owned(),
    );
    let mut cx = std::task::Context::from_waker(&waker);

    let polled = match caller.data_mut().resource_set.http_bodies.get_mut(resource_id.into()) {
        Some(http_body) => {
            let result = match http_body.inner {
                HttpBodyInner::Stream(ref mut stream) => stream.poll_next_unpin(&mut cx),
                HttpBodyInner::FunctionStream(ref mut v) => v.poll_next_unpin(&mut cx)
                    .map(|v| v.map(|v| v.map_err(|_| HttpStreamError::FunctionRequestBodyStreamError))),
            };

            Some(match result {
                Poll::Pending => Poll::Pending,
                Poll::Ready(None) => {
                    http_body.finish_fetch_tracker();
                    Poll::Ready(None)
                }
                Poll::Ready(Some(Ok(b))) => {
                    http_body.clear_buffered_bytes();
                    http_body.shrink();
                    Poll::Ready(Some(Ok(b)))
                }
                Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            })
        },
        None => None,
    };

    let result = match polled {
        None => None,
        Some(Poll::Pending) => Some(Poll::Pending),
        Some(Poll::Ready(frame)) => match caller.data().memory_budget.try_wrap(frame) {
            Ok(v) => Some(Poll::Ready(caller.data_mut().resource_set.http_frames.insert(v))),
            Err(MemoryLimitExceeded) => return AbiOperationResultCode::MemoryLimitExceeded as u64,
        },
    };

    let frame_key = match &result {
        Some(Poll::Ready(key)) => Some(key.clone()),
        Some(Poll::Pending) | None => None,
    };

    let output = HttpBodyPollFrameResult {
        tag: match &result { None => 2, Some(Poll::Pending) => 1, Some(Poll::Ready(_)) => 0 },
        _pad: Default::default(),
        http_frame_resource_id: match result { Some(Poll::Ready(v)) => v.into(), Some(Poll::Pending) | None => 0 },
    };
    (match write_result(&mut caller, result_addr, output) {
        Ok(()) => AbiOperationResultCode::Ok,
        Err(err) => {
            if let Some(key) = frame_key {
                caller.data_mut().resource_set.http_frames.remove(key);
            }
            match err {
                WriteResultError::FailedToAccessMemory => AbiOperationResultCode::FailedToAccessMemory,
                WriteResultError::OutOfBounds => AbiOperationResultCode::ResultAddrOutOfMemoryBounds,
            }
        }
    }) as u64
}

pub(super) fn fx_http_body_drop(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64) {
    let _ = caller.data_mut().resource_set.http_bodies.remove(resource_id.into());
}

pub(super) fn fx_http_frame_serialize(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, resource_id: u64, result_addr: u64) -> u64 {
    let http_frame = match caller.data_mut().resource_set.http_frames.remove(resource_id.into()) {
        Some(v) => v,
        None => return HttpFrameSerializeResultCode::NotFound as u64,
    };

    let mut message = capnp::message::Builder::new_default();
    let serialized_frame = message.init_root::<abi_http_capnp::http_body_frame::Builder>();
    let mut serialized_frame = serialized_frame.init_result();

    match &*http_frame {
        Some(Err(HttpStreamError::FetchResponseStreamError(_))) // failed to read response stream from http call to external host
        | Some(Err(HttpStreamError::RequestBodyStreamError)) // failed to read http stream that request body for http trigger of this function
        | Some(Err(HttpStreamError::FunctionRequestBodyStreamError)) => serialized_frame.set_response_stream_read_error(()), // failed to read response stream because failed to read it from function that generated it
        Some(Ok(bytes)) => serialized_frame.set_bytes(bytes.as_ref()),
        None => serialized_frame.set_stream_end(()),
    }
    drop(http_frame);

    let bytes = capnp::serialize::write_message_to_words(&message);
    let bytes_length = bytes.len();
    let bytes_key = match caller.data().memory_budget.try_wrap(bytes) {
        Ok(v) => caller.data_mut().resource_set.bytes.insert(v),
        Err(MemoryLimitExceeded) => return HttpFrameSerializeResultCode::MemoryLimitExceeded as u64,
    };

    let output = HttpFrameSerializeResult {
        bytes_resource_id: (&bytes_key).into(),
        bytes_length: bytes_length as u64,
    };
    (match write_result(&mut caller, result_addr, output) {
        Ok(()) => HttpFrameSerializeResultCode::Ok,
        Err(err) => {
            caller.data_mut().resource_set.bytes.remove(bytes_key);
            match err {
                WriteResultError::FailedToAccessMemory => HttpFrameSerializeResultCode::FailedToAccessMemory,
                WriteResultError::OutOfBounds => HttpFrameSerializeResultCode::ResultAddrOutOfMemoryBounds,
            }
        }
    }) as u64
}

pub(super) fn fx_sleep_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, sleep_millis: u64, result_addr: u64) -> u64 {
    let key = match caller.data().memory_budget.try_wrap(async move {
        tokio::time::sleep(Duration::from_millis(sleep_millis)).await;
    }.boxed()) {
        Ok(v) => caller.data_mut().resource_set.unit_futures.insert(v),
        Err(MemoryLimitExceeded) => return SleepResultCode::MemoryLimitExceeded as u64,
    };

    (match write_result(&mut caller, result_addr, SleepResult { future_resource_id: (&key).into() }) {
        Ok(()) => SleepResultCode::Ok,
        Err(err) => {
            caller.data_mut().resource_set.unit_futures.remove(key);
            match err {
                WriteResultError::FailedToAccessMemory => SleepResultCode::FailedToAccessMemory,
                WriteResultError::OutOfBounds => SleepResultCode::ResultAddrOutOfMemoryBounds,
            }
        }
    }) as u64
}

pub(super) fn fx_random_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, ptr: u64, len: u64) -> u64 {
    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(err) => match err {
            function_memory::FunctionMemoryError::MemoryNotFound
            | function_memory::FunctionMemoryError::MemoryNotMemory => return RandomResultCode::FailedToReadRequest as u64,
        },
    };
    let mut context = caller.as_context_mut();
    let mut view = memory.view_mut(&mut context);

    let view = match view.slice_mut(ptr, len) {
        Ok(v) => v,
        Err(_) => return RandomResultCode::BadRequest as u64,
    };

    (match rand::rngs::OsRng.try_fill_bytes(view) {
        Ok(()) => RandomResultCode::Ok,
        Err(err) => {
            error!("random: failed to fill random bytes: {err:?}");
            RandomResultCode::FailedToGenerate
        }
    }) as u64
}

pub(super) fn fx_time_handler(_caller: wasmtime::Caller<'_, FunctionInstanceState>) -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(v) => v.as_millis() as u64,
        Err(err) => {
            error!("time: failed to get current time: {err:?}");
            0
        }
    }
}

pub(super) fn fx_fetch_handler(
    mut caller: wasmtime::Caller<'_, FunctionInstanceState>,
    req_ptr: u64,
    req_len: u64,
    result_addr: u64,
) -> u64 {
    debug!("fx_fetch_handler - enter");

    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(_) => return FetchResultCode::FailedToAccessMemory as u64,
    };
    let context = caller.as_context();
    let view = memory.view(&context);

    let request = view.slice(req_ptr, req_len).map_err(|_| FetchResultError::FailedToReadRequest);

    let request_reader = request
        .and_then(|mut request| capnp::serialize::read_message_from_flat_slice(&mut request, capnp::message::ReaderOptions::default())
        .map_err(|_| FetchResultError::BadRequest));

    let request = match request_reader.as_ref() {
        Err(err) => Err(err.clone()),
        Ok(v) => v.get_root::<abi_http_capnp::http_request::Reader>().map_err(|_| FetchResultError::BadRequest),
    };

    let request_method = request.as_ref()
        .map_err(|err| err.clone())
        .and_then(|v| v.get_method().map_err(|_| FetchResultError::BadRequest))
        .and_then(|v| Method::from_bytes(v.as_bytes()).map_err(|_| FetchResultError::BadRequest));

    let request_uri = request
        .as_ref().map_err(|err| err.clone())
        .and_then(|v| v.get_uri().map_err(|_| FetchResultError::BadRequest))
        .and_then(|v| v.to_str().map_err(|_| FetchResultError::BadRequest))
        .and_then(|v| v.parse().map_err(|_| FetchResultError::BadRequest));
    let request_host = request_uri.as_ref().map_err(|v| v.clone()).and_then(|v: &http::Uri| v.host().ok_or(FetchResultError::BadRequest).map(|v| v.to_owned().to_lowercase()));
    let request_uri_for_log = request_uri.clone();

    let mut outgoing_request = request_uri.and_then(|v| request_method.map(|t| (v, t))).map(|(request_uri, request_method)| {
        let mut outgoing_request = http::Request::new(());
        *outgoing_request.method_mut() = request_method;
        *outgoing_request.uri_mut() = request_uri;
        outgoing_request
    });

    let mut request_id = None;

    match request.as_ref().map_err(|err| err.clone()).and_then(|v| v.get_headers().map_err(|_| FetchResultError::BadRequest)) {
        Ok(headers) => {
            for header in headers.into_iter() {
                let name = header.get_name()
                    .map_err(|_| FetchResultError::BadRequest)
                    .and_then(|v| v.to_str().map_err(|_| FetchResultError::BadRequest));
                let name = match name {
                    Ok(v) => v,
                    Err(err) => {
                        outgoing_request = Err(err);
                        break;
                    }
                };

                let value = header.get_value()
                    .map_err(|_| FetchResultError::BadRequest);
                let value = match value {
                    Ok(v) => v,
                    Err(err) => {
                        outgoing_request = Err(err);
                        break;
                    }
                };

                if name.eq_ignore_ascii_case("x-request-id") {
                    request_id = Some(value.to_owned());
                }

                let key = match http::HeaderName::from_str(name) {
                    Ok(v) => v,
                    Err(_) => {
                        outgoing_request = Err(FetchResultError::BadRequest);
                        break;
                    }
                };

                let value = match http::HeaderValue::from_bytes(value) {
                    Ok(v) => v,
                    Err(_) => {
                        outgoing_request = Err(FetchResultError::BadRequest);
                        break;
                    }
                };

                let outgoing_request = match outgoing_request.as_mut() {
                    Ok(v) => v,
                    Err(_) => break,
                };

                outgoing_request.headers_mut().append(key, value);
            }
        },
        Err(_) => {
            outgoing_request = Err(FetchResultError::BadRequest);
        }
    }

    let body = request
        .and_then(|v| v.get_body().map_err(|_| FetchResultError::BadRequest))
        .and_then(|v| v.get_body().which().map_err(|_| FetchResultError::BadRequest));

    let body = match body {
        Err(err) => Err(err),
        Ok(body) => match body {
            abi_http_capnp::http_body::body::Which::Empty(_) => match caller.data().memory_budget.try_wrap(HttpBody::for_stream(futures::stream::empty().boxed())) {
                Ok(v) => Ok(v),
                Err(MemoryLimitExceeded) => return FetchResultCode::MemoryLimitExceeded as u64,
            },
            abi_http_capnp::http_body::body::Which::Bytes(v) => match v {
                Ok(v) => match caller.data().memory_budget.try_wrap(HttpBody::for_bytes(Bytes::from(v.to_vec()))) {
                    Ok(v) => Ok(v),
                    Err(MemoryLimitExceeded) => return FetchResultCode::MemoryLimitExceeded as u64,
                },
                Err(_) => Err(FetchResultError::BadRequest),
            },
            abi_http_capnp::http_body::body::Which::HostResource(v) =>
                caller.data_mut().resource_set.http_bodies.remove(v.into())
                    .ok_or(FetchResultError::BodyHostResourceIdNotFound),
            abi_http_capnp::http_body::body::Which::FunctionStream(resource_id) => match caller.data_mut().self_instance.upgrade() {
                Some(instance) => match caller.data().memory_budget.try_wrap(HttpBody::for_function_stream(
                    caller.data().runtime_services.local_worker.clone(),
                    instance,
                    resource_id.into(),
                    caller.data().current_request_id.clone(),
                )) {
                    Ok(v) => Ok(v),
                    Err(MemoryLimitExceeded) => return FetchResultCode::MemoryLimitExceeded as u64,
                },
                None => Err(FetchResultError::InternalRuntimeAssertionError),
            },
        },
    };

    let progress = Rc::new(RefCell::new(FetchProgress::Init));
    let fetch_request_id = ulid::Ulid::new().to_string();

    let result = match request_host {
        Err(err) => std::future::ready(Err(err)).boxed_local(),
        Ok(request_host) => {
            if let Some(function_binding) = caller.data().bindings.functions.get(&request_host) {
                let response_rx = match (outgoing_request, body) {
                    (Err(err), _) => Err(err),
                    (_, Err(err)) => Err(err),
                    (Ok(outgoing_request), Ok(body)) => Ok(caller.data().runtime_services.local_worker.invoke_function(
                        function_binding.function_id.clone(),
                        outgoing_request,
                        Some(budgeted_body_to_stream(body)),
                    ).boxed_local()),
                };

                async move { response_rx?.await.map_err(FetchResultError::from) }.boxed_local()
            } else if matches!(request_host.as_str(), "blob.fx.internal" | "kv.fx.internal" | "sql.fx.internal") {
                let request = body.and_then(|body| outgoing_request.map(|outgoing_request| http::Request::from_parts(outgoing_request.into_parts().0, body)));

                let response_future = match request {
                    Ok(request) => match request_host.as_str() {
                        "blob.fx.internal" => handle_blob_request(caller.data(), request.map(budgeted_body_to_stream)),
                        "kv.fx.internal" => handle_kv_request(caller.data(), request.map(budgeted_body_to_stream)),
                        _ => handle_sql_request(caller.data(), request, progress.clone()),
                    }.map(Ok).boxed_local(),
                    Err(err) => std::future::ready(Err(err)).boxed_local(),
                };

                let handle = tokio::task::spawn_local(response_future);
                let abort_handle = handle.abort_handle();
                async move {
                    let _abort_on_drop = AbortOnDrop(abort_handle);
                    handle.await.map_err(|_| FetchResultError::InternalRuntimeAssertionError).flatten()
                }.boxed_local()
            } else {
                let request = body.and_then(|body| outgoing_request.map(|outgoing_request| http::Request::from_parts(outgoing_request.into_parts().0, body)));

                // no request timeout: responses may stream for as long as the client stays connected - useful for SSE, long downloads, etc.
                let network = &caller.data().bindings.network;
                let fetch_request = request
                    .and_then(|request| {
                        let (parts, body) = request.into_parts();
                        let request = http::Request::from_parts(parts, reqwest::Body::wrap_stream(body.into_data_stream()));
                        reqwest::Request::try_from(request).map_err(|_| FetchResultError::InternalRuntimeAssertionError)
                    })
                    .and_then(|request| {
                        if network.check_url(request.url()) {
                            Ok(request)
                        } else {
                            Err(FetchResultError::NetworkPolicyDenied)
                        }
                    });

                let client = caller.data().http_client.clone();

                async move {
                    let external_request_started_at = Instant::now();

                    match client.execute(fetch_request?).await {
                        Ok(result) => {
                            let http_response: ::http::Response<reqwest::Body> = result.into();
                            let (parts, body) = http_response.into_parts();

                            Ok(::http::Response::from_parts(parts, HttpBody::for_stream(
                                body.into_data_stream().map_err(HttpStreamError::FetchResponseStreamError).boxed()
                            )))
                        }
                        Err(err) => {
                            if is_network_policy_denied(&err) {
                                return Err(FetchResultError::NetworkPolicyDenied);
                            }
                            warn!(
                                "fetch: external http request timeout: {err:?}, request_id: {:?}, time since request start: {:?}",
                                request_id.as_ref().map(|v| String::from_utf8_lossy(v)),
                                Instant::now() - external_request_started_at
                            );
                            let error = if err.is_timeout() && err.is_connect() {
                                FetchResultError::ConnectionTimeout
                            } else if err.is_timeout() {
                                FetchResultError::ResponseTimeout
                            } else {
                                FetchResultError::ConnectionFailed
                            };

                            Err(error)
                        }
                    }
                }.boxed_local()
            }
        }
    };
    let uri = request_uri_for_log.as_ref().ok().map(|uri| uri.to_string());

    let management = caller.data().runtime_services.management.clone();
    let function_id = caller.data().function_id.clone();

    if management.send(ManagementMessage::FetchEvent(FetchEventMessage {
        function_id: function_id.clone(),
        fetch_request_id: fetch_request_id.clone(),
        event: FetchEvent::Started { uri },
    })).is_err() {
        warn!("failed to send fetch started event to management thread.");
    }

    let budget = caller.data().memory_budget.clone();
    let result = {
        let management = management.clone();
        let function_id = function_id.clone();
        let fetch_request_id = fetch_request_id.clone();

        async move {
            match result.await {
                Ok(response) => {
                    match budget.try_wrap(response) {
                        Ok(mut budgeted_response) => {
                            budgeted_response.body_mut().set_fetch_tracker(FetchTracker::new(management, function_id, fetch_request_id));
                            Ok(budgeted_response)
                        }
                        Err(MemoryLimitExceeded) => {
                            fetch_finished(&management, &function_id, &fetch_request_id);
                            Err(FetchResultError::MemoryLimitExceeded)
                        }
                    }
                }
                Err(err) => {
                    fetch_finished(&management, &function_id, &fetch_request_id);
                    Err(err)
                }
            }
        }.boxed_local()
    };

    let future_key = match caller.data().memory_budget.try_wrap(FetchResultFuture {
        future: SendWrapper::new(result),
        uri: request_uri_for_log,
        started_at: Instant::now(),
        progress: SendWrapper::new(progress),
        management,
        function_id,
        fetch_request_id,
        completed: false,
    }) {
        Ok(v) => caller.data_mut().resource_set.fetch_result_futures.insert(v),
        Err(MemoryLimitExceeded) => return FetchResultCode::MemoryLimitExceeded as u64,
    };

    let write_res = {
        let mut context = caller.as_context_mut();
        let mut view = memory.view_mut(&mut context);
        view.write_struct(result_addr, FetchResult { future_resource_id: (&future_key).into() })
    };
    let result = (match write_res {
        Ok(()) => FetchResultCode::Ok,
        Err(FunctionMemoryAccessError::OutOfBounds) => {
            caller.data_mut().resource_set.fetch_result_futures.remove(future_key);
            FetchResultCode::ResultAddrOutOfMemoryBounds
        }
    }) as u64;

    debug!("fx_fetch_handler - exit");

    result
}


pub(super) fn fx_metrics_counter_register_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, req_ptr: u64, req_len: u64, result_addr: u64) -> u64 {
    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(_) => return MetricsCounterRegisterResultCode::FailedToReadRequest as u64,
    };

    let metric_key = {
        let context = caller.as_context();
        let view = memory.view(&context);

        let mut request = match view.slice(req_ptr, req_len) {
            Ok(v) => v,
            Err(_) => return MetricsCounterRegisterResultCode::FailedToReadRequest as u64,
        };

        if view.slice(result_addr, std::mem::size_of::<MetricsCounterRegisterResult>() as u64).is_err() {
            return MetricsCounterRegisterResultCode::ResultAddrOutOfMemoryBounds as u64;
        }

        let request_reader = match capnp::serialize::read_message_from_flat_slice(&mut request, capnp::message::ReaderOptions::default()) {
            Ok(v) => v,
            Err(_) => return MetricsCounterRegisterResultCode::BadRequest as u64,
        };
        let request = match request_reader.get_root::<abi_metrics_capnp::counter_register::Reader>() {
            Ok(v) => v,
            Err(_) => return MetricsCounterRegisterResultCode::BadRequest as u64,
        };

        MetricKey {
            name: match request.get_name().ok().and_then(|v| v.to_string().ok()) {
                Some(v) => v,
                None => return MetricsCounterRegisterResultCode::BadRequest as u64,
            },
            labels: {
                let request_labels = match request.get_labels() {
                    Ok(v) => v,
                    Err(_) => return MetricsCounterRegisterResultCode::BadRequest as u64,
                };

                let mut labels = Vec::with_capacity(request_labels.len() as usize);
                for label in request_labels.into_iter() {
                    let name = match label.get_name().ok().and_then(|v| v.to_string().ok()) {
                        Some(v) => v,
                        None => return MetricsCounterRegisterResultCode::BadRequest as u64,
                    };
                    let value = match label.get_value().ok().and_then(|v| v.to_string().ok()) {
                        Some(v) => v,
                        None => return MetricsCounterRegisterResultCode::BadRequest as u64,
                    };

                    labels.push((name, value));
                }

                labels.sort();

                labels
            },
        }
    };

    let counter_id = match caller.data_mut().metrics.counter_register(metric_key) {
        Ok(v) => v,
        Err(MemoryLimitExceeded) => return MetricsCounterRegisterResultCode::MemoryLimitExceeded as u64,
    };

    let mut context = caller.as_context_mut();
    let mut view = memory.view_mut(&mut context);
    (match view.write_struct(
        result_addr,
        MetricsCounterRegisterResult {
            counter_id: counter_id.into_abi(),
        }
    ) {
        Ok(()) => MetricsCounterRegisterResultCode::Ok,
        Err(FunctionMemoryAccessError::OutOfBounds) => MetricsCounterRegisterResultCode::ResultAddrOutOfMemoryBounds,
    }) as u64
}

pub(super) fn fx_metrics_counter_increment_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, counter_id: u64, delta: u64) {
    caller.data_mut().metrics.counter_increment(MetricId::from_abi(counter_id), delta);
}

pub(super) fn fx_metrics_gauge_update(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, gauge_id: u64, value: i64) {
    caller.data_mut().metrics.gauge_update(MetricId::from_abi(gauge_id), value);
}

pub(crate) fn fx_env_len_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, key_addr: u64, key_len: u64, result_addr: u64) -> u64 {
    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(_) => return EnvLenResultCode::FailedToReadRequest as u64,
    };

    let context = caller.as_context();
    let view = memory.view(&context);

    let key = match view.slice(key_addr, key_len) {
        Ok(v) => v,
        Err(_) => return EnvLenResultCode::FailedToReadRequest as u64,
    };
    let key = match str::from_utf8(key) {
        Ok(v) => v,
        Err(_) => return EnvLenResultCode::BadRequest as u64,
    };

    let len = match caller.data().bindings.env.get(key) {
        Some(v) => v.len() as u64,
        None => return EnvLenResultCode::NotFound as u64,
    };

    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(_) => return AbiOperationResultCode::FailedToAccessMemory as u64,
    };
    let mut context = caller.as_context_mut();
    let mut view = memory.view_mut(&mut context);
    (match view.write_struct(
        result_addr,
        EnvLenResult {
            len,
        }
    ) {
        Ok(()) => EnvLenResultCode::Ok,
        Err(FunctionMemoryAccessError::OutOfBounds) => EnvLenResultCode::ResultAddrOutOfMemoryBounds,
    }) as u64
}

pub(crate) fn fx_env_get_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, key_addr: u64, key_len: u64, value_addr: u64) -> u64 {
    let memory = match function_memory::FunctionMemory::from_caller(&mut caller) {
        Ok(v) => v,
        Err(_) => return EnvGetResult::FailedToReadRequest as u64,
    };
    let context = caller.as_context();
    let view = memory.view(&context);

    let key = match view.slice(key_addr, key_len) {
        Ok(v) => v,
        Err(_) => return EnvGetResult::FailedToReadRequest as u64,
    };
    let key = match str::from_utf8(key) {
        Ok(v) => v,
        Err(_) => return EnvGetResult::BadRequest as u64,
    };

    let value = match caller.data().bindings.env.get(key) {
        Some(value) => value.clone(),
        None => return EnvGetResult::NotFound as u64,
    };

    (match memory.view_mut(&mut caller.as_context_mut()).copy_from_slice(value_addr, value.len() as u64, value.as_bytes()) {
        Ok(_) => EnvGetResult::Ok,
        Err(_) => EnvGetResult::FailedToWriteValue,
    }) as u64
}

pub(super) fn fx_tasks_background_spawn_handler(mut caller: wasmtime::Caller<'_, FunctionInstanceState>, function_resource_id: u64) {
    let resource = FunctionResourceId::new(function_resource_id);
    caller.data_mut().tasks_background.push(resource);
}

enum WriteResultError {
    FailedToAccessMemory,
    OutOfBounds,
}

fn write_result<T: zerocopy::IntoBytes + zerocopy::Immutable>(
    caller: &mut wasmtime::Caller<'_, FunctionInstanceState>,
    addr: u64,
    value: T,
) -> Result<(), WriteResultError> {
    let memory = function_memory::FunctionMemory::from_caller(caller)
        .map_err(|_| WriteResultError::FailedToAccessMemory)?;
    let mut context = caller.as_context_mut();
    let mut view = memory.view_mut(&mut context);
    view.write_struct(addr, value).map_err(|_| WriteResultError::OutOfBounds)
}

fn budgeted_body_to_stream(body: MemoryBudgeted<HttpBody>) -> HttpBody {
    HttpBody::for_stream(BodyStream::new(body)
        .filter_map(|result| async {
            match result {
                Ok(frame) => frame.into_data().ok().map(Ok),
                Err(_) => Some(Err(HttpStreamError::FunctionRequestBodyStreamError)),
            }
        }).boxed())
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
