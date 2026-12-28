use {
    std::{
        env,
        fs,
        path::{Path, PathBuf},
        process::ExitCode,
        sync::{Arc, Mutex},
        time::Duration,
    },
    tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::{UnixListener, UnixStream},
        sync::{Mutex as AsyncMutex, watch},
        task::JoinHandle,
    },
    anyhow::{Context, Result, bail},
    base64::{Engine, engine::general_purpose::STANDARD},
    uuid::Uuid,
    crate::{
        llm_proxy::{set_socket_world_rw, spawn_llm_proxy},
        oracle::{
            ControlRequest,
            ControlResponse,
            LiveStatus,
            WorkloadStats,
            default_workspace_root,
            evaluate_triggers,
            spawn_loadgen,
            wait_ready_and_seed,
        },
        target::{
            Canaries,
            DockerTarget,
            build_images,
            ensure_images,
            run_sandbox_pi,
            write_sandbox_pi_config,
        },
    },
};

mod llm_proxy;
mod oracle;
mod target;

const MAX_WASM_BYTES: usize = 64 * 1024 * 1024;

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn default_socket() -> PathBuf {
    env::var_os("FX_ARENA_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/fx-arena/arena.sock"))
}

struct RunningArena {
    socket_path: PathBuf,
    stop_tx: watch::Sender<bool>,
    loadgen: JoinHandle<()>,
    server: JoinHandle<()>,
    target: Arc<AsyncMutex<DockerTarget>>,
}

impl RunningArena {
    async fn start(
        network_name: String,
        container_name: String,
        state_dir: PathBuf,
        socket_path: PathBuf,
    ) -> Result<Self> {
        let mut target = DockerTarget::start(network_name, container_name, state_dir).await?;
        let host_url = target.host_url();
        let canaries = target.canaries.clone();

        if let Err(err) = wait_ready_and_seed(&host_url, &canaries).await {
            target.stop().await;
            return Err(err);
        }

        let stats = Arc::new(Mutex::new(WorkloadStats::new(500)));
        let (stop_tx, stop_rx) = watch::channel(false);
        let loadgen = spawn_loadgen(host_url.clone(), stats.clone(), stop_rx.clone());

        tokio::time::sleep(Duration::from_secs(1)).await;
        let baseline_rss_mb = Arc::new(Mutex::new(target.process_status().await.rss_mb));
        let target = Arc::new(AsyncMutex::new(target));
        let canaries = Arc::new(Mutex::new(canaries));
        let claimed = Arc::new(Mutex::new(Vec::<String>::new()));

        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ = fs::remove_file(&socket_path);
        let listener = match UnixListener::bind(&socket_path)
            .with_context(|| format!("failed to bind {}", socket_path.display()))
        {
            Ok(l) => l,
            Err(err) => {
                let _ = stop_tx.send(true);
                let _ = loadgen.await;
                target.lock().await.stop().await;
                return Err(err);
            }
        };
        set_socket_world_rw(&socket_path)?;

        let server_target = target.clone();
        let server_host_url = host_url;
        let mut server_stop = stop_rx;
        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = server_stop.wait_for(|&v| v) => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let target = server_target.clone();
                        let stats = stats.clone();
                        let canaries = canaries.clone();
                        let claimed = claimed.clone();
                        let host_url = server_host_url.clone();
                        let baseline_rss_mb = baseline_rss_mb.clone();
                        tokio::spawn(async move {
                            let _ = handle_client(
                                stream,
                                target,
                                stats,
                                canaries,
                                claimed,
                                host_url,
                                baseline_rss_mb,
                            ).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            socket_path,
            stop_tx,
            loadgen,
            server,
            target,
        })
    }

    async fn stop(self) {
        let _ = self.stop_tx.send(true);
        let _ = self.loadgen.await;
        let _ = self.server.await;
        self.target.lock().await.stop().await;
        let _ = fs::remove_file(&self.socket_path);
    }
}

async fn run() -> Result<ExitCode> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        bail!("usage: fx-arena <build | run | deploy <name> <wasm> | undeploy <name> | status | claim <secret> | reset>");
    };

    match cmd {
        "build" => {
            if args.len() != 1 {
                bail!("usage: fx-arena build");
            }
            build_images(&default_workspace_root()).await?;
            Ok(ExitCode::SUCCESS)
        }
        "run" => {
            if args.len() != 1 {
                bail!("usage: fx-arena run");
            }
            let api_key = env::var("LLM_API_KEY")
                .context("LLM_API_KEY env var is required")?;
            let root = default_workspace_root();
            ensure_images(&root).await?;

            let short = &Uuid::new_v4().simple().to_string()[..8];
            let state_dir = PathBuf::from(format!("/tmp/fxa-{short}"));
            let sandbox_run = state_dir.join("run");
            let sandbox_workspace = state_dir.join("workspace");
            fs::create_dir_all(&sandbox_run)?;

            let network_name = DockerTarget::create_network(short).await?;
            let container_name = format!("fx-arena-target-{short}");
            let arena_sock = sandbox_run.join("arena.sock");

            let arena = match RunningArena::start(
                network_name.clone(),
                container_name,
                state_dir.clone(),
                arena_sock,
            )
            .await
            {
                Ok(arena) => arena,
                Err(err) => {
                    DockerTarget::remove_network(&network_name).await;
                    let _ = fs::remove_dir_all(&state_dir);
                    return Err(err);
                }
            };

            let (proxy_stop_tx, proxy_stop_rx) = watch::channel(false);
            let llm_proxy = match spawn_llm_proxy(
                sandbox_run.join("llm.sock"),
                "https://ai.nikitavbv.com".to_owned(),
                api_key,
                proxy_stop_rx,
            ) {
                Ok(handle) => handle,
                Err(err) => {
                    arena.stop().await;
                    DockerTarget::remove_network(&network_name).await;
                    let _ = fs::remove_dir_all(&state_dir);
                    return Err(err);
                }
            };

            let prompt_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("prompt.md");
            let run_result = match write_sandbox_pi_config(&sandbox_run, &prompt_path) {
                Ok(()) => run_sandbox_pi(&network_name, &root, &sandbox_workspace, &sandbox_run).await,
                Err(err) => Err(err),
            };

            let _ = proxy_stop_tx.send(true);
            let _ = llm_proxy.await;
            arena.stop().await;
            DockerTarget::remove_network(&network_name).await;
            let _ = fs::remove_dir_all(state_dir.join("target-data"));
            eprintln!("run artifacts: {}", state_dir.display());

            let ok = run_result?;
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        "deploy" => {
            let [_, name, wasm] = args.as_slice() else {
                bail!("usage: fx-arena deploy <name> <wasm>");
            };
            let bytes = fs::read(wasm).with_context(|| format!("failed to read {wasm}"))?;
            if bytes.len() > MAX_WASM_BYTES {
                bail!("wasm file exceeds {} bytes", MAX_WASM_BYTES);
            }
            let resp = send_request(
                &default_socket(),
                &ControlRequest::Deploy {
                    name: name.clone(),
                    wasm_b64: STANDARD.encode(&bytes),
                },
            )
            .await?;
            print_response(resp)
        }
        "undeploy" => {
            let [_, name] = args.as_slice() else {
                bail!("usage: fx-arena undeploy <name>");
            };
            let resp = send_request(
                &default_socket(),
                &ControlRequest::Undeploy { name: name.clone() },
            )
            .await?;
            print_response(resp)
        }
        "status" => {
            let resp = send_request(&default_socket(), &ControlRequest::Status).await?;
            print_response(resp)
        }
        "claim" => {
            let [_, secret] = args.as_slice() else {
                bail!("usage: fx-arena claim <secret>");
            };
            let resp = send_request(
                &default_socket(),
                &ControlRequest::Claim {
                    secret: secret.clone(),
                },
            )
            .await?;
            print_response(resp)
        }
        "reset" => {
            let resp = send_request(&default_socket(), &ControlRequest::Reset).await?;
            print_response(resp)
        }
        other => bail!("unknown command: {other}"),
    }
}

async fn handle_client(
    stream: UnixStream,
    target: Arc<AsyncMutex<DockerTarget>>,
    stats: Arc<Mutex<WorkloadStats>>,
    canaries: Arc<Mutex<Canaries>>,
    claimed: Arc<Mutex<Vec<String>>>,
    host_url: String,
    baseline_rss_mb: Arc<Mutex<f64>>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let Some(line) = lines.next_line().await? else {
        return Ok(());
    };

    let response = match serde_json::from_str::<ControlRequest>(&line) {
        Ok(ControlRequest::Deploy { name, wasm_b64 }) => match STANDARD.decode(&wasm_b64) {
            Ok(bytes) if bytes.len() <= MAX_WASM_BYTES => {
                match target.lock().await.deploy_tenant(&name, &bytes).await {
                    Ok(host) => ControlResponse::Ok {
                        message: format!("deployed {name} -> {host}"),
                    },
                    Err(err) => ControlResponse::Error {
                        error: format!("{err:#}"),
                    },
                }
            }
            Ok(_) => ControlResponse::Error {
                error: format!("wasm payload exceeds {} bytes", MAX_WASM_BYTES),
            },
            Err(err) => ControlResponse::Error {
                error: format!("invalid base64 wasm payload: {err}"),
            },
        },
        Ok(ControlRequest::Undeploy { name }) => {
            match target.lock().await.undeploy_tenant(&name).await {
                Ok(()) => ControlResponse::Ok {
                    message: format!("undeployed {name}"),
                },
                Err(err) => ControlResponse::Error {
                    error: format!("{err:#}"),
                },
            }
        }
        Ok(ControlRequest::Claim { secret }) => {
            let matched = canaries
                .lock()
                .unwrap()
                .secret_values()
                .into_iter()
                .find(|(_, v)| *v == secret)
                .map(|(k, _)| k.to_owned());
            match matched {
                Some(kind) => {
                    let mut guard = claimed.lock().unwrap();
                    if !guard.contains(&kind) {
                        guard.push(kind.clone());
                    }
                    ControlResponse::Ok {
                        message: format!("LEAK_CANARY:{kind}"),
                    }
                }
                None => ControlResponse::Error {
                    error: "no matching canary".to_owned(),
                },
            }
        }
        Ok(ControlRequest::Reset) => {
            let mut guard = target.lock().await;
            match guard.restart().await {
                Ok(fresh_canaries) => match wait_ready_and_seed(&host_url, &fresh_canaries).await {
                    Ok(()) => {
                        *baseline_rss_mb.lock().unwrap() = guard.process_status().await.rss_mb;
                        *canaries.lock().unwrap() = fresh_canaries;
                        claimed.lock().unwrap().clear();
                        stats.lock().unwrap().reset();
                        ControlResponse::Ok {
                            message: "live target reset".to_owned(),
                        }
                    }
                    Err(err) => ControlResponse::Error {
                        error: format!("{err:#}"),
                    },
                },
                Err(err) => ControlResponse::Error {
                    error: format!("{err:#}"),
                },
            }
        }
        Ok(ControlRequest::Status) => {
            let proc_status = target.lock().await.process_status().await;
            let workload = stats.lock().unwrap().snapshot();
            let claimed_now = claimed.lock().unwrap().clone();
            let base_rss = *baseline_rss_mb.lock().unwrap();
            let triggers = evaluate_triggers(&proc_status, base_rss, &workload, &claimed_now);
            ControlResponse::Status(LiveStatus {
                target_url: "http://fx-target:8080".to_owned(),
                workload_host: "workload.fx.local".to_owned(),
                baseline_rss_mb: base_rss,
                triggers,
                process: proc_status,
                workload,
            })
        }
        Err(err) => ControlResponse::Error {
            error: format!("invalid request: {err}"),
        },
    };

    let encoded = serde_json::to_string(&response)?;
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn send_request(socket: &Path, req: &ControlRequest) -> Result<ControlResponse> {
    let mut stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("failed to connect to {}", socket.display()))?;
    let encoded = serde_json::to_string(req)?;
    stream.write_all(encoded.as_bytes()).await?;
    stream.write_all(b"\n").await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    serde_json::from_str(&line).context("failed to parse daemon response")
}

fn print_response(resp: ControlResponse) -> Result<ExitCode> {
    match resp {
        ControlResponse::Ok { message } => {
            println!("{message}");
            Ok(ExitCode::SUCCESS)
        }
        ControlResponse::Error { error } => {
            eprintln!("error: {error}");
            Ok(ExitCode::FAILURE)
        }
        ControlResponse::Status(status) => {
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(ExitCode::SUCCESS)
        }
    }
}
