use {
    std::{fmt, task::Poll, rc::Rc, pin::Pin, cell::RefCell, time::{Instant, Duration}},
    futures::{future::LocalBoxFuture, FutureExt},
    crate::{
        function::instance::{
            FunctionInstance,
            background_task_poll::BackgroundTaskPollError,
            function_response_poll::{FunctionResponsePollError, FunctionResponsePollProgress},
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
    progress_tracker: Rc<RefCell<FunctionResponseFuturePollProgress>>,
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

        let Some(request_id) = self.request_id.as_ref() else {
            return;
        };

        if self.management_tx.send(ManagementMessage::RequestEvent(RequestEventMessage {
            request_id: request_id.clone(),
            function_id: self.function_id.clone(),
            event: RequestEvent::Aborted,
        })).is_err() {
            tracing::warn!("failed to send request aborted event to management thread.");
        }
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
        progress_tracker: Rc<RefCell<FunctionResponseFuturePollProgress>>,
        management_tx: flume::Sender<ManagementMessage>,
        function_id: FunctionId,
        request_id: Option<String>,
    ) -> Self {
        report_poll(&management_tx, &function_id, &request_id, FunctionResponsePollState::NewPollCallCreated);

        Self {
            inner: Self::start_new_poll_call(instance.clone(), resource_id.clone(), progress_tracker.clone(), management_tx.clone(), function_id.clone(), request_id.clone()),
            instance,
            resource_id,
            progress_tracker,
            management_tx,
            function_id,
            request_id,
            completed: false,
        }
    }

    fn start_new_poll_call(
        instance: Rc<FunctionInstance>,
        resource_id: FunctionResourceId,
        progress_tracker: Rc<RefCell<FunctionResponseFuturePollProgress>>,
        management_tx: flume::Sender<ManagementMessage>,
        function_id: FunctionId,
        request_id: Option<String>,
    ) -> LocalBoxFuture<'static, Poll<Result<http::Response<HttpBody>, FunctionResponsePollError>>> {
        async move {
            *progress_tracker.borrow_mut() = FunctionResponseFuturePollProgress::NewPollStarted;
            let waker = std::future::poll_fn(|cx| Poll::Ready(cx.waker().clone())).await;

            let function_response_poll_progress = Rc::new(RefCell::new(FunctionResponsePollProgress::Init));
            let started_at = Instant::now();
            *progress_tracker.borrow_mut() = FunctionResponseFuturePollProgress::PollStarted {
                progress: function_response_poll_progress.clone(),
                started_at,
            };
            report_poll(&management_tx, &function_id, &request_id, FunctionResponsePollState::PollStarted);

            let result = instance.function_response_poll(&resource_id, waker, function_response_poll_progress, request_id.clone()).await;
            let finished_at = Instant::now();

            report_poll(&management_tx, &function_id, &request_id, FunctionResponsePollState::PollDone);
            *progress_tracker.borrow_mut() = FunctionResponseFuturePollProgress::PollDone {
                elapsed: finished_at - started_at,
                finished_at,
            };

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
                    self.progress_tracker.clone(),
                    self.management_tx.clone(),
                    self.function_id.clone(),
                    self.request_id.clone(),
                );
                Poll::Pending
            },
            Poll::Ready(Poll::Ready(Err(err))) => {
                self.completed = true;
                if err == FunctionResponsePollError::FunctionPanicked || err == FunctionResponsePollError::FunctionCrashed {
                    *self.instance.has_panicked.borrow_mut() = true;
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

#[allow(dead_code)] // dead code is allowed because nested fields are used in Debug.
pub(crate) enum FunctionResponseFuturePollProgress {
    Init,
    NewPollStarted,
    PollStarted {
        progress: Rc<RefCell<FunctionResponsePollProgress>>,
        started_at: Instant,
    },
    PollDone {
        elapsed: Duration,
        finished_at: Instant,
    },
}

impl fmt::Debug for FunctionResponseFuturePollProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Init => f.write_str("Init"),
            Self::NewPollStarted => f.write_str("NewPollStarted"),
            Self::PollStarted { progress, started_at } => f
                .debug_struct("PollStarted")
                .field("progress", progress)
                .field("started_ago", &started_at.elapsed())
                .finish(),
            Self::PollDone { elapsed, finished_at } => f
                .debug_struct("PollDone")
                .field("elapsed", elapsed)
                .field("finished_ago", &finished_at.elapsed())
                .finish(),
        }
    }
}
