use crate::database_traffic as traffic;
use serde_json::Value as JsonValue;
use sqlx::PgPool;

pub(crate) async fn load_run_spec_payload(
    pool: &PgPool,
    run_id: i32,
) -> Result<Option<(JsonValue, JsonValue)>, sqlx::Error> {
    let payload = sqlx::query_as::<
        _,
        (
            traffic::JsonPayload<JsonValue>,
            traffic::JsonPayload<JsonValue>,
        ),
    >(
        r#"
        SELECT
            COALESCE(integration_params, '{}'::jsonb) AS integration_params,
            point_spec AS domain
        FROM runs
        WHERE id = $1
        "#,
    )
    .bind(run_id)
    .fetch_optional(traffic::read(pool))
    .await?;

    Ok(payload.map(|(a, b)| (a.0, b.0)))
}
