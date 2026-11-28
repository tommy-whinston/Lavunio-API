use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::auth;
use crate::error::ApiError;
use crate::models::SimpleStatus;
use crate::AppState;

#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct LibraryItem {
    pub slug: String,
    pub title: String,
    pub cover_url: Option<String>,
    pub favorite: bool,
    pub hidden: bool,
    pub added_at: DateTime<Utc>,
    pub installed_at: Option<DateTime<Utc>>,
    pub last_played_at: Option<DateTime<Utc>>,
    pub playtime_secs: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LibraryUpdate {
    pub favorite: Option<bool>,
    pub hidden: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaytimeRequest {
    pub session_id: Uuid,
    pub mode_slug: String,
    #[serde(default)]
    pub seconds: i64,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaytimeResponse {
    pub ok: bool,
    pub duplicate: bool,
    pub playtime_secs: i64,
    pub last_played_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct StatsResponse {
    pub total_playtime_secs: i64,
    pub modes_played: i64,
    pub last_played_at: Option<DateTime<Utc>>,
}

#[derive(Debug, FromRow)]
struct InstallRow {
    playtime_secs: i64,
    last_played_at: Option<DateTime<Utc>>,
}

async fn published_mode_id(pool: &PgPool, slug: &str) -> Result<Uuid, ApiError> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM modes WHERE slug = $1 AND status = 'published'")
        .bind(slug.trim())
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ApiError::NotFound("Режим не найден".to_string()))
}

pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<LibraryItem>>, ApiError> {
    let user = auth::require_user(&state.pool, &headers).await?;
    let items = sqlx::query_as::<_, LibraryItem>(
        r#"
        SELECT m.slug,
               m.title,
               m.cover_url,
               l.favorite,
               l.hidden,
               l.added_at,
               i.installed_at,
               i.last_played_at,
               COALESCE(i.playtime_secs, 0) AS playtime_secs
        FROM library l
        JOIN modes m ON m.id = l.mode_id
        LEFT JOIN installs i
               ON i.user_id = l.user_id AND i.mode_id = l.mode_id
        WHERE l.user_id = $1 AND m.status = 'published'
        ORDER BY l.added_at DESC
        "#,
    )
    .bind(user.id)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(items))
}

pub async fn upsert(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Json(body): Json<LibraryUpdate>,
) -> Result<Json<SimpleStatus>, ApiError> {
    let user = auth::require_user(&state.pool, &headers).await?;
    let mode_id = published_mode_id(&state.pool, &slug).await?;
    sqlx::query(
        r#"
        INSERT INTO library (user_id, mode_id, favorite, hidden)
        VALUES ($1, $2, COALESCE($3, false), COALESCE($4, false))
        ON CONFLICT (user_id, mode_id) DO UPDATE
            SET favorite = COALESCE($3, library.favorite),
                hidden = COALESCE($4, library.hidden)
        "#,
    )
    .bind(user.id)
    .bind(mode_id)
    .bind(body.favorite)
    .bind(body.hidden)
    .execute(&state.pool)
    .await?;
    Ok(Json(SimpleStatus {
        ok: true,
        status: "updated".to_string(),
    }))
}

pub async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Result<Json<SimpleStatus>, ApiError> {
    let user = auth::require_user(&state.pool, &headers).await?;
    let mode_id = published_mode_id(&state.pool, &slug).await?;
    sqlx::query("DELETE FROM library WHERE user_id = $1 AND mode_id = $2")
        .bind(user.id)
        .bind(mode_id)
        .execute(&state.pool)
        .await?;
    Ok(Json(SimpleStatus {
        ok: true,
        status: "removed".to_string(),
    }))
}

pub async fn playtime(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PlaytimeRequest>,
) -> Result<Json<PlaytimeResponse>, ApiError> {
    let user = auth::require_user(&state.pool, &headers).await?;
    if body.session_id.is_nil() {
        return Err(ApiError::BadRequest("sessionId обязателен".to_string()));
    }
    if !(1..=7 * 24 * 60 * 60).contains(&body.seconds) {
        return Err(ApiError::BadRequest(
            "Некорректная длительность сессии".to_string(),
        ));
    }
    let mode_id = published_mode_id(&state.pool, &body.mode_slug).await?;

    let ended_at = body
        .ended_at
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .unwrap_or_else(Utc::now);
    let started_at = body
        .started_at
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .filter(|started| *started <= ended_at)
        .unwrap_or_else(|| ended_at - Duration::seconds(body.seconds));

    let mut tx = state.pool.begin().await?;
    let inserted = sqlx::query_scalar::<_, Uuid>(
        r#"
        INSERT INTO play_sessions
            (id, user_id, mode_id, session_id, seconds, started_at, ended_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        ON CONFLICT (user_id, session_id) DO NOTHING
        RETURNING id
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(user.id)
    .bind(mode_id)
    .bind(body.session_id)
    .bind(body.seconds)
    .bind(started_at)
    .bind(ended_at)
    .fetch_optional(&mut *tx)
    .await?
    .is_some();

    if inserted {
        sqlx::query(
            "INSERT INTO library (user_id, mode_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(user.id)
        .bind(mode_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO installs
                (id, user_id, mode_id, installed_at, last_played_at, playtime_secs)
            VALUES ($1, $2, $3, now(), $4, $5)
            ON CONFLICT (user_id, mode_id) DO UPDATE
                SET last_played_at = GREATEST(
                        installs.last_played_at,
                        EXCLUDED.last_played_at
                    ),
                    playtime_secs = installs.playtime_secs + EXCLUDED.playtime_secs
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(user.id)
        .bind(mode_id)
        .bind(ended_at)
        .bind(body.seconds)
        .execute(&mut *tx)
        .await?;
    }

    let row = sqlx::query_as::<_, InstallRow>(
        "SELECT playtime_secs, last_played_at FROM installs WHERE user_id = $1 AND mode_id = $2",
    )
    .bind(user.id)
    .bind(mode_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;

    let (playtime_secs, last_played_at) = row
        .map(|row| (row.playtime_secs, row.last_played_at))
        .unwrap_or((0, None));
    Ok(Json(PlaytimeResponse {
        ok: true,
        duplicate: !inserted,
        playtime_secs,
        last_played_at,
    }))
}

pub async fn stats(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<StatsResponse>, ApiError> {
    let user = auth::require_user(&state.pool, &headers).await?;
    let stats = sqlx::query_as::<_, StatsResponse>(
        r#"
        SELECT COALESCE(SUM(playtime_secs), 0)::bigint AS total_playtime_secs,
               COUNT(*) FILTER (WHERE playtime_secs > 0) AS modes_played,
               MAX(last_played_at) AS last_played_at
        FROM installs
        WHERE user_id = $1
        "#,
    )
    .bind(user.id)
    .fetch_one(&state.pool)
    .await?;
    Ok(Json(stats))
}
