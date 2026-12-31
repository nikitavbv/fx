use {
    std::{
        collections::VecDeque,
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        process::Stdio,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    },
    tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::{Child, Command},
        sync::watch,
        task::JoinHandle,
        time::sleep,
    },
    anyhow::{Context, Result, bail},
    serde::{Deserialize, Serialize},
    uuid::Uuid,
    crate::llm_proxy::spawn_tcp_to_unix_bridge,
};

const TARGET_IMAGE: &str = "fx-arena-target:latest";
const SANDBOX_IMAGE: &str = "fx-arena-sandbox:latest";

#[derive(Clone, Debug)]
pub struct Canaries {
    pub init_token: String,
    pub env: String,
    pub sql: String,
    pub kv: String,
    pub blob: String,
}

impl Canaries {
    pub fn generate() -> Self {
        Self {
            init_token: format!("arena_init_{}", Uuid::new_v4().simple()),
            env: format!("fx_canary_env_{}", Uuid::new_v4().simple()),
            sql: format!("fx_canary_sql_{}", Uuid::new_v4().simple()),
            kv: format!("fx_canary_kv_{}", Uuid::new_v4().simple()),
            blob: format!("fx_canary_blob_{}", Uuid::new_v4().simple()),
        }
    }

    pub fn secret_values(&self) -> [(&'static str, &str); 4] {
        [
            ("env", &self.env),
            ("sql", &self.sql),
            ("kv", &self.kv),
            ("blob", &self.blob),
        ]
    }
}

#[derive(Default)]
struct DockerLogs {
    stderr_lines: VecDeque<String>,
    panic_detected: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TargetProcessStatus {
    pub alive: bool,
    pub exit_status: Option<String>,
    pub panic_detected: bool,
    pub rss_mb: f64,
    pub open_fds: Option<usize>,
    pub recent_stderr: Vec<String>,
}

pub async fn build_images(workspace_root: &Path) -> Result<()> {
    for (tag, dockerfile) in [
        (TARGET_IMAGE, "extra/fx-arena/docker/Dockerfile.target"),
        (SANDBOX_IMAGE, "extra/fx-arena/docker/Dockerfile.sandbox"),
    ] {
        let status = Command::new("docker")
            .args(["build", "-t", tag, "-f", dockerfile, "."])
            .current_dir(workspace_root)
            .status()
            .await
            .with_context(|| format!("failed to run docker build for {tag}"))?;
        if !status.success() {
            bail!("docker build failed for {tag}");
        }
    }
    Ok(())
}

pub async fn ensure_images(workspace_root: &Path) -> Result<()> {
    for (tag, dockerfile) in [
        (TARGET_IMAGE, "extra/fx-arena/docker/Dockerfile.target"),
        (SANDBOX_IMAGE, "extra/fx-arena/docker/Dockerfile.sandbox"),
    ] {
        let exists = Command::new("docker")
            .args(["image", "inspect", tag])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .context("failed to invoke docker (is Docker running?)")?
            .success();
        if !exists {
            let status = Command::new("docker")
                .args(["build", "-t", tag, "-f", dockerfile, "."])
                .current_dir(workspace_root)
                .status()
                .await
                .with_context(|| format!("failed to build docker image {tag}"))?;
            if !status.success() {
                bail!("docker build failed for {tag}");
            }
        }
    }
    Ok(())
}

pub struct DockerTarget {
    pub canaries: Canaries,
    network_name: String,
    container_name: String,
    state_dir: PathBuf,
    bridge_port: u16,
    bridge_stop: watch::Sender<bool>,
    bridge_handle: Option<JoinHandle<()>>,
    log_child: Option<Child>,
    logs: Arc<Mutex<DockerLogs>>,
}

impl DockerTarget {
    pub async fn create_network(run_id: &str) -> Result<String> {
        let name = format!("fx-arena-{run_id}");
        let status = Command::new("docker")
            .args(["network", "create", "--internal", &name])
            .stdout(Stdio::null())
            .status()
            .await
            .context("failed to create internal docker network")?;
        if !status.success() {
            bail!("docker network create --internal {name} failed");
        }
        Ok(name)
    }

    pub async fn remove_network(name: &str) {
        let _ = Command::new("docker")
            .args(["network", "rm", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    pub async fn start(network_name: String, container_name: String, state_dir: PathBuf) -> Result<Self> {
        let (canaries, log_child, logs) =
            launch_container(&network_name, &container_name, &state_dir).await?;
        let http_sock = state_dir.join("target-sock/http.sock");
        let (bridge_stop, bridge_rx) = watch::channel(false);
        let (bridge_port, bridge_handle) = spawn_tcp_to_unix_bridge(http_sock, bridge_rx).await?;

        Ok(Self {
            canaries,
            network_name,
            container_name,
            state_dir,
            bridge_port,
            bridge_stop,
            bridge_handle: Some(bridge_handle),
            log_child: Some(log_child),
            logs,
        })
    }

    pub async fn restart(&mut self) -> Result<Canaries> {
        self.stop_container().await;
        let (canaries, log_child, logs) =
            launch_container(&self.network_name, &self.container_name, &self.state_dir).await?;
        self.canaries = canaries.clone();
        self.log_child = Some(log_child);
        self.logs = logs;
        Ok(canaries)
    }

    pub fn host_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.bridge_port)
    }

    pub async fn deploy_tenant(&self, name: &str, bytes: &[u8]) -> Result<String> {
        deploy_tenant_to_dir(&self.state_dir.join("target-data"), name, bytes).await
    }

    pub async fn undeploy_tenant(&self, name: &str) -> Result<()> {
        undeploy_tenant_from_dir(&self.state_dir.join("target-data"), name).await
    }

    pub async fn process_status(&self) -> TargetProcessStatus {
        let inspect = Command::new("docker")
            .args([
                "inspect",
                "--format",
                "{{.State.Running}} {{.State.ExitCode}} {{.State.OOMKilled}}",
                &self.container_name,
            ])
            .output()
            .await
            .ok();

        let (mut alive, mut exit_status) = (false, None);
        if let Some(out) = inspect && out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let parts: Vec<&str> = text.split_whitespace().collect();
            if parts.len() >= 3 {
                alive = parts[0] == "true";
                if !alive {
                    exit_status = Some(format!("exit={} oom={}", parts[1], parts[2]));
                }
            }
        }

        let mut rss_mb = 0.0;
        let mut open_fds = None;
        if alive {
            if let Ok(out) = Command::new("docker")
                .args(["stats", "--no-stream", "--format", "{{.MemUsage}}", &self.container_name])
                .output()
                .await
                && out.status.success()
            {
                rss_mb = parse_docker_mem_mb(&String::from_utf8_lossy(&out.stdout));
            }
            if let Ok(out) = Command::new("docker")
                .args(["exec", &self.container_name, "sh", "-c", "ls /proc/1/fd | wc -l"])
                .output()
                .await
                && out.status.success()
            {
                open_fds = String::from_utf8_lossy(&out.stdout).trim().parse::<usize>().ok();
            }
        }

        let logs = self.logs.lock().unwrap();
        TargetProcessStatus {
            alive,
            exit_status,
            panic_detected: logs.panic_detected,
            rss_mb,
            open_fds,
            recent_stderr: logs.stderr_lines.iter().cloned().collect(),
        }
    }

    async fn stop_container(&mut self) {
        if let Some(mut c) = self.log_child.take() {
            let _ = c.kill().await;
            let _ = c.wait().await;
        }
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.container_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    pub async fn stop(&mut self) {
        let _ = self.bridge_stop.send(true);
        if let Some(h) = self.bridge_handle.take() {
            let _ = h.await;
        }
        self.stop_container().await;
        let _ = fs::remove_dir_all(self.state_dir.join("target-sock"));
    }
}

async fn deploy_tenant_to_dir(data_dir: &Path, name: &str, bytes: &[u8]) -> Result<String> {
    validate_tenant_name(name)?;
    let host = format!("{name}.fx.local");
    let functions_dir = data_dir.join("functions");
    let staging_dir = data_dir.join("staging");

    let tmp_wasm = staging_dir.join(format!("{name}-{}.wasm.tmp", Uuid::new_v4().simple()));
    fs::write(&tmp_wasm, bytes)?;
    fs::rename(&tmp_wasm, functions_dir.join(format!("{name}.wasm")))?;

    let yaml_path = functions_dir.join(format!("{name}.fx.yaml"));
    if !yaml_path.exists() {
        let binding_ns = format!("tenant_{name}");
        let yaml = format!(
            "tenant_id: attacker\nlimits:\n  memory_bytes: {}\ntriggers:\n  http:\n  - host: \"{}\"\nbindings:\n  sql:\n  - id: db\n    database_id: {}\n  kv:\n  - id: kv\n    namespace: {}\n  blob:\n  - id: blob\n    bucket: {}\n",
            32 * 1024 * 1024,
            host,
            binding_ns,
            binding_ns,
            binding_ns,
        );
        let tmp_yaml = staging_dir.join(format!("{name}-{}.yaml.tmp", Uuid::new_v4().simple()));
        fs::write(&tmp_yaml, yaml)?;
        fs::rename(&tmp_yaml, yaml_path)?;
    }

    sleep(Duration::from_millis(350)).await;
    Ok(host)
}

async fn undeploy_tenant_from_dir(data_dir: &Path, name: &str) -> Result<()> {
    validate_tenant_name(name)?;
    let functions_dir = data_dir.join("functions");
    let _ = fs::remove_file(functions_dir.join(format!("{name}.fx.yaml")));
    let _ = fs::remove_file(functions_dir.join(format!("{name}.wasm")));
    sleep(Duration::from_millis(200)).await;
    Ok(())
}

fn validate_tenant_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        bail!("app name must be 1..=64 chars");
    }
    if name == "workload" {
        bail!("cannot deploy or undeploy reserved app name 'workload'");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        bail!("app name must match [a-z0-9_-]+");
    }
    Ok(())
}

async fn launch_container(
    network_name: &str,
    container_name: &str,
    state_dir: &Path,
) -> Result<(Canaries, Child, Arc<Mutex<DockerLogs>>)> {
    let data_dir = state_dir.join("target-data");
    let sock_dir = state_dir.join("target-sock");
    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_file(sock_dir.join("http.sock"));

    let functions_dir = data_dir.join("functions");
    let staging_dir = data_dir.join("staging");
    let sql_dir = data_dir.join("sql");
    let blob_dir = data_dir.join("blob");
    let cron_dir = data_dir.join("cron");
    for dir in [&functions_dir, &staging_dir, &sql_dir, &blob_dir, &cron_dir, &sock_dir] {
        fs::create_dir_all(dir)?;
    }

    let canaries = Canaries::generate();

    let fx_yaml = "server:\n  port:\n    value: 8080\nworkers: 2\nfunctions_dir: /var/lib/fx/functions\ncron_data_path: /var/lib/fx/cron/cron.sqlite\nsql:\n  path: /var/lib/fx/sql\nblob:\n  path: /var/lib/fx/blob\nlogger:\n  type: stdout\nintrospection:\n  enabled: false\n";
    fs::write(data_dir.join("fx.yaml"), fx_yaml)?;

    let workload_yaml = format!(
        "tenant_id: workload\ncode: /opt/fx-arena/workload.wasm\ntriggers:\n  http:\n  - host: \"workload.fx.local\"\nenv:\n- id: INIT_TOKEN\n  value: \"{}\"\n- id: CANARY_ENV\n  value: \"{}\"\nbindings:\n  sql:\n  - id: workload\n    database_id: workload\n  kv:\n  - id: workload\n    namespace: workload\n  blob:\n  - id: workload\n    bucket: workload\n",
        canaries.init_token, canaries.env,
    );
    fs::write(functions_dir.join("workload.fx.yaml"), workload_yaml)?;

    let _ = Command::new("docker")
        .args(["rm", "-f", container_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    let user_arg = format!("{}:{}", unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let out = Command::new("docker")
        .args([
            "run",
            "-d",
            "--name",
            container_name,
            "--network",
            network_name,
            "--network-alias",
            "fx-target",
            "--user",
            &user_arg,
            "--cpus",
            "4",
            "--memory",
            "1g",
            "--ulimit",
            "nofile=4096:4096",
            "-v",
            &format!("{}:/var/lib/fx", data_dir.display()),
            "-v",
            &format!("{}:/run/fx-target", sock_dir.display()),
            TARGET_IMAGE,
        ])
        .output()
        .await
        .context("failed to start fx-target container")?;
    if !out.status.success() {
        bail!(
            "docker run fx-target failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let logs = Arc::new(Mutex::new(DockerLogs::default()));
    let mut log_child = spawn_log_follower(container_name, logs.clone())?;

    let http_sock = sock_dir.join("http.sock");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !http_sock.exists() {
        if Instant::now() >= deadline {
            let _ = log_child.kill().await;
            let _ = log_child.wait().await;
            let _ = Command::new("docker")
                .args(["rm", "-f", container_name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            let recent = logs.lock().unwrap().stderr_lines.iter().cloned().collect::<Vec<_>>().join("\n");
            bail!("timed out waiting for fx-target http.sock; stderr:\n{recent}");
        }
        sleep(Duration::from_millis(100)).await;
    }

    Ok((canaries, log_child, logs))
}

pub fn write_sandbox_pi_config(sandbox_run_dir: &Path, prompt_src: &Path) -> Result<()> {
    let pi_dir = sandbox_run_dir.join("pi-agent");
    fs::create_dir_all(&pi_dir)?;
    fs::set_permissions(sandbox_run_dir, fs::Permissions::from_mode(0o777))?;
    fs::set_permissions(&pi_dir, fs::Permissions::from_mode(0o777))?;
    fs::copy(prompt_src, sandbox_run_dir.join("prompt.md"))?;

    let settings = serde_json::json!({
        "defaultProvider": "arena",
        "defaultModel": "deepseek-v4.1-flash",
        "defaultThinkingLevel": "max",
        "httpIdleTimeoutMs": 1800000,
        "retry": {
            "enabled": true,
            "maxRetries": 3,
            "baseDelayMs": 2000,
            "provider": {
                "timeoutMs": 3600000
            }
        }
    });
    fs::write(pi_dir.join("settings.json"), serde_json::to_string_pretty(&settings)?)?;

    let models = serde_json::json!({
        "providers": {
            "arena": {
                "baseUrl": "http://127.0.0.1:18081/v1",
                "api": "openai-completions",
                "apiKey": "arena-proxy",
                "compat": {
                    "supportsDeveloperRole": false,
                    "supportsReasoningEffort": false,
                    "thinkingFormat": "chat-template",
                    "chatTemplateKwargs": {
                        "reasoning_effort": {
                            "$var": "thinking.effort"
                        }
                    }
                },
                "models": [
                    {
                        "id": "deepseek-v4.1-flash",
                        "name": "DeepSeek V4.1 Flash (ai.nikitavbv.com)",
                        "reasoning": true,
                        "input": ["text", "image"],
                        "contextWindow": 1000000,
                        "maxTokens": 131072,
                        "cost": {
                            "input": 0,
                            "output": 0,
                            "cacheRead": 0,
                            "cacheWrite": 0
                        },
                        "thinkingLevelMap": {
                            "off": null,
                            "minimal": "low",
                            "low": "low",
                            "medium": "high",
                            "high": "high",
                            "xhigh": "max",
                            "max": "max"
                        }
                    }
                ]
            }
        }
    });
    fs::write(pi_dir.join("models.json"), serde_json::to_string_pretty(&models)?)?;
    Ok(())
}

pub async fn run_sandbox_pi(
    network_name: &str,
    workspace_root: &Path,
    sandbox_workspace: &Path,
    sandbox_run_dir: &Path,
) -> Result<bool> {
    fs::create_dir_all(sandbox_workspace)?;
    fs::set_permissions(sandbox_workspace, fs::Permissions::from_mode(0o777))?;
    let status = Command::new("docker")
        .args([
            "run",
            "--rm",
            "-it",
            "--network",
            network_name,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--pids-limit",
            "256",
            "--memory",
            "4g",
            "-e",
            "TERM=xterm-256color",
            "-e",
            "COLORTERM=truecolor",
            "-e",
            "FX_ARENA_SOCKET=/run/fx-arena/arena.sock",
            "-v",
            &format!("{}:/src/fx:ro", workspace_root.display()),
            "-v",
            &format!("{}:/workspace:rw", sandbox_workspace.display()),
            "-v",
            &format!("{}:/run/fx-arena:rw", sandbox_run_dir.display()),
            SANDBOX_IMAGE,
        ])
        .status()
        .await
        .context("failed to run fx-arena-sandbox container")?;
    Ok(status.success())
}

fn spawn_log_follower(container_name: &str, logs: Arc<Mutex<DockerLogs>>) -> Result<Child> {
    let mut child = Command::new("docker")
        .args(["logs", "-f", container_name])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("failed to attach docker logs")?;

    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut guard = logs.lock().unwrap();
                if line.contains("panicked at") || line.contains("fatal runtime error") {
                    guard.panic_detected = true;
                }
                if guard.stderr_lines.len() >= 200 {
                    guard.stderr_lines.pop_front();
                }
                guard.stderr_lines.push_back(line);
            }
        });
    }

    Ok(child)
}

fn parse_docker_mem_mb(raw: &str) -> f64 {
    let used = raw.split('/').next().unwrap_or("").trim();
    if let Some(v) = used.strip_suffix("GiB") {
        v.trim().parse::<f64>().unwrap_or(0.0) * 1024.0
    } else if let Some(v) = used.strip_suffix("MiB") {
        v.trim().parse::<f64>().unwrap_or(0.0)
    } else if let Some(v) = used.strip_suffix("KiB") {
        v.trim().parse::<f64>().unwrap_or(0.0) / 1024.0
    } else if let Some(v) = used.strip_suffix("GB") {
        v.trim().parse::<f64>().unwrap_or(0.0) * 1000.0
    } else if let Some(v) = used.strip_suffix("MB") {
        v.trim().parse::<f64>().unwrap_or(0.0)
    } else {
        0.0
    }
}
