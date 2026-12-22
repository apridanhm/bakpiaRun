use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::Response,
};
use crate::types::AppState;

pub async fn admin_auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    // Read expected token from live AppState config (stays in sync after /reload & SIGHUP)
    let expected_token = {
        let cfg = state.config.read().await;
        cfg.server.admin_token.clone().unwrap_or_default()
    };

    // If no token configured, skip auth (for local development)
    if expected_token.is_empty() {
        return Ok(next.run(req).await);
    }

    // Get token from X-Admin-Token or Authorization: Bearer <token>
    let provided_token = req
        .headers()
        .get("X-Admin-Token")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            req.headers()
                .get("Authorization")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.strip_prefix("Bearer ").unwrap_or(s).trim())
        })
        .unwrap_or("");

    if provided_token == expected_token {
        Ok(next.run(req).await)
    } else {
        println!("[SECURITY] Unauthorized admin access attempt");
        Err(StatusCode::UNAUTHORIZED)
    }
}
