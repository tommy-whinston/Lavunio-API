pub mod auth;
pub mod build_scan;
pub mod config;
pub mod db;
pub mod error;
pub mod legal;
pub mod mail;
pub mod metrics;
pub mod models;
pub mod rate_limit;
pub mod retention;
pub mod routes;
pub mod storage;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use sqlx::PgPool;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use crate::config::Config;
use crate::mail::Mailer;
use crate::metrics::Metrics;
use crate::rate_limit::RateLimiter;
use crate::storage::Storage;

#[derive(Clone)]
pub struct LoginChallenge {
    pub user_id: uuid::Uuid,
    pub code_hash: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub attempts: u32,
}

#[derive(Default)]
pub struct LoginChallenges {
    entries: Mutex<HashMap<String, LoginChallenge>>,
}

impl LoginChallenges {
    pub fn add(&self, id: String, challenge: LoginChallenge) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if entries.len() > 1_000 {
            let now = chrono::Utc::now();
            entries.retain(|_, item| item.expires_at > now);
        }
        entries.insert(id, challenge);
    }

    pub fn verify(&self, id: &str, code_hash: &str) -> Option<LoginChallenge> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = entries.get_mut(id)?;
        if entry.expires_at <= chrono::Utc::now() || entry.attempts >= 5 {
            entries.remove(id);
            return None;
        }
        entry.attempts += 1;
        if entry.code_hash != code_hash {
            return None;
        }
        entries.remove(id)
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub pool: PgPool,
    pub storage: Arc<Storage>,
    pub mailer: Arc<Mailer>,
    pub rate_limiter: Arc<RateLimiter>,
    pub metrics: Arc<Metrics>,
    pub login_challenges: Arc<LoginChallenges>,
}

impl AppState {
    pub fn new(config: Arc<Config>, pool: PgPool, storage: Arc<Storage>) -> Self {
        Self {
            rate_limiter: Arc::new(RateLimiter::from_config(&config)),
            metrics: Arc::new(Metrics::new()),
            mailer: Arc::new(Mailer::new(&config)),
            login_challenges: Arc::new(LoginChallenges::default()),
            config,
            pool,
            storage,
        }
    }
}

async fn track_metrics(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let started = std::time::Instant::now();
    let response = next.run(request).await;
    let status = response.status();
    let latency_ms = started.elapsed().as_millis() as u64;
    state.metrics.record(status.as_u16());
    tracing::info!(
        method = %method,
        path = %path,
        status = status.as_u16(),
        latency_ms = latency_ms,
        "http_request"
    );
    response
}

pub fn app(state: AppState) -> Router {
    let upload_root = state.storage.local_root().map(|path| path.to_path_buf());
    let router = Router::new()
        .route(
            "/",
            get(|State(state): State<AppState>| async move {
                Json(json!({
                    "name": "Lavunio API",
                    "version": env!("CARGO_PKG_VERSION"),
                    "docs": "/v1/health",
                    "meta": {
                        "serverName": "Lavunio",
                        "implementationName": "Lavunio API",
                        "implementationVersion": env!("CARGO_PKG_VERSION"),
                        "links": {
                            "homepage": "https://github.com/tommy-whinston/Lavunio"
                        },
                        "feature.non_email_login": true
                    },
                    "skinDomains": state.config.skin_domains,
                }))
            }),
        )
        .merge(crate::routes::router())
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            track_metrics,
        ))
        .with_state(state);

    if let Some(root) = upload_root {
        router.nest_service("/uploads", ServeDir::new(root))
    } else {
        router
    }
}

pub fn slugify(value: &str) -> String {
    let mut out = String::new();
    for ch in value.to_lowercase().chars() {
        let mapped = match ch {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'ё' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' | 'й' => "i",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "c",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "sch",
            'ъ' | 'ь' => "",
            'ы' => "y",
            'э' => "e",
            'ю' => "yu",
            'я' => "ya",
            _ => "",
        };
        if mapped.is_empty() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch);
            } else if !out.ends_with('-') {
                out.push('-');
            }
        } else if mapped.chars().all(|part| part.is_ascii_alphanumeric()) {
            out.push_str(mapped);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}
