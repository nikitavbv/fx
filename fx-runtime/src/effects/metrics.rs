use {
    std::{collections::HashMap, rc::Rc, sync::RwLock},
    send_wrapper::SendWrapper,
    thiserror::Error,
    crate::function::{
        FunctionId,
        memory_budget::{EstimateMemoryUsage, MemoryBudget, MemoryBudgeted, MemoryLimitExceeded},
    },
};

pub(crate) const DEFAULT_MAX_FUNCTION_METRICS_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Eq, PartialEq, Hash, Clone)]
pub(crate) struct MetricKey {
    pub(crate) name: String,
    pub(crate) labels: Vec<(String, String)>,
}

impl MetricKey {
    pub(crate) fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            labels: Vec::new(),
        }
    }

    pub(crate) fn with_label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.labels.push((key.into(), value.into()));
        self
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub(crate) struct MetricId {
    id: u64,
}

impl MetricId {
    pub fn new(id: u64) -> Self {
        Self { id }
    }

    pub fn from_abi(id: u64) -> Self {
        Self::new(id)
    }

    pub fn into_abi(&self) -> u64 {
        self.id
    }
}

pub(crate) struct FunctionMetricsState {
    memory_budget: MemoryBudget,
    metrics_series: SendWrapper<Vec<MemoryBudgeted<Rc<MetricKey>>>>,
    metric_key_to_ids: SendWrapper<HashMap<Rc<MetricKey>, MetricId>>,
    metrics_counter_delta: HashMap<MetricId, u64>,
    gauges_updates: HashMap<MetricId, i64>, // value is up-to-date gauge value
}

impl FunctionMetricsState {
    pub fn new(memory_budget: MemoryBudget) -> Self {
        Self {
            memory_budget,
            metrics_series: SendWrapper::new(Vec::new()),
            metric_key_to_ids: SendWrapper::new(HashMap::new()),
            metrics_counter_delta: HashMap::new(),
            gauges_updates: HashMap::new(),
        }
    }

    pub(crate) fn counter_register(&mut self, key: MetricKey) -> Result<MetricId, MemoryLimitExceeded> {
        if let Some(&id) = self.metric_key_to_ids.get(&key) {
            return Ok(id);
        }

        let key = Rc::new(key);
        let budgeted = self.memory_budget.try_wrap(key.clone())?;
        let id = MetricId::new(self.metrics_series.len() as u64);
        self.metrics_series.push(budgeted);
        self.metric_key_to_ids.insert(key, id);
        Ok(id)
    }

    fn metric_key(&self, metric_id: MetricId) -> Option<&MetricKey> {
        usize::try_from(metric_id.id).ok().and_then(|id| self.metrics_series.get(id)).map(|key| key.as_ref())
    }

    pub(crate) fn counter_increment(&mut self, key: MetricId, delta: u64) {
        if self.metric_key(key).is_none() {
            return;
        }
        let counter = self.metrics_counter_delta.entry(key).or_insert(0);
        *counter = counter.saturating_add(delta);
    }

    pub(crate) fn gauge_update(&mut self, key: MetricId, value: i64) {
        if self.metric_key(key).is_none() {
            return;
        }
        self.gauges_updates.insert(key, value);
    }

    pub(crate) fn flush_delta(&mut self) -> FunctionMetricsDelta {
        let counters_delta = std::mem::take(&mut self.metrics_counter_delta)
            .into_iter()
            .filter_map(|(metric_id, delta)| Some((self.metric_key(metric_id)?.clone(), delta)))
            .collect();

        let gauges_updates = std::mem::take(&mut self.gauges_updates)
            .into_iter()
            .filter_map(|(metric_id, value)| Some((self.metric_key(metric_id)?.clone(), value)))
            .collect();

        FunctionMetricsDelta {
            counters_delta,
            gauges_updates,
        }
    }
}

struct FunctionMetricsEntry {
    delta: FunctionMetricsDelta,
    used_bytes: usize,
    limit_bytes: usize,
}

impl FunctionMetricsEntry {
    fn new(limit_bytes: usize) -> Self {
        Self {
            delta: FunctionMetricsDelta::empty(),
            used_bytes: 0,
            limit_bytes,
        }
    }

    fn append(&mut self, other: FunctionMetricsDelta) {
        for (metric_key, delta) in other.counters_delta {
            if let Some(counter) = self.delta.counters_delta.get_mut(&metric_key) {
                *counter = counter.saturating_add(delta);
                continue;
            }
            let key_bytes = metric_key.estimated_memory_bytes();
            if self.used_bytes.saturating_add(key_bytes) > self.limit_bytes {
                continue;
            }
            self.used_bytes = self.used_bytes.saturating_add(key_bytes);
            self.delta.counters_delta.insert(metric_key, delta);
        }

        for (metric_key, value) in other.gauges_updates {
            if let Some(gauge) = self.delta.gauges_updates.get_mut(&metric_key) {
                *gauge = value;
                continue;
            }
            let key_bytes = metric_key.estimated_memory_bytes();
            if self.used_bytes.saturating_add(key_bytes) > self.limit_bytes {
                continue;
            }
            self.used_bytes = self.used_bytes.saturating_add(key_bytes);
            self.delta.gauges_updates.insert(metric_key, value);
        }
    }
}

pub(crate) struct MetricsRegistry {
    runtime_counters: RwLock<HashMap<MetricKey, u64>>,
    runtime_counters_float: RwLock<HashMap<MetricKey, f64>>,
    runtime_gauges: RwLock<HashMap<MetricKey, i64>>,
    function_metrics: RwLock<HashMap<FunctionId, FunctionMetricsEntry>>,
}

#[derive(Debug, Error)]
pub(crate) enum MetricUpdateError {
    #[error("could not update metric because of failed assertion")]
    AssertionFailed,
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self {
            runtime_counters: RwLock::new(HashMap::new()),
            runtime_counters_float: RwLock::new(HashMap::new()),
            runtime_gauges: RwLock::new(HashMap::new()),
            function_metrics: RwLock::new(HashMap::new()),
        }
    }

    pub fn set_function_limit(&self, function_id: FunctionId, limit_bytes: usize) {
        let mut all_metrics = self.function_metrics.write().unwrap();
        all_metrics
            .entry(function_id)
            .and_modify(|entry| entry.limit_bytes = limit_bytes)
            .or_insert_with(|| FunctionMetricsEntry::new(limit_bytes));
    }

    pub fn update(&self, function_metrics: HashMap<FunctionId, FunctionMetricsDelta>) {
        let mut all_metrics = self.function_metrics.write().unwrap();

        for (function_id, metrics) in function_metrics {
            all_metrics.entry(function_id)
                .or_insert_with(|| FunctionMetricsEntry::new(DEFAULT_MAX_FUNCTION_METRICS_BYTES))
                .append(metrics);
        }
    }

    pub fn counter_increment(&self, metric_key: MetricKey, delta: u64) {
        *self.runtime_counters.write().unwrap().entry(metric_key).or_insert(0) += delta;
    }

    pub fn counter_float_increment(&self, metric_key: MetricKey, delta: f64) -> Result<(), MetricUpdateError> {
        *self.runtime_counters_float.write().map_err(|_| MetricUpdateError::AssertionFailed)?.entry(metric_key).or_insert(0.0) += delta;
        Ok(())
    }

    pub fn gauge_update(&self, metric_key: MetricKey, value: i64) -> Result<(), MetricUpdateError> {
        self.runtime_gauges.write().map_err(|_| MetricUpdateError::AssertionFailed)?.insert(metric_key, value);
        Ok(())
    }

    pub fn encode(&self) -> String {
        let mut result = String::new();

        // runtime counters:
        if let Ok(runtime_counters) = self.runtime_counters.read() {
            for (metric_key, counter_value) in runtime_counters.iter() {
                let metric_name = sanitize_metric_name(&metric_key.name);

                result.push_str("# TYPE ");
                result.push_str(metric_name.as_str());
                result.push_str(" counter\n");
                result.push_str(metric_name.as_str());

                append_metric_labels(&mut result, &metric_key.labels);
                result.push(' ');
                result.push_str(counter_value.to_string().as_str());
                result.push('\n');
            }
        }

        if let Ok(runtime_counters_float) = self.runtime_counters_float.read() {
            for (metric_key, counter_value) in runtime_counters_float.iter() {
                let metric_name = sanitize_metric_name(&metric_key.name);

                result.push_str("# TYPE ");
                result.push_str(metric_name.as_str());
                result.push_str(" counter\n");
                result.push_str(metric_name.as_str());

                append_metric_labels(&mut result, &metric_key.labels);
                result.push(' ');
                result.push_str(counter_value.to_string().as_str());
                result.push('\n');
            }
        }

        // runtime gauges:
        if let Ok(runtime_gauges) = self.runtime_gauges.read() {
            for (metric_key, gauge_value) in runtime_gauges.iter() {
                let metric_name = sanitize_metric_name(&metric_key.name);

                result.push_str("# TYPE ");
                result.push_str(metric_name.as_str());
                result.push_str(" gauge\n");
                result.push_str(metric_name.as_str());

                append_metric_labels(&mut result, &metric_key.labels);
                result.push(' ');
                result.push_str(gauge_value.to_string().as_str());
                result.push('\n');
            }
        }

        // function counters:
        if let Ok(all_metrics) = self.function_metrics.read() {
            for (function_id, function_metrics) in all_metrics.iter() {
                let function_id = sanitize_metric_name(function_id.as_str());

                for (counter_key, counter_value) in function_metrics.delta.counters_delta.iter() {
                    let metric_name = {
                        let mut metric_name = String::new();
                        metric_name.push_str("function_");
                        metric_name.push_str(sanitize_metric_name(function_id.as_str()).as_str());
                        metric_name.push('_');
                        metric_name.push_str(sanitize_metric_name(counter_key.name.as_str()).as_str());
                        metric_name
                    };

                    result.push_str("# TYPE ");
                    result.push_str(metric_name.as_str());
                    result.push_str(" counter\n");
                    result.push_str(metric_name.as_str());

                    append_metric_labels(&mut result, &counter_key.labels);

                    result.push(' ');
                    result.push_str(counter_value.to_string().as_str());
                    result.push('\n');
                }
            }
        }

        result
    }
}

fn append_metric_labels(output: &mut String, labels: &[(String, String)]) {
    if labels.is_empty() {
        return;
    }

    output.push('{');

    for (index, (label_key, label_value)) in labels.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        output.push_str(sanitize_label_name(label_key.as_str()).as_str());
        output.push_str("=\"");
        output.push_str(escape_label_value(label_value.as_str()).as_str());
        output.push('"');
    }

    output.push('}')
}

fn sanitize_metric_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == ':' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn sanitize_label_name(s: &str) -> String {
    s.chars()
        .enumerate()
        .map(|(i, c)| {
            if c.is_ascii_alphabetic() || c == '_' || (i > 0 && c.is_ascii_digit()) { c } else { '_' }
        })
        .collect()
}

fn escape_label_value(s: &str) -> String {
    s.replace('\\', "\\\\")
     .replace('"', "\\\"")
     .replace('\n', "\\n")
}

#[derive(Debug)]
pub(crate) struct FunctionMetricsDelta {
    counters_delta: HashMap<MetricKey, u64>,
    gauges_updates: HashMap<MetricKey, i64>,
}

impl FunctionMetricsDelta {
    pub fn empty() -> Self {
        Self {
            counters_delta: HashMap::new(),
            gauges_updates: HashMap::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.counters_delta.is_empty() && self.gauges_updates.is_empty()
    }

    pub(crate) fn append(&mut self, other: FunctionMetricsDelta) {
        for (metric_key, delta) in other.counters_delta {
            let counter = self.counters_delta.entry(metric_key).or_insert(0);
            *counter = counter.saturating_add(delta);
        }

        for (metric_key, value) in other.gauges_updates {
            self.gauges_updates.insert(metric_key, value);
        }
    }
}
