use crate::{
    App,
    admin::TokenInput,
    auth::{self, DashboardSession},
    error::{Error, Result},
};
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde_json::{Value, json};
use sqlx::Row;
use std::sync::Arc;

pub async fn tokens(
    State(app): State<Arc<App>>,
    Extension(session): Extension<DashboardSession>,
) -> Result<Json<Value>> {
    let rows = sqlx::query(
        "SELECT t.id,t.name,t.prefix,t.created_at,u.last_used_at FROM tokens t \
         LEFT JOIN token_usage u ON u.token_id=t.id WHERE t.user_id=? ORDER BY t.created_at,t.id",
    )
    .bind(session.user_id)
    .fetch_all(&app.db)
    .await?;
    Ok(Json(json!(rows.iter().map(|row|json!({"id":row.get::<String,_>("id"),"name":row.get::<String,_>("name"),"prefix":row.get::<String,_>("prefix"),"created_at":row.get::<i64,_>("created_at"),"last_used_at":row.get::<Option<i64>,_>("last_used_at")})).collect::<Vec<_>>())))
}
pub async fn create_token(
    State(app): State<Arc<App>>,
    Extension(session): Extension<DashboardSession>,
    Json(input): Json<TokenInput>,
) -> Result<Json<Value>> {
    if input.name.trim().is_empty() || input.name.len() > 100 {
        return Err(Error::bad("Token name must contain 1–100 characters"));
    }
    let value = format!("spm_{}", auth::random_secret()?);
    let id = uuid::Uuid::new_v4().to_string();
    let result=sqlx::query("INSERT INTO tokens(id,user_id,name,prefix,hash,created_at) SELECT ?,u.id,?,?,?,? FROM users u WHERE u.id=? AND u.enabled=1 AND u.must_change_password=0 AND EXISTS(SELECT 1 FROM user_sessions s WHERE s.id=? AND s.user_id=u.id)").bind(&id).bind(input.name).bind(&value[..12]).bind(auth::digest(&value)).bind(app.now()).bind(&session.user_id).bind(&session.id).execute(&app.db).await?;
    if result.rows_affected() == 0 {
        return Err(Error::unauthorized());
    }
    Ok(Json(json!({"id":id,"token":value})))
}
pub async fn delete_token(
    State(app): State<Arc<App>>,
    Extension(session): Extension<DashboardSession>,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    let result = sqlx::query("DELETE FROM tokens WHERE id=? AND user_id=?")
        .bind(id)
        .bind(session.user_id)
        .execute(&app.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(Error::not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}
pub async fn config(State(app): State<Arc<App>>) -> Json<Value> {
    let settings = app.snapshot().await.settings;
    let registries = settings
        .registries
        .iter()
        .map(|(kind, config)| {
            (
                kind.clone(),
                json!({"enabled":config.enabled,"auth_required":config.auth_required}),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    Json(json!({"public_base_url":settings.public_base_url,"registries":registries}))
}
