use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use engram_mcp::{
    build_project_adapters_with_cache, router_with_options, AdapterCache, MetricsLog, OriginPolicy,
    Project, Registry, SessionPolicy,
};

/// Native Engram MCP gateway (issue #211, slices 1-2).
#[derive(Debug, Parser)]
#[command(name = "engram-mcp", version, about)]
struct Args {
    /// Comma-separated project routes to serve when no registry is configured.
    #[arg(long, value_delimiter = ',')]
    projects: Vec<String>,

    /// Loopback bind address. Non-loopback binds are refused.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Deployment-local instance registry. When set, HTTP backends are
    /// aggregated and prewarmed before serving.
    #[arg(long)]
    config: Option<PathBuf>,

    #[arg(long, default_value_t = 8898)]
    port: u16,

    /// Require `Mcp-Session-Id` on non-initialize requests. Opt-in strict MCP
    /// behavior; the default matches the Python gateway's stateless mode.
    #[arg(long, conflicts_with = "_allow_stateless")]
    require_session: bool,

    /// Deprecated compatibility alias; stateless is already the default.
    #[arg(long = "allow-stateless", hide = true)]
    _allow_stateless: bool,

    /// Additional browser Origin allowed to call the gateway. Loopback
    /// origins are always allowed; requests without Origin are native clients.
    #[arg(long = "allow-origin", value_name = "ORIGIN")]
    allow_origins: Vec<String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // A stalled blocking filesystem task (for example canonicalize) must not
    // keep the process alive after shutdown.
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    result
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    let host: IpAddr = args
        .host
        .parse()
        .map_err(|_| format!("invalid --host {:?}: expected an IP address", args.host))?;
    if !host.is_loopback() {
        return Err(format!(
            "refusing non-loopback bind {host}; the MCP catalog is unauthenticated"
        )
        .into());
    }

    let config = match &args.config {
        Some(path) => Some(path.clone()),
        None if args.projects.is_empty() => default_config_path(),
        None => None,
    };
    let projects: Vec<Project> = if let Some(path) = config {
        let registry = Registry::load(&path)?;
        let mut projects = Vec::new();
        let mut adapter_cache = AdapterCache::default();
        for (name, spec) in &registry.projects {
            let adapters = build_project_adapters_with_cache(name, spec, &mut adapter_cache)?;
            projects.push(Project::with_backends(name.clone(), adapters));
        }
        projects
    } else {
        if args.projects.is_empty() {
            return Err("provide --config or --projects".into());
        }
        let mut projects = Vec::new();
        for name in args.projects {
            let name = name.trim();
            if name.is_empty() {
                return Err("--projects contains an empty name".into());
            }
            projects.push(Project::new(name));
        }
        projects
    };

    let metrics = MetricsLog::from_environment().map(Arc::new);
    let projects: Vec<Project> = match &metrics {
        Some(metrics) => projects
            .into_iter()
            .map(|project| project.with_metrics(Arc::clone(metrics)))
            .collect(),
        None => projects,
    };

    let policy = session_policy(args.require_session);
    let address = SocketAddr::new(host, args.port);
    let listener = tokio::net::TcpListener::bind(address).await?;

    // Bind first, then warm catalogs in the background. A slow backend must
    // not delay the listener or take down unrelated routes.
    for project in &projects {
        let project = project.clone();
        tokio::spawn(async move {
            project.prewarm().await;
        });
    }

    let supervisors: Vec<_> = projects
        .iter()
        .flat_map(|project| project.serena_supervisors())
        .collect();
    let app = router_with_options(
        projects,
        policy,
        OriginPolicy {
            allow_no_origin: true,
            allowed_origins: args.allow_origins,
        },
    );
    println!("engram-mcp listening on http://{address}/mcp/<project>");
    // Graceful shutdown drops the router (and every supervised Serena
    // process group) instead of leaving children behind after a restart. The
    // drain is bounded so a client that stops sending a request body cannot
    // keep supervised processes alive forever.
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    use std::future::IntoFuture;
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .into_future();
    tokio::pin!(server);
    let result = tokio::select! {
        result = server.as_mut() => result,
        _ = shutdown_signal() => {
            let _ = shutdown_tx.send(());
            match tokio::time::timeout(std::time::Duration::from_secs(10), server.as_mut()).await {
                Ok(result) => result,
                Err(_) => {
                    eprintln!("engram-mcp: shutdown drain timed out; dropping connections");
                    Ok(())
                }
            }
        }
    };
    if !stop_supervisors(&supervisors, std::time::Duration::from_secs(20)).await {
        eprintln!("engram-mcp: Serena supervisor stop timed out");
    }
    result?;
    Ok(())
}

async fn stop_supervisors(
    supervisors: &[Arc<engram_mcp::SerenaSupervisor>],
    timeout: std::time::Duration,
) -> bool {
    tokio::time::timeout(timeout, async {
        for supervisor in supervisors {
            supervisor.stop().await;
        }
    })
    .await
    .is_ok()
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            eprintln!("engram-mcp: Ctrl-C handler registration failed; waiting for SIGTERM");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                eprintln!("engram-mcp: SIGTERM handler registration failed: {error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn session_policy(require_session: bool) -> SessionPolicy {
    if require_session {
        SessionPolicy::Required
    } else {
        SessionPolicy::Optional
    }
}

fn default_config_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let path = PathBuf::from(home).join(".engram/runtime/native-instances.toml");
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_policy_defaults_to_python_stateless_mode() {
        assert_eq!(session_policy(false), SessionPolicy::Optional);
        assert_eq!(session_policy(true), SessionPolicy::Required);
    }

    #[tokio::test]
    async fn stop_supervisors_reaps_a_running_child() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("python3 unavailable; skipping supervisor shutdown test");
            return;
        }
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/mock_serena_http.py");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let workspace =
            std::env::temp_dir().join(format!("engram-shutdown-{}-{port}", std::process::id()));
        std::fs::create_dir_all(&workspace).unwrap();
        let spec = engram_mcp::SerenaSupervisorSpec {
            command: vec![
                "python3".into(),
                fixture.to_string_lossy().into_owned(),
                "--port".into(),
                "{port}".into(),
                "--workspace".into(),
                "{workspace}".into(),
            ],
            env: Default::default(),
            allowed_roots: vec![workspace.to_string_lossy().into_owned()],
            port_base: port,
            port_span: 1,
            idle_ttl_s: 1_800.0,
            max_processes: Some(1),
            ready_timeout_s: 5.0,
            liveness_timeout_s: 2.0,
            liveness_cache_s: 30.0,
            freshness: Default::default(),
        };
        let supervisor =
            Arc::new(engram_mcp::SerenaSupervisor::with_default_runtime(&spec).unwrap());
        supervisor
            .ensure(workspace.to_str().unwrap())
            .await
            .expect("fixture starts");
        assert_eq!(supervisor.process_count().await, 1);
        assert!(
            stop_supervisors(
                &[Arc::clone(&supervisor)],
                std::time::Duration::from_secs(5)
            )
            .await
        );
        assert_eq!(supervisor.process_count().await, 0);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn args_accept_the_compatibility_alias_and_reject_conflicting_flags() {
        assert!(Args::try_parse_from(["engram-mcp", "--allow-stateless"]).is_ok());
        assert!(Args::try_parse_from(["engram-mcp", "--require-session"]).is_ok());
        assert!(
            Args::try_parse_from(["engram-mcp", "--require-session", "--allow-stateless"]).is_err()
        );
    }
}
