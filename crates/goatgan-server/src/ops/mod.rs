//! Administrative operations shared by the REST admin API and the console.
//!
//! Each operation validates its input, changes state, writes the audit record
//! and publishes the console events, so both entry points behave the same.

pub mod account;
pub mod audit;
pub mod authority;
pub mod bundles;
pub mod cleanup;
pub mod imports;
pub mod repo_active;
pub mod repos;
pub mod rules;
pub mod seed;
pub mod server;
pub mod update;
pub mod users;

use axum::http::StatusCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    BadRequest,
    NotFound,
    Conflict,
    Forbidden,
    Unavailable,
    Internal,
}

impl Code {
    /// The console's `error.code`.
    pub fn as_str(self) -> &'static str {
        match self {
            Code::BadRequest => "bad_request",
            Code::NotFound => "not_found",
            Code::Conflict => "conflict",
            Code::Forbidden => "forbidden",
            Code::Unavailable => "unavailable",
            Code::Internal => "internal",
        }
    }

    pub fn status(self) -> StatusCode {
        match self {
            Code::BadRequest => StatusCode::BAD_REQUEST,
            Code::NotFound => StatusCode::NOT_FOUND,
            Code::Conflict => StatusCode::CONFLICT,
            Code::Forbidden => StatusCode::FORBIDDEN,
            Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Code::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Debug)]
pub struct OpError {
    pub code: Code,
    pub message: String,
}

impl OpError {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for OpError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!(err = %format!("{e:#}"), "admin operation failed");
        Self::new(Code::Internal, "internal error")
    }
}

impl From<std::io::Error> for OpError {
    fn from(e: std::io::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

impl From<crate::service::Error> for OpError {
    fn from(e: crate::service::Error) -> Self {
        use crate::service::Error as E;
        match e {
            E::NotFound => not_found("not found"),
            E::BadRequest(m) => bad(m),
            E::RedeployDenied | E::ReadOnly => conflict(e.to_string()),
            E::Upstream => OpError::new(Code::Unavailable, e.to_string()),
            E::TokenRequired(m) => OpError::new(Code::Forbidden, m),
            E::Internal(e) => e.into(),
        }
    }
}

pub type OpResult<T> = Result<T, OpError>;

/// Publishes a user's current view (role and grants) to the `users` topic.
pub async fn publish_user(svc: &crate::service::Service, username: &str) {
    match crate::console::views::user_view(svc, username).await {
        Ok(Some(user)) => svc.events.publish(
            crate::events::Topic::Users,
            serde_json::json!({ "op": "upsert", "user": user }),
        ),
        Ok(None) => {}
        Err(e) => tracing::warn!(user = username, err = %e, "user view"),
    }
}

pub fn bad(msg: impl Into<String>) -> OpError {
    OpError::new(Code::BadRequest, msg)
}

pub fn not_found(msg: impl Into<String>) -> OpError {
    OpError::new(Code::NotFound, msg)
}

pub fn conflict(msg: impl Into<String>) -> OpError {
    OpError::new(Code::Conflict, msg)
}

pub fn forbidden(msg: impl Into<String>) -> OpError {
    OpError::new(Code::Forbidden, msg)
}
