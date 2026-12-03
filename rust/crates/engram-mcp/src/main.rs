use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use engram_mcp::{
    build_project_adapters_with_cache, router_with_admin, AdapterCache, AdminConfig, AuditLog,
    MetricsLog, OriginPolicy, Project, Registry, SessionPolicy,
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

    /// File containing the shared token required by `/admin/invalidate` and
    /// `/admin/recover`. Without it the admin routes stay unregistered.
    #[arg(long)]
    invalidation_token_file: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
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

    let invalidation_token = match &args.invalidation_token_file {
        Some(path) => {
            let path = expand_home_path(path);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(metadata) = std::fs::metadata(&path) {
                    if metadata.permissions().mode() & 0o077 != 0 {
                        eprintln!(
                            "engram-mcp: warning: {} is readable by group/other; restrict it to 0600",
                            path.display()
                        );
                    }
                }
            }
            let token = std::fs::read_to_string(&path)
                .map_err(|error| format!("cannot read --invalidation-token-file: {error}"))?
                .trim()
                .to_string();
            if token.is_empty() {
                return Err("--invalidation-token-file is empty".into());
            }
            Some(token)
        }
        None => None,
    };
    let freshness_configured = projects.iter().any(|project| project.needs_admin_token());
    validate_invalidation_config(freshness_configured, invalidation_token.is_some())?;
    let admin_audit = invalidation_token.as_ref().map(|_| {
        Arc::new(AuditLog::from_environment().unwrap_or_else(|| {
            eprintln!(
                "engram-mcp: no durable Serena audit sink; control-plane audit records go to stderr"
            );
            AuditLog::stderr()
        }))
    });
    let policy = session_policy(args.require_session);
    let address = SocketAddr::new(host, args.port);
    let listener = tokio::net::TcpListener::bind(address).await?;

    // Bind first, then start liveness sweeps and warm catalogs/workspaces in
    // the background. A slow backend must not delay the listener or take down
    // unrelated routes.
    for project in &projects {
        project.start_watchdogs();
    }
    for project in &projects {
        let project = project.clone();
        tokio::spawn(async move {
            project.prewarm().await;
        });
    }

    let app = router_with_admin(
        projects.clone(),
        policy,
        OriginPolicy {
            allow_no_origin: true,
            allowed_origins: args.allow_origins,
        },
        AdminConfig {
            token: invalidation_token,
            audit: admin_audit,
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
    let serve_result: std::io::Result<()> = tokio::select! {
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
    // Always flush durable spool events and stop supervised children, even
    // when the listener exited with an error.
    for project in &projects {
        project.shutdown().await;
    }
    serve_result?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        loop {
            match tokio::signal::ctrl_c().await {
                Ok(()) => return,
                Err(error) => {
                    eprintln!("engram-mcp: cannot register Ctrl-C handler: {error}; retrying");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                eprintln!("engram-mcp: cannot register SIGTERM handler: {error}");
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

fn validate_invalidation_config(
    freshness_configured: bool,
    token_present: bool,
) -> Result<(), String> {
    match (freshness_configured, token_present) {
        (true, false) => Err(
            "Serena invalidation is configured but --invalidation-token-file is missing".into(),
        ),
        (false, true) => Err(
            "--invalidation-token-file requires a Serena invalidation backend (invalidation_spool_dir)"
                .into(),
        ),
        _ => Ok(()),
    }
}

fn expand_home_path(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if text == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    path.to_path_buf()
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

    #[test]
    fn invalidation_and_token_must_be_configured_together() {
        assert!(validate_invalidation_config(false, false).is_ok());
        assert!(validate_invalidation_config(true, true).is_ok());
        assert!(validate_invalidation_config(true, false)
            .unwrap_err()
            .contains("token-file is missing"));
        assert!(validate_invalidation_config(false, true)
            .unwrap_err()
            .contains("requires a Serena invalidation backend"));
    }

    #[test]
    fn token_paths_expand_a_home_prefix_like_python() {
        let home = std::env::var_os("HOME").expect("HOME in tests");
        assert_eq!(
            expand_home_path(&PathBuf::from("~/token")),
            PathBuf::from(&home).join("token")
        );
        assert_eq!(
            expand_home_path(&PathBuf::from("/absolute/token")),
            PathBuf::from("/absolute/token")
        );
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
