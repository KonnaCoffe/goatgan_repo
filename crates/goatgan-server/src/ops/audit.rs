//! Reading the audit log past the `audit` topic's snapshot: the console's
//! `audit.query` and `GET /api/admin/audit` share the filter here. Reading
//! writes no audit record.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{bad, OpResult};
use crate::bundle::parse_since;
use crate::db::{now_unix, AuditEntry, AuditFilter};
use crate::service::Service;

/// Console `audit.query` page size: default and cap.
pub const QUERY_LIMIT: i64 = 100;
pub const QUERY_LIMIT_MAX: i64 = 500;

/// `audit.query` arguments. `since` and `until` take a number or a string,
/// like `bundle.export`'s `since` (`1700000000`, `"2026-11-01"`, `"7d"`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryArgs {
    pub before: Option<i64>,
    pub limit: Option<i64>,
    pub user: Option<String>,
    #[serde(default)]
    pub actions: Vec<String>,
    pub target: Option<String>,
    pub since: Option<Value>,
    pub until: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct Page {
    pub entries: Vec<AuditEntry>,
    /// The `before` for the next page, `None` at the end.
    pub next: Option<i64>,
}

/// A time argument: Unix seconds as a number, or a string `parse_since`
/// reads. Null and blank strings mean "not given".
pub fn time_arg(v: Option<Value>, now: i64, name: &str) -> OpResult<Option<i64>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| bad(format!("invalid {name}"))),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => parse_since(&s, now).map(Some).map_err(bad),
        Some(_) => Err(bad(format!("{name} must be a number or a string"))),
    }
}

/// Builds the filter shared by the console and REST.
pub fn filter(
    user: Option<String>,
    actions: Vec<String>,
    target: Option<String>,
    since: Option<Value>,
    until: Option<Value>,
) -> OpResult<AuditFilter> {
    let now = now_unix();
    let given = |s: Option<String>| s.filter(|s| !s.is_empty());
    Ok(AuditFilter {
        user: given(user),
        actions: actions.into_iter().filter(|a| !a.is_empty()).collect(),
        target: given(target),
        since: time_arg(since, now, "since")?,
        until: time_arg(until, now, "until")?,
    })
}

/// A page size: [`QUERY_LIMIT`] when not given, at most [`QUERY_LIMIT_MAX`].
/// The console's `audit.query` and `GET /api/admin/audit` share it.
pub fn page_limit(limit: Option<i64>) -> OpResult<i64> {
    match limit {
        None => Ok(QUERY_LIMIT),
        Some(n) if n >= 1 => Ok(n.min(QUERY_LIMIT_MAX)),
        Some(_) => Err(bad("limit must be at least 1")),
    }
}

/// `audit.query`: one page, newest first, and the cursor for the next.
pub async fn query(svc: &Service, a: QueryArgs) -> OpResult<Page> {
    let limit = page_limit(a.limit)?;
    let f = filter(a.user, a.actions, a.target, a.since, a.until)?;
    let mut entries = svc.db.audit_page(limit + 1, a.before, &f).await?;
    let next = if entries.len() as i64 > limit {
        entries.truncate(limit as usize);
        entries.last().map(|e| e.id)
    } else {
        None
    };
    Ok(Page { entries, next })
}
