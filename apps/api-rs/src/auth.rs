use axum::{
    extract::{FromRequestParts, Request},
    http::{header::AUTHORIZATION, request::Parts, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use jsonwebtoken::{decode, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Same fallback as apps/api/config/settings.py SECRET_KEY default.
pub fn jwt_secret() -> String {
    std::env::var("SECRET_KEY").unwrap_or_else(|_| {
        "django-insecure-cr2f7%e$cke&1k6hhxf(%_a2+d!2u@0sy)6u)n4yrj6f0=n$tg".to_string()
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub user_id: i64,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub department: String,
    #[serde(default)]
    pub department_code: String,
    #[serde(default)]
    pub token_type: String,
    #[serde(default)]
    pub exp: i64,
    #[serde(default)]
    pub iat: i64,
    #[serde(default)]
    pub jti: String,
}

fn unauthorized(detail: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "detail": detail })),
    )
        .into_response()
}

fn decode_token(token: &str) -> Result<Claims, Response> {
    let mut validation = Validation::default();
    validation.validate_aud = false;
    decode::<Claims>(
        token,
        &DecodingKey::from_secret(jwt_secret().as_bytes()),
        &validation,
    )
    .map(|d| d.claims)
    .map_err(|_| unauthorized("Given token not valid for any token type"))
}

impl<S> FromRequestParts<S> for Claims
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| unauthorized("Authentication credentials were not provided."))?;
        decode_token(token)
    }
}

/// Bearer-token gate for protected route groups.
pub async fn require_auth(req: Request, next: Next) -> Response {
    let token = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    match token {
        Some(t) => match decode_token(&t) {
            Ok(_) => next.run(req).await,
            Err(resp) => resp,
        },
        None => unauthorized("Authentication credentials were not provided."),
    }
}

// ─── Role helpers (mirror core/permissions.py decorators) ─────────────────────

fn role_is(claims: &Claims, roles: &[&str]) -> bool {
    let r = claims.role.as_str();
    roles.contains(&r) || r == "SUPER_ADMIN" || r == "ADMIN"
}

/// require_admin — SUPER_ADMIN or ADMIN.
pub fn is_admin(claims: &Claims) -> bool {
    role_is(claims, &["SUPER_ADMIN", "ADMIN"])
}

/// require_super_admin — same set in Django; keep alias for clarity.
pub fn is_super_admin(claims: &Claims) -> bool {
    is_admin(claims)
}

pub fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "detail": "Insufficient permissions." })),
    )
        .into_response()
}
