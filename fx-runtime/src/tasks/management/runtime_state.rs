use {
    std::{cell::RefCell, collections::{HashMap, HashSet}, rc::Rc},
    chrono::{DateTime, Utc},
    crate::function::FunctionId,
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum RequestStage {
    Started,
    InstanceReady,
    HttpBodyReady,
    FunctionResponsePolling,
    FunctionResponseReady,
    BackgroundTasksSpawned,
    ResultFutureCreated,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum FunctionResponsePollState {
    NewPollCallCreated,
    PollStarted,
    PollDone,
}

#[derive(Clone, Debug)]
pub struct CronTaskInfo {
    pub name: String,
    pub function_id: FunctionId,
    pub schedule: String,
}

#[derive(Clone)]
pub struct RuntimeState {
    functions: Rc<RefCell<Vec<FunctionId>>>,
    cron_tasks: Rc<RefCell<Vec<CronTaskInfo>>>,
    cron_last_runs: Rc<RefCell<HashMap<CronTaskKey, DateTime<Utc>>>>,
    cron_running: Rc<RefCell<HashSet<(FunctionId, String)>>>,
    in_flight_requests: Rc<RefCell<Vec<InFlightRequest>>>,
    outgoing_fetches: Rc<RefCell<Vec<OutgoingFetch>>>,
}

#[derive(Clone)]
pub struct OutgoingFetch {
    pub fetch_request_id: String,
    pub function_id: FunctionId,
    pub uri: Option<String>,
    pub started_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct InFlightRequest {
    pub request_id: String,
    pub function_id: FunctionId,
    pub started_at: DateTime<Utc>,
    pub stage: RequestStage,
    pub stage_changed_at: DateTime<Utc>,
    pub poll_calls: u64,
    pub poll_state: Option<FunctionResponsePollState>,
    pub poll_state_changed_at: Option<DateTime<Utc>>,
    pub wakes: u64,
    pub last_wake_at: Option<DateTime<Utc>>,
    pub last_woken_resource: Option<String>,
    pub aborted_at: Option<DateTime<Utc>>,
}

impl RuntimeState {
    pub fn new() -> Self {
        Self {
            functions: Rc::new(RefCell::new(Vec::new())),
            cron_tasks: Rc::new(RefCell::new(Vec::new())),
            cron_last_runs: Rc::new(RefCell::new(HashMap::new())),
            cron_running: Rc::new(RefCell::new(HashSet::new())),
            in_flight_requests: Rc::new(RefCell::new(Vec::new())),
            outgoing_fetches: Rc::new(RefCell::new(Vec::new())),
        }
    }

    pub fn functions(&self) -> Vec<FunctionId> {
        self.functions.borrow().clone()
    }

    pub fn add_function(&self, function_id: FunctionId) {
        let mut functions = self.functions.borrow_mut();
        functions.retain(|f| f != &function_id);
        functions.push(function_id);
    }

    pub fn remove_function(&self, function_id: &FunctionId) {
        let mut functions = self.functions.borrow_mut();
        functions.retain(|f| f != function_id);
        let mut cron_tasks = self.cron_tasks.borrow_mut();
        cron_tasks.retain(|t| &t.function_id != function_id);
    }

    pub fn set_cron_tasks(&self, function_id: FunctionId, tasks: Vec<CronTaskInfo>) {
        let mut cron_tasks = self.cron_tasks.borrow_mut();
        cron_tasks.retain(|t| t.function_id != function_id);
        cron_tasks.extend(tasks);
    }

    pub fn cron_tasks(&self) -> Vec<CronTaskInfo> {
        self.cron_tasks.borrow().clone()
    }

    pub fn record_cron_run(&self, name: String, function_id: FunctionId, run_at: DateTime<Utc>) {
        self.cron_last_runs.borrow_mut().insert(CronTaskKey { function_id: function_id.clone(), task_name: name.clone() }, run_at);
        self.cron_running.borrow_mut().remove(&(function_id, name));
    }

    pub fn cron_last_run(&self, name: &str, function_id: &FunctionId) -> Option<DateTime<Utc>> {
        self.cron_last_runs.borrow().get(&CronTaskKey { function_id: function_id.clone(), task_name: name.to_owned() }).copied()
    }

    pub fn mark_cron_running(&self, name: String, function_id: FunctionId) {
        self.cron_running.borrow_mut().insert((function_id, name));
    }

    pub fn is_cron_running(&self, name: &str, function_id: &FunctionId) -> bool {
        self.cron_running.borrow().contains(&(function_id.clone(), name.to_owned()))
    }

    pub fn request_started(&self, request_id: String, function_id: FunctionId) {
        let now = Utc::now();

        self.in_flight_requests.borrow_mut().push(InFlightRequest {
            request_id,
            function_id,
            started_at: now,
            stage: RequestStage::Started,
            stage_changed_at: now,
            poll_calls: 0,
            poll_state: None,
            poll_state_changed_at: None,
            wakes: 0,
            last_wake_at: None,
            last_woken_resource: None,
            aborted_at: None,
        });
    }

    pub fn request_progress(&self, request_id: &str, stage: RequestStage) {
        let mut requests = self.in_flight_requests.borrow_mut();

        if let Some(request) = requests.iter_mut().find(|request| request.request_id == request_id) {
            request.stage = stage;
            request.stage_changed_at = Utc::now();
        }
    }

    pub fn request_polled(&self, request_id: &str, state: FunctionResponsePollState) {
        let mut requests = self.in_flight_requests.borrow_mut();

        if let Some(request) = requests.iter_mut().find(|request| request.request_id == request_id) {
            if matches!(state, FunctionResponsePollState::NewPollCallCreated) {
                request.poll_calls += 1;
            }

            request.poll_state = Some(state);
            request.poll_state_changed_at = Some(Utc::now());
        }
    }

    pub fn request_woken(&self, request_id: &str, resource: String) -> bool {
        let mut requests = self.in_flight_requests.borrow_mut();

        match requests.iter_mut().find(|request| request.request_id == request_id) {
            Some(request) => {
                request.wakes += 1;
                request.last_wake_at = Some(Utc::now());
                request.last_woken_resource = Some(resource);

                true
            },
            None => false,
        }
    }

    pub fn request_aborted(&self, request_id: &str) {
        let mut requests = self.in_flight_requests.borrow_mut();

        if let Some(request) = requests.iter_mut().find(|request| request.request_id == request_id) {
            request.aborted_at = Some(Utc::now());
        }
    }

    pub fn request_finished(&self, request_id: &str) {
        self.in_flight_requests.borrow_mut().retain(|request| request.request_id != request_id);
    }

    pub fn in_flight_requests(&self) -> Vec<InFlightRequest> {
        self.in_flight_requests.borrow().clone()
    }

    pub fn fetch_started(&self, fetch_request_id: String, function_id: FunctionId, uri: Option<String>) {
        let mut fetches = self.outgoing_fetches.borrow_mut();
        fetches.push(OutgoingFetch {
            fetch_request_id,
            function_id,
            uri,
            started_at: Utc::now(),
        });
    }

    pub fn fetch_finished(&self, fetch_request_id: &str) {
        self.outgoing_fetches.borrow_mut().retain(|fetch| fetch.fetch_request_id != fetch_request_id);
    }

    pub fn outgoing_fetches(&self) -> Vec<OutgoingFetch> {
        self.outgoing_fetches.borrow().clone()
    }
}

#[derive(Eq, PartialEq, Hash)]
struct CronTaskKey {
    function_id: FunctionId,
    task_name: String,
}
