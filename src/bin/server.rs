//! HTTP tablebase API. `/outcome` describes the requested position; `/query`
//! also includes its legal moves, sorted best-first for the root.
//!
//! Root outcomes are from the requested position's side to move. Move outcomes
//! are from the successor's side to move, so a winning move has category `loss`.
//! Returned successor outcomes are not inverted or distance-adjusted. Captures
//! and promotions reset DTC to one ply for ranking only.
//!
//! `dtc` is signed in plies: positive for wins, negative for losses, zero for an
//! already checkmated position. Draws have null `dtc` and `dtc_type`.
//!
//! Each outcome names the canonical table of the position it describes. Every
//! response allows any origin, so browser frontends can call the API directly.

use axum::{
    Json, Router,
    extract::{Query, Request, State, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use chess_egtb::{
    AggregateStats, ConversionType, DtcOutcome, EgtbError, TableId, Tablebase, parse_position,
};
use clap::Parser;
use serde::{Deserialize, Serialize};
use shakmaty::{CastlingMode, Chess, Position, san::SanPlus};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const MAX_OPERATIONS: usize = 8;
const CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Parser)]
#[command(about = "gg-EGTB API server")]
struct Cli {
    #[arg(long, default_value = "./ggegtb")]
    path: PathBuf,

    /// Retained frame-cache memory (bytes, B, KiB, MiB, or GiB).
    #[arg(long, default_value = "256MiB", value_parser = parse_byte_size)]
    cache_size: usize,

    /// Evict frames after this many idle seconds (checked every 60 seconds).
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    cache_idle_timeout: Option<u64>,

    #[arg(long, default_value = "127.0.0.1:44348")]
    bind: SocketAddr,
}

fn parse_byte_size(value: &str) -> Result<usize, String> {
    let normalized = value.to_ascii_lowercase();
    let (number, multiplier) = [
        ("kib", 1 << 10),
        ("mib", 1 << 20),
        ("gib", 1 << 30),
        ("b", 1),
    ]
    .into_iter()
    .find_map(|(unit, multiplier)| Some((normalized.strip_suffix(unit)?, multiplier)))
    .unwrap_or((&normalized, 1));
    let bytes = number
        .parse::<usize>()
        .map_err(|_| format!("invalid byte size '{value}'"))?;
    bytes
        .checked_mul(multiplier)
        .ok_or_else(|| format!("byte size '{value}' is too large"))
}

#[derive(Clone)]
struct AppState {
    tablebase: Arc<Tablebase>,
    operations: Arc<Semaphore>,
}

impl AppState {
    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let permit = self.operations.clone().try_acquire_owned().map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_busy",
                "Server is busy",
            )
        })?;
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            // Keep the permit until the work finishes, even if the client disconnects.
            let _permit = permit;
            operation(&state)
        })
        .await
        .map_err(|error| {
            eprintln!("tablebase task failed: {error}");
            ApiError::internal()
        })?
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let tablebase = tokio::task::spawn_blocking(move || {
        let mut tablebase = Tablebase::new(&cli.path)?;
        tablebase.set_cache_size(cli.cache_size);
        if let Some(seconds) = cli.cache_idle_timeout {
            tablebase.set_cache_idle_timeout(Duration::from_secs(seconds));
        }
        // An empty selection validates the root format without loading any tables.
        tablebase.stats(&[])?;
        Ok::<_, EgtbError>(Arc::new(tablebase))
    })
    .await??;
    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    eprintln!("Listening on http://{}", listener.local_addr()?);
    if cli.cache_idle_timeout.is_some() {
        tokio::spawn(sweep_cache(tablebase.clone()));
    }
    axum::serve(listener, router(tablebase))
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn sweep_cache(tablebase: Arc<Tablebase>) {
    let mut interval = tokio::time::interval(CACHE_SWEEP_INTERVAL);
    loop {
        interval.tick().await;
        let tablebase = tablebase.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || tablebase.evict_idle_frames()).await
        {
            eprintln!("frame cache sweep failed: {error}");
            break;
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to install SIGTERM handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.expect("failed to install SIGINT handler"),
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .expect("failed to install interrupt handler");
}

fn router(tablebase: Arc<Tablebase>) -> Router {
    Router::new()
        .route("/outcome", get(outcome))
        .route("/query", get(query))
        .route("/stats", get(stats))
        .fallback(async || ApiError::new(StatusCode::NOT_FOUND, "not_found", "Unknown route"))
        .method_not_allowed_fallback(async || {
            ApiError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "Method not allowed",
            )
        })
        .layer(middleware::from_fn(limit_uri_length))
        .layer(middleware::from_fn(allow_any_origin))
        .layer(middleware::from_fn(log_request))
        .with_state(AppState {
            tablebase,
            operations: Arc::new(Semaphore::new(MAX_OPERATIONS)),
        })
}

async fn log_request(request: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    eprintln!(
        "{method} {path} {} {}ms",
        response.status(),
        start.elapsed().as_millis()
    );
    response
}

/// Requests are simple GETs, so no preflight handling is needed.
async fn allow_any_origin(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response
}

async fn limit_uri_length(request: Request, next: Next) -> Response {
    let uri = request.uri();
    if uri.path().len() + uri.query().map_or(0, str::len) > 8192 {
        return ApiError::new(
            StatusCode::URI_TOO_LONG,
            "uri_too_long",
            "Request URI is too long",
        )
        .into_response();
    }
    next.run(request).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryParams {
    fen: String,
}

#[derive(Serialize)]
struct OutcomeResponse {
    checkmate: bool,
    stalemate: bool,
    insufficient_material: bool,
    dtc: Option<i32>,
    dtc_type: Option<&'static str>,
    category: &'static str,
    table: String,
}

impl OutcomeResponse {
    fn new(position: &Chess, outcome: DtcOutcome) -> Result<Self, ApiError> {
        let (category, dtc, conversion) = match outcome {
            DtcOutcome::Win(conversion, ply) => ("win", Some(i32::from(ply)), Some(conversion)),
            DtcOutcome::Loss(conversion, ply) => ("loss", Some(-i32::from(ply)), Some(conversion)),
            DtcOutcome::Draw => ("draw", None, None),
        };
        Ok(Self {
            checkmate: position.is_checkmate(),
            stalemate: position.is_stalemate(),
            insufficient_material: position.is_insufficient_material(),
            dtc,
            dtc_type: conversion.map(ConversionType::as_str),
            category,
            table: TableId::from_position(position)?.0.to_string(),
        })
    }
}

async fn outcome(
    State(state): State<AppState>,
    params: Result<Query<QueryParams>, QueryRejection>,
) -> Result<Json<OutcomeResponse>, ApiError> {
    let Query(params) = params?;
    state
        .run(move |state| {
            let position = parse_position(&params.fen)?;
            let outcome = state.tablebase.probe(&position)?;
            Ok(Json(OutcomeResponse::new(&position, outcome)?))
        })
        .await
}

#[derive(Serialize)]
struct QueryResponse {
    #[serde(flatten)]
    outcome: OutcomeResponse,
    moves: Vec<MoveResponse>,
}

#[derive(Serialize)]
struct MoveResponse {
    uci: String,
    san: String,
    conversion: bool,
    #[serde(flatten)]
    outcome: OutcomeResponse,
}

async fn query(
    State(state): State<AppState>,
    params: Result<Query<QueryParams>, QueryRejection>,
) -> Result<Json<QueryResponse>, ApiError> {
    let Query(params) = params?;
    state
        .run(move |state| {
            let position = parse_position(&params.fen)?;
            let mut result = state.tablebase.probe_with_moves(&position)?;
            // Best for the root first; response outcomes still describe successors.
            result
                .moves
                .sort_by_key(|(m, outcome)| std::cmp::Reverse(outcome.before_move(m)));
            let moves = result
                .moves
                .into_iter()
                .map(|(m, outcome)| {
                    let mut successor = position.clone();
                    let san = SanPlus::from_move_and_play_unchecked(&mut successor, m).to_string();
                    Ok(MoveResponse {
                        uci: m.to_uci(CastlingMode::Standard).to_string(),
                        san,
                        conversion: m.is_capture() || m.is_promotion(),
                        outcome: OutcomeResponse::new(&successor, outcome)?,
                    })
                })
                .collect::<Result<_, ApiError>>()?;
            Ok(Json(QueryResponse {
                outcome: OutcomeResponse::new(&position, result.outcome)?,
                moves,
            }))
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatsParams {
    tables: String,
}

async fn stats(
    State(state): State<AppState>,
    params: Result<Query<StatsParams>, QueryRejection>,
) -> Result<Json<AggregateStats>, ApiError> {
    let Query(params) = params?;
    state
        .run(move |state| {
            let selectors: Vec<_> = params.tables.split(',').map(str::trim).collect();
            Ok(Json(state.tablebase.stats(&selectors)?))
        })
        .await
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: &'static str,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }

    fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal tablebase error",
        )
    }
}

impl From<QueryRejection> for ApiError {
    fn from(_: QueryRejection) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            "Missing or invalid query parameters",
        )
    }
}

impl From<EgtbError> for ApiError {
    fn from(error: EgtbError) -> Self {
        use StatusCode as S;
        let (status, code, message) = match error {
            EgtbError::InvalidEndgameName { .. } => (
                S::BAD_REQUEST,
                "invalid_selector",
                "Invalid table selection",
            ),
            EgtbError::InvalidFen(_) => (S::BAD_REQUEST, "invalid_fen", "Invalid FEN"),
            EgtbError::InvalidPosition(_) => {
                (S::BAD_REQUEST, "invalid_position", "Invalid position")
            }
            EgtbError::UnsupportedPosition(reason) => {
                (S::UNPROCESSABLE_ENTITY, "unsupported_position", reason)
            }
            EgtbError::FileNotFound(_) => (
                S::NOT_FOUND,
                "table_unavailable",
                "Required tablebase data is unavailable",
            ),
            other => {
                eprintln!("tablebase error: {other}");
                if !matches!(other, EgtbError::Storage { .. }) {
                    return Self::internal();
                }
                (
                    S::SERVICE_UNAVAILABLE,
                    "storage_unavailable",
                    "Tablebase storage is unavailable",
                )
            }
        };
        Self::new(status, code, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({"error": {"code": self.code, "message": self.message}});
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use serde_json::{Value, json};
    use shakmaty::fen::Fen;
    use tower::ServiceExt;

    async fn request(app: &Router, uri: &str, status: StatusCode) -> String {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{uri}");
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
        String::from_utf8(
            to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    fn query_uri(fen: &str) -> String {
        format!(
            "/query?{}",
            url::form_urlencoded::Serializer::new(String::new())
                .append_pair("fen", fen)
                .finish()
        )
    }

    #[test]
    fn response_distances_conversions_and_field_order() {
        let position = parse_position("8/8/8/8/8/2K5/6P1/7k w - - 0 1").unwrap();
        for (conversion, name) in [
            (ConversionType::Capture, "capture"),
            (ConversionType::Promotion, "promotion"),
            (ConversionType::Checkmate, "checkmate"),
        ] {
            for (outcome, dtc, category) in [
                (DtcOutcome::Win(conversion, 9), "9", "win"),
                (DtcOutcome::Loss(conversion, 8), "-8", "loss"),
            ] {
                assert_eq!(
                    serde_json::to_string(&OutcomeResponse::new(&position, outcome).unwrap())
                        .unwrap(),
                    format!(
                        r#"{{"checkmate":false,"stalemate":false,"insufficient_material":false,"dtc":{dtc},"dtc_type":"{name}","category":"{category}","table":"KPb_K"}}"#
                    )
                );
            }
        }
        let cli = Cli::try_parse_from(["chess-egtb-server"]).unwrap();
        assert_eq!(cli.cache_size, 256 * 1024 * 1024);
        assert_eq!(cli.bind, "127.0.0.1:44348".parse::<SocketAddr>().unwrap());
    }

    #[tokio::test]
    async fn routes_probe_aggregate_and_reject_bad_requests() {
        struct TestDir(PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir =
            TestDir(std::env::temp_dir().join(format!("chess-egtb-server-{}", std::process::id())));
        std::fs::create_dir(&dir.0).unwrap();
        let path = dir.0.clone();
        let tablebase = tokio::task::spawn_blocking(move || {
            let mut tablebase = Tablebase::new(path).unwrap();
            tablebase.set_threads(2);
            tablebase
                .generate(&["K_K", "KQ_K", "KR_K", "KB_K", "KN_K", "KP_K"])
                .unwrap();
            tablebase.cache_stats(&["3/2v1/op0/0pawns"]).unwrap();
            tablebase.set_cache_size(0);
            tablebase
        })
        .await
        .unwrap();
        let app = router(Arc::new(tablebase));
        for (fen, expected) in [
            (
                "8/8/8/8/8/8/3K4/k7 w - - 0 1",
                json!({"checkmate":false,"stalemate":false,"insufficient_material":true,"dtc":null,"dtc_type":null,"category":"draw","table":"K_K"}),
            ),
            (
                "7k/6Q1/5K2/8/8/8/8/8 b - - 100 1",
                json!({"checkmate":true,"stalemate":false,"insufficient_material":false,"dtc":0,"dtc_type":"checkmate","category":"loss","table":"K_KQ"}),
            ),
            (
                "7k/5K2/6Q1/8/8/8/8/8 b - - 0 1",
                json!({"checkmate":false,"stalemate":true,"insufficient_material":false,"dtc":null,"dtc_type":null,"category":"draw","table":"K_KQ"}),
            ),
        ] {
            let uri = query_uri(fen);
            let body = request(&app, &uri.replace("/query?", "/outcome?"), StatusCode::OK).await;
            assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), expected);
            let body = request(&app, &uri, StatusCode::OK).await;
            let mut actual: Value = serde_json::from_str(&body).unwrap();
            let moves = actual.as_object_mut().unwrap().remove("moves").unwrap();
            assert_eq!(actual, expected);
            assert_eq!(
                moves.as_array().unwrap().len(),
                parse_position(fen).unwrap().legal_moves().len()
            );
        }
        for fen in [
            "7k/8/5KQ1/8/8/8/8/8 w - - 0 1",
            "8/7P/8/8/8/8/8/k1K5 w - - 0 1",
            "8/8/8/8/8/8/1Q6/k2K4 b - - 0 1",
        ] {
            let position = parse_position(fen).unwrap();
            let body = request(&app, &query_uri(fen), StatusCode::OK).await;
            let response: Value = serde_json::from_str(&body).unwrap();
            let moves = response["moves"].as_array().unwrap();
            assert_eq!(moves.len(), position.legal_moves().len());
            let mut keys = Vec::new();
            for entry in moves {
                let m = position
                    .legal_moves()
                    .into_iter()
                    .find(|m| m.to_uci(CastlingMode::Standard).to_string() == entry["uci"])
                    .unwrap();
                assert_eq!(
                    entry["san"],
                    SanPlus::from_move(position.clone(), m).to_string()
                );
                assert_eq!(entry["conversion"], m.is_capture() || m.is_promotion());
                let successor = position.clone().play(m).unwrap();
                let fen =
                    Fen::from_position(&successor, shakmaty::EnPassantMode::Legal).to_string();
                let uri = query_uri(&fen).replace("/query?", "/outcome?");
                let body = request(&app, &uri, StatusCode::OK).await;
                let expected: Value = serde_json::from_str(&body).unwrap();
                for (field, value) in expected.as_object().unwrap() {
                    assert_eq!(&entry[field], value);
                }
                let rank = match entry["category"].as_str().unwrap() {
                    "loss" => 0,
                    "draw" => 1,
                    "win" => 2,
                    _ => unreachable!(),
                };
                let dtc = entry["dtc"].as_i64().unwrap_or(0);
                let distance = if entry["conversion"] == true { 0 } else { -dtc };
                keys.push((rank, distance));
            }
            assert!(keys.windows(2).all(|pair| pair[0] <= pair[1]));
        }
        for (table, field) in [("KQ_K", "longest_dtc_win"), ("K_KQ", "longest_dtc_loss")] {
            let uri = format!("/stats?tables={table},{table}");
            let body = request(&app, &uri, StatusCode::OK).await;
            let stats: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(stats["selected_tables"], 1);
            assert_eq!(stats["available_tables"], 1);
            let examples = stats["totals"][field].as_array().unwrap();
            assert!(!examples.is_empty());
            assert!(examples.iter().all(|example| example["table"] == table));
        }
        let body = request(&app, "/stats?tables=3/2v1/op0/0pawns", StatusCode::OK).await;
        let stats: Value = serde_json::from_str(&body).unwrap();
        let cached: Value = serde_json::from_slice(
            &std::fs::read(dir.0.join("3/2v1/op0/0pawns/stats.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stats, cached["stats"]);
        for field in ["longest_dtc_win", "longest_dtc_loss"] {
            let examples = stats["totals"][field].as_array().unwrap();
            assert!(!examples.is_empty());
            for example in examples {
                assert!(TableId::parse(example["table"].as_str().unwrap()).is_ok());
            }
        }
        let body = request(&app, "/stats?tables=4/2v2", StatusCode::OK).await;
        let stats: AggregateStats = serde_json::from_str(&body).unwrap();
        assert!(stats.selected_tables > 0);
        assert_eq!(stats.available_tables, 0);
        assert_eq!(stats.totals, None);
        for (uri, status, code) in [
            (
                "/query".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_query",
            ),
            (
                "/query?fen=bad".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_fen",
            ),
            (
                query_uri("8/8/8/8/8/8/8/k7 w - - 0 1"),
                StatusCode::BAD_REQUEST,
                "invalid_position",
            ),
            (
                query_uri("r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1"),
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_position",
            ),
            (
                query_uri("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w - - 0 1"),
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_position",
            ),
            (
                query_uri("8/8/8/8/8/2K5/3RR3/7k w - - 0 1"),
                StatusCode::NOT_FOUND,
                "table_unavailable",
            ),
            (
                "/stats".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_query",
            ),
            (
                "/stats?tables=".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_selector",
            ),
            (
                "/stats?tables=../secret".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_selector",
            ),
            (
                "/stats?tables=3,KQ_K".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_selector",
            ),
            ("/unknown".to_owned(), StatusCode::NOT_FOUND, "not_found"),
        ] {
            for uri in [uri.clone(), uri.replace("/query", "/outcome")] {
                let body = request(&app, &uri, status).await;
                let error: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(error["error"]["code"], code);
                assert!(!body.contains(dir.0.to_str().unwrap()));
            }
        }
        let state = AppState {
            tablebase: Arc::new(Tablebase::new(&dir.0).unwrap()),
            operations: Arc::new(Semaphore::new(0)),
        };
        assert_eq!(state.run(|_| Ok(())).await.unwrap_err().code, "server_busy");
        assert!(!dir.0.join("4/2v2/stats.json").exists());
    }
}
