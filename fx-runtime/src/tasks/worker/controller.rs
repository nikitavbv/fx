use {
    std::rc::Rc,
    tokio::sync::oneshot,
    futures::{stream::FuturesUnordered, StreamExt, FutureExt},
    send_wrapper::SendWrapper,
    thiserror::Error,
    crate::{
        function::{FunctionId, resource::FunctionStreamResourceId, instance::FunctionInstance},
        triggers::http::HttpBody,
        tasks::worker::messages::FunctionInvokeError,
        resources::FunctionResourceId,
    },
    super::messages::{WorkerMessage, WorkerLocalMessage, FunctionInvokeMessage, LocalFunctionInvokeMessage},
};

pub(crate) use self::local_worker_controller::LocalWorkerController;

#[derive(Clone)]
pub(crate) struct WorkersController {
    any_worker_tx: flume::Sender<WorkerMessage>,
    workers_tx: Vec<flume::Sender<WorkerMessage>>,
}

impl WorkersController {
    pub fn new(any_worker_tx: flume::Sender<WorkerMessage>, workers_tx: Vec<flume::Sender<WorkerMessage>>) -> Self {
        Self {
            any_worker_tx,
            workers_tx,
        }
    }

    pub(crate) fn function_remove(&self, function_id: &FunctionId) -> impl Future<Output = Result<(), FunctionRemoveError>> {
        let workers_tx = self.workers_tx.clone();
        async move {
            let subtasks = FuturesUnordered::new();

            for worker in workers_tx {
                subtasks.push(async move {
                    let (on_ready_tx, on_ready_rx) = oneshot::channel();
                    worker.send_async(WorkerMessage::RemoveFunction {
                        function_id: function_id.clone(),
                        on_ready: Some(on_ready_tx),
                    }).await.map_err(|_| FunctionRemoveError::WorkerShutdown)?;
                    on_ready_rx.await
                        .map_err(|_| FunctionRemoveError::WorkerShutdown)
                });
            }

            for result in subtasks.collect::<Vec<_>>().await {
                result?;
            }
            Ok(())
        }
    }

    pub(crate) async fn function_invoke(&self, function_id: FunctionId, req: http::Request<()>) -> Result<(), WorkersControllerFunctionInvokeError> {
        let (response_tx, response_rx) = oneshot::channel();
        self.any_worker_tx.send_async(WorkerMessage::FunctionInvoke(Box::new(FunctionInvokeMessage { function_id, header: req, response_tx }))).await
            .map_err(|_| WorkersControllerFunctionInvokeError::WorkerShutdown)?;
        response_rx.await
            .map_err(|_| WorkersControllerFunctionInvokeError::WorkerShutdown)?
            .map_err(WorkersControllerFunctionInvokeError::from)
    }
}

#[derive(Debug, Error)]
pub(crate) enum FunctionRemoveError {
    #[error("failed to remove function because worker shut down")]
    WorkerShutdown,
}

#[derive(Debug, Error)]
pub(crate) enum WorkersControllerFunctionInvokeError {
    #[error("failed to run function because worker shut down")]
    WorkerShutdown,

    #[error("target function not found")]
    NotFound,

    #[error("failed to create function instance")]
    FunctionInstantiationError,

    #[error("function panicked")]
    FunctionPanicked,

    #[error("function stopped execution with unknown wasm trap")]
    FunctionCrashed,

    #[error("function is busy handling other requests and cannot accept a new one")]
    FunctionBusy,

    #[error("function exceeded memory limit")]
    FunctionMemoryLimitExceeded,

    #[error("function returned incorrect response")]
    FunctionIncorrectResponse,

    #[error("internal runtime assertion error")]
    InternalRuntimeAssertionError,

    #[error("internal runtime timeout error")]
    InternalRuntimeTimeoutError,
}

impl From<FunctionInvokeError> for WorkersControllerFunctionInvokeError {
    fn from(error: FunctionInvokeError) -> Self {
        match error {
            FunctionInvokeError::NotFound => Self::NotFound,
            FunctionInvokeError::FunctionPanicked => Self::FunctionPanicked,
            FunctionInvokeError::FunctionCrashed => Self::FunctionCrashed,
            FunctionInvokeError::FunctionBusy => Self::FunctionBusy,
            FunctionInvokeError::FunctionMemoryLimitExceeded => Self::FunctionMemoryLimitExceeded,
            FunctionInvokeError::FunctionIncorrectResponse => Self::FunctionIncorrectResponse,
            FunctionInvokeError::InternalRuntimeAssertionError => Self::InternalRuntimeAssertionError,
            FunctionInvokeError::InternalRuntimeTimeoutError => Self::InternalRuntimeTimeoutError,
            FunctionInvokeError::FunctionInstantiationError => Self::FunctionInstantiationError,
        }
    }
}

pub(crate) mod local_worker_controller {
    use super::*;

    #[derive(Clone)]
    pub(crate) struct LocalWorkerController {
        self_tx: SendWrapper<async_unsync::unbounded::UnboundedSender<WorkerLocalMessage>>,
    }

    impl LocalWorkerController {
        pub(crate) fn new(self_tx: async_unsync::unbounded::UnboundedSender<WorkerLocalMessage>) -> Self {
            Self {
                self_tx: SendWrapper::new(self_tx),
            }
        }
    }

    pub(crate) mod invoke_function {
        use super::*;

        #[derive(Debug, Error)]
        pub(crate) enum FunctionInvokeError {
            #[error("function with this id is not found")]
            NotFound,

            #[error("function panicked during execution")]
            FunctionPanicked,

            #[error("failed to create function instance")]
            FunctionInstantiationError,

            #[error("function stopped execution with unknown wasm trap")]
            FunctionCrashed,

            #[error("function is busy handling other requests and cannot accept new requests")]
            FunctionBusy,

            #[error("function exceeded memory limit")]
            FunctionMemoryLimitExceeded,

            #[error("function returned incorrect response")]
            FunctionIncorrectResponse,

            #[error("runtime is being shut down. New requests are rejected")]
            RuntimeShutdown,

            #[error("internal runtime assertion error")]
            InternalRuntimeAssertionError,

            #[error("internal runtime timeout error")]
            InternalRuntimeTimeoutError,
        }

        impl From<crate::tasks::worker::messages::FunctionInvokeError> for FunctionInvokeError {
            fn from(err: crate::tasks::worker::messages::FunctionInvokeError) -> Self {
                use crate::tasks::worker::messages::FunctionInvokeError as SourceError;

                match err {
                    SourceError::NotFound => Self::NotFound,
                    SourceError::FunctionPanicked => Self::FunctionPanicked,
                    SourceError::FunctionCrashed => Self::FunctionCrashed,
                    SourceError::FunctionBusy => Self::FunctionBusy,
                    SourceError::FunctionMemoryLimitExceeded => Self::FunctionMemoryLimitExceeded,
                    SourceError::FunctionIncorrectResponse => Self::FunctionIncorrectResponse,
                    SourceError::InternalRuntimeAssertionError => Self::InternalRuntimeAssertionError,
                    SourceError::InternalRuntimeTimeoutError => Self::InternalRuntimeTimeoutError,
                    SourceError::FunctionInstantiationError => Self::FunctionInstantiationError,
                }
            }
        }

        impl LocalWorkerController {
            pub(crate) fn invoke_function(&self, function_id: FunctionId, header: http::Request<()>, body: Option<HttpBody>) -> impl Future<Output = Result<http::Response<HttpBody>, FunctionInvokeError>> + 'static {
                let (response_tx, response_rx) = async_unsync::oneshot::channel().into_split();

                let send_message_result = self.self_tx.send(WorkerLocalMessage::FunctionInvoke(Box::new(LocalFunctionInvokeMessage {
                    function_id,
                    header,
                    body,
                    response_tx,
                })));

                async move {
                    send_message_result.map_err(|_| FunctionInvokeError::RuntimeShutdown)?;

                    response_rx.await
                        .map_err(|_| FunctionInvokeError::RuntimeShutdown)?
                        .map_err(FunctionInvokeError::from)
                }.boxed_local()
            }

            pub(crate) fn bytes_drop(&self, instance: Rc<FunctionInstance>, bytes_resource_id: FunctionResourceId) {
                // error can be ignored here because that means that runtime is being shut down
                let _ = self.self_tx.send(WorkerLocalMessage::FunctionBytesDrop { instance, bytes_resource_id });
            }

            pub(crate) fn http_body_drop(&self, instance: Rc<FunctionInstance>, resource_id: FunctionStreamResourceId) {
                // error can be ignored here because that means that runtime is being shut down
                let _ = self.self_tx.send(WorkerLocalMessage::FunctionHttpBodyDrop { instance, resource_id });
            }
        }
    }
}
