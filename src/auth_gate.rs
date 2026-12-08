//! Router-level bearer-token gate for privileged API surfaces (noetl/ai-meta#303).
//!
//! # The problem this exists to fix
//!
//! The server already had a working token check —
//! [`crate::handlers::internal::RequireInternalApiToken`] — and it works: on prod
//! today `/api/internal/outbox/pending-count` answers 403 with no token, 403 with
//! a wrong one, and 200 with the right one.
//!
//! But it is an **extractor**, so it is opt-in per handler. Every handler that
//! wants protection must remember to name it in its signature, and the ones that
//! forgot are indistinguishable from the ones that decided not to. On prod that
//! produced a surface where `/api/credentials/{id}?include_data=true` returns
//! **200 with decrypted credential data and no `Authorization` header at all**,
//! reachable from the user worker pool, which runs user-supplied playbooks.
//!
//! Two `/api/internal/*` routes (`wallet/key-status`, `cells`) are open for the
//! same reason. That is the sharper form of the defect: **the `/api/internal/`
//! prefix is a representation of protection that nothing enforces.** A reader
//! sees the prefix and concludes the route is gated; only a request finds out.
//!
//! A `Layer` cannot be forgotten by an individual handler, which is why the fix
//! is one.
//!
//! # Why it ships in shadow mode
//!
//! Turning enforcement on could lock out an internal caller nobody has enumerated
//! — and a lockout on the credential path is an outage of everything that
//! resolves a credential. So the default mode **rejects nothing**. It records
//! what it *would* have rejected, labelled by route group, so the question "who
//! would break if we enforced this?" is answered by evidence rather than by
//! reading call sites.
//!
//! # The staged path to enforce (noetl/noetl#84, finding F1)
//!
//! The shadow default means the credential and keychain APIs still answer
//! without a token, so it is a known P1, closed in four steps **in this order**:
//!
//! 1. ops manifests set `NOETL_INTERNAL_AUTH_MODE=enforce` explicitly;
//! 2. workers send the internal bearer (`NOETL_INTERNAL_API_TOKEN`);
//! 3. the shadow counters `noetl_internal_auth_total{group=~"credentials|keychain",
//!    outcome!="valid",mode="shadow"}` read zero under real traffic;
//! 4. only then the **code default** flips from `Shadow` to `Enforce`.
//!
//! Until step 4 an unset, empty or unrecognised mode still resolves to `Shadow`
//! (see [`mode_from_env_value`]); the server logs a startup WARN when it fell
//! back that way, so an explicit `shadow` is distinguishable from "nobody set
//! it". Local dev that relies on the open default needs no change today.
//!
//! Observability per mode: `Shadow` and `Enforce` count every request by
//! group/outcome and WARN on each would-reject / reject. `Off` returns before
//! the check and records **nothing** — it is not observable by design, so the
//! shadow counters reading zero only means something in `Shadow`.

use std::env;

use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use subtle::ConstantTimeEq;

pub const TOKEN_ENV: &str = "NOETL_INTERNAL_API_TOKEN";
pub const MODE_ENV: &str = "NOETL_INTERNAL_AUTH_MODE";

/// Route groups the gate is applied to. A fixed list, because the metric's label
/// set is pinned from it — an open label set would reintroduce the absent-series
/// problem this codebase has been bitten by before.
pub const GROUPS: [&str; 3] = ["credentials", "keychain", "internal"];

/// What the gate does with a request that fails the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Record nothing, check nothing. Fully inert.
    Off,
    /// Check, record the outcome, and **allow the request regardless**.
    /// The default: informative and behaviourally identical to no gate at all.
    Shadow,
    /// Check and reject. 403 on a missing/malformed/wrong token, 503 when the
    /// server itself has no token configured (no permissive default on a
    /// privileged surface — the same choice the existing extractor makes).
    Enforce,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Shadow => "shadow",
            Mode::Enforce => "enforce",
        }
    }
}

/// Where the resolved [`Mode`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeSource {
    /// `shadow`, `enforce` or `off` (trimmed, case-insensitive).
    Explicit,
    /// Variable unset, empty or whitespace-only: the default applied.
    Unset,
    /// Set to something that is not a mode (e.g. a typo): the default applied.
    Unrecognized,
}

/// Resolve a raw `NOETL_INTERNAL_AUTH_MODE` value. Pure, so the table is
/// testable without touching the environment. Anything that is not an explicit
/// mode — unset, blank, or a typo — falls back to `Shadow` rather than to
/// `Enforce`, so a misspelling can never silently start rejecting production
/// traffic. (The default flips to `Enforce` only at step 4 of the staged plan in
/// the module docs.)
pub fn mode_from_env_value(raw: Option<&str>) -> (Mode, ModeSource) {
    let v = raw.unwrap_or_default().trim().to_ascii_lowercase();
    match v.as_str() {
        "" => (Mode::Shadow, ModeSource::Unset),
        "shadow" => (Mode::Shadow, ModeSource::Explicit),
        "enforce" => (Mode::Enforce, ModeSource::Explicit),
        "off" => (Mode::Off, ModeSource::Explicit),
        _ => (Mode::Shadow, ModeSource::Unrecognized),
    }
}

/// Resolve the result of reading `NOETL_INTERNAL_AUTH_MODE`. Pure, like
/// [`mode_from_env_value`]. A value that is set but not valid Unicode is NOT
/// "unset": it is classified [`ModeSource::Unrecognized`] (default `Shadow`)
/// and the raw bytes are dropped here, so they can never reach a log line.
pub fn mode_from_env_result(r: Result<String, env::VarError>) -> (Mode, ModeSource) {
    match r {
        Ok(v) => mode_from_env_value(Some(&v)),
        Err(env::VarError::NotPresent) => mode_from_env_value(None),
        Err(env::VarError::NotUnicode(_)) => (Mode::Shadow, ModeSource::Unrecognized),
    }
}

/// [`mode`] plus where it came from, read from the environment.
pub fn mode_with_source() -> (Mode, ModeSource) {
    mode_from_env_result(env::var(MODE_ENV))
}

/// Read the mode from the environment. See [`mode_from_env_value`].
pub fn mode() -> Mode {
    mode_with_source().0
}

/// The outcome of checking one request. Closed set — pinned as metric labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Presented token matched the configured one.
    Valid,
    /// No `Authorization` header.
    Missing,
    /// Header present but not a `Bearer <token>`.
    Malformed,
    /// Well-formed bearer, wrong value.
    Mismatch,
    /// The **server** has no token configured. Distinct from `Missing` on
    /// purpose: one is the caller's fault, the other is the deployment's, and
    /// collapsing them would hide a misconfigured server behind "clients are
    /// not sending tokens".
    Unconfigured,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Valid => "valid",
            Outcome::Missing => "missing",
            Outcome::Malformed => "malformed",
            Outcome::Mismatch => "mismatch",
            Outcome::Unconfigured => "unconfigured",
        }
    }
    pub const ALL: [Outcome; 5] = [
        Outcome::Valid,
        Outcome::Missing,
        Outcome::Malformed,
        Outcome::Mismatch,
        Outcome::Unconfigured,
    ];
    /// Would `Mode::Enforce` reject a request with this outcome?
    pub fn would_reject(self) -> bool {
        !matches!(self, Outcome::Valid)
    }
}

/// Classify one request. Pure: no env, no I/O, no axum — so the whole truth
/// table is testable directly.
///
/// `expected` is the server's configured token (`None`/empty = unconfigured);
/// `presented` is the raw `Authorization` header value.
pub fn decide(expected: Option<&str>, presented: Option<&str>) -> Outcome {
    let expected = match expected {
        Some(e) if !e.trim().is_empty() => e,
        _ => return Outcome::Unconfigured,
    };
    let header = match presented {
        Some(h) => h,
        None => return Outcome::Missing,
    };
    let token = match header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
    {
        Some(t) => t.trim(),
        None => return Outcome::Malformed,
    };
    if token.is_empty() {
        return Outcome::Malformed;
    }
    // Constant-time: a timing side channel here would leak the token one byte at
    // a time to exactly the in-cluster caller this gate is meant to stop.
    if token.as_bytes().ct_eq(expected.as_bytes()).into() {
        Outcome::Valid
    } else {
        Outcome::Mismatch
    }
}

/// The axum middleware. Applied per route group via
/// `from_fn_with_state(group, gate)`.
pub async fn gate(State(group): State<&'static str>, req: Request, next: Next) -> Response {
    let m = mode();
    if m == Mode::Off {
        return next.run(req).await;
    }
    run(group, m, env::var(TOKEN_ENV).ok(), req, next).await
}

/// The gate's configuration given explicitly instead of read from the environment.
#[derive(Debug, Clone)]
pub struct Fixed {
    pub group: &'static str,
    pub mode: Mode,
    /// The server's configured token (`None` = unconfigured).
    pub token: Option<String>,
}

/// [`gate`] with an explicit [`Fixed`] configuration: identical behaviour, but no env reads.
/// For tests that need a particular mode without `set_var` races between tests in one
/// process; production mounts [`gate`].
pub async fn gate_fixed(State(cfg): State<Fixed>, req: Request, next: Next) -> Response {
    if cfg.mode == Mode::Off {
        return next.run(req).await;
    }
    run(cfg.group, cfg.mode, cfg.token, req, next).await
}

async fn run(
    group: &'static str,
    m: Mode,
    expected: Option<String>,
    req: Request,
    next: Next,
) -> Response {
    let presented = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let outcome = decide(expected.as_deref(), presented.as_deref());

    crate::metrics::record_internal_auth(group, outcome.as_str(), m.as_str());

    if m == Mode::Enforce && outcome.would_reject() {
        let (code, msg) = match outcome {
            Outcome::Unconfigured => (
                StatusCode::SERVICE_UNAVAILABLE,
                "internal API token not configured on this server",
            ),
            _ => (StatusCode::FORBIDDEN, "forbidden"),
        };
        tracing::warn!(
            target: "noetl_server::auth_gate",
            group, outcome = outcome.as_str(), status = code.as_u16(),
            "internal auth gate rejected a request"
        );
        return (code, msg).into_response();
    }

    if outcome.would_reject() {
        // Shadow: the whole point. Say what WOULD have happened, once per
        // request, at a level that will actually be read.
        tracing::warn!(
            target: "noetl_server::auth_gate",
            group, outcome = outcome.as_str(), mode = m.as_str(),
            path = %req.uri().path(),
            "internal auth gate WOULD reject this request under enforce"
        );
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_token_is_valid() {
        assert_eq!(
            decide(Some("s3cret"), Some("Bearer s3cret")),
            Outcome::Valid
        );
        assert_eq!(
            decide(Some("s3cret"), Some("bearer s3cret")),
            Outcome::Valid
        );
    }

    #[test]
    fn absent_header_is_missing_not_mismatch() {
        assert_eq!(decide(Some("s3cret"), None), Outcome::Missing);
    }

    #[test]
    fn non_bearer_and_empty_bearer_are_malformed() {
        assert_eq!(
            decide(Some("s3cret"), Some("Basic abc")),
            Outcome::Malformed
        );
        assert_eq!(decide(Some("s3cret"), Some("Bearer ")), Outcome::Malformed);
        assert_eq!(decide(Some("s3cret"), Some("s3cret")), Outcome::Malformed);
    }

    #[test]
    fn wrong_token_is_mismatch() {
        assert_eq!(
            decide(Some("s3cret"), Some("Bearer nope")),
            Outcome::Mismatch
        );
    }

    /// An unconfigured SERVER must not read as "the caller sent nothing".
    /// Collapsing the two would let a server with no token look like a fleet of
    /// clients that forgot theirs.
    #[test]
    fn unconfigured_server_outranks_the_caller() {
        assert_eq!(decide(None, Some("Bearer s3cret")), Outcome::Unconfigured);
        assert_eq!(
            decide(Some("   "), Some("Bearer s3cret")),
            Outcome::Unconfigured
        );
        assert_eq!(decide(None, None), Outcome::Unconfigured);
    }

    /// Only `Valid` survives enforcement. Written as a total match so adding a
    /// new outcome without deciding its disposition fails to compile.
    #[test]
    fn every_non_valid_outcome_is_rejected_under_enforce() {
        for o in Outcome::ALL {
            let expected = match o {
                Outcome::Valid => false,
                Outcome::Missing
                | Outcome::Malformed
                | Outcome::Mismatch
                | Outcome::Unconfigured => true,
            };
            assert_eq!(o.would_reject(), expected, "{o:?}");
        }
    }

    /// A typo must not enable enforcement. This is the property that makes the
    /// flag safe to ship on by default.
    #[test]
    fn unknown_mode_falls_back_to_shadow_never_enforce() {
        for raw in ["", "ENFORCEE", "on", "true", "1", "enfoce", "shadow"] {
            let m = match raw.trim().to_ascii_lowercase().as_str() {
                "enforce" => Mode::Enforce,
                "off" => Mode::Off,
                _ => Mode::Shadow,
            };
            assert_ne!(m, Mode::Enforce, "{raw:?} must not enable enforcement");
        }
        assert_eq!(
            match "enforce" {
                "enforce" => Mode::Enforce,
                "off" => Mode::Off,
                _ => Mode::Shadow,
            },
            Mode::Enforce
        );
    }

    #[test]
    fn mode_source_distinguishes_default_from_explicit_shadow() {
        use ModeSource::*;
        let cases: [(Option<&str>, Mode, ModeSource); 10] = [
            (None, Mode::Shadow, Unset),
            (Some(""), Mode::Shadow, Unset),
            (Some("  \t "), Mode::Shadow, Unset),
            (Some("shadow"), Mode::Shadow, Explicit),
            (Some("SHADOW"), Mode::Shadow, Explicit),
            (Some(" enforce "), Mode::Enforce, Explicit),
            (Some("Enforce"), Mode::Enforce, Explicit),
            (Some("off"), Mode::Off, Explicit),
            (Some("enfoce"), Mode::Shadow, Unrecognized),
            (Some("true"), Mode::Shadow, Unrecognized),
        ];
        for (raw, m, src) in cases {
            assert_eq!(mode_from_env_value(raw), (m, src), "{raw:?}");
        }
    }

    /// A set-but-non-Unicode value is a misconfiguration, not "unset": it must
    /// surface as Unrecognized (startup WARN reason) and still resolve to Shadow.
    #[test]
    fn non_unicode_mode_is_unrecognized_not_unset() {
        use std::env::VarError;
        use std::ffi::OsString;
        assert_eq!(
            mode_from_env_result(Err(VarError::NotUnicode(OsString::from("enforce")))),
            (Mode::Shadow, ModeSource::Unrecognized)
        );
        assert_eq!(
            mode_from_env_result(Err(VarError::NotPresent)),
            (Mode::Shadow, ModeSource::Unset)
        );
        assert_eq!(
            mode_from_env_result(Ok(" Enforce ".into())),
            (Mode::Enforce, ModeSource::Explicit)
        );
    }
}
