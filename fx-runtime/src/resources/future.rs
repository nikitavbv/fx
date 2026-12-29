use {
    std::{task::Poll, rc::Rc, pin::Pin},
    futures::{future::LocalBoxFuture, FutureExt},
    crate::{
        function::instance::{
            FunctionInstance,
            background_task_poll::BackgroundTaskPollError,
            function_response_poll::FunctionResponsePollError,
        },
        resources::FunctionResourceId,
        tasks::management::{ManagementMessage, RequestEvent, RequestEventMessage, runtime_state::FunctionResponsePollState},
        triggers::http::HttpBody,
        function::FunctionId,
    },
};

pub(crate) struct FunctionBackgroundTask {
    inner: LocalBoxFuture<'static, Result<Poll<()>, BackgroundTaskPollError>>,
    instance: Rc<FunctionInstance>,
    resource_id: FunctionResourceId,
}

impl FunctionBackgroundTask {
    pub(crate) fn new(instance: Rc<FunctionInstance>, resource_id: FunctionResourceId) -> Self {
        Self {
            inner: Self::start_new_poll_call(instance.clone(), resource_id.clone()),
            instance,
            resource_id,
        }
    }

    fn start_new_poll_call(instance: Rc<FunctionInstance>, resource_id: FunctionResourceId) -> LocalBoxFuture<'static, Result<Poll<()>, BackgroundTaskPollError>> {
        async move {
            let waker = std::future::poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;
            instance.background_task_poll(&resource_id, waker).await
        }.boxed_local()
    }
}

impl Future for FunctionBackgroundTask {
    type Output = Result<(), BackgroundTaskPollError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        match self.inner.poll_unpin(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => {
                if err == BackgroundTaskPollError::FunctionCrashed || err == BackgroundTaskPollError::FunctionPanicked {
                    *self.instance.has_panicked.borrow_mut() = true;
                }
                Poll::Ready(Err(err))
            },
            Poll::Ready(Ok(Poll::Pending)) => {
                self.inner = Self::start_new_poll_call(self.instance.clone(), self.resource_id.clone());
                Poll::Pending
            },
            Poll::Ready(Ok(Poll::Ready(_))) => Poll::Ready(Ok(())),
        }
    }
}

pub(crate) struct FunctionResponseFuture {
    inner: LocalBoxFuture<'static, Poll<Result<http::Response<HttpBody>, FunctionResponsePollError>>>,
    instance: Rc<FunctionInstance>,
    resource_id: FunctionResourceId,
    management_tx: flume::Sender<ManagementMessage>,
    function_id: FunctionId,
    request_id: Option<String>,
    completed: bool,
}

impl Drop for FunctionResponseFuture {
    fn drop(&mut self) {
        if self.completed {
            return;
        }

        let instance = self.instance.clone();
        let resource_id = self.resource_id.clone();
        tokio::task::spawn_local(async move {
            if let Err(err) = instance.function_response_drop(&resource_id).await {
                tracing::warn!("failed to async drop function response: {err:?}");
            }
        });
    }
}

fn report_poll(management_tx: &flume::Sender<ManagementMessage>, function_id: &FunctionId, request_id: &Option<String>, state: FunctionResponsePollState) {
    let Some(request_id) = request_id else {
        return;
    };

    if management_tx.send(ManagementMessage::RequestEvent(RequestEventMessage {
        request_id: request_id.clone(),
        function_id: function_id.clone(),
        event: RequestEvent::Polled(state),
    })).is_err() {
        tracing::warn!("failed to send request poll event to management thread.");
    }
}

impl FunctionResponseFuture {
    pub(crate) fn new(
        instance: Rc<FunctionInstance>,
        resource_id: FunctionResourceId,
        management_tx: flume::Sender<ManagementMessage>,
        function_id: FunctionId,
        request_id: Option<String>,
    ) -> Self {
        report_poll(&management_tx, &function_id, &request_id, FunctionResponsePollState::NewPollCallCreated);

        Self {
            inner: Self::start_new_poll_call(instance.clone(), resource_id.clone(), management_tx.clone(), function_id.clone(), request_id.clone()),
            instance,
            resource_id,
            management_tx,
            function_id,
            request_id,
            completed: false,
        }
    }

    fn start_new_poll_call(
        instance: Rc<FunctionInstance>,
        resource_id: FunctionResourceId,
        management_tx: flume::Sender<ManagementMessage>,
        function_id: FunctionId,
        request_id: Option<String>,
    ) -> LocalBoxFuture<'static, Poll<Result<http::Response<HttpBody>, FunctionResponsePollError>>> {
        async move {
            let waker = std::future::poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;

            report_poll(&management_tx, &function_id, &request_id, FunctionResponsePollState::PollStarted);

            let result = instance.function_response_poll(&resource_id, waker, request_id.clone()).await;

            report_poll(&management_tx, &function_id, &request_id, FunctionResponsePollState::PollDone);

            result
        }.boxed_local()
    }
}

impl Future for FunctionResponseFuture {
    type Output = Result<http::Response<HttpBody>, FunctionResponsePollError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        match self.inner.poll_unpin(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Poll::Pending) => {
                report_poll(&self.management_tx, &self.function_id, &self.request_id, FunctionResponsePollState::NewPollCallCreated);

                self.inner = Self::start_new_poll_call(
                    self.instance.clone(),
                    self.resource_id.clone(),
                    self.management_tx.clone(),
                    self.function_id.clone(),
                    self.request_id.clone(),
                );
                Poll::Pending
            },
            Poll::Ready(Poll::Ready(Err(err))) => {
                if err == FunctionResponsePollError::FunctionPanicked || err == FunctionResponsePollError::FunctionCrashed {
                    *self.instance.has_panicked.borrow_mut() = true;
                    self.completed = true;
                }
                Poll::Ready(Err(err))
            },
            Poll::Ready(Poll::Ready(Ok(v))) => {
                self.completed = true;
                Poll::Ready(Ok(v))
            },
        }
    }
}
