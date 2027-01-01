use {
    std::{
        cell::Cell,
        ops::{Deref, DerefMut},
        pin::Pin,
        rc::Rc,
        task::{Context, Poll},
    },
    futures::future::BoxFuture,
    hyper::body::Bytes,
    rusqlite::types::ValueRef,
    send_wrapper::SendWrapper,
    thiserror::Error,
    crate::{
        effects::{
            fetch::{FetchResultFuture, FetchResultResource, HttpStreamError},
            metrics::MetricKey,
        },
        triggers::http::HttpBody,
    },
};

#[derive(Debug, Clone, Copy, Error)]
#[error("host memory limit exceeded")]
pub(crate) struct MemoryLimitExceeded;

pub(crate) trait EstimateMemoryUsage {
    fn estimated_memory_bytes(&self) -> usize;
}

impl EstimateMemoryUsage for Vec<u8> {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.capacity())
    }
}

impl<T> EstimateMemoryUsage for http::Request<T> {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.uri().to_string().len())
            .saturating_add(self.method().as_str().len())
            .saturating_add(headers_bytes(self.headers()))
    }
}

impl EstimateMemoryUsage for HttpBody {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.buffered_bytes())
    }
}

impl EstimateMemoryUsage for http::Response<HttpBody> {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(headers_bytes(self.headers()))
            .saturating_add(self.body().buffered_bytes())
    }
}

impl EstimateMemoryUsage for FetchResultResource {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl EstimateMemoryUsage for Option<Result<Bytes, HttpStreamError>> {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(match self {
            Some(Ok(bytes)) => bytes.len(),
            Some(Err(_)) | None => 0,
        })
    }
}

impl EstimateMemoryUsage for BoxFuture<'static, ()> {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(std::mem::size_of_val(self.as_ref().get_ref()))
            .saturating_add(128)
    }
}

impl EstimateMemoryUsage for FetchResultFuture {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(std::mem::size_of_val(self.future.as_ref().get_ref()))
            .saturating_add(self.uri.as_ref().map(|uri| uri.to_string().len()).unwrap_or(0))
            .saturating_add(self.fetch_request_id.capacity())
            .saturating_add(512)
    }
}

impl EstimateMemoryUsage for ValueRef<'_> {
    fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(match self {
            ValueRef::Text(v) | ValueRef::Blob(v) => v.len(),
            ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => 0,
        })
    }
}

impl EstimateMemoryUsage for MetricKey {
    fn estimated_memory_bytes(&self) -> usize {
        let label_strings_bytes = self.labels
            .iter()
            .map(|(k, v)| k.capacity().saturating_add(v.capacity()))
            .fold(0usize, usize::saturating_add);
        std::mem::size_of::<Self>()
            .saturating_add(self.name.capacity())
            .saturating_add(self.labels.capacity().saturating_mul(std::mem::size_of::<(String, String)>().saturating_add(64)))
            .saturating_add(label_strings_bytes)
            .saturating_add(192)
    }
}

impl<T: EstimateMemoryUsage> EstimateMemoryUsage for Rc<T> {
    fn estimated_memory_bytes(&self) -> usize {
        self.as_ref().estimated_memory_bytes()
    }
}

#[derive(Clone)]
pub(crate) struct MemoryBudget {
    inner: SendWrapper<Rc<MemoryBudgetInner>>,
}

struct MemoryBudgetInner {
    limit_bytes: Option<usize>,
    wasm_bytes: Cell<usize>,
    prev_wasm_bytes: Cell<usize>,
    host_bytes: Cell<usize>,
}

impl MemoryBudget {
    pub(crate) fn new(limit_bytes: Option<usize>) -> Self {
        Self {
            inner: SendWrapper::new(Rc::new(MemoryBudgetInner {
                limit_bytes,
                wasm_bytes: Cell::new(0),
                prev_wasm_bytes: Cell::new(0),
                host_bytes: Cell::new(0),
            })),
        }
    }

    fn try_reserve_host(&self, delta_bytes: usize) -> Result<(), MemoryLimitExceeded> {
        let next = self.inner.host_bytes.get().saturating_add(delta_bytes);
        if let Some(limit) = self.inner.limit_bytes
            && self.inner.wasm_bytes.get().saturating_add(next) > limit
        {
            return Err(MemoryLimitExceeded);
        }
        self.inner.host_bytes.set(next);
        Ok(())
    }

    pub(crate) fn try_wrap<T: EstimateMemoryUsage>(&self, value: T) -> Result<MemoryBudgeted<T>, MemoryLimitExceeded> {
        let bytes = value.estimated_memory_bytes();
        self.try_reserve_host(bytes)?;
        Ok(MemoryBudgeted {
            value,
            guard: MemoryLimitGuard {
                budget: self.clone(),
                bytes,
            },
        })
    }

    fn try_grow_wasm(&self, delta_bytes: usize) -> bool {
        let current = self.inner.wasm_bytes.get();
        let next = current.saturating_add(delta_bytes);
        if let Some(limit) = self.inner.limit_bytes
            && next.saturating_add(self.inner.host_bytes.get()) > limit
        {
            return false;
        }
        self.inner.prev_wasm_bytes.set(current);
        self.inner.wasm_bytes.set(next);
        true
    }

    fn revert_wasm_grow(&self) {
        self.inner.wasm_bytes.set(self.inner.prev_wasm_bytes.get());
    }
}

struct MemoryLimitGuard {
    budget: MemoryBudget,
    bytes: usize,
}

impl Drop for MemoryLimitGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.budget.inner.host_bytes.set(self.budget.inner.host_bytes.get().saturating_sub(self.bytes));
        }
    }
}

pub(crate) struct MemoryBudgeted<T> {
    value: T,
    guard: MemoryLimitGuard,
}

impl<T> MemoryBudgeted<T> {
    pub(crate) fn into_inner(self) -> T {
        self.value
    }
}

impl<T: EstimateMemoryUsage> MemoryBudgeted<T> {
    pub(crate) fn shrink(&mut self) {
        let new_bytes = self.value.estimated_memory_bytes();
        if new_bytes < self.guard.bytes {
            let host_bytes = &self.guard.budget.inner.host_bytes;
            host_bytes.set(host_bytes.get().saturating_sub(self.guard.bytes - new_bytes));
            self.guard.bytes = new_bytes;
        }
    }
}

impl MemoryBudgeted<Vec<u8>> {
    pub(crate) fn try_extend_from_slice(&mut self, slice: &[u8]) -> Result<(), MemoryLimitExceeded> {
        let new_len = self.value.len().checked_add(slice.len()).ok_or(MemoryLimitExceeded)?;
        if new_len > self.value.capacity() {
            let max_capacity = self.guard.budget.inner.limit_bytes.map(|limit| {
                let used_other = self
                    .guard
                    .budget
                    .inner
                    .wasm_bytes
                    .get()
                    .saturating_add(self.guard.budget.inner.host_bytes.get())
                    .saturating_sub(self.guard.bytes);
                limit
                    .saturating_sub(used_other)
                    .saturating_sub(std::mem::size_of::<Vec<u8>>())
            });
            if let Some(max_cap) = max_capacity
                && new_len > max_cap
            {
                return Err(MemoryLimitExceeded);
            }

            let target_cap = self.value.capacity().saturating_mul(2).max(new_len);
            let reserve_cap = match max_capacity {
                Some(max_cap) => target_cap.min(max_cap),
                None => target_cap,
            };
            self.value.reserve_exact(reserve_cap - self.value.len());

            let actual_bytes = self.value.estimated_memory_bytes();
            if actual_bytes > self.guard.bytes {
                let delta = actual_bytes - self.guard.bytes;
                if self.guard.budget.try_reserve_host(delta).is_err() {
                    self.value.shrink_to(self.value.len());
                    self.shrink();
                    return Err(MemoryLimitExceeded);
                }
                self.guard.bytes = actual_bytes;
            }
        }
        self.value.extend_from_slice(slice);
        Ok(())
    }
}

impl<T> Deref for MemoryBudgeted<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> DerefMut for MemoryBudgeted<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl<T: AsRef<[u8]>> AsRef<[u8]> for MemoryBudgeted<T> {
    fn as_ref(&self) -> &[u8] {
        self.value.as_ref()
    }
}

impl<T: hyper::body::Body + Unpin> hyper::body::Body for MemoryBudgeted<T> {
    type Data = T::Data;
    type Error = T::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.value).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.value.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.value.size_hint()
    }
}

pub(crate) struct InstanceMemoryLimiter {
    budget: MemoryBudget,
    store_limits: wasmtime::StoreLimits,
}

impl InstanceMemoryLimiter {
    pub(crate) fn new(budget: MemoryBudget, limit_bytes: Option<usize>) -> Self {
        let store_limits = wasmtime::StoreLimitsBuilder::new();
        let store_limits = match limit_bytes {
            Some(limit_bytes) => store_limits.memory_size(limit_bytes).memories(1).tables(64),
            None => store_limits,
        };
        Self {
            budget,
            store_limits: store_limits.build(),
        }
    }
}

impl wasmtime::ResourceLimiter for InstanceMemoryLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if !self.store_limits.memory_growing(current, desired, maximum)? {
            return Ok(false);
        }
        Ok(self.budget.try_grow_wasm(desired.saturating_sub(current)))
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.budget.revert_wasm_grow();
        self.store_limits.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if maximum.is_some_and(|max| desired > max) || !self.store_limits.table_growing(current, desired, maximum)? {
            return Ok(false);
        }
        Ok(self.budget.try_grow_wasm(
            desired.saturating_sub(current).saturating_mul(std::mem::size_of::<usize>()),
        ))
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.store_limits.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.store_limits.instances()
    }

    fn tables(&self) -> usize {
        self.store_limits.tables()
    }

    fn memories(&self) -> usize {
        self.store_limits.memories()
    }
}

fn headers_bytes(headers: &http::HeaderMap) -> usize {
    headers
        .iter()
        .map(|(name, value)| name.as_str().len().saturating_add(value.len()).saturating_add(64))
        .fold(0usize, usize::saturating_add)
}
