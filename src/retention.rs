use serde_json::Value;
use sqlx::FromRow;
use uuid::Uuid;

use crate::AppState;

const KEEP_RELEASES: i64 = 5;

#[derive(Debug, FromRow)]
struct ReleaseAssetRow {
    storage_key: Option<String>,
    url: String,
    parts: Value,
}

/// Keep metadata for every release, but remove binaries for all but the
/// five newest published releases of a mode.
pub async fn purge_old_releases(state: &AppState, mode_id: Uuid) -> Result<usize, String> {
    let old_releases = sqlx::query_scalar::<_, Uuid>(
        r#"
        SELECT id
        FROM releases
        WHERE mode_id = $1 AND status = 'published'
        ORDER BY published_at DESC NULLS LAST, created_at DESC
        OFFSET $2
        "#,
    )
    .bind(mode_id)
    .bind(KEEP_RELEASES)
    .fetch_all(&state.pool)
    .await
    .map_err(|error| format!("Не удалось выбрать старые релизы: {error}"))?;

    let mut purged = 0;
    for release_id in old_releases {
        let assets = sqlx::query_as::<_, ReleaseAssetRow>(
            "SELECT storage_key, url, parts FROM release_assets WHERE release_id = $1",
        )
        .bind(release_id)
        .fetch_all(&state.pool)
        .await
        .map_err(|error| format!("Не удалось прочитать файлы релиза: {error}"))?;

        for asset in &assets {
            if let Some(key) = asset.storage_key.as_deref().filter(|key| !key.is_empty()) {
                state.storage.delete_object(key).await?;
            }
            if let Some(parts) = asset.parts.as_array() {
                for part in parts {
                    let Some(url) = part.get("url").and_then(Value::as_str) else {
                        continue;
                    };
                    if let Some(key) = state.storage.key_from_url(url) {
                        state.storage.delete_object(&key).await?;
                    }
                }
            }
            if asset.storage_key.is_none() {
                if let Some(key) = state.storage.key_from_url(&asset.url) {
                    state.storage.delete_object(&key).await?;
                }
            }
        }

        let mut tx = state
            .pool
            .begin()
            .await
            .map_err(|error| format!("Не удалось начать очистку релиза: {error}"))?;
        sqlx::query("DELETE FROM release_assets WHERE release_id = $1")
            .bind(release_id)
            .execute(&mut *tx)
            .await
            .map_err(|error| format!("Не удалось удалить файлы релиза из БД: {error}"))?;
        sqlx::query("UPDATE releases SET assets_purged_at = now() WHERE id = $1")
            .bind(release_id)
            .execute(&mut *tx)
            .await
            .map_err(|error| format!("Не удалось отметить очистку релиза: {error}"))?;
        tx.commit()
            .await
            .map_err(|error| format!("Не удалось сохранить очистку релиза: {error}"))?;

        tracing::info!("retention: purged assets for release {release_id}");
        purged += 1;
    }

    Ok(purged)
}
