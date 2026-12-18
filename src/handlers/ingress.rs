//! Gateway push-ingress config endpoint (`GET /api/internal/ingress/{listener}`).
//!
//! Phase 3 of the subscription/listener RFC
//! ([noetl/ai-meta#90](https://github.com/noetl/ai-meta/issues/90), RFC §6).
//!
//! ### Why this exists
//!
//! The gateway terminates untrusted inbound push/webhook traffic and is the
//! component that **verifies** a delivery (RFC §6: "verification lives there").
//! To do that it needs the subscription's verify scheme + the decrypted verify
//! secret — but the gateway holds **no** database connection and never reads
//! domain data directly (`agents/rules/data-access-boundary.md`).  So the
//! server exposes this single internal endpoint: the gateway calls it (gated by
//! `RequireInternalApiToken`, the same service-account bearer the
//! `/api/internal/*` family uses), and the server:
//!
//! 1. resolves the `kind: Subscription` whose `spec.ingress.gateway_path`
//!    trailing segment matches the requested `listener`,
//! 2. resolves the verify-secret **alias** through the Secrets Wallet
//!    (`CredentialService`) — never a gateway env var (RFC §6),
//! 3. idempotently registers the subscription so per-delivery executions get a
//!    parent-execution lineage + lifecycle events (Mode C parity with Mode B),
//! 4. returns the verify + dispatch + directive config the gateway needs to
//!    verify-then-forward.
//!
//! The decrypted secret crosses the internal boundary to the gateway because
//! HMAC/bearer verification genuinely needs the key material at the edge; the
//! endpoint is privileged (service-account-gated) and the value never reaches
//! a user-facing response.
//!
//! ### Security ordering (RFC §7.5)
//!
//! This endpoint returns *config*, including the directive allowlist
//! (`spec.headers`) verbatim.  The gateway parses + applies those directives
//! **only after** it verifies the request (auth-gated directive trust).  The
//! server does not apply directives here — it only hands the gateway the
//! allowlist to run post-verification.

use axum::{
    extract::{Path, State},
    Json,
};
use serde::Serialize;
use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::handlers::internal::RequireInternalApiToken;
use crate::services::CredentialService;
use crate::state::AppState;

/// Route state: the control-plane state (catalog lookup + register) plus the
/// credential service (Wallet secret resolution).
#[derive(Clone)]
pub struct IngressDeps {
    pub state: AppState,
    pub credentials: CredentialService,
}

/// The verify config the gateway needs to authenticate a delivery (RFC §6).
#[derive(Debug, Serialize)]
pub struct VerifyConfig {
    /// `hmac_sha256` | `stripe_signature` | `bearer` | `pubsub_oidc`.
    #[serde(rename = "type")]
    pub verify_type: String,
    /// HMAC signature header name (hmac_sha256), or the bearer header
    /// (defaults to `authorization` when absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// Decrypted secret (HMAC signing key / expected bearer token).  Absent
    /// for `pubsub_oidc` (Google JWKS is public; no Wallet secret).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// Expected OIDC audience (`pubsub_oidc`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// Expected Google push service-account email (`pubsub_oidc`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_account: Option<String>,
    /// Replay window in seconds (`stripe_signature`; gateway default 300).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tolerance_secs: Option<u64>,
    /// Drop redeliveries of an already-dispatched Stripe event id
    /// (`stripe_signature` only; noetl/gateway#73).  Omitted when `false`, so
    /// responses for subscriptions without dedup are unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dedup_event_id: bool,
    /// How long the gateway remembers a dispatched event id, in seconds.  Only
    /// sent together with `dedup_event_id: true`; absent means the gateway
    /// default (259200 s), and the gateway clamps it to 7 days.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dedup_window_secs: Option<u64>,
}

/// The dispatch config the gateway applies per delivery (mirrors the worker's
/// Mode-B `dispatch` block).
#[derive(Debug, Serialize)]
pub struct DispatchConfig {
    pub playbook: String,
    pub payload_from: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_pool: Option<String>,
}

/// The full ingress config response.
#[derive(Debug, Serialize)]
pub struct IngressConfig {
    pub listener: String,
    pub catalog_path: String,
    /// Source backend (`webhook` | `pubsub` | ...) — tells the gateway whether
    /// to unwrap a Pub/Sub push envelope (attributes channel) or treat the body
    /// as a generic webhook payload (HTTP-header channel).
    pub source: String,
    /// Registered subscription id — the parent execution for per-delivery runs.
    pub subscription_id: String,
    pub verify: VerifyConfig,
    pub dispatch: DispatchConfig,
    /// The raw `spec.headers` directive allowlist (JSON), or null when the
    /// subscription declares none.  The gateway parses it with its own
    /// directive engine and applies it **only after** verification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directives: Option<Value>,
}

/// `GET /api/internal/ingress/{listener}` — resolve the push-ingress config for
/// the gateway.  Gated by `RequireInternalApiToken`.
pub async fn get_ingress_config(
    _auth: RequireInternalApiToken,
    State(deps): State<IngressDeps>,
    Path(listener): Path<String>,
) -> AppResult<Json<IngressConfig>> {
    let span = tracing::info_span!("gateway.ingress.config", listener = %listener);
    let _g = span.enter();

    // Find the subscription whose ingress.gateway_path matches this listener.
    let (catalog_path, spec) = resolve_subscription_by_listener(&deps.state, &listener)
        .await?
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "No push subscription for ingress listener '{}'",
                listener
            ))
        })?;

    let ingress = spec
        .get("ingress")
        .ok_or_else(|| AppError::Validation("subscription has no 'ingress' block".into()))?;
    let verify_block = ingress
        .get("verify")
        .ok_or_else(|| AppError::Validation("subscription ingress has no 'verify' block".into()))?;

    let verify_type = verify_block
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::Validation("ingress.verify.type missing".into()))?
        .to_string();

    let header = verify_block
        .get("header")
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_lowercase());
    let audience = verify_block
        .get("audience")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let service_account = verify_block
        .get("service_account")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let tolerance_secs = parse_tolerance_secs(verify_block)?;
    let dedup = parse_dedup(verify_block, &verify_type);
    for field in dedup.invalid_fields {
        // Never log the verify block itself (it names the secret alias).
        tracing::warn!(
            listener = %listener,
            field,
            "ignoring invalid or inapplicable ingress.verify.{} on stored subscription (gateway default applies)",
            field
        );
    }

    // Resolve the verify secret from the Wallet for the schemes that need it.
    let secret = match verify_type.as_str() {
        "hmac_sha256" | "stripe_signature" | "bearer" => {
            let alias = verify_block
                .get("secret")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::Validation(format!(
                        "ingress.verify.secret (Wallet alias) is required for '{}'",
                        verify_type
                    ))
                })?;
            Some(resolve_secret_alias(&deps.credentials, alias).await?)
        }
        "pubsub_oidc" => None,
        other => {
            return Err(AppError::Validation(format!(
                "unsupported ingress.verify.type '{}'",
                other
            )))
        }
    };

    // dispatch block.
    let dispatch_block = spec
        .get("dispatch")
        .ok_or_else(|| AppError::Validation("subscription has no 'dispatch' block".into()))?;
    let playbook = dispatch_block
        .get("playbook")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::Validation("dispatch.playbook missing".into()))?
        .to_string();
    let payload_from = dispatch_block
        .get("payload_from")
        .and_then(|v| v.as_str())
        .unwrap_or("message.json")
        .to_string();
    let execution_pool = dispatch_block
        .get("execution_pool")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // The directive allowlist (raw) — gateway applies it post-verification.
    let directives = spec
        .get("headers")
        .map(|h| serde_json::to_value(h).unwrap_or(Value::Null))
        .filter(|v| !v.is_null());

    // Idempotently register so per-delivery runs get parent lineage + lifecycle.
    let registered =
        crate::handlers::subscription::ensure_registered(&deps.state, &catalog_path).await?;

    tracing::info!(
        listener = %listener,
        catalog_path = %catalog_path,
        subscription_id = %registered.subscription_id,
        verify_type = %verify_type,
        "Resolved push-ingress config for gateway"
    );

    let source = spec
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("webhook")
        .to_string();

    Ok(Json(IngressConfig {
        listener,
        catalog_path,
        source,
        subscription_id: registered.subscription_id,
        verify: VerifyConfig {
            verify_type,
            header,
            secret,
            audience,
            service_account,
            tolerance_secs,
            dedup_event_id: dedup.event_id,
            dedup_window_secs: dedup.window_secs,
        },
        dispatch: DispatchConfig {
            playbook,
            payload_from,
            execution_pool,
        },
        directives,
    }))
}

/// Scan `kind: subscription` catalog entries (latest version per path) for the
/// one whose `spec.ingress.gateway_path` trailing segment equals `listener`.
/// Subscriptions are low-cardinality, so an O(n) scan is fine; the gateway
/// caches the resolved config so this runs once per listener per cache window.
async fn resolve_subscription_by_listener(
    state: &AppState,
    listener: &str,
) -> AppResult<Option<(String, serde_yaml::Value)>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        r#"
        SELECT DISTINCT ON (path) path, content
        FROM noetl.catalog
        WHERE LOWER(kind) = 'subscription'
        ORDER BY path, version DESC
        "#,
    )
    .fetch_all(state.pools.cluster())
    .await?;

    for (path, content) in rows {
        let Ok(spec_doc) = serde_yaml::from_str::<serde_yaml::Value>(&content) else {
            continue;
        };
        let Some(spec) = spec_doc.get("spec") else {
            continue;
        };
        let gateway_path = spec
            .get("ingress")
            .and_then(|i| i.get("gateway_path"))
            .and_then(|v| v.as_str());
        let Some(gp) = gateway_path else { continue };
        if listener_matches(gp, listener) {
            return Ok(Some((path, spec.clone())));
        }
    }
    Ok(None)
}

/// True when `gateway_path`'s trailing segment equals `listener`, or the whole
/// path equals `/ingress/{listener}` or `/{listener}`.
fn listener_matches(gateway_path: &str, listener: &str) -> bool {
    let trimmed = gateway_path.trim_end_matches('/');
    trimmed
        .rsplit('/')
        .next()
        .map(|seg| seg == listener)
        .unwrap_or(false)
}

/// Resolve a verify-secret alias through the Wallet and extract the secret
/// string.  The credential's decrypted `data` is expected to carry the secret
/// under `secret` (preferred), `token`, `value`, `key`, or `password`, or be a
/// bare string.
/// Optional `verify.tolerance_secs` (stripe_signature replay window).  Must be
/// a positive integer when present; absent means the gateway default (300 s).
fn parse_tolerance_secs(verify_block: &serde_yaml::Value) -> AppResult<Option<u64>> {
    match verify_block.get("tolerance_secs") {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(v) => v.as_u64().filter(|n| *n > 0).map(Some).ok_or_else(|| {
            AppError::Validation("ingress.verify.tolerance_secs must be a positive integer".into())
        }),
    }
}

/// Stripe event-id dedupe settings passed through to the gateway
/// (noetl/gateway#73), parsed leniently by [`parse_dedup`].
#[derive(Debug, Default, PartialEq, Eq)]
struct DedupSettings {
    event_id: bool,
    window_secs: Option<u64>,
    /// Fields present on the stored row but ignored, either because the value
    /// is invalid or because it does not apply (the caller warns).  Each field
    /// appears at most once.
    invalid_fields: Vec<&'static str>,
}

/// Read `verify.dedup_event_id` / `verify.dedup_window_secs`.
///
/// Only honoured for `stripe_signature`; other schemes always yield
/// `false`/`None`.  Lenient by design, since stored rows may predate catalog
/// validation (or be `mode: pull` rows, which skip push-ingress validation):
/// a non-boolean `dedup_event_id` (including null) means `false`, a
/// non-positive-integer window is omitted (gateway default), and a window
/// without `dedup_event_id: true` is dropped.  Never an error.
///
/// Every field that is present but ignored is recorded in `invalid_fields`
/// so the caller can warn:
/// - either dedup field on a non-`stripe_signature` scheme;
/// - a non-boolean `dedup_event_id`;
/// - `dedup_window_secs` (any value) when `dedup_event_id` is not `true`;
/// - an invalid `dedup_window_secs` when dedup is enabled.
fn parse_dedup(verify_block: &serde_yaml::Value, verify_type: &str) -> DedupSettings {
    let mut out = DedupSettings::default();
    if verify_type != "stripe_signature" {
        for field in ["dedup_event_id", "dedup_window_secs"] {
            if verify_block.get(field).is_some() {
                out.invalid_fields.push(field);
            }
        }
        return out;
    }
    if let Some(v) = verify_block.get("dedup_event_id") {
        match v.as_bool() {
            Some(b) => out.event_id = b,
            None => out.invalid_fields.push("dedup_event_id"),
        }
    }
    if let Some(w) = verify_block.get("dedup_window_secs") {
        match w.as_u64().filter(|n| *n > 0) {
            Some(n) if out.event_id => out.window_secs = Some(n),
            // Dedup not enabled (window dropped) or invalid window: one entry.
            _ => out.invalid_fields.push("dedup_window_secs"),
        }
    }
    out
}

async fn resolve_secret_alias(credentials: &CredentialService, alias: &str) -> AppResult<String> {
    let resolved = credentials.get(alias, true, None).await?;
    let data = resolved.data.ok_or_else(|| {
        AppError::Internal(format!(
            "verify secret alias '{}' resolved with no data",
            alias
        ))
    })?;

    let value = match &data {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => ["secret", "token", "value", "key", "password"]
            .iter()
            .find_map(|k| map.get(*k).and_then(|v| v.as_str()).map(str::to_string)),
        _ => None,
    };

    value.ok_or_else(|| {
        AppError::Validation(format!(
            "verify secret alias '{}' did not yield a string secret (expected a bare string or a \
             'secret'/'token'/'value'/'key'/'password' field)",
            alias
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_match_trailing_segment() {
        assert!(listener_matches("/ingress/stripe", "stripe"));
        assert!(listener_matches("/ingress/stripe/", "stripe"));
        assert!(listener_matches("/stripe", "stripe"));
        assert!(listener_matches("/api/hooks/billing", "billing"));
    }

    #[test]
    fn tolerance_secs_parsing() {
        let y = |src: &str| -> serde_yaml::Value { serde_yaml::from_str(src).unwrap() };
        assert_eq!(
            parse_tolerance_secs(&y("{type: stripe_signature}")).unwrap(),
            None
        );
        assert_eq!(
            parse_tolerance_secs(&y("{tolerance_secs: ~}")).unwrap(),
            None
        );
        assert_eq!(
            parse_tolerance_secs(&y("{tolerance_secs: 120}")).unwrap(),
            Some(120)
        );
        assert!(parse_tolerance_secs(&y("{tolerance_secs: 0}")).is_err());
        assert!(parse_tolerance_secs(&y("{tolerance_secs: -5}")).is_err());
        assert!(parse_tolerance_secs(&y("{tolerance_secs: '300'}")).is_err());
    }

    #[test]
    fn stripe_config_serializes_for_gateway() {
        let v = serde_json::to_value(VerifyConfig {
            verify_type: "stripe_signature".into(),
            header: None,
            secret: Some("whsec_x".into()),
            audience: None,
            service_account: None,
            tolerance_secs: Some(300),
            dedup_event_id: false,
            dedup_window_secs: None,
        })
        .unwrap();
        assert_eq!(v["type"], "stripe_signature");
        assert_eq!(v["secret"], "whsec_x");
        assert_eq!(v["tolerance_secs"], 300);
        assert!(v.get("header").is_none());
    }

    fn stripe_verify(dedup_event_id: bool, dedup_window_secs: Option<u64>) -> VerifyConfig {
        VerifyConfig {
            verify_type: "stripe_signature".into(),
            header: None,
            secret: Some("whsec_x".into()),
            audience: None,
            service_account: None,
            tolerance_secs: None,
            dedup_event_id,
            dedup_window_secs,
        }
    }

    #[test]
    fn dedup_fields_omitted_when_unset() {
        let s = serde_json::to_string(&stripe_verify(false, None)).unwrap();
        // Byte-identical to the pre-dedup response shape.
        assert_eq!(s, r#"{"type":"stripe_signature","secret":"whsec_x"}"#);
    }

    #[test]
    fn dedup_fields_serialized_when_set() {
        let v = serde_json::to_value(stripe_verify(true, None)).unwrap();
        assert_eq!(v["dedup_event_id"], true);
        assert!(v.get("dedup_window_secs").is_none());
        let v = serde_json::to_value(stripe_verify(true, Some(3600))).unwrap();
        assert_eq!(v["dedup_event_id"], true);
        assert_eq!(v["dedup_window_secs"], 3600);
    }

    fn y(src: &str) -> serde_yaml::Value {
        serde_yaml::from_str(src).unwrap()
    }

    fn dedup(src: &str, vtype: &str) -> (bool, Option<u64>, Vec<&'static str>) {
        let d = parse_dedup(&y(src), vtype);
        (d.event_id, d.window_secs, d.invalid_fields)
    }

    #[test]
    fn dedup_parsing_valid_values_pass_through() {
        let st = "stripe_signature";
        assert_eq!(dedup("{type: stripe_signature}", st), (false, None, vec![]));
        assert_eq!(dedup("{dedup_event_id: false}", st), (false, None, vec![]));
        assert_eq!(dedup("{dedup_event_id: true}", st), (true, None, vec![]));
        assert_eq!(
            dedup("{dedup_event_id: true, dedup_window_secs: 3600}", st),
            (true, Some(3600), vec![])
        );
    }

    #[test]
    fn dedup_parsing_invalid_stored_values_degrade() {
        let st = "stripe_signature";
        for bad in ["~", "'true'", "1"] {
            assert_eq!(
                dedup(&format!("{{dedup_event_id: {bad}}}"), st),
                (false, None, vec!["dedup_event_id"]),
                "{bad}"
            );
        }
        for bad in ["0", "-1", "'300'", "1.5", "~"] {
            assert_eq!(
                dedup(
                    &format!("{{dedup_event_id: true, dedup_window_secs: {bad}}}"),
                    st
                ),
                (true, None, vec!["dedup_window_secs"]),
                "{bad}"
            );
        }
        // Invalid flag + valid window: dedup off, window dropped; both warn.
        assert_eq!(
            dedup("{dedup_event_id: 'yes', dedup_window_secs: 60}", st),
            (false, None, vec!["dedup_event_id", "dedup_window_secs"])
        );
        // Invalid flag + invalid window: each field reported exactly once.
        assert_eq!(
            dedup("{dedup_event_id: ~, dedup_window_secs: 0}", st),
            (false, None, vec!["dedup_event_id", "dedup_window_secs"])
        );
    }

    #[test]
    fn dedup_window_dropped_and_warned_when_not_enabled() {
        let st = "stripe_signature";
        for src in [
            "{dedup_window_secs: 60}",
            "{dedup_event_id: false, dedup_window_secs: 60}",
            // Invalid window without dedup: still a single entry.
            "{dedup_window_secs: 0}",
            "{dedup_event_id: false, dedup_window_secs: ~}",
        ] {
            assert_eq!(
                dedup(src, st),
                (false, None, vec!["dedup_window_secs"]),
                "{src}"
            );
        }
    }

    #[test]
    fn dedup_never_emitted_for_non_stripe_types_but_warned() {
        for vtype in ["hmac_sha256", "bearer", "pubsub_oidc"] {
            assert_eq!(
                dedup("{dedup_event_id: true, dedup_window_secs: 60}", vtype),
                (false, None, vec!["dedup_event_id", "dedup_window_secs"]),
                "{vtype}"
            );
            assert_eq!(
                dedup("{dedup_event_id: false}", vtype),
                (false, None, vec!["dedup_event_id"]),
                "{vtype}"
            );
            assert_eq!(
                dedup("{dedup_window_secs: ~}", vtype),
                (false, None, vec!["dedup_window_secs"]),
                "{vtype}"
            );
            assert_eq!(dedup("{}", vtype), (false, None, vec![]), "{vtype}");
        }
    }

    #[test]
    fn dedup_flag_honours_yaml_tags_like_window() {
        // as_bool()/as_u64() both strip custom tags, so the two fields agree.
        assert_eq!(
            dedup(
                "{dedup_event_id: !foo true, dedup_window_secs: !foo 60}",
                "stripe_signature"
            ),
            (true, Some(60), vec![])
        );
    }

    #[test]
    fn listener_no_false_match() {
        assert!(!listener_matches("/ingress/stripe", "billing"));
        assert!(!listener_matches("/ingress/stripe-events", "stripe"));
    }
}
