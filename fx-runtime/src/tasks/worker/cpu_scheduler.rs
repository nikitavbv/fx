use {
    std::{
        cell::RefCell,
        collections::{HashMap, VecDeque},
        rc::Rc,
        time::{Duration, Instant},
    },
    tokio::sync::oneshot,
    send_wrapper::SendWrapper,
};

const IO_TURN_INTERVAL: Duration = Duration::from_millis(5);
const MAX_IDLE_TENANTS: usize = 1024;

#[derive(Clone)]
pub(crate) struct CpuScheduler {
    state: SendWrapper<Rc<RefCell<CpuSchedulerState>>>,
}

struct CpuSchedulerState {
    running: bool,
    dispatch_pending: bool,
    io_turn_pending: bool,
    last_io_turn: Instant,
    last_tenant: Option<String>,
    min_vruntime_ns: u64,
    tenants: HashMap<String, TenantCpuState>,
}

struct TenantCpuState {
    vruntime_ns: u64,
    waiters: VecDeque<oneshot::Sender<CpuPermit>>,
}

pub(crate) struct CpuPermit {
    scheduler: CpuScheduler,
    tenant_id: String,
    started_at: Option<Instant>,
    active: bool,
    nested: bool,
}

impl CpuPermit {
    pub(crate) fn is_nested(&self) -> bool {
        self.nested
    }

    pub(crate) fn release_preempted(mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if self.nested {
            return;
        }
        let elapsed_ns = self.elapsed_ns();
        self.scheduler.release(&self.tenant_id, elapsed_ns, true);
    }

    fn elapsed_ns(&self) -> u64 {
        self.started_at
            .map(|started_at| started_at.elapsed().as_nanos().min(u64::MAX as u128) as u64)
            .unwrap_or(0)
    }
}

impl Drop for CpuPermit {
    fn drop(&mut self) {
        if !self.active || self.nested {
            return;
        }
        let elapsed_ns = self.elapsed_ns();
        self.scheduler.release(&self.tenant_id, elapsed_ns, false);
    }
}

impl CpuScheduler {
    pub(crate) fn new() -> Self {
        Self {
            state: SendWrapper::new(Rc::new(RefCell::new(CpuSchedulerState {
                running: false,
                dispatch_pending: false,
                io_turn_pending: false,
                last_io_turn: Instant::now(),
                last_tenant: None,
                min_vruntime_ns: 0,
                tenants: HashMap::new(),
            }))),
        }
    }

    pub(crate) async fn acquire(&self, tenant_id: &str) -> CpuPermit {
        let (rx, schedule_dispatch) = {
            let mut state = self.state.borrow_mut();
            if state.running {
                return CpuPermit {
                    scheduler: self.clone(),
                    tenant_id: tenant_id.to_owned(),
                    started_at: None,
                    active: true,
                    nested: true,
                };
            }
            if !state.running && !state.io_turn_pending && !state.has_higher_priority_waiter(tenant_id) {
                let caller_vruntime = state.tenant_entry(tenant_id).vruntime_ns;
                state.advance_min_vruntime(caller_vruntime);
                state.prune_idle_tenants(Some(tenant_id));
                state.running = true;
                state.last_tenant = Some(tenant_id.to_owned());
                return CpuPermit {
                    scheduler: self.clone(),
                    tenant_id: tenant_id.to_owned(),
                    started_at: Some(Instant::now()),
                    active: true,
                    nested: false,
                };
            }

            let (tx, rx) = oneshot::channel();
            state.tenant_entry(tenant_id).waiters.push_back(tx);

            let schedule_dispatch = if !state.running && !state.io_turn_pending && !state.dispatch_pending {
                state.dispatch_pending = true;
                true
            } else {
                false
            };

            (rx, schedule_dispatch)
        };

        if schedule_dispatch {
            self.spawn_dispatch();
        }

        match rx.await {
            Ok(mut permit) => {
                permit.started_at = Some(Instant::now());
                permit
            }
            Err(_) => CpuPermit {
                scheduler: self.clone(),
                tenant_id: tenant_id.to_owned(),
                started_at: None,
                active: false,
                nested: false,
            },
        }
    }

    fn release(&self, tenant_id: &str, elapsed_ns: u64, preempted: bool) {
        enum NextStep {
            IoTurn,
            Dispatch,
            None,
        }

        let next_step = {
            let mut state = self.state.borrow_mut();
            state.running = false;

            if elapsed_ns > 0 {
                let tenant = state.tenant_entry(tenant_id);
                tenant.vruntime_ns = tenant.vruntime_ns.saturating_add(elapsed_ns);
            }

            let has_waiters = state.has_live_waiters();
            if preempted || (has_waiters && state.last_io_turn.elapsed() >= IO_TURN_INTERVAL) {
                if !state.io_turn_pending {
                    state.io_turn_pending = true;
                    NextStep::IoTurn
                } else {
                    NextStep::None
                }
            } else if has_waiters {
                if !state.dispatch_pending {
                    state.dispatch_pending = true;
                    NextStep::Dispatch
                } else {
                    NextStep::None
                }
            } else {
                state.last_io_turn = Instant::now();
                state.prune_idle_tenants(None);
                NextStep::None
            }
        };

        match next_step {
            NextStep::IoTurn => {
                let scheduler = self.clone();
                tokio::task::spawn_local(async move {
                    tokio::time::sleep(Duration::ZERO).await;
                    tokio::task::yield_now().await;
                    {
                        let mut state = scheduler.state.borrow_mut();
                        state.io_turn_pending = false;
                        state.last_io_turn = Instant::now();
                    }
                    scheduler.dispatch();
                });
            }
            NextStep::Dispatch => self.spawn_dispatch(),
            NextStep::None => {}
        }
    }

    fn spawn_dispatch(&self) {
        let scheduler = self.clone();
        tokio::task::spawn_local(async move {
            {
                let mut state = scheduler.state.borrow_mut();
                state.dispatch_pending = false;
            }
            scheduler.dispatch();
        });
    }

    fn dispatch(&self) {
        loop {
            let next = {
                let mut state = self.state.borrow_mut();
                if state.running || state.io_turn_pending {
                    return;
                }

                let Some((tenant_id, vruntime_ns, tx)) = state.pop_next_waiter() else {
                    state.prune_idle_tenants(None);
                    return;
                };

                state.advance_min_vruntime(vruntime_ns);
                state.prune_idle_tenants(Some(&tenant_id));
                state.running = true;
                state.last_tenant = Some(tenant_id.clone());

                (tenant_id, tx)
            };

            let (tenant_id, tx) = next;
            let permit = CpuPermit {
                scheduler: self.clone(),
                tenant_id,
                started_at: None,
                active: true,
                nested: false,
            };

            match tx.send(permit) {
                Ok(()) => return,
                Err(mut returned_permit) => {
                    returned_permit.active = false;
                    self.state.borrow_mut().running = false;
                }
            }
        }
    }
}

impl TenantCpuState {
    fn drop_closed_front(&mut self) {
        while self.waiters.front().is_some_and(oneshot::Sender::is_closed) {
            self.waiters.pop_front();
        }
    }
}

impl CpuSchedulerState {
    fn tenant_entry(&mut self, tenant_id: &str) -> &mut TenantCpuState {
        let min_vruntime = self.min_vruntime_ns;
        let tenant = self.tenants.entry(tenant_id.to_owned()).or_insert_with(|| TenantCpuState {
            vruntime_ns: min_vruntime,
            waiters: VecDeque::new(),
        });
        tenant.vruntime_ns = tenant.vruntime_ns.max(min_vruntime);
        tenant
    }

    fn has_live_waiters(&mut self) -> bool {
        let mut found = false;
        for tenant in self.tenants.values_mut() {
            tenant.drop_closed_front();
            if !tenant.waiters.is_empty() {
                found = true;
            }
        }
        found
    }

    fn has_higher_priority_waiter(&mut self, tenant_id: &str) -> bool {
        let caller_vruntime = self.tenants
            .get(tenant_id)
            .map_or(self.min_vruntime_ns, |t| t.vruntime_ns)
            .max(self.min_vruntime_ns);
        let caller_was_last = self.last_tenant.as_deref() == Some(tenant_id);

        for (other_id, other_state) in self.tenants.iter_mut() {
            other_state.drop_closed_front();
            if other_state.waiters.is_empty() {
                continue;
            }
            if other_id == tenant_id {
                return true;
            }
            if other_state.vruntime_ns < caller_vruntime
                || (other_state.vruntime_ns == caller_vruntime && caller_was_last)
            {
                return true;
            }
        }
        false
    }

    fn pop_next_waiter(&mut self) -> Option<(String, u64, oneshot::Sender<CpuPermit>)> {
        let mut chosen: Option<(String, u64, bool)> = None;

        for (tenant_id, tenant) in self.tenants.iter_mut() {
            tenant.drop_closed_front();
            if tenant.waiters.is_empty() {
                continue;
            }
            let is_last = self.last_tenant.as_deref() == Some(tenant_id.as_str());
            let better = match &chosen {
                None => true,
                Some((_, best_vruntime, best_is_last)) => {
                    tenant.vruntime_ns < *best_vruntime
                        || (tenant.vruntime_ns == *best_vruntime && !is_last && *best_is_last)
                }
            };
            if better {
                chosen = Some((tenant_id.clone(), tenant.vruntime_ns, is_last));
            }
        }

        let (tenant_id, vruntime_ns, _) = chosen?;
        let tx = self.tenants.get_mut(&tenant_id)?.waiters.pop_front()?;
        Some((tenant_id, vruntime_ns, tx))
    }

    fn advance_min_vruntime(&mut self, running_vruntime: u64) {
        let mut min_runnable = running_vruntime;
        for tenant in self.tenants.values_mut() {
            tenant.drop_closed_front();
            if !tenant.waiters.is_empty() {
                min_runnable = min_runnable.min(tenant.vruntime_ns);
            }
        }
        self.min_vruntime_ns = self.min_vruntime_ns.max(min_runnable);
    }

    fn prune_idle_tenants(&mut self, active_tenant: Option<&str>) {
        let min_vruntime = self.min_vruntime_ns;
        self.tenants.retain(|tenant_id, tenant| {
            tenant.drop_closed_front();
            !tenant.waiters.is_empty()
                || active_tenant == Some(tenant_id.as_str())
                || tenant.vruntime_ns > min_vruntime
        });
        if self.tenants.len() > MAX_IDLE_TENANTS {
            self.tenants.retain(|tenant_id, tenant| {
                !tenant.waiters.is_empty() || active_tenant == Some(tenant_id.as_str())
            });
        }
    }
}
