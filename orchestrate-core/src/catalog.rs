//! Content-addressed catalog core: playbook digests, references, and the
//! execution-pinning resolver.
//!
//! Pure and sans-IO, so it builds for `wasm32-unknown-unknown` and is shared by
//! the server, the CLI and the WASM runner. The resolver does not read a store.
//! [`plan`] turns a request plus the execution's [`Pin`] into one [`Lookup`].
//! The caller runs that lookup against its own store (Postgres, memory, EHDB)
//! and passes the row back to [`finish`].
//!
//! Design: `ai-meta/docs/rfc/distributed-playbook-catalog.md` (noetl/ai-meta#548).
//!
//! # Invariants
//!
//! - **The digest is the identity.** [`playbook_digest`] hashes the YAML's JSON
//!   value with keys sorted ([`crate::dsl::digest`]), so formatting and comments
//!   never change it, while any value change does.
//! - **A pinned execution never sees a row registered after its root started.**
//!   [`Lookup::Pinned`] bounds the search by the root's `catalog_id` watermark.
//! - **`@latest` inside a pinned tree is refused unless hot-reload is allowed
//!   three ways** (server flag, the root's policy, the explicit `@latest`).
//!   The resolver never quietly downgrades to the pinned version, because then
//!   the author would never learn that `@latest` was not honoured.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Prefix every playbook digest carries.
pub const DIGEST_PREFIX: &str = "sha256:";

/// Errors from the pure catalog core. Each one names what was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// The YAML did not parse, or has no JSON form (non-string keys, tags).
    BadContent(String),
    /// The reference string is not one of the accepted forms.
    BadRef(String),
    /// `@latest` was asked for inside a pinned tree without permission.
    HotReloadRefused { path: String, why: &'static str },
    /// The lookup found nothing.
    NotFound(String),
    /// A row was found but its body has a different digest than demanded.
    DigestMismatch { expected: String, actual: String },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CatalogError::BadContent(m) => write!(f, "playbook content has no digest: {m}"),
            CatalogError::BadRef(m) => write!(f, "invalid playbook reference: {m}"),
            CatalogError::HotReloadRefused { path, why } => write!(
                f,
                "'{path}@latest' asked for hot reload inside a pinned execution, refused: {why}"
            ),
            CatalogError::NotFound(m) => write!(f, "playbook not found: {m}"),
            CatalogError::DigestMismatch { expected, actual } => {
                write!(f, "digest mismatch: expected {expected}, got {actual}")
            }
        }
    }
}

impl std::error::Error for CatalogError {}

// ---------------------------------------------------------------------------
// Digest
// ---------------------------------------------------------------------------

/// `sha256:<hex>` of the playbook's JSON value with keys sorted at every level.
///
/// Refuses YAML with no JSON form, so a digest is always reproducible from the
/// JSON a peer or a WASM module carries.
pub fn playbook_digest(yaml: &str) -> Result<String, CatalogError> {
    Ok(crate::dsl::digest(&playbook_value(yaml)?))
}

/// Parse YAML into the JSON value the digest is computed over.
pub fn playbook_value(yaml: &str) -> Result<Value, CatalogError> {
    let y: serde_yaml::Value =
        serde_yaml::from_str(yaml).map_err(|e| CatalogError::BadContent(e.to_string()))?;
    yaml_to_json(&y)
}

fn yaml_to_json(y: &serde_yaml::Value) -> Result<Value, CatalogError> {
    use serde_yaml::Value as Y;
    Ok(match y {
        Y::Null => Value::Null,
        Y::Bool(b) => Value::Bool(*b),
        Y::Number(n) => {
            serde_json::to_value(n).map_err(|e| CatalogError::BadContent(e.to_string()))?
        }
        Y::String(s) => Value::String(s.clone()),
        Y::Sequence(items) => {
            Value::Array(items.iter().map(yaml_to_json).collect::<Result<_, _>>()?)
        }
        Y::Mapping(m) => {
            let mut out = serde_json::Map::new();
            for (k, v) in m {
                let key = match k {
                    Y::String(s) => s.clone(),
                    other => {
                        return Err(CatalogError::BadContent(format!(
                            "mapping key {other:?} is not a string"
                        )))
                    }
                };
                out.insert(key, yaml_to_json(v)?);
            }
            Value::Object(out)
        }
        Y::Tagged(t) => {
            return Err(CatalogError::BadContent(format!(
                "YAML tag {} has no JSON form",
                t.tag
            )))
        }
    })
}

/// True for `sha256:` followed by exactly 64 lowercase hex characters.
pub fn is_digest(s: &str) -> bool {
    s.strip_prefix(DIGEST_PREFIX).is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

// ---------------------------------------------------------------------------
// References
// ---------------------------------------------------------------------------

/// Which version of a named playbook a reference asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionSel {
    /// No version given: the pinned version inside a tree, else latest.
    Default,
    /// `@latest`, explicitly. A hot-reload request inside a pinned tree.
    Latest,
    /// `@3`.
    Exact(i32),
    /// `@sha256:…`: this name, and it must have this body.
    Digest(String),
}

/// URI schemes a source reference may use (RFC §3.3).
pub const SOURCE_SCHEMES: &[&str] = &[
    "noetl",
    "gs",
    "s3",
    "az",
    "minio+http",
    "minio+https",
    "https",
    "http",
    "db",
    "ehdb",
    "file",
];

/// A parsed playbook reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlaybookRef {
    /// A catalog name with a version selector.
    Name { path: String, version: VersionSel },
    /// A bare body digest, under any name.
    Digest { digest: String },
    /// A source URI. `expect` is the `#sha256:` fragment, if given.
    Source {
        scheme: String,
        uri: String,
        expect: Option<String>,
    },
}

impl PlaybookRef {
    /// Parse one of the RFC §3.3 forms.
    pub fn parse(s: &str) -> Result<Self, CatalogError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(CatalogError::BadRef("empty".into()));
        }
        if is_digest(s) {
            return Ok(PlaybookRef::Digest {
                digest: s.to_string(),
            });
        }
        if s.starts_with(DIGEST_PREFIX) {
            return Err(CatalogError::BadRef(format!(
                "'{s}' is not sha256: + 64 lowercase hex"
            )));
        }
        if let Some((scheme, rest)) = s.split_once("://") {
            if !SOURCE_SCHEMES.contains(&scheme) {
                return Err(CatalogError::BadRef(format!(
                    "unknown scheme '{scheme}://'"
                )));
            }
            let (body, expect) = match rest.rsplit_once('#') {
                Some((b, frag)) => {
                    if !is_digest(frag) {
                        return Err(CatalogError::BadRef(format!(
                            "fragment '#{frag}' is not a sha256 digest"
                        )));
                    }
                    (b, Some(frag.to_string()))
                }
                None => (rest, None),
            };
            let authority = body.split('/').next().unwrap_or("");
            if authority.contains('@') && scheme != "noetl" {
                return Err(CatalogError::BadRef(
                    "credentials in a source URI are refused; use a keychain alias".into(),
                ));
            }
            if body.is_empty() || (scheme != "file" && authority.is_empty()) {
                return Err(CatalogError::BadRef(format!("'{s}' has no location")));
            }
            return Ok(PlaybookRef::Source {
                scheme: scheme.to_string(),
                uri: format!("{scheme}://{body}"),
                expect,
            });
        }
        let (path, version) = match s.split_once('@') {
            None => (s, VersionSel::Default),
            Some((p, "latest")) => (p, VersionSel::Latest),
            Some((p, v)) if is_digest(v) => (p, VersionSel::Digest(v.to_string())),
            Some((p, v)) => match v.parse::<i32>() {
                Ok(n) if n > 0 => (p, VersionSel::Exact(n)),
                _ => {
                    return Err(CatalogError::BadRef(format!(
                        "version '{v}' is not a positive number, 'latest' or a digest"
                    )))
                }
            },
        };
        validate_path(path)?;
        Ok(PlaybookRef::Name {
            path: path.to_string(),
            version,
        })
    }

    /// What `/api/execute` resolves: `path` may itself be a reference
    /// (`a/b@3`, `a/b@latest`, `sha256:…`), because the playbook tool's
    /// `version` field is numeric and cannot say `latest`. A version given both
    /// in `path` and in `version`/`digest` is refused, not merged.
    pub fn from_request(
        path: &str,
        version: Option<&Value>,
        digest: Option<&str>,
    ) -> Result<Self, CatalogError> {
        let given = |v: Option<&Value>| v.is_some_and(|v| !v.is_null());
        if path.contains('@') || path.starts_with(DIGEST_PREFIX) || path.contains("://") {
            if given(version) || digest.is_some() {
                return Err(CatalogError::BadRef(format!(
                    "'{path}' already names a version; drop version/digest or the '@' suffix"
                )));
            }
            return Self::parse(path);
        }
        Self::from_fields(path, version, digest)
    }

    /// Build from the fields `/api/execute` (and the playbook tool) send.
    /// `version` may be a number or `"latest"`; a `digest` wins over it.
    pub fn from_fields(
        path: &str,
        version: Option<&Value>,
        digest: Option<&str>,
    ) -> Result<Self, CatalogError> {
        validate_path(path)?;
        let version = match (digest, version) {
            (Some(d), _) if is_digest(d) => VersionSel::Digest(d.to_string()),
            (Some(d), _) => {
                return Err(CatalogError::BadRef(format!(
                    "digest '{d}' is not sha256: + 64 hex"
                )))
            }
            (None, None) | (None, Some(Value::Null)) => VersionSel::Default,
            (None, Some(Value::Number(n))) => match n.as_i64() {
                Some(v) if v > 0 && v <= i32::MAX as i64 => VersionSel::Exact(v as i32),
                _ => {
                    return Err(CatalogError::BadRef(format!(
                        "version {n} is not a positive integer"
                    )))
                }
            },
            (None, Some(Value::String(s))) if s == "latest" => VersionSel::Latest,
            (None, Some(Value::String(s))) => match s.parse::<i32>() {
                Ok(v) if v > 0 => VersionSel::Exact(v),
                _ => {
                    return Err(CatalogError::BadRef(format!(
                        "version '{s}' is not a positive number or 'latest'"
                    )))
                }
            },
            (None, Some(other)) => {
                return Err(CatalogError::BadRef(format!(
                    "version {other} is not a number or 'latest'"
                )))
            }
        };
        Ok(PlaybookRef::Name {
            path: path.to_string(),
            version,
        })
    }
}

fn validate_path(p: &str) -> Result<(), CatalogError> {
    if p.is_empty()
        || p.len() > 512
        || p.starts_with('/')
        || p.contains("..")
        || p.chars().any(|c| c.is_control() || c == '@' || c == '#')
    {
        return Err(CatalogError::BadRef(format!("'{p}' is not a catalog path")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Pin and policy
// ---------------------------------------------------------------------------

/// The root playbook's hot-reload policy: `metadata.catalog.hot_reload` globs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinPolicy {
    #[serde(default)]
    pub hot_reload: Vec<String>,
}

impl PinPolicy {
    /// Read the policy from the playbook's JSON value. Anything malformed is
    /// ignored entry by entry: a typo can only make the policy narrower.
    pub fn from_playbook(v: &Value) -> Self {
        let hot_reload = v
            .pointer("/metadata/catalog/hot_reload")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty() && s.len() <= 512)
                    .take(64)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        PinPolicy { hot_reload }
    }

    pub fn allows(&self, path: &str) -> bool {
        self.hot_reload.iter().any(|g| glob_match(g, path))
    }
}

/// `*` matches any run of characters, including `/`. Nothing else is special.
pub fn glob_match(pattern: &str, s: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == s;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !s.starts_with(first) || s.len() < first.len() + last.len() || !s.ends_with(last) {
        return false;
    }
    let mut rest = &s[first.len()..s.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// Why a resolution produced the row it did. Stored on every pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Exact,
    Digest,
    Pinned,
    Latest,
    HotReload,
    Import,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Exact => "exact",
            Reason::Digest => "digest",
            Reason::Pinned => "pinned",
            Reason::Latest => "latest",
            Reason::HotReload => "hot_reload",
            Reason::Import => "import",
        }
    }
}

/// The inherited part of an execution's pin, which every resolution in the
/// tree uses: the root's watermark, the root's start time and the root's policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub root_execution_id: i64,
    /// `max(catalog_id)` when the root started.
    pub watermark: i64,
    /// Root start, ms since epoch. Versions archived before it are invisible.
    pub pinned_at_ms: i64,
    #[serde(default)]
    pub policy: PinPolicy,
}

/// A catalog row as the resolver sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub catalog_id: i64,
    pub path: String,
    pub version: i32,
    pub digest: String,
}

/// The one store query a resolution needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "lookup", rename_all = "snake_case")]
pub enum Lookup {
    /// `path` at exactly `version`, archived or not (an exact ask is honoured).
    Exact { path: String, version: i32 },
    /// The highest-version row with this body; if `path` is given, under that name.
    Digest {
        digest: String,
        path: Option<String>,
    },
    /// Highest version of `path` with `catalog_id <= watermark`, excluding rows
    /// archived before `pinned_at_ms`.
    Pinned {
        path: String,
        watermark: i64,
        pinned_at_ms: i64,
    },
    /// Highest non-archived version of `path` now.
    Latest { path: String },
    /// Not a catalog lookup: fetch from a source (Phase 2).
    Source {
        scheme: String,
        uri: String,
        expect: Option<String>,
    },
}

/// What a resolution yields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    pub entry: Entry,
    pub reason: Reason,
}

/// Plan the lookup for `r` inside an execution tree pinned by `pin`.
///
/// `hot_reload_enabled` is the server flag (`NOETL_CATALOG_HOT_RELOAD`).
pub fn plan(
    r: &PlaybookRef,
    pin: Option<&Pin>,
    hot_reload_enabled: bool,
) -> Result<(Lookup, Reason), CatalogError> {
    Ok(match r {
        PlaybookRef::Digest { digest } => (
            Lookup::Digest {
                digest: digest.clone(),
                path: None,
            },
            Reason::Digest,
        ),
        PlaybookRef::Source {
            scheme,
            uri,
            expect,
        } => (
            Lookup::Source {
                scheme: scheme.clone(),
                uri: uri.clone(),
                expect: expect.clone(),
            },
            Reason::Import,
        ),
        PlaybookRef::Name { path, version } => match version {
            VersionSel::Exact(v) => (
                Lookup::Exact {
                    path: path.clone(),
                    version: *v,
                },
                Reason::Exact,
            ),
            VersionSel::Digest(d) => (
                Lookup::Digest {
                    digest: d.clone(),
                    path: Some(path.clone()),
                },
                Reason::Digest,
            ),
            VersionSel::Default => match pin {
                Some(p) => (
                    Lookup::Pinned {
                        path: path.clone(),
                        watermark: p.watermark,
                        pinned_at_ms: p.pinned_at_ms,
                    },
                    Reason::Pinned,
                ),
                None => (Lookup::Latest { path: path.clone() }, Reason::Latest),
            },
            VersionSel::Latest => match pin {
                None => (Lookup::Latest { path: path.clone() }, Reason::Latest),
                Some(_) if !hot_reload_enabled => {
                    return Err(CatalogError::HotReloadRefused {
                        path: path.clone(),
                        why: "NOETL_CATALOG_HOT_RELOAD is off on this server",
                    })
                }
                Some(p) if !p.policy.allows(path) => return Err(CatalogError::HotReloadRefused {
                    path: path.clone(),
                    why: "the root playbook's metadata.catalog.hot_reload does not list this path",
                }),
                Some(_) => (Lookup::Latest { path: path.clone() }, Reason::HotReload),
            },
        },
    })
}

/// Check the row a lookup returned and produce the resolution.
pub fn finish(
    lookup: &Lookup,
    reason: Reason,
    found: Option<Entry>,
) -> Result<Resolution, CatalogError> {
    let entry = found.ok_or_else(|| CatalogError::NotFound(describe(lookup)))?;
    if let Lookup::Digest { digest, .. } = lookup {
        if &entry.digest != digest {
            return Err(CatalogError::DigestMismatch {
                expected: digest.clone(),
                actual: entry.digest,
            });
        }
    }
    Ok(Resolution { entry, reason })
}

/// Human description of a lookup, for errors and logs.
pub fn describe(l: &Lookup) -> String {
    match l {
        Lookup::Exact { path, version } => format!("{path}@{version}"),
        Lookup::Digest {
            digest,
            path: Some(p),
        } => format!("{p}@{digest}"),
        Lookup::Digest { digest, path: None } => digest.clone(),
        Lookup::Pinned {
            path, watermark, ..
        } => format!("{path} (pinned at catalog_id <= {watermark})"),
        Lookup::Latest { path } => format!("{path}@latest"),
        Lookup::Source { uri, .. } => uri.clone(),
    }
}

// ---------------------------------------------------------------------------
// Discovery keys (RFC §4.2) and imports (§4.4)
// ---------------------------------------------------------------------------

/// The three bloom keys an entry is advertised under: `p:<path>`,
/// `v:<path>@<version>`, `d:<digest>`.
pub fn advert_keys(path: &str, version: i32, digest: &str) -> [String; 3] {
    [
        format!("p:{path}"),
        format!("v:{path}@{version}"),
        format!("d:{digest}"),
    ]
}

/// The bloom key a reference is probed with, or `None` when a reference names
/// its source (it is fetched directly, never probed).
pub fn probe_key(r: &PlaybookRef) -> Option<String> {
    match r {
        PlaybookRef::Digest { digest } => Some(format!("d:{digest}")),
        PlaybookRef::Name { path, version } => Some(match version {
            VersionSel::Exact(v) => format!("v:{path}@{v}"),
            VersionSel::Digest(d) => format!("d:{d}"),
            VersionSel::Default | VersionSel::Latest => format!("p:{path}"),
        }),
        PlaybookRef::Source { .. } => None,
    }
}

/// Where a peer's playbook is imported locally: `peer/<instance-id>/<path>`, so
/// an imported copy can never shadow a local path of the same name.
pub fn import_path(instance_id: &str, path: &str) -> String {
    format!("peer/{instance_id}/{path}")
}

/// A `noetl://<instance>/<path>[@<version>]` source, split. `local` is this
/// catalog.
pub fn split_noetl_uri(uri: &str) -> Result<(String, PlaybookRef), CatalogError> {
    let rest = uri
        .strip_prefix("noetl://")
        .ok_or_else(|| CatalogError::BadRef(format!("'{uri}' is not a noetl:// URI")))?;
    let (instance, reference) = rest
        .split_once('/')
        .ok_or_else(|| CatalogError::BadRef(format!("'{uri}' names no playbook")))?;
    if instance.is_empty() {
        return Err(CatalogError::BadRef(format!("'{uri}' names no instance")));
    }
    let r = PlaybookRef::parse(reference)?;
    if matches!(r, PlaybookRef::Source { .. }) {
        return Err(CatalogError::BadRef(format!("'{uri}' nests a URI")));
    }
    Ok((instance.to_string(), r))
}

/// Verify a fetched body against the digest it must have (if any) and return
/// its digest. The digest of what was fetched is what gets pinned.
pub fn verify_fetched(content: &str, expect: Option<&str>) -> Result<String, CatalogError> {
    let actual = playbook_digest(content)?;
    match expect {
        Some(e) if e != actual => Err(CatalogError::DigestMismatch {
            expected: e.to_string(),
            actual,
        }),
        _ => Ok(actual),
    }
}

// ---------------------------------------------------------------------------
// Purity: what may be compiled to WASM (RFC §7)
// ---------------------------------------------------------------------------

/// Tool kinds a compiled playbook may contain.
///
/// - `noop`: templates in `result`/`message`.
/// - `rhai`: only when the script is literal (no template markers in `code`
///   or `args`, no `auth`) and calls none of noetl-rhai-pure's
///   `HOST_ONLY_FUNCTIONS` (http_*, timestamp*, sleep*, random_*,
///   get_gcp_token, the credential helpers) nor reaches one indirectly
///   (`eval`, `Fn`, `call`, `curry`, `import`). A compiled playbook runs it
///   with noetl-rhai-pure's pure functions only, the same implementations a
///   worker's rhai tool registers. Only with the `rhai-purity` feature (the
///   build-time scanner); without it every `rhai` step is refused.
pub const PURE_TOOL_KINDS: &[&str] = &["noop", "rhai"];

/// Why a playbook cannot be compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Impure {
    pub step: Option<String>,
    pub why: String,
}

impl fmt::Display for Impure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.step {
            Some(s) => write!(f, "step '{s}': {}", self.why),
            None => write!(f, "{}", self.why),
        }
    }
}

/// Check that every step is deterministic and does no I/O: a single
/// `noop` tool (templates in `result`/`message` are fine), no pipelines, no
/// cursor loops, no keychain, no sub-playbooks.
pub fn purity(v: &Value) -> Result<(), Impure> {
    let top = |why: &str| Impure {
        step: None,
        why: why.to_string(),
    };
    if v.get("keychain").is_some_and(|k| !k.is_null()) {
        return Err(top("a keychain means credentials, which means I/O"));
    }
    let steps = v
        .get("workflow")
        .and_then(Value::as_array)
        .ok_or_else(|| top("no workflow"))?;
    for s in steps {
        let name = s.get("step").and_then(Value::as_str).map(str::to_string);
        let bad = |why: String| Impure {
            step: name.clone(),
            why,
        };
        let tool = s.get("tool").ok_or_else(|| bad("no tool".into()))?;
        let kind = match tool {
            Value::Object(t) => t.get("kind").and_then(Value::as_str).unwrap_or(""),
            Value::Array(_) => return Err(bad("pipelines are not compiled yet (TARGET)".into())),
            _ => return Err(bad("tool is not an object".into())),
        };
        if !PURE_TOOL_KINDS.contains(&kind) {
            return Err(bad(format!(
                "tool kind '{kind}' is not pure (allowed: {PURE_TOOL_KINDS:?})"
            )));
        }
        if kind == "rhai" {
            rhai_purity(s, tool).map_err(bad)?;
        }
        if s.pointer("/loop/cursor").is_some_and(|c| !c.is_null()) {
            return Err(bad("cursor loops claim rows from a store".into()));
        }
    }
    Ok(())
}

/// The template markers a literal rhai script may not contain: a worker
/// renders the tool config before running it, so a marker would make the
/// script depend on the context in a way the scanner can't see.
const TEMPLATE_MARKERS: [&str; 3] = ["{{", "{%", "{#"];

fn rhai_purity(step: &Value, tool: &Value) -> Result<(), String> {
    if step.get("auth").is_some_and(|a| !a.is_null()) || tool.get("auth").is_some_and(|a| !a.is_null()) {
        return Err("rhai with `auth` means credentials, which means I/O".into());
    }
    let code = tool
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| "rhai needs a literal `code` string".to_string())?;
    if let Some(m) = TEMPLATE_MARKERS.iter().find(|m| code.contains(**m)) {
        return Err(format!(
            "rhai `code` contains the template marker '{m}'; a compiled script must be literal (read inputs from the scope: workload, earlier steps)"
        ));
    }
    match tool.get("args") {
        None | Some(Value::Null) => {}
        Some(Value::Object(args)) => {
            for (k, v) in args {
                let lit = v.as_str().ok_or_else(|| format!("rhai arg '{k}' is not a string"))?;
                if TEMPLATE_MARKERS.iter().any(|m| lit.contains(m)) {
                    return Err(format!("rhai arg '{k}' is a template; a compiled script's args must be literal"));
                }
            }
        }
        Some(_) => return Err("rhai `args` is not a map".into()),
    }
    #[cfg(feature = "rhai-purity")]
    {
        noetl_rhai_pure::scan(code).map_err(|e| format!("rhai {e}"))
    }
    // Without the scanner a script cannot be proven pure, so it is refused.
    #[cfg(not(feature = "rhai-purity"))]
    {
        Err(RHAI_PURITY_DISABLED.into())
    }
}

/// The refusal for every `kind: rhai` step when this crate is built without
/// the `rhai-purity` feature (no build-time scanner linked).
#[cfg(not(feature = "rhai-purity"))]
const RHAI_PURITY_DISABLED: &str =
    "rhai steps are only accepted with noetl-orchestrate-core's `rhai-purity` feature (the build-time scanner)";

/// The build-time gate for a compiled playbook (`plugins/playbook-wasm`
/// `build.rs`). Returns the JSON value the module embeds.
///
/// The YAML must first pass the shared parser ([`crate::parse::parse_playbook`],
/// what the server runs at execute time), so a playbook the server would refuse
/// cannot be baked into a module. Without it, `playbook_value` turned a YAML
/// non-finite float in `next` (`when: .nan`) into JSON `null`, an unconditional
/// transition, and a target-shaped `next` map compiled and failed only when
/// the module was invoked (review r10). Then the value must be [`purity`]-clean.
///
/// The parser's warnings (unknown keys, ignored fields) are returned with the
/// value, never turned into errors, so the caller can surface them (review r14:
/// `build.rs` prints them as cargo warnings). Without them a typo such as
/// `next.arcs[].whne` compiled silently into an unconditional transition.
pub fn compile_check(yaml: &str) -> Result<CompiledPlaybook, String> {
    let parsed = crate::parse::parse_playbook_with(yaml, &crate::parse::ParseOptions::default())
        .map_err(|e| format!("it does not parse: {e}"))?;
    let value = playbook_value(yaml).map_err(|e| e.to_string())?;
    purity(&value).map_err(|e| e.to_string())?;
    Ok(CompiledPlaybook {
        value,
        warnings: parsed.warnings,
    })
}

/// What [`compile_check`] admits: the JSON value to embed, plus the shared
/// parser's warnings for the playbook.
#[derive(Debug, Clone)]
pub struct CompiledPlaybook {
    pub value: Value,
    pub warnings: Vec<crate::parse::ParseWarning>,
}

// ---------------------------------------------------------------------------
// In-memory store (tests, the CLI, the WASM runner)
// ---------------------------------------------------------------------------

/// A row with the fields the in-memory store needs to answer every [`Lookup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemRow {
    pub entry: Entry,
    pub archived_at_ms: Option<i64>,
}

/// An in-memory catalog that answers [`Lookup`]s the way the Postgres store must.
/// The server's SQL is tested against the same cases (`tests/catalog_cas_*.rs`).
#[derive(Debug, Clone, Default)]
pub struct MemoryCatalog {
    pub rows: Vec<MemRow>,
}

impl MemoryCatalog {
    pub fn lookup(&self, l: &Lookup) -> Option<Entry> {
        let best = |it: &mut dyn Iterator<Item = &MemRow>| {
            it.max_by_key(|r| (r.entry.version, r.entry.catalog_id))
                .map(|r| r.entry.clone())
        };
        match l {
            Lookup::Exact { path, version } => self
                .rows
                .iter()
                .find(|r| &r.entry.path == path && r.entry.version == *version)
                .map(|r| r.entry.clone()),
            Lookup::Digest { digest, path } => best(&mut self.rows.iter().filter(|r| {
                &r.entry.digest == digest && path.as_ref().is_none_or(|p| &r.entry.path == p)
            })),
            Lookup::Pinned {
                path,
                watermark,
                pinned_at_ms,
            } => best(&mut self.rows.iter().filter(|r| {
                &r.entry.path == path
                    && r.entry.catalog_id <= *watermark
                    && r.archived_at_ms.is_none_or(|a| a > *pinned_at_ms)
            })),
            Lookup::Latest { path } => best(
                &mut self
                    .rows
                    .iter()
                    .filter(|r| &r.entry.path == path && r.archived_at_ms.is_none()),
            ),
            Lookup::Source { .. } => None,
        }
    }

    /// Plan, look up, finish.
    pub fn resolve(
        &self,
        r: &PlaybookRef,
        pin: Option<&Pin>,
        hot_reload: bool,
    ) -> Result<Resolution, CatalogError> {
        let (l, reason) = plan(r, pin, hot_reload)?;
        finish(&l, reason, self.lookup(&l))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PB: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: a\n  path: a/b\nworkflow:\n  - step: start\n    tool: {kind: noop}\n";

    fn d(n: u8) -> String {
        format!("sha256:{}", format!("{n:02x}").repeat(32))
    }

    fn row(id: i64, path: &str, v: i32, digest: &str, archived: Option<i64>) -> MemRow {
        MemRow {
            entry: Entry {
                catalog_id: id,
                path: path.into(),
                version: v,
                digest: digest.into(),
            },
            archived_at_ms: archived,
        }
    }

    fn pin(watermark: i64, hot: &[&str]) -> Pin {
        Pin {
            root_execution_id: 1,
            watermark,
            pinned_at_ms: 1_000,
            policy: PinPolicy {
                hot_reload: hot.iter().map(|s| s.to_string()).collect(),
            },
        }
    }

    #[test]
    fn digest_ignores_formatting_and_comments_but_not_values() {
        let reformatted = "# a comment\nkind: Playbook\napiVersion: 'noetl.io/v2'\nworkflow:\n- tool: {kind: noop}\n  step: start\nmetadata: {path: a/b, name: a}\n";
        assert_eq!(
            playbook_digest(PB).unwrap(),
            playbook_digest(reformatted).unwrap()
        );
        let changed = PB.replace("noop", "rhai");
        assert_ne!(
            playbook_digest(PB).unwrap(),
            playbook_digest(&changed).unwrap()
        );
        assert!(is_digest(&playbook_digest(PB).unwrap()));
    }

    #[test]
    fn digest_is_the_dsl_digest_of_the_json_value() {
        let v = playbook_value(PB).unwrap();
        assert_eq!(playbook_digest(PB).unwrap(), crate::dsl::digest(&v));
    }

    #[test]
    fn digest_refuses_yaml_with_no_json_form() {
        assert!(matches!(
            playbook_digest("? [1, 2]\n: x\n"),
            Err(CatalogError::BadContent(_))
        ));
        assert!(matches!(
            playbook_digest("a: !custom 1\n"),
            Err(CatalogError::BadContent(_))
        ));
        assert!(matches!(
            playbook_digest("a: [\n"),
            Err(CatalogError::BadContent(_))
        ));
    }

    #[test]
    fn refs_parse_every_documented_form() {
        use PlaybookRef as R;
        assert_eq!(
            R::parse("a/b").unwrap(),
            R::Name {
                path: "a/b".into(),
                version: VersionSel::Default
            }
        );
        assert_eq!(
            R::parse("a/b@3").unwrap(),
            R::Name {
                path: "a/b".into(),
                version: VersionSel::Exact(3)
            }
        );
        assert_eq!(
            R::parse("a/b@latest").unwrap(),
            R::Name {
                path: "a/b".into(),
                version: VersionSel::Latest
            }
        );
        assert_eq!(
            R::parse(&format!("a/b@{}", d(1))).unwrap(),
            R::Name {
                path: "a/b".into(),
                version: VersionSel::Digest(d(1))
            }
        );
        assert_eq!(R::parse(&d(2)).unwrap(), R::Digest { digest: d(2) });
        assert_eq!(
            R::parse(&format!("gs://bkt/pb/a.yaml#{}", d(3))).unwrap(),
            R::Source {
                scheme: "gs".into(),
                uri: "gs://bkt/pb/a.yaml".into(),
                expect: Some(d(3))
            }
        );
        assert_eq!(
            R::parse("noetl://ni-0123456789abcdef0123456789abcdef/a/b@2").unwrap(),
            R::Source {
                scheme: "noetl".into(),
                uri: "noetl://ni-0123456789abcdef0123456789abcdef/a/b@2".into(),
                expect: None
            }
        );
        for s in [
            "s3://b/k",
            "az://c/k",
            "minio+http://host:9000/b/k",
            "https://h/p.yaml",
            "db://pg_alias/s.t?path=a",
            "ehdb://catalog/42",
            "file:///tmp/a.yaml",
        ] {
            assert!(matches!(R::parse(s), Ok(R::Source { .. })), "{s}");
        }
    }

    #[test]
    fn refs_refuse_malformed_and_credentialed_input() {
        for s in [
            "",
            "a/b@0",
            "a/b@-1",
            "a/b@x",
            "sha256:abc",
            "ftp://h/x",
            "s3://user:pw@b/k",
            "/abs/path",
            "a/../b",
            "gs://",
            "https://h/p#sha256:zz",
        ] {
            assert!(PlaybookRef::parse(s).is_err(), "{s} should be refused");
        }
    }

    #[test]
    fn from_request_accepts_a_reference_in_path_but_not_twice() {
        use PlaybookRef as R;
        assert_eq!(
            R::from_request("a@latest", None, None).unwrap(),
            R::Name {
                path: "a".into(),
                version: VersionSel::Latest
            }
        );
        assert_eq!(
            R::from_request("a@3", Some(&Value::Null), None).unwrap(),
            R::Name {
                path: "a".into(),
                version: VersionSel::Exact(3)
            }
        );
        assert_eq!(
            R::from_request(&d(9), None, None).unwrap(),
            R::Digest { digest: d(9) }
        );
        assert!(R::from_request("a@3", Some(&json!(4)), None).is_err());
        assert!(R::from_request("a@3", None, Some(&d(1))).is_err());
        assert_eq!(
            R::from_request("a", Some(&json!(4)), None).unwrap(),
            R::Name {
                path: "a".into(),
                version: VersionSel::Exact(4)
            }
        );
    }

    #[test]
    fn from_fields_honours_version_and_digest() {
        use PlaybookRef as R;
        assert_eq!(
            R::from_fields("a", Some(&json!(2)), None).unwrap(),
            R::Name {
                path: "a".into(),
                version: VersionSel::Exact(2)
            }
        );
        assert_eq!(
            R::from_fields("a", Some(&json!("2")), None).unwrap(),
            R::Name {
                path: "a".into(),
                version: VersionSel::Exact(2)
            }
        );
        assert_eq!(
            R::from_fields("a", Some(&json!("latest")), None).unwrap(),
            R::Name {
                path: "a".into(),
                version: VersionSel::Latest
            }
        );
        assert_eq!(
            R::from_fields("a", None, Some(&d(4))).unwrap(),
            R::Name {
                path: "a".into(),
                version: VersionSel::Digest(d(4))
            }
        );
        assert_eq!(
            R::from_fields("a", Some(&Value::Null), None).unwrap(),
            R::Name {
                path: "a".into(),
                version: VersionSel::Default
            }
        );
        assert!(R::from_fields("a", Some(&json!(0)), None).is_err());
        assert!(R::from_fields("a", Some(&json!(true)), None).is_err());
        assert!(R::from_fields("a", None, Some("sha256:nope")).is_err());
    }

    fn store() -> MemoryCatalog {
        MemoryCatalog {
            rows: vec![
                row(100, "child", 1, &d(1), None),
                row(200, "child", 2, &d(2), None),
                // registered after the root started (watermark 250):
                row(300, "child", 3, &d(3), None),
                row(110, "gone", 1, &d(5), Some(500)), // archived before the pin (1000)
                row(120, "late", 1, &d(6), Some(2_000)), // archived after the pin
                row(130, "alias", 1, &d(2), None),     // same body as child@2
            ],
        }
    }

    #[test]
    fn a_pinned_child_does_not_see_versions_registered_after_the_root_started() {
        let s = store();
        let r = s
            .resolve(
                &PlaybookRef::parse("child").unwrap(),
                Some(&pin(250, &[])),
                false,
            )
            .unwrap();
        assert_eq!((r.entry.version, r.reason), (2, Reason::Pinned));
        let unpinned = s
            .resolve(&PlaybookRef::parse("child").unwrap(), None, false)
            .unwrap();
        assert_eq!(
            (unpinned.entry.version, unpinned.reason),
            (3, Reason::Latest)
        );
    }

    #[test]
    fn archive_never_breaks_a_running_execution_but_hides_rows_archived_before_it() {
        let s = store();
        assert!(matches!(
            s.resolve(
                &PlaybookRef::parse("gone").unwrap(),
                Some(&pin(250, &[])),
                false
            ),
            Err(CatalogError::NotFound(_))
        ));
        assert_eq!(
            s.resolve(
                &PlaybookRef::parse("late").unwrap(),
                Some(&pin(250, &[])),
                false
            )
            .unwrap()
            .entry
            .version,
            1
        );
        // Unpinned, both are archived now.
        assert!(s
            .resolve(&PlaybookRef::parse("late").unwrap(), None, false)
            .is_err());
    }

    #[test]
    fn exact_and_digest_requests_win_over_the_pin() {
        let s = store();
        let p = pin(250, &[]);
        let r = s
            .resolve(&PlaybookRef::parse("child@3").unwrap(), Some(&p), false)
            .unwrap();
        assert_eq!((r.entry.version, r.reason), (3, Reason::Exact));
        let r = s
            .resolve(&PlaybookRef::parse(&d(3)).unwrap(), Some(&p), false)
            .unwrap();
        assert_eq!((r.entry.catalog_id, r.reason), (300, Reason::Digest));
        let named = s
            .resolve(
                &PlaybookRef::parse(&format!("alias@{}", d(2))).unwrap(),
                Some(&p),
                false,
            )
            .unwrap();
        assert_eq!(named.entry.catalog_id, 130);
        assert!(s
            .resolve(
                &PlaybookRef::parse(&format!("alias@{}", d(1))).unwrap(),
                Some(&p),
                false
            )
            .is_err());
    }

    #[test]
    fn latest_inside_a_pinned_tree_needs_all_three_controls() {
        let s = store();
        let r = PlaybookRef::parse("child@latest").unwrap();
        // 1. flag off
        assert!(matches!(
            s.resolve(&r, Some(&pin(250, &["child"])), false),
            Err(CatalogError::HotReloadRefused { .. })
        ));
        // 2. flag on, policy does not list it
        assert!(matches!(
            s.resolve(&r, Some(&pin(250, &["other/*"])), true),
            Err(CatalogError::HotReloadRefused { .. })
        ));
        // 3. all three
        let ok = s.resolve(&r, Some(&pin(250, &["chi*"])), true).unwrap();
        assert_eq!((ok.entry.version, ok.reason), (3, Reason::HotReload));
        // Without `@latest` the policy alone changes nothing.
        let pinned = s
            .resolve(
                &PlaybookRef::parse("child").unwrap(),
                Some(&pin(250, &["child"])),
                true,
            )
            .unwrap();
        assert_eq!(pinned.entry.version, 2);
        // A root execution asking @latest is plain latest.
        assert_eq!(s.resolve(&r, None, false).unwrap().reason, Reason::Latest);
    }

    #[test]
    fn policy_reads_globs_from_metadata_and_ignores_junk() {
        let v = json!({"metadata": {"catalog": {"hot_reload": ["ops/*", 7, "", "x/y"]}}});
        let p = PinPolicy::from_playbook(&v);
        assert_eq!(p.hot_reload, vec!["ops/*", "x/y"]);
        assert!(p.allows("ops/a/b") && p.allows("x/y") && !p.allows("x/y/z"));
        assert_eq!(
            PinPolicy::from_playbook(&json!({"metadata": {}})),
            PinPolicy::default()
        );
    }

    #[test]
    fn advert_and_probe_keys_agree() {
        let keys = advert_keys("a/b", 3, &d(1));
        let probe = |s: &str| probe_key(&PlaybookRef::parse(s).unwrap()).unwrap();
        assert!(keys.contains(&probe("a/b")));
        assert!(keys.contains(&probe("a/b@latest")));
        assert!(keys.contains(&probe("a/b@3")));
        assert!(keys.contains(&probe(&d(1))));
        assert!(keys.contains(&probe(&format!("x/y@{}", d(1)))));
        assert!(!keys.contains(&probe("a/b@4")));
        assert_eq!(probe_key(&PlaybookRef::parse("gs://b/k").unwrap()), None);
    }

    #[test]
    fn noetl_uris_split_into_instance_and_reference() {
        let (i, r) = split_noetl_uri("noetl://ni-abc/a/b@2").unwrap();
        assert_eq!(
            (i.as_str(), r),
            (
                "ni-abc",
                PlaybookRef::Name {
                    path: "a/b".into(),
                    version: VersionSel::Exact(2)
                }
            )
        );
        let (_, r) = split_noetl_uri(&format!("noetl://local/{}", d(2))).unwrap();
        assert_eq!(r, PlaybookRef::Digest { digest: d(2) });
        assert!(split_noetl_uri("noetl:///a").is_err());
        assert!(split_noetl_uri("noetl://ni-x").is_err());
        assert!(split_noetl_uri("noetl://ni-x/gs://b/k").is_err());
        assert_eq!(import_path("ni-x", "a/b"), "peer/ni-x/a/b");
    }

    #[test]
    fn fetched_bodies_are_verified() {
        let good = playbook_digest(PB).unwrap();
        assert_eq!(verify_fetched(PB, Some(&good)).unwrap(), good);
        assert_eq!(verify_fetched(PB, None).unwrap(), good);
        assert!(matches!(
            verify_fetched(PB, Some(&d(7))),
            Err(CatalogError::DigestMismatch { .. })
        ));
    }

    #[test]
    fn purity_admits_noop_graphs_and_names_what_is_not() {
        let ok = playbook_value(PB).unwrap();
        assert_eq!(purity(&ok), Ok(()));
        let looped = playbook_value("workflow:\n  - step: s\n    loop: {in: '{{ workload.xs }}', iterator: x}\n    tool: {kind: noop}\n").unwrap();
        assert_eq!(purity(&looped), Ok(()));
        let rhai = playbook_value("workflow:\n  - step: r\n    tool:\n      kind: rhai\n      code: |\n        // http_get() in a comment is fine\n        let m = parse_json(\"{}\");\n        log(to_json(m)); sha256_hex(\"x\") + if contains_any(\"a\", [\"a\"]) { \"y\" } else { \"n\" }\n").unwrap();
        assert_eq!(purity(&rhai), Ok(()));
        for (yaml, step, needle) in [
            ("workflow:\n  - step: a\n    tool: {kind: noop}\n  - step: b\n    tool: {kind: http, url: x}\n", Some("b"), "http"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai, code: 'http_get(\"u\")'}\n", Some("r"), "http_get"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai, code: 'let t = timestamp_ms(); t'}\n", Some("r"), "timestamp_ms"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai, code: 'sleep(1)'}\n", Some("r"), "sleep"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai, code: 'random_token(8)'}\n", Some("r"), "random_token"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai, code: 'eval(\"1\")'}\n", Some("r"), "eval"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai, code: '{{ workload.x }}'}\n", Some("r"), "template marker"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai, code: 'x', args: {x: '{{ workload.x }}'}}\n", Some("r"), "literal"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai, code: '1', auth: k}\n", Some("r"), "auth"),
            ("workflow:\n  - step: r\n    tool: {kind: rhai}\n", Some("r"), "code"),
            ("workflow:\n  - step: p\n    tool: {kind: playbook, path: x}\n", Some("p"), "playbook"),
            ("workflow:\n  - step: c\n    loop: {cursor: {kind: postgres}, iterator: r}\n    tool: {kind: noop}\n", Some("c"), "cursor"),
            ("workflow:\n  - step: t\n    tool: [{a: {kind: noop}}]\n", Some("t"), "pipeline"),
            ("keychain: [{name: k}]\nworkflow: []\n", None, "keychain"),
        ] {
            let e = purity(&playbook_value(yaml).unwrap()).unwrap_err();
            assert_eq!(e.step.as_deref(), step, "{yaml}");
            assert!(e.why.contains(needle), "{yaml}: {e}");
        }
    }

    #[test]
    fn glob_semantics() {
        assert!(glob_match("a/*", "a/b/c"));
        assert!(glob_match("*", ""));
        assert!(glob_match("a*b*c", "aXbYc"));
        assert!(!glob_match("a*b*c", "aXcYb"));
        assert!(!glob_match("ab*ba", "aba"));
        assert!(glob_match("exact", "exact") && !glob_match("exact", "exactly"));
    }

    #[test]
    fn source_lookups_are_never_answered_by_the_catalog() {
        let r = PlaybookRef::parse("gs://b/k.yaml").unwrap();
        let (l, reason) = plan(&r, None, false).unwrap();
        assert_eq!(reason, Reason::Import);
        assert!(store().lookup(&l).is_none());
    }

    /// Review r10: the compiled-playbook gate runs the shared parser before
    /// embedding, so what the server refuses cannot become a module. Uses
    /// copies of the plugin's example playbooks (the files its CI builds) kept
    /// inside this crate, so the test also runs from the packaged crate
    /// (review r12); `compile_check_fixtures_match_the_plugin_examples` keeps
    /// the copies in sync while the plugin is next to it.
    #[test]
    fn compile_check_runs_the_shared_parser_then_purity() {
        let read = |f: &str| {
            std::fs::read_to_string(format!("{COMPILE_CHECK_FIXTURES}/{f}"))
                .unwrap_or_else(|e| panic!("{f}: {e}"))
        };
        for ok in ["sum.yaml", "sum_v2.yaml", "pure_rhai.yaml"] {
            let yaml = read(ok);
            let c = compile_check(&yaml).unwrap_or_else(|e| panic!("{ok}: {e}"));
            assert_eq!(
                c.value,
                playbook_value(&yaml).unwrap(),
                "{ok}: embeds the same value"
            );
            assert!(c.warnings.is_empty(), "{ok}: {:#?}", c.warnings);
        }
        let err = compile_check(&read("nonfinite.yaml")).unwrap_err();
        assert!(
            err.contains("does not parse") && err.contains(".nan"),
            "{err}"
        );
        let err = compile_check(&read("target_shaped.yaml")).unwrap_err();
        assert!(
            err.contains("does not parse") && err.contains("but no `arcs`"),
            "{err}"
        );
        let err = compile_check(&read("impure.yaml")).unwrap_err();
        assert!(
            err.contains("step 'fetch'") && err.contains("not pure"),
            "{err}"
        );
        let err = compile_check(&read("impure_rhai.yaml")).unwrap_err();
        assert!(err.contains("http_get"), "{err}");
        // Inline: a parse-clean pure playbook passes; an unknown step does not.
        compile_check(PB).expect("pure and valid");
        let dangling = format!("{PB}    next: nowhere\n");
        let err = compile_check(&dangling).unwrap_err();
        assert!(err.contains("unknown step 'nowhere'"), "{err}");
    }

    /// The rhai tests here need the scanner. `rhai-purity` is not a default
    /// feature, so the self dev-dependency in Cargo.toml turns it on for this
    /// crate's tests; this pins that it is on (otherwise every rhai step would
    /// be refused and the tests above would fail for the wrong reason). The
    /// behaviour WITHOUT the feature cannot be observed from this crate's own
    /// tests (the dev-dep always unifies it in); plugins/orchestrate, which
    /// depends on the core without it, pins it in
    /// `tests/rhai_without_scanner.rs`.
    #[test]
    fn tests_run_with_the_rhai_purity_feature() {
        const { assert!(cfg!(feature = "rhai-purity")) }
    }

    /// Codex r6 P1: noetl-rhai-pure 0.1.0 does not lex Rhai raw strings, so
    /// `let s = #"a" b"#; sleep(30)` bypasses the purity scan. Fixed in 0.1.1,
    /// which this crate now pins.
    #[test]
    fn compile_check_refuses_a_raw_string_that_hides_sleep() {
        let yaml = concat!(
            "apiVersion: noetl.io/v2\nkind: Playbook\n",
            "metadata: { name: raw, path: compiled/raw }\n",
            "workflow:\n  - step: start\n    tool:\n      kind: rhai\n",
            "      code: |\n        let s = #\"a\" b\"#; sleep(30)\n",
        );
        let err = compile_check(yaml).unwrap_err();
        assert!(err.contains("sleep"), "{err}");
    }

    /// Review r14: a playbook the parser accepts with warnings still compiles,
    /// and the warnings come back with it. A control-flow typo (`whne` for
    /// `when`) on a router arc is dropped by the decoder, so the arc becomes
    /// unconditional; the admission path must keep the `unknown_key` warning.
    #[test]
    fn compile_check_returns_parser_warnings() {
        let yaml = format!(
            "{PB}    next:\n      arcs:\n        - step: end\n          whne: \"{{{{ false }}}}\"\n  \
             - step: end\n    tool: {{kind: noop}}\n"
        );
        let c = compile_check(&yaml).expect("warnings never fail the compile check");
        assert_eq!(c.value, playbook_value(&yaml).unwrap());
        let got: Vec<_> = c
            .warnings
            .iter()
            .map(|w| (w.rule, w.path.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![(
                crate::parse::RULE_UNKNOWN_KEY,
                "workflow[0].next.arcs[0].whne"
            )]
        );
        // Same verdict and warnings as the server's warnings path.
        let server =
            crate::parse::parse_playbook_with(&yaml, &crate::parse::ParseOptions::default())
                .unwrap()
                .warnings;
        assert_eq!(server, c.warnings);
    }

    /// Fixtures for the compile check, inside the crate (packaged with it).
    const COMPILE_CHECK_FIXTURES: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/compile_check");

    /// In the repository, the fixtures are byte-for-byte copies of
    /// `plugins/playbook-wasm/examples` (the playbooks the plugin's CI builds
    /// and refuses). The plugin is not part of the packaged crate, so outside
    /// the repository there is nothing to compare and the test passes.
    #[test]
    fn compile_check_fixtures_match_the_plugin_examples() {
        let plugin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../plugins/playbook-wasm/examples");
        if !plugin.is_dir() {
            return;
        }
        let names = |dir: &std::path::Path| {
            let mut v: Vec<String> = std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".yaml"))
                .collect();
            v.sort();
            v
        };
        let ours = std::path::Path::new(COMPILE_CHECK_FIXTURES);
        assert_eq!(names(ours), names(&plugin));
        for n in names(ours) {
            assert_eq!(
                std::fs::read(ours.join(&n)).unwrap(),
                std::fs::read(plugin.join(&n)).unwrap(),
                "tests/fixtures/compile_check/{n} differs from plugins/playbook-wasm/examples/{n}"
            );
        }
    }
}
