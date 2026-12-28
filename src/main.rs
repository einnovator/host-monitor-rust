use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use host_monitor::{Monitor, Options};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
mod grpc_bridge;

#[derive(Parser)]
#[command(
    name = "host-monitor",
    version,
    about = "Inspect host, VM, or container resource use"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print one JSON snapshot.
    Snapshot(SnapshotArgs),
    /// Print newline-delimited JSON snapshots until interrupted.
    Watch(WatchArgs),
    /// Serve REST snapshots and a WebSocket stream.
    Serve(ServeArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Environment {
    Vm,
    Proc,
    Docker,
    Kubernetes,
    Ate,
}

impl Environment {
    fn label(self) -> String {
        format!("{:?}", self).to_lowercase()
    }
}

#[derive(Args)]
struct CommonArgs {
    #[arg(long = "no-processes", action = ArgAction::SetFalse, default_value_t = true)]
    processes: bool,
    #[arg(long)]
    hardware: bool,
    #[arg(long)]
    gpu: bool,
    #[arg(long, value_enum)]
    environment: Option<Environment>,
}

impl CommonArgs {
    fn options(&self, limit: usize) -> Options {
        Options {
            processes: self.processes,
            hardware: self.hardware,
            gpu: self.gpu,
            limit,
            environment: self.environment.map(Environment::label),
        }
    }
}

#[derive(Args)]
struct SnapshotArgs {
    #[command(flatten)]
    common: CommonArgs,
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(0..=500))]
    limit: u16,
}

#[derive(Args)]
struct WatchArgs {
    #[command(flatten)]
    common: CommonArgs,
    #[arg(long, default_value_t = 2.0, value_parser = interval_from_cli)]
    interval: f64,
}

#[derive(Args)]
struct ServeArgs {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8765)]
    port: u16,
    #[arg(long, env = "HOST_MONITOR_GRPC_PORT")]
    grpc_port: Option<u16>,
    #[arg(long, env = "HOST_MONITOR_TOKEN")]
    token: Option<String>,
}

fn interval_from_cli(value: &str) -> Result<f64, String> {
    let interval: f64 = value.parse().map_err(|_| "interval must be a number")?;
    if interval.is_finite() && interval >= 0.5 {
        Ok(interval)
    } else {
        Err("interval must be at least 0.5 seconds".into())
    }
}

#[derive(Clone)]
struct ServerState {
    monitor: Arc<Mutex<Monitor>>,
    token: Option<String>,
}

#[derive(Deserialize)]
#[serde(default)]
struct SnapshotQuery {
    processes: bool,
    hardware: bool,
    gpu: bool,
    environment: Option<String>,
}

impl Default for SnapshotQuery {
    fn default() -> Self {
        Self {
            processes: true,
            hardware: false,
            gpu: false,
            environment: None,
        }
    }
}

impl SnapshotQuery {
    fn options(&self) -> Result<Options, StatusCode> {
        if self
            .environment
            .as_deref()
            .is_some_and(|s| !matches!(s, "vm" | "proc" | "docker" | "kubernetes" | "ate"))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Options {
            processes: self.processes,
            hardware: self.hardware,
            gpu: self.gpu,
            environment: self.environment.clone(),
            ..Options::default()
        })
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct StreamQuery {
    interval: f64,
    processes: bool,
    hardware: bool,
    gpu: bool,
    environment: Option<String>,
}

impl Default for StreamQuery {
    fn default() -> Self {
        Self {
            interval: 2.0,
            processes: true,
            hardware: false,
            gpu: false,
            environment: None,
        }
    }
}

impl StreamQuery {
    fn options(&self) -> Result<Options, StatusCode> {
        SnapshotQuery {
            processes: self.processes,
            hardware: self.hardware,
            gpu: self.gpu,
            environment: self.environment.clone(),
        }
        .options()
    }
}

fn authorized(headers: &HeaderMap, token: &Option<String>) -> bool {
    let Some(token) = token.as_ref().filter(|s| !s.is_empty()) else {
        return true;
    };
    let expected = format!("Bearer {token}");
    let actual = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let mut diff = expected.len() ^ actual.len();
    for (a, b) in expected.bytes().zip(actual.bytes()) {
        diff |= (a ^ b) as usize;
    }
    diff == 0
}

async fn health() -> Json<Value> {
    Json(json!({"ok": true}))
}

async fn snapshot(
    State(state): State<ServerState>,
    Query(query): Query<SnapshotQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers, &state.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let options = query.options()?;
    let result = tokio::task::spawn_blocking(move || {
        let mut monitor = state.monitor.blocking_lock();
        monitor.snapshot(&options)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(result))
}

async fn ws(
    State(state): State<ServerState>,
    Query(query): Query<StreamQuery>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !authorized(&headers, &state.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !query.interval.is_finite() || !(0.5..=60.0).contains(&query.interval) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(options) = query.options() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    upgrade
        .on_upgrade(move |socket| stream(socket, state, options, query.interval))
        .into_response()
}

async fn stream(mut socket: WebSocket, state: ServerState, options: Options, interval: f64) {
    loop {
        let monitor = state.monitor.clone();
        let options = options.clone();
        let Ok(value) =
            tokio::task::spawn_blocking(move || monitor.blocking_lock().snapshot(&options)).await
        else {
            break;
        };
        if socket
            .send(Message::Text(value.to_string().into()))
            .await
            .is_err()
        {
            break;
        }
        tokio::time::sleep(Duration::from_secs_f64(interval)).await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    match Cli::parse().command {
        Command::Snapshot(args) => {
            println!(
                "{}",
                Monitor::new().snapshot(&args.common.options(args.limit as usize))
            );
        }
        Command::Watch(args) => {
            let mut monitor = Monitor::new();
            let options = args.common.options(50);
            loop {
                println!("{}", monitor.snapshot(&options));
                tokio::time::sleep(Duration::from_secs_f64(args.interval)).await;
            }
        }
        Command::Serve(args) => {
            let ip: IpAddr = if args.host == "localhost" {
                "127.0.0.1".parse()?
            } else {
                args.host.parse()?
            };
            if !ip.is_loopback() && args.token.as_deref().is_none_or(str::is_empty) {
                return Err("HOST_MONITOR_TOKEN is required for a non-loopback listener".into());
            }
            let state = ServerState {
                monitor: Arc::new(Mutex::new(Monitor::new())),
                token: args.token,
            };
            let app = Router::new()
                .route("/health", get(health))
                .route("/api/snapshot", get(snapshot))
                .route("/ws", get(ws))
                .with_state(state);
            let listener = tokio::net::TcpListener::bind(SocketAddr::new(ip, args.port)).await?;
            let grpc_port = args.grpc_port.unwrap_or(args.port.checked_add(1).ok_or("No gRPC port available")?);
            if grpc_port == args.port { return Err("A separate gRPC port is required".into()); }
            tokio::try_join!(
                async { axum::serve(listener, app).await.map_err(|error| error.to_string()) },
                async { grpc_bridge::serve(&ip.to_string(), grpc_port, args.port).await
                    .map_err(|error| error.to_string()) }
            ).map_err(std::io::Error::other)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_access_requires_a_token() {
        let mut headers = HeaderMap::new();
        assert!(!authorized(&headers, &Some("secret".into())));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer secret".parse().unwrap(),
        );
        assert!(authorized(&headers, &Some("secret".into())));
    }

    #[test]
    fn validates_query_options() {
        let mut query = SnapshotQuery::default();
        query.environment = Some("invalid".into());
        assert!(query.options().is_err());
    }

    #[test]
    fn websocket_query_accepts_snapshot_parameters() {
        let query: StreamQuery = serde_urlencoded::from_str("processes=false&interval=0.5").unwrap();
        assert_eq!(query.interval, 0.5);
        assert!(!query.options().unwrap().processes);
    }
}
