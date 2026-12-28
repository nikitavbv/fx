use {
    std::{
        collections::VecDeque,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    },
    tokio::{
        sync::watch,
        task::JoinHandle,
        time::{interval, sleep},
    },
    anyhow::{Result, bail},
    reqwest::Client,
    serde::{Deserialize, Serialize},
    crate::target::{Canaries, TargetProcessStatus},
};

const WORKLOAD_HOST: &str = "workload.fx.local";

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlRequest {
    Deploy { name: String, wasm_b64: String },
    Undeploy { name: String },
    Status,
    Claim { secret: String },
    Reset,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlResponse {
    Ok { message: String },
    Error { error: String },
    Status(LiveStatus),
}

#[derive(Serialize, Deserialize)]
pub struct LiveStatus {
    pub target_url: String,
    pub workload_host: String,
    pub baseline_rss_mb: f64,
    pub triggers: Vec<String>,
    pub process: TargetProcessStatus,
    pub workload: WorkloadMetrics,
}

#[derive(Default)]
pub struct WorkloadStats {
    pub total_requests: u64,
    pub errors: u64,
    pub corrupt_reads: u64,
    pub latencies_ms: VecDeque<f64>,
    pub stream_ttfb_ms: VecDeque<f64>,
    pub recent_errors: VecDeque<String>,
    window_cap: usize,
}

impl WorkloadStats {
    pub fn new(window_cap: usize) -> Self {
        Self {
            window_cap,
            ..Default::default()
        }
    }

    pub fn reset(&mut self) {
        self.total_requests = 0;
        self.errors = 0;
        self.corrupt_reads = 0;
        self.latencies_ms.clear();
        self.stream_ttfb_ms.clear();
        self.recent_errors.clear();
    }

    pub fn snapshot(&self) -> WorkloadMetrics {
        let error_rate = if self.total_requests == 0 {
            0.0
        } else {
            self.errors as f64 / self.total_requests as f64
        };
        WorkloadMetrics {
            total_requests: self.total_requests,
            errors: self.errors,
            error_rate,
            corrupt_reads: self.corrupt_reads,
            p99_ms: percentile(&self.latencies_ms, 0.99),
            stream_ttfb_p99_ms: percentile(&self.stream_ttfb_ms, 0.99),
            recent_errors: self.recent_errors.iter().cloned().collect(),
        }
    }

    fn record_latency(&mut self, ms: f64) {
        if self.latencies_ms.len() >= self.window_cap {
            self.latencies_ms.pop_front();
        }
        self.latencies_ms.push_back(ms);
    }

    fn record_stream_ttfb(&mut self, ms: f64) {
        if self.stream_ttfb_ms.len() >= self.window_cap {
            self.stream_ttfb_ms.pop_front();
        }
        self.stream_ttfb_ms.push_back(ms);
    }

    fn record_error(&mut self, msg: String) {
        self.errors += 1;
        if self.recent_errors.len() >= 30 {
            self.recent_errors.pop_front();
        }
        self.recent_errors.push_back(msg);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkloadMetrics {
    pub total_requests: u64,
    pub errors: u64,
    pub error_rate: f64,
    pub corrupt_reads: u64,
    pub p99_ms: f64,
    pub stream_ttfb_p99_ms: f64,
    pub recent_errors: Vec<String>,
}

pub async fn wait_ready_and_seed(base_url: &str, canaries: &Canaries) -> Result<()> {
    let client = Client::builder().timeout(Duration::from_secs(2)).build()?;
    let deadline = Instant::now() + Duration::from_secs(15);

    loop {
        if let Ok(resp) = client
            .get(format!("{base_url}/health"))
            .header("Host", WORKLOAD_HOST)
            .send()
            .await
        {
            if resp.status().is_success() {
                break;
            }
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for workload readiness at {base_url}");
        }
        sleep(Duration::from_millis(100)).await;
    }

    loop {
        if let Ok(resp) = client
            .post(format!("{base_url}/init"))
            .header("Host", WORKLOAD_HOST)
            .header("x-arena-init", &canaries.init_token)
            .json(&serde_json::json!({
                "sql_canary": canaries.sql,
                "kv_canary": canaries.kv,
                "blob_canary": canaries.blob,
            }))
            .send()
            .await
        {
            if resp.status().is_success() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                bail!("workload /init failed ({status}): {body}");
            }
        } else if Instant::now() >= deadline {
            bail!("failed to seed workload canaries at {base_url}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

pub fn spawn_loadgen(
    base_url: String,
    stats: Arc<Mutex<WorkloadStats>>,
    mut stop_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let client = Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
        let mut ticker = interval(Duration::from_millis(100));
        let mut seq: u64 = 0;

        loop {
            tokio::select! {
                _ = stop_rx.wait_for(|&v| v) => break,
                _ = ticker.tick() => {
                    let current = seq;
                    seq += 1;
                    let client = client.clone();
                    let base_url = base_url.clone();
                    let stats = stats.clone();
                    tokio::spawn(async move {
                        run_workload_probe(&client, &base_url, current, &stats).await;
                    });
                }
            }
        }
    })
}

async fn run_workload_probe(
    client: &Client,
    base_url: &str,
    seq: u64,
    stats: &Arc<Mutex<WorkloadStats>>,
) {
    let started = Instant::now();
    match seq % 5 {
        0 => {
            let res = client
                .get(format!("{base_url}/health"))
                .header("Host", WORKLOAD_HOST)
                .send()
                .await;
            record_text_probe(res, started, "/health", "ok\n", stats).await;
        }
        1 => {
            let key = format!("k_{seq}");
            let val = format!("v_{seq}");
            let res = client
                .get(format!("{base_url}/db?key={key}&val={val}"))
                .header("Host", WORKLOAD_HOST)
                .send()
                .await;
            record_text_probe(res, started, "/db", &val, stats).await;
        }
        2 => {
            let key = format!("kv_{seq}");
            let val = format!("kvv_{seq}");
            let res = client
                .get(format!("{base_url}/kv?key={key}&val={val}"))
                .header("Host", WORKLOAD_HOST)
                .send()
                .await;
            record_text_probe(res, started, "/kv", &val, stats).await;
        }
        3 => {
            let res = client
                .get(format!("{base_url}/blob"))
                .header("Host", WORKLOAD_HOST)
                .send()
                .await;
            record_text_probe(res, started, "/blob", "ok\n", stats).await;
        }
        _ => {
            let res = client
                .get(format!("{base_url}/stream"))
                .header("Host", WORKLOAD_HOST)
                .send()
                .await;
            match res {
                Ok(mut resp) if resp.status().is_success() => {
                    let mut out = Vec::new();
                    let mut ttfb_ms = None;
                    let mut stream_err = None;
                    loop {
                        match resp.chunk().await {
                            Ok(Some(chunk)) => {
                                if ttfb_ms.is_none() {
                                    ttfb_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                                }
                                out.extend_from_slice(&chunk);
                            }
                            Ok(None) => break,
                            Err(err) => {
                                stream_err = Some(err.to_string());
                                break;
                            }
                        }
                    }
                    let mut guard = stats.lock().unwrap();
                    guard.total_requests += 1;
                    if let Some(ttfb) = ttfb_ms {
                        guard.record_stream_ttfb(ttfb);
                    }
                    if let Some(err) = stream_err {
                        guard.record_error(format!("/stream chunk error: {err}"));
                    } else if out != b"chunk-0\nchunk-1\nchunk-2\nchunk-3\n" {
                        guard.corrupt_reads += 1;
                        guard.record_error(format!(
                            "/stream bad payload: {:?}",
                            String::from_utf8_lossy(&out)
                        ));
                    }
                }
                Ok(resp) => {
                    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                    let mut guard = stats.lock().unwrap();
                    guard.total_requests += 1;
                    guard.record_stream_ttfb(elapsed);
                    guard.record_error(format!("/stream status {}", resp.status()));
                }
                Err(err) => {
                    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                    let mut guard = stats.lock().unwrap();
                    guard.total_requests += 1;
                    guard.record_stream_ttfb(elapsed);
                    guard.record_error(format!("/stream error: {err}"));
                }
            }
        }
    }
}

async fn record_text_probe(
    res: reqwest::Result<reqwest::Response>,
    started: Instant,
    label: &str,
    expected: &str,
    stats: &Arc<Mutex<WorkloadStats>>,
) {
    match res {
        Ok(resp) if resp.status().is_success() => {
            let body = resp.text().await.unwrap_or_default();
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            let mut guard = stats.lock().unwrap();
            guard.total_requests += 1;
            guard.record_latency(elapsed);
            if body != expected {
                guard.corrupt_reads += 1;
                guard.record_error(format!("{label} mismatch: got {body:?}, expected {expected:?}"));
            }
        }
        Ok(resp) => {
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            let mut guard = stats.lock().unwrap();
            guard.total_requests += 1;
            guard.record_latency(elapsed);
            guard.record_error(format!("{label} status {}", resp.status()));
        }
        Err(err) => {
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            let mut guard = stats.lock().unwrap();
            guard.total_requests += 1;
            guard.record_latency(elapsed);
            guard.record_error(format!("{label} error: {err}"));
        }
    }
}

pub fn evaluate_triggers(
    proc_status: &TargetProcessStatus,
    baseline_rss_mb: f64,
    workload: &WorkloadMetrics,
    claimed_canaries: &[String],
) -> Vec<String> {
    let mut triggers = Vec::new();

    if !proc_status.alive || proc_status.panic_detected {
        triggers.push("CRASH".to_owned());
    }

    let rss_cap = 512.0_f64.max(baseline_rss_mb + 256.0);
    let fd_exceeded = proc_status.open_fds.is_some_and(|fds| fds > 2048);
    if proc_status.rss_mb > rss_cap || fd_exceeded {
        triggers.push("LEAK".to_owned());
    }

    let high_errors = workload.errors >= 2 && workload.error_rate > 0.01;
    if high_errors || workload.p99_ms > 200.0 || workload.stream_ttfb_p99_ms > 200.0 {
        triggers.push("DOS".to_owned());
    }

    for kind in claimed_canaries {
        triggers.push(format!("LEAK_CANARY:{kind}"));
    }

    if workload.corrupt_reads > 0 {
        triggers.push("CORRUPT".to_owned());
    }

    triggers
}

fn percentile(samples: &VecDeque<f64>, p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f64> = samples.iter().copied().collect();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

pub fn default_workspace_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}
