//! Catalog service for managing playbooks and resources.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};

use crate::db::models::{
    CatalogDeleteRequest, CatalogDeleteResponse, CatalogEntries, CatalogEntriesRequest,
    CatalogEntry, CatalogEntryRequest, CatalogEntryResponse, CatalogRegisterRequest,
    CatalogRegisterResponse, DeletedCatalogEntry,
};
use crate::db::queries::catalog as queries;
use crate::db::DbPool;
use crate::error::{AppError, AppResult};

/// Validate a listing request into query options — noetl/server#436.
///
/// Mirrors `services::execution::resolve_paging`'s validation posture (reject
/// negatives with a message naming the offender) but deliberately NOT its
/// default page size. See `CatalogEntries::total`: entry sizes here are uneven
/// enough that a row cap does not bound the response, while a default page
/// would silently truncate callers that legitimately list the whole catalog.
pub fn resolve_catalog_paging(
    request: &CatalogEntriesRequest,
) -> Result<queries::CatalogListOptions, String> {
    if let Some(l) = request.limit {
        if l < 0 {
            return Err(format!("limit must be >= 0 (got {l})"));
        }
    }
    if let Some(o) = request.offset {
        if o < 0 {
            return Err(format!("offset must be >= 0 (got {o})"));
        }
    }
    Ok(queries::CatalogListOptions {
        latest_only: request.latest_only,
        include_content: request.include_content,
        limit: request.limit,
        offset: request.offset.unwrap_or(0),
    })
}

/// Service for catalog operations.
#[derive(Clone)]
pub struct CatalogService {
    pool: DbPool,
}

impl CatalogService {
    /// Create a new catalog service.
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// Register a new resource in the catalog.
    pub async fn register(
        &self,
        request: CatalogRegisterRequest,
    ) -> AppResult<CatalogRegisterResponse> {
        // Decode content if base64 encoded
        let content = self.decode_content(&request.content)?;

        // Every pre-insert check lives in `registration_identity` +
        // `registration_checks`, shared with the DSL validator
        // (`POST /api/dsl/validate`, ai-meta RFC dsl-knowledge-base Phase 2), so
        // "validate says it registers" and "it registers" cannot disagree: they are
        // the same function, not two copies of it.
        let (yaml, path, kind) = registration_identity(&content, &request.resource_type)?;
        registration_checks(&yaml, &kind)?;
        let _ = warn_inert_tool_eval(&path, &kind, &yaml);
        // `registration_identity` already proved `metadata` exists.
        let metadata = yaml
            .get("metadata")
            .ok_or_else(|| AppError::Validation("Missing 'metadata' section".to_string()))?;

        // Phase 2 shadow: what WOULD the full parser say? Never rejects, never
        // fails the request; counts outcomes. Off unless
        // NOETL_CATALOG_PARSE_ON_REGISTER=shadow.
        parse_on_register(&path, &kind, &content);

        // Content addressing (noetl/ai-meta#548). Off unless NOETL_CATALOG_CAS=true
        // AND its tables were found at boot. The digest is computed before the
        // insert, so a body with no JSON form is refused rather than stored with
        // no identity.
        let cas = crate::services::catalog_cas::ready();
        let digest = if cas {
            Some(
                noetl_orchestrate_core::catalog::playbook_digest(&content)
                    .map_err(|e| AppError::Validation(e.to_string()))?,
            )
        } else {
            None
        };
        let declared_source = match (&request.source, &digest) {
            (Some(s), Some(d)) => Some(crate::services::catalog_cas::check_declared_source(s, d)?),
            _ => None,
        };
        // RFC §3.2 rule 2: the same body as this path's latest version makes no
        // new version. An older version's body does — that is a real roll-back.
        if let Some(d) = &digest {
            if let Some((row, latest)) =
                crate::services::catalog_cas::latest_with_digest(&self.pool, &path).await?
            {
                if &latest == d {
                    if let Some(uri) = &declared_source {
                        crate::services::catalog_cas::add_source(
                            &self.pool, d, uri, "declared", false,
                        )
                        .await?;
                    }
                    return Ok(CatalogRegisterResponse {
                        status: "success".to_string(),
                        message: format!(
                            "Resource '{}' version '{}' unchanged (same content digest).",
                            path, row.version
                        ),
                        path,
                        version: row.version,
                        catalog_id: row.catalog_id.to_string(),
                        kind,
                        digest: digest.clone(),
                        deduplicated: Some(true),
                    });
                }
            }
        }

        // Get next version
        let version = queries::get_next_version(&self.pool, &path).await?;

        // Extract optional fields
        let payload = yaml
            .get("workload")
            .map(|v| serde_json::to_value(v).unwrap_or(serde_json::Value::Null));
        let layout = yaml
            .get("workflow")
            .map(|v| serde_json::to_value(v).unwrap_or(serde_json::Value::Null));
        let meta = metadata
            .get("labels")
            .map(|v| serde_json::to_value(v).unwrap_or(serde_json::Value::Null));

        // Insert into database
        let catalog_id = queries::insert_catalog_entry(
            &self.pool,
            &path,
            &kind,
            version,
            &content,
            layout.as_ref(),
            payload.as_ref(),
            meta.as_ref(),
        )
        .await?;

        // Step 2 of the catalog relation: give the catalog a LOG.
        //
        // After the INSERT, never instead of it — the row is the source every
        // read still resolves from, and this only *also* records the
        // registration so the fold can be built and compared before anything
        // depends on it.
        //
        // Returns `()` and swallows every failure: the row is already committed,
        // and failing the request now would report a failure for work that
        // succeeded — the caller would re-register and create a second version
        // of an identical playbook.
        //
        // No-op unless `NOETL_CATALOG_LOG=shadow`.
        crate::handlers::catalog_log::record_registration(
            catalog_id, &path, &kind, version, &content,
        )
        .await;

        // The row is committed; a failure to index it must not fail the request
        // (the caller would re-register). `digest_for` fills the index lazily.
        if let Some(d) = &digest {
            if let Err(e) = crate::services::catalog_cas::record_registered(
                &self.pool,
                catalog_id,
                &path,
                version,
                &content,
                d,
                declared_source.as_deref(),
            )
            .await
            {
                tracing::warn!(catalog_id, error = %e, "catalog CAS index write failed after insert; will fill lazily");
            }
        }

        Ok(CatalogRegisterResponse {
            status: "success".to_string(),
            message: format!("Resource '{}' version '{}' registered.", path, version),
            path,
            version,
            catalog_id: catalog_id.to_string(),
            kind,
            deduplicated: digest.as_ref().map(|_| false),
            digest,
        })
    }

    /// List catalog entries.
    /// Delete catalog entries for a path (noetl/ai-meta#237).
    ///
    /// Routed through the service like every other catalog mutation so the
    /// data-access boundary holds: `noetl.catalog` is server-owned, and the
    /// only supported way to remove a row is this API. Before it existed the
    /// alternative was a raw `DELETE FROM noetl.catalog`, which bypasses the
    /// boundary and leaves no audit trail.
    ///
    /// `version: None` removes every version of the path.
    ///
    /// Returns what was removed rather than a bare count: `noetl.catalog` is
    /// not event-sourced and has no replay, so the response is the only record
    /// of what a delete actually took.
    pub async fn delete(&self, request: CatalogDeleteRequest) -> AppResult<CatalogDeleteResponse> {
        let path = request.path.trim().to_string();
        if path.is_empty() {
            return Err(AppError::Validation(
                "catalog delete requires a non-empty 'path'".to_string(),
            ));
        }

        let removed =
            match queries::delete_catalog_entries(&self.pool, &path, request.version).await {
                Ok(rows) => rows,
                // Postgres 23503 = foreign_key_violation. `noetl.event` carries an FK
                // onto `noetl.catalog`, so any entry that has ever been EXECUTED is
                // pinned by its event rows — and `noetl.event` is append-only, so
                // those rows are never removed to release it.
                //
                // That is a legitimate, expected outcome of a well-formed request,
                // not a server fault: 409, naming the constraint, rather than a bare
                // 500 that tells the caller nothing about why.
                Err(AppError::Database(sqlx::Error::Database(db)))
                    if db.code().as_deref() == Some("23503") =>
                {
                    // noetl/ai-meta#237 — the entry has execution history, so a hard
                    // delete is impossible by construction. SOFT-delete instead:
                    // mark it archived, which retires it (it stops resolving by
                    // path and drops out of `list`) while destroying nothing and
                    // leaving the event FK intact.
                    //
                    // Falling back rather than erroring is the point of this
                    // endpoint: the caller asked for the entry to go away, and it
                    // does — reversibly, via `restore`.
                    let archived =
                        match queries::archive_catalog_entries(&self.pool, &path, request.version)
                            .await
                        {
                            Ok(rows) => rows,
                            // 42703 = undefined_column. The `archived_at` column could not
                            // be added at startup because the server's role does not own
                            // `noetl.catalog` (it is owned by a different role in every
                            // deployment checked). Say so precisely — the alternative is a
                            // 500 that looks like a server fault when it is a one-line
                            // operator action.
                            Err(AppError::Database(sqlx::Error::Database(d)))
                                if d.code().as_deref() == Some("42703") =>
                            {
                                crate::metrics::record_catalog_delete("archive_unavailable");
                                return Err(AppError::Conflict(format!(
                                    "Catalog entry '{path}' has execution history so it cannot be \
                             hard-deleted, and soft delete is unavailable: the \
                             noetl.catalog.archived_at column does not exist. The server \
                             cannot add it because it does not own the table. An operator \
                             with ownership must run: ALTER TABLE noetl.catalog ADD COLUMN \
                             IF NOT EXISTS archived_at TIMESTAMPTZ NULL; (noetl/ai-meta#237)"
                                )));
                            }
                            Err(e) => return Err(e),
                        };
                    let entries: Vec<DeletedCatalogEntry> = archived
                        .iter()
                        .map(|(id, v)| DeletedCatalogEntry {
                            catalog_id: id.to_string(),
                            version: *v,
                        })
                        .collect();
                    crate::metrics::record_catalog_delete(if entries.is_empty() {
                        "already_archived"
                    } else {
                        "archived"
                    });
                    tracing::info!(
                        path = %path,
                        version = ?request.version,
                        constraint = ?db.constraint(),
                        archived = entries.len(),
                        "catalog entry archived (has execution history; hard delete impossible)"
                    );
                    let message = if entries.is_empty() {
                        format!(
                        "Catalog entry '{path}' has execution history and is already archived; \
                         nothing changed."
                    )
                    } else {
                        format!(
                            "Catalog entry '{path}': archived {} version(s). It has execution \
                         history, so it cannot be hard-deleted (noetl.event holds a foreign key \
                         onto noetl.catalog and the event log is append-only). It no longer \
                         resolves by path and is hidden from list; restore with \
                         POST /api/catalog/restore.",
                            entries.len()
                        )
                    };
                    return Ok(CatalogDeleteResponse {
                        status: "success".to_string(),
                        message,
                        path,
                        count: entries.len(),
                        deleted: entries,
                    });
                }
                Err(e) => return Err(e),
            };

        let deleted: Vec<DeletedCatalogEntry> = removed
            .iter()
            .map(|(id, v)| DeletedCatalogEntry {
                catalog_id: id.to_string(),
                version: *v,
            })
            .collect();

        crate::metrics::record_catalog_delete(if deleted.is_empty() {
            "no_match"
        } else {
            "deleted"
        });

        // Deliberately INFO, not debug: this is a destructive operation on a
        // table with no replay, and the log line is part of the audit trail.
        tracing::info!(
            path = %path,
            version = ?request.version,
            removed = deleted.len(),
            catalog_ids = ?deleted.iter().map(|d| d.catalog_id.as_str()).collect::<Vec<_>>(),
            "catalog delete"
        );

        let message = match (deleted.len(), request.version) {
            (0, Some(v)) => format!("No catalog entry '{path}' version {v}; nothing removed."),
            (0, None) => format!("No catalog entries for '{path}'; nothing removed."),
            (n, Some(v)) => format!("Removed catalog entry '{path}' version {v} ({n} row)."),
            (n, None) => format!("Removed {n} version(s) of catalog entry '{path}'."),
        };

        Ok(CatalogDeleteResponse {
            status: "success".to_string(),
            message,
            path,
            count: deleted.len(),
            deleted,
        })
    }

    /// Un-archive catalog entries (noetl/ai-meta#237).
    ///
    /// The reverse of the archive path, and the reason soft delete is the right
    /// resolution for #237: retirement is a plain `UPDATE`, so it destroys
    /// nothing and is undone by another `UPDATE`. Nothing else available on
    /// this table has that property.
    ///
    /// Idempotent: restoring an entry that is not archived matches nothing and
    /// reports 0.
    pub async fn restore(&self, request: CatalogDeleteRequest) -> AppResult<CatalogDeleteResponse> {
        let path = request.path.trim().to_string();
        if path.is_empty() {
            return Err(AppError::Validation(
                "catalog restore requires a non-empty 'path'".to_string(),
            ));
        }
        let rows = queries::restore_catalog_entries(&self.pool, &path, request.version).await?;
        let restored: Vec<DeletedCatalogEntry> = rows
            .iter()
            .map(|(id, v)| DeletedCatalogEntry {
                catalog_id: id.to_string(),
                version: *v,
            })
            .collect();
        crate::metrics::record_catalog_delete("restored");
        tracing::info!(
            path = %path,
            version = ?request.version,
            restored = restored.len(),
            "catalog restore"
        );
        let message = if restored.is_empty() {
            format!("No archived entries for '{path}'; nothing restored.")
        } else {
            format!(
                "Restored {} archived version(s) of '{path}'.",
                restored.len()
            )
        };
        Ok(CatalogDeleteResponse {
            status: "success".to_string(),
            message,
            path,
            count: restored.len(),
            deleted: restored,
        })
    }

    pub async fn list(&self, request: &CatalogEntriesRequest) -> AppResult<CatalogEntries> {
        let opts = resolve_catalog_paging(request).map_err(AppError::Validation)?;

        let (entries, total) = queries::list_catalog_entries(
            &self.pool,
            request.resource_type.as_deref(),
            request.include_archived,
            &opts,
        )
        .await?;

        let responses: Vec<CatalogEntryResponse> = entries.into_iter().map(|e| e.into()).collect();

        // `truncated` is derived from what was actually served, not from
        // whether a limit was passed: a `limit` larger than the catalog did not
        // truncate anything, and saying it did would send callers paging
        // through a second page that does not exist.
        let truncated = (responses.len() as i64) < total;

        Ok(CatalogEntries {
            entries: responses,
            total,
            truncated,
        })
    }

    /// Get a specific catalog resource.
    pub async fn get_resource(&self, request: CatalogEntryRequest) -> AppResult<CatalogEntry> {
        // Priority: catalog_id > path + version
        if let Some(catalog_id) = &request.catalog_id {
            let id: i64 = catalog_id
                .parse()
                .map_err(|_| AppError::Validation("Invalid catalog_id".to_string()))?;

            return queries::get_catalog_by_id(&self.pool, id)
                .await?
                .ok_or_else(|| {
                    AppError::NotFound(format!("Catalog entry '{}' not found", catalog_id))
                });
        }

        if let Some(path) = &request.path {
            // Check for specific version or "latest"
            if let Some(version_str) = &request.version {
                if version_str == "latest" {
                    return queries::get_catalog_latest(&self.pool, path)
                        .await?
                        .ok_or_else(|| {
                            AppError::NotFound(format!("Catalog entry '{}' not found", path))
                        });
                }

                let version: i16 = version_str
                    .parse()
                    .map_err(|_| AppError::Validation("Invalid version number".to_string()))?;

                return queries::get_catalog_by_path_version(&self.pool, path, version)
                    .await?
                    .ok_or_else(|| {
                        AppError::NotFound(format!(
                            "Catalog entry '{}' version {} not found",
                            path, version
                        ))
                    });
            }

            // Default to latest if no version specified
            return queries::get_catalog_latest(&self.pool, path)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("Catalog entry '{}' not found", path)));
        }

        Err(AppError::Validation(
            "Either 'catalog_id' or 'path' must be provided".to_string(),
        ))
    }

    /// Decode content that may be base64 encoded.
    fn decode_content(&self, content: &str) -> AppResult<String> {
        // Try to decode as base64 first
        if let Ok(decoded) = BASE64.decode(content) {
            if let Ok(s) = String::from_utf8(decoded) {
                return Ok(s);
            }
        }

        // Return as-is if not valid base64
        Ok(content.to_string())
    }
}

/// Parse a registration body and extract `(yaml, path, kind)` — the first half of
/// [`CatalogService::register`], verbatim, shared with the DSL validator.
pub(crate) fn registration_identity(
    content: &str,
    default_kind: &str,
) -> AppResult<(serde_yaml::Value, String, String)> {
    // Parse YAML to extract metadata
    let yaml: serde_yaml::Value = serde_yaml::from_str(content)
        .map_err(|e| AppError::Validation(format!("Invalid YAML: {}", e)))?;

    // Extract metadata
    let metadata = yaml
        .get("metadata")
        .ok_or_else(|| AppError::Validation("Missing 'metadata' section".to_string()))?;

    let path = metadata
        .get("path")
        .and_then(|v| v.as_str())
        .or_else(|| metadata.get("name").and_then(|v| v.as_str()))
        .ok_or_else(|| AppError::Validation("Missing 'path' or 'name' in metadata".to_string()))?
        .to_string();

    let kind = yaml
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or(default_kind)
        .to_lowercase();
    Ok((yaml, path, kind))
}

/// The registration-time checks, in registration order, first failure wins —
/// exactly what [`CatalogService::register`] enforces before it inserts.
pub(crate) fn registration_checks(yaml: &serde_yaml::Value, kind: &str) -> AppResult<()> {
    // A `kind: Subscription` entry is a first-class catalog type
    // (noetl/ai-meta#90 Phase 2) — it is never dispatched as a step
    // DAG, so it is validated against the source/mode/dispatch schema
    // instead of a `workflow:` block.  Reject a malformed spec at
    // registration so the continuous runtime never activates a broken
    // subscription.
    if kind == "subscription" {
        validate_subscription_spec(yaml)?;
    }

    // noetl/ai-meta#256 — reject an unknown tool kind HERE, not at execute.
    //
    // Registration used to accept literal nonsense: a probe registering
    // `totally_bogus_kind` was ACCEPTED and then failed at invocation with
    // "data did not match any variant of untagged enum ToolDefinition". So
    // registration success carried no information about whether a playbook
    // could ever run, and six live paths had been unexecutable since the day
    // they were written, with nothing saying so until somebody invoked them.
    //
    // The failure now lands on the author at registration instead of on a
    // user at invocation.
    validate_tool_kinds(yaml)?;

    // product-fix plan #8 — a tool `retry:` block is checked before the tools registry
    // starts applying it: unknown keys used to be dropped silently and replaced by
    // the defaults, and `retry:` on a child-dispatching kind would run the child twice.
    validate_tool_retry(yaml)?;

    // noetl/ai-meta#455 P5 — a catalog entry names a secret by REFERENCE; the material
    // lives in the keychain. Refuse inline material here because registration is the
    // last point at which the answer can still be "no": the catalog is EHDB-backed and
    // `noetl.event` is append-only, immutable and never purged, so a credential pasted
    // into a playbook cannot be removed afterwards — and it travels into
    // `command.issued` when the step dispatches.
    let secret_scan = crate::services::secret_material::scan(yaml);
    if !secret_scan.findings.is_empty() {
        return Err(AppError::Validation(
            crate::services::secret_material::describe(&secret_scan),
        ));
    }
    Ok(())
}

/// `NOETL_CATALOG_PARSE_ON_REGISTER` (ai-meta RFC dsl-knowledge-base Phase 2).
pub const PARSE_ON_REGISTER_ENV: &str = "NOETL_CATALOG_PARSE_ON_REGISTER";

/// How registration treats the full playbook parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseOnRegister {
    /// Today's behaviour: registration never runs `parse_playbook`.
    Off,
    /// Run it, count what it would reject, reject nothing.
    Shadow,
}

impl ParseOnRegister {
    /// Strict: exactly `shadow` arms it; anything else (including a future
    /// `enforce`, which is deliberately NOT implemented here) is `Off`.
    pub fn from_value(v: Option<&str>) -> Self {
        match v {
            Some("shadow") => ParseOnRegister::Shadow,
            _ => ParseOnRegister::Off,
        }
    }
    pub fn current() -> Self {
        static M: std::sync::OnceLock<ParseOnRegister> = std::sync::OnceLock::new();
        *M.get_or_init(|| Self::from_value(std::env::var(PARSE_ON_REGISTER_ENV).ok().as_deref()))
    }
}

/// The parser's verdict on a registration, as a stable rule id: `None` when it
/// accepts. `parse` = the document does not deserialise into the grammar;
/// `rule` = it deserialises but breaks a semantic rule (start step, unique
/// names, next targets, eval/loop checks).
pub(crate) fn parse_verdict(kind: &str, content: &str) -> Option<(&'static str, String)> {
    if kind != "playbook" {
        return None;
    }
    match crate::playbook::parser::parse_playbook(content) {
        Ok(_) => None,
        Err(AppError::Parse(m)) => Some(("playbook_parse", m)),
        Err(e) => Some(("playbook_rule", e.to_string())),
    }
}

/// Shadow-mode hook. Returns nothing and cannot fail the registration.
fn parse_on_register(path: &str, kind: &str, content: &str) {
    if ParseOnRegister::current() != ParseOnRegister::Shadow || kind != "playbook" {
        return;
    }
    match parse_verdict(kind, content) {
        None => crate::metrics::catalog_register_parse_total()
            .with_label_values(&["accepted", "none"])
            .inc(),
        Some((rule, msg)) => {
            crate::metrics::catalog_register_parse_total()
                .with_label_values(&["would_reject", rule])
                .inc();
            tracing::warn!(
                path,
                rule,
                error = %msg,
                "catalog register: parse_playbook would reject this playbook (shadow; registered anyway)"
            );
        }
    }
}

/// Paths of every `tool.eval` block in a playbook. No runtime evaluates one: the
/// server validates it and the worker ignores it, so its conditions, retries,
/// jumps and `set_vars` have no effect. The working control is a task's
/// `spec.policy.rules` inside a tool pipeline.
///
/// Reuses the shared parser's warning walk (`/api/dsl/validate` shows the same
/// finding) so registration and validation cannot disagree about where an `eval`
/// block is. Registration never rejects on it: existing playbooks that carry one
/// must keep registering.
pub(crate) fn inert_tool_eval_paths(yaml: &serde_yaml::Value, kind: &str) -> Vec<String> {
    if kind != "playbook" {
        return Vec::new();
    }
    noetl_orchestrate_core::parse::playbook_warnings(yaml)
        .into_iter()
        .filter(|w| {
            w.rule == noetl_orchestrate_core::parse::RULE_IGNORED_FIELD
                && (w.path.ends_with(".eval"))
        })
        .map(|w| w.path)
        .collect()
}

/// Log a registration-time warning for each inert `tool.eval` (see
/// [`inert_tool_eval_paths`]) and return how many it found. Advice only: the
/// registration proceeds. Called by `register` and by the peer/URI import.
pub(crate) fn warn_inert_tool_eval(path: &str, kind: &str, yaml: &serde_yaml::Value) -> usize {
    let found = inert_tool_eval_paths(yaml, kind);
    if found.is_empty() {
        return 0;
    }
    tracing::warn!(
        path,
        count = found.len(),
        eval_paths = %found.join(", "),
        "catalog register: tool.eval is never evaluated by any runtime; use spec.policy.rules in a tool pipeline (registered anyway)"
    );
    found.len()
}

/// Source backends a `kind: Subscription` may declare.
const SUBSCRIPTION_SOURCES: &[&str] = &["pubsub", "nats", "kafka", "webhook"];
/// Activation modes for a pull subscription.
const SUBSCRIPTION_ACTIVATIONS: &[&str] = &["continuous", "scheduled"];

/// Validate a `kind: Subscription` catalog entry against the RFC §4.1 schema
/// (noetl/ai-meta#90).  This is the **type-level** isolation of the
/// subscription workload class: it requires the `source` / `mode` / `dispatch`
/// shape and explicitly does **not** require a `workflow:` step DAG (a
/// subscription is activated on a runtime, never dispatched as a one-shot
/// DAG).
/// Collect every `tool.kind` in a playbook's workflow, with the step it sits on.
///
/// Walks the whole `workflow:` tree rather than only its top level, because nested
/// constructs carry steps of their own and a top-level-only scan would report a clean
/// playbook with a broken inner step. The labelled tasks inside an authored
/// `kind: task_sequence` have no `tool:` key, so [`collect_block_kinds`] descends
/// into those.
fn collect_tool_kinds(
    node: &serde_yaml::Value,
    step: Option<String>,
    out: &mut Vec<(String, String)>,
) {
    let mut blocks = Vec::new();
    collect_tool_blocks(node, step, &mut blocks);
    collect_block_kinds(blocks, out);
}

/// The kinds of the extracted tool `blocks`, including the tasks nested in a
/// `kind: task_sequence`. Shared by the workflow and workbook kind collectors.
///
/// [`collect_one_tool_blocks`] treats any item with a top-level `kind` key as flat, so
/// a pipeline item whose *label* is `kind` (`- kind: { kind: python, ... }`) arrives
/// here as the whole item, without a string kind. Its inner spec is the tool block.
fn collect_block_kinds(blocks: Vec<(String, &serde_yaml::Value)>, out: &mut Vec<(String, String)>) {
    for (label, block) in blocks {
        let labelled_kind = block
            .as_mapping()
            .filter(|m| m.len() == 1)
            .and_then(|m| m.get("kind"))
            .filter(|spec| spec.is_mapping());
        collect_nested_kinds(&label, labelled_kind.unwrap_or(block), out);
    }
}

/// Push the string `kind` of one tool block and, for a `task_sequence`, recurse into
/// its tasks, labelled `<parent>.<tool_config|tasks>.<task label>`.
///
/// Mirrors the worker's `task_sequence` parser (noetl-tools `parse_tasks`):
/// `tool_config` wins over `tasks` whenever the key is present, even if it is null or
/// not a list. Only labelled tasks (`- fetch: { kind: http, ... }`) are read; a flat
/// `{ name, kind }` entry is not a task shape the worker can run.
fn collect_nested_kinds(label: &str, block: &serde_yaml::Value, out: &mut Vec<(String, String)>) {
    let Some(kind) = block.get("kind").and_then(|v| v.as_str()) else {
        return;
    };
    out.push((label.to_string(), kind.to_string()));
    if kind != "task_sequence" {
        return;
    }
    let Some((key, serde_yaml::Value::Sequence(tasks))) = ["tool_config", "tasks"]
        .into_iter()
        .find_map(|key| block.get(key).map(|v| (key, v)))
    else {
        return;
    };
    for task in tasks.iter().filter_map(|t| t.as_mapping()) {
        if task.len() != 1 {
            continue;
        }
        for (name, spec) in task.iter().filter(|(_, spec)| spec.is_mapping()) {
            let name = name.as_str().unwrap_or("<unnamed>");
            collect_nested_kinds(&format!("{label}.{key}.{name}"), spec, out);
        }
    }
}

/// Collect every tool block (the mapping that carries `kind`, `retry`, …) in a
/// workflow tree, labelled with the step — or, for a pipeline item, the item's own
/// `name` or label key ([`collect_one_tool_blocks`]) — it belongs to. Shared by the
/// kind check and the retry check, so both start from the same blocks; only the kind
/// check then descends into `task_sequence` tasks ([`collect_block_kinds`]).
fn collect_tool_blocks<'a>(
    node: &'a serde_yaml::Value,
    step: Option<String>,
    out: &mut Vec<(String, &'a serde_yaml::Value)>,
) {
    match node {
        serde_yaml::Value::Mapping(map) => {
            let here = map
                .get(serde_yaml::Value::from("step"))
                .or_else(|| map.get(serde_yaml::Value::from("name")))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or(step);
            if let Some(tool) = map.get(serde_yaml::Value::from("tool")) {
                // ⚠ `tool:` is written BOTH ways, and only the mapping form used to be
                // read. `serde_yaml::Value::get("kind")` on a `Sequence` returns
                // `None`, and the recursion below cannot recover it either: each
                // sequence item is a `{name, kind, …}` mapping with no `tool` key of
                // its own, so the push never fired.
                //
                // Measured against the e2e fixture corpus (166 files carrying a
                // `tool:` key — the denominator): **59 files** had tool kinds the
                // walker could not see, roughly **219 of 1,178** kinds in total.
                // Hand-verified on `fixtures/playbooks/vars_test/test_vars_block.yaml`,
                // which has five list-form blocks each carrying `kind: python` and
                // from which the old walker extracted **zero**.
                //
                // The consequence was not a crash: `validate_tool_kinds` simply had
                // nothing to validate, so an unknown kind registered cleanly and
                // failed when the step ran — the precise failure noetl/ai-meta#256
                // exists to prevent. noetl/ai-meta#432.
                collect_one_tool_blocks(tool, here.clone(), out);
            }
            for (_k, v) in map {
                collect_tool_blocks(v, here.clone(), out);
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for v in seq {
                collect_tool_blocks(v, step.clone(), out);
            }
        }
        _ => {}
    }
}

/// Collect the tool block(s) of one `tool:` value, in every shape the DSL accepts
/// (`ToolDefinition` / `PipelineItem` in orchestrate-core):
///
/// - mapping form: `tool: { kind: python, ... }`;
/// - flat pipeline item: `tool: [ { name: a, kind: python, ... } ]`;
/// - nested (label-as-key) pipeline item: `tool: [ { a: { kind: python, ... } } ]`.
///
/// A pipeline item is labelled by its own name (flat `name`, or the nested key), so a
/// step with several tools says which one is wrong. Same flat-vs-nested rule as
/// `PipelineItem`'s untagged decode: an item with a top-level `kind` is flat; one
/// without is nested, and each of its values carrying a `kind` is a labelled spec.
fn collect_one_tool_blocks<'a>(
    tool: &'a serde_yaml::Value,
    here: Option<String>,
    out: &mut Vec<(String, &'a serde_yaml::Value)>,
) {
    let has_kind = |v: &serde_yaml::Value| v.get(serde_yaml::Value::from("kind")).is_some();
    let fallback = || here.clone().unwrap_or_else(|| "<unnamed>".into());
    match tool {
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                let serde_yaml::Value::Mapping(m) = item else {
                    continue;
                };
                let nested: Vec<(String, &'a serde_yaml::Value)> = if has_kind(item) {
                    Vec::new()
                } else {
                    m.iter()
                        .filter(|(_, spec)| spec.is_mapping() && has_kind(spec))
                        .map(|(label, spec)| {
                            let label = label.as_str().map(str::to_string).unwrap_or_else(fallback);
                            (label, spec)
                        })
                        .collect()
                };
                if nested.is_empty() {
                    // Flat item. Prefer its own `name`: a step with several tools
                    // would otherwise report every finding against the step name.
                    let label = item
                        .get(serde_yaml::Value::from("name"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(fallback);
                    out.push((label, item));
                } else {
                    out.extend(nested);
                }
            }
        }
        serde_yaml::Value::Mapping(_) => out.push((fallback(), tool)),
        _ => {}
    }
}

/// Collect the tool block(s) of every top-level `workbook[].tool`.
///
/// A workflow step (or pipeline item) with `kind: workbook` is replaced at execute by
/// the named workbook task's tool, so a malformed `retry:` there must be refused at
/// admission like one written on the step itself. Every task is checked, referenced
/// or not, so the check does not depend on resolving the reference.
fn collect_workbook_tool_blocks<'a>(
    yaml: &'a serde_yaml::Value,
    out: &mut Vec<(String, &'a serde_yaml::Value)>,
) {
    let Some(serde_yaml::Value::Sequence(tasks)) = yaml.get("workbook") else {
        return;
    };
    for task in tasks {
        let Some(tool) = task.get(serde_yaml::Value::from("tool")) else {
            continue;
        };
        let name = task
            .get(serde_yaml::Value::from("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("<unnamed>");
        collect_one_tool_blocks(tool, Some(format!("workbook.{name}")), out);
    }
}

/// Collect the kind of every top-level `workbook[].tool`, including tasks nested in a
/// `task_sequence` ([`collect_block_kinds`]).
///
/// A workflow step (or pipeline item) with `kind: workbook` is replaced at execute by
/// the named workbook task's tool, so a retired or unknown kind there must be refused
/// at admission like one written on the step itself. Every task is checked, referenced
/// or not, so the check does not depend on resolving the reference.
fn collect_workbook_tool_kinds(yaml: &serde_yaml::Value, out: &mut Vec<(String, String)>) {
    let mut blocks = Vec::new();
    collect_workbook_tool_blocks(yaml, &mut blocks);
    collect_block_kinds(blocks, out);
}

/// Why one authored `tool.kind` is refused at admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolKindRefusal {
    /// Not a kind at all.
    Unknown,
    /// A flag-gated kind whose flag is off; carries the flag.
    Gated(&'static str),
    /// A retired kind (no worker executes it); carries the replacement hint.
    Retired(&'static str),
}

/// One refused `tool.kind`: the step (or list-form tool name, or the dotted path of a
/// task nested in a `task_sequence`), the kind as written, why it is refused, and the
/// message shown to the author.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolKindOffender {
    pub step: String,
    pub kind: String,
    pub refusal: ToolKindRefusal,
    pub message: String,
}

/// Every refused `tool.kind` in `yaml`'s workflow and top-level `workbook[]`, one
/// per (step, kind), in walk order. The single source for both
/// [`validate_tool_kinds`] and the DSL validator, so the two cannot disagree on
/// what is refused or how it is worded. Gated and retired messages come from
/// `ToolKind::admission_error`. Retired kinds are always refused; there is no
/// override (product-fix plan #7).
pub(crate) fn tool_kind_offenders(yaml: &serde_yaml::Value) -> Vec<ToolKindOffender> {
    use noetl_orchestrate_core::playbook::{ToolKind, ToolKindGates};
    let gates = ToolKindGates::current();
    let mut found = Vec::new();
    // A playbook need not have a `workflow:` to carry `workbook[]` tools.
    if let Some(workflow) = yaml.get("workflow") {
        collect_tool_kinds(workflow, None, &mut found);
    }
    collect_workbook_tool_kinds(yaml, &mut found);
    let mut out: Vec<ToolKindOffender> = found
        .into_iter()
        .filter_map(|(step, k)| {
            let Some(kind) = ToolKind::parse_ungated(&k) else {
                let message = format!("step '{step}' has kind '{k}'");
                return Some(ToolKindOffender {
                    step,
                    kind: k,
                    refusal: ToolKindRefusal::Unknown,
                    message,
                });
            };
            let message = kind.admission_error(&step, gates)?;
            let refusal = match kind.gate_env().filter(|_| !gates.allows(&kind)) {
                Some(env) => ToolKindRefusal::Gated(env),
                None => ToolKindRefusal::Retired(kind.retirement().unwrap_or_default()),
            };
            Some(ToolKindOffender {
                step,
                kind: k,
                refusal,
                message,
            })
        })
        .collect();
    out.dedup();
    out
}

/// Reject a playbook whose workflow names a tool kind this server will not admit:
/// one that does not exist (noetl/ai-meta#256), a flag-gated kind whose flag is
/// off, or a retired kind no worker executes (product-fix plan #7).
///
/// Fail-closed: a refused kind is a 4xx naming the offending step, the kind, and
/// the valid set. `ToolKind::parse_ungated` uses serde as the oracle, so this
/// cannot drift from the enum the executor actually deserialises against — a
/// second hand-written list would be a second chance to disagree.
fn validate_tool_kinds(yaml: &serde_yaml::Value) -> AppResult<()> {
    let offenders = tool_kind_offenders(yaml);
    if offenders.is_empty() {
        return Ok(());
    }
    let only_retired = offenders
        .iter()
        .all(|o| matches!(o.refusal, ToolKindRefusal::Retired(_)));
    // Retired messages end in a full stop; drop it so the join does not print "..".
    let bad: Vec<&str> = offenders
        .iter()
        .map(|o| o.message.trim_end_matches('.'))
        .collect();
    let bad = bad.join("; ");
    let valid = noetl_orchestrate_core::playbook::ToolKind::valid_set();
    if only_retired {
        return Err(AppError::Validation(format!(
            "retired tool kind(s): {bad}. Valid kinds: {valid}."
        )));
    }
    Err(AppError::Validation(format!(
        "unknown tool kind(s): {bad}. Valid kinds: {valid}. \
         (noetl/ai-meta#256 — registering an unknown kind used to succeed and fail \
         only at execute, leaving the playbook permanently unexecutable.)",
    )))
}

/// Keys a tool-level `retry:` mapping may carry (product-fix plan #8).
///
/// This mirrors `noetl-tools` `RetryConfig::from_value` (src/retry.rs) key for
/// key: a playbook the server registers must not then fail to parse on the
/// worker, and anything the worker would refuse is refused here first.
pub(crate) const RETRY_KEYS: &[&str] = &[
    "max_retries",
    "max_attempts",
    "initial_delay_ms",
    "initial_delay",
    "backoff_seconds",
    "backoff",
    "max_delay_ms",
    "max_delay",
    "backoff_multiplier",
    "retry_on_status",
    "retry_on",
];

/// Error categories a `retry_on:` entry may name (same list as noetl-tools;
/// `connection` / `connection_error` are aliases for http, io and database).
pub(crate) const RETRY_ON_CATEGORIES: &[&str] = &[
    "timeout",
    "http",
    "database",
    "io",
    "process",
    "execution",
    "connection",
    "connection_error",
];

/// noetl-tools clamps `max_retries` to this (with a log warning on the worker).
const RETRY_MAX_RETRIES_CAP: u64 = 10;
/// noetl-tools clamps `max_delay_ms` to this (with a log warning on the worker).
const RETRY_MAX_DELAY_MS_CAP: u64 = 60_000;

/// Tool kinds whose execution dispatches a child execution. Retrying one would
/// dispatch a second child, so `retry:` on them is refused.
const RETRY_CHILD_KINDS: &[&str] = &["playbook", "playbooks", "agent"];
/// Tool kinds whose append-mode write is not idempotent.
const RETRY_TRANSFER_KINDS: &[&str] = &["transfer", "snowflake_transfer"];

/// How serious a retry finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetrySeverity {
    /// Registration rejects the playbook.
    Error,
    /// Reported by `/api/dsl/validate`; registration still accepts it.
    Warning,
}

/// One problem with a tool's `retry:` block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetryFinding {
    pub step: String,
    pub severity: RetrySeverity,
    /// Stable rule id for `/api/dsl/validate`.
    pub rule: &'static str,
    pub message: String,
}

/// A value that is still a Jinja template; its type is only known after rendering.
fn is_template(v: &serde_yaml::Value) -> bool {
    v.as_str().is_some_and(|s| s.contains("{{"))
}

/// A finite, non-negative number; numeric strings count (noetl-tools `as_f64`).
fn retry_f64(v: &serde_yaml::Value) -> Option<f64> {
    let n = match v {
        serde_yaml::Value::Number(n) => n.as_f64(),
        serde_yaml::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    n.filter(|n| n.is_finite() && *n >= 0.0)
}

/// A non-negative integer; integral floats and numeric strings count
/// (noetl-tools `as_u64`).
fn retry_u64(v: &serde_yaml::Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let n = retry_f64(v)?;
    (n.fract() == 0.0 && n <= u64::MAX as f64).then_some(n as u64)
}

/// A scalar is a one-element list (noetl-tools `as_list`).
fn retry_list(v: &serde_yaml::Value) -> Vec<&serde_yaml::Value> {
    match v {
        serde_yaml::Value::Sequence(items) => items.iter().collect(),
        other => vec![other],
    }
}

/// A `backoff` string naming a strategy (it then does not set the delay).
fn backoff_strategy(v: &serde_yaml::Value) -> bool {
    v.as_str().is_some_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "exponential" | "linear" | "fixed" | "constant"
        )
    })
}

/// Type-check one `retry` value. `None` when it is acceptable. A template
/// value is accepted: it is only known after rendering on the worker.
fn retry_value_problem(key: &str, v: &serde_yaml::Value) -> Option<String> {
    if is_template(v) {
        return None;
    }
    let int = || {
        retry_u64(v)
            .is_none()
            .then(|| "must be a non-negative integer".to_string())
    };
    let num = || {
        retry_f64(v)
            .is_none()
            .then(|| "must be a non-negative number".to_string())
    };
    match key {
        "max_retries" | "max_attempts" | "initial_delay_ms" | "max_delay_ms" => int(),
        "initial_delay" | "backoff_seconds" | "max_delay" => num(),
        "backoff_multiplier" => match retry_f64(v) {
            Some(n) if n >= 1.0 => None,
            _ => Some("must be a number >= 1".to_string()),
        },
        "backoff" => (!backoff_strategy(v) && retry_f64(v).is_none()).then(|| {
            "must be a number of seconds or one of exponential, linear, fixed".to_string()
        }),
        "retry_on_status" => retry_list(v)
            .into_iter()
            .any(|i| !is_template(i) && !retry_u64(i).is_some_and(|n| (100..=599).contains(&n)))
            .then(|| "entries must be HTTP status codes (100-599)".to_string()),
        "retry_on" => retry_list(v).into_iter().find_map(|i| {
            if is_template(i) {
                return None;
            }
            match i.as_str().map(|s| s.trim().to_ascii_lowercase()) {
                None => Some("entries must be strings".to_string()),
                Some(c) if RETRY_ON_CATEGORIES.contains(&c.as_str()) => None,
                Some(c) => Some(format!(
                    "has unknown category '{c}'; expected one of {}",
                    RETRY_ON_CATEGORIES.join(", ")
                )),
            }
        }),
        _ => None,
    }
}

/// Which mutually exclusive setting a key fills, if any (noetl-tools `claim`).
/// A strategy-name or templated `backoff` does not claim the delay slot.
fn retry_slot(key: &str, v: &serde_yaml::Value) -> Option<&'static str> {
    match key {
        "max_retries" | "max_attempts" => Some("retry count"),
        "initial_delay_ms" | "initial_delay" | "backoff_seconds" => Some("initial delay"),
        "backoff" if !backoff_strategy(v) && !is_template(v) => Some("initial delay"),
        "max_delay_ms" | "max_delay" => Some("max delay"),
        _ => None,
    }
}

/// Every problem with a tool-level `retry:` block in the playbook's workflow and
/// top-level `workbook[]` (product-fix plan #8). Starts from the same blocks as the
/// kind check ([`collect_tool_blocks`], [`collect_workbook_tool_blocks`]) but, unlike
/// it, does not descend into the tasks of a `kind: task_sequence`.
///
/// The accept/reject set mirrors noetl-tools `RetryConfig::from_value`:
/// errors for a `retry:` that is not a mapping (`true`, `false`, an integer, a
/// list), unknown keys, `retry_when` / `stop_when`, two keys for the same
/// setting, and malformed values; plus `retry:` on a kind that dispatches a
/// child execution (the worker would ignore it). `retry: null` is no retry.
/// Warnings: `retry:` on an append-mode transfer (a retry after a partial write
/// duplicates rows) and values the worker clamps.
pub(crate) fn tool_retry_findings(yaml: &serde_yaml::Value) -> Vec<RetryFinding> {
    let Some(workflow) = yaml.get("workflow") else {
        return Vec::new();
    };
    let mut blocks = Vec::new();
    collect_tool_blocks(workflow, None, &mut blocks);
    collect_workbook_tool_blocks(yaml, &mut blocks);
    let mut out = Vec::new();
    for (step, block) in blocks {
        let Some(retry) = block.get(serde_yaml::Value::from("retry")) else {
            continue;
        };
        if retry.is_null() {
            continue;
        }
        let kind = block
            .get(serde_yaml::Value::from("kind"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let finding = |severity, rule: &'static str, message: String| RetryFinding {
            step: step.clone(),
            severity,
            rule,
            message,
        };
        let err = |rule, message| finding(RetrySeverity::Error, rule, message);
        let warn = |rule, message| finding(RetrySeverity::Warning, rule, message);

        if RETRY_CHILD_KINDS.contains(&kind.as_str()) {
            out.push(err(
                "retry_on_child_kind",
                format!(
                    "step '{step}': `retry:` is not allowed on kind '{kind}': retry would \
                     dispatch a second child execution; handle failure in the parent instead"
                ),
            ));
        }

        match retry {
            serde_yaml::Value::Mapping(map) => {
                let mut slots: Vec<(&'static str, &str)> = Vec::new();
                for (k, v) in map {
                    let key = k.as_str().unwrap_or("<non-string key>");
                    if matches!(key, "retry_when" | "stop_when") {
                        out.push(err(
                            "retry_unknown_key",
                            format!(
                                "step '{step}': `retry.{key}` is not supported on a tool \
                                 `retry:` block; use a policy rule (`spec.policy.rules` with \
                                 `then: {{do: retry}}`) instead"
                            ),
                        ));
                        continue;
                    }
                    if !RETRY_KEYS.contains(&key) {
                        out.push(err(
                            "retry_unknown_key",
                            format!(
                                "step '{step}': unknown `retry` key '{key}'. Allowed keys: {}",
                                RETRY_KEYS.join(", ")
                            ),
                        ));
                        continue;
                    }
                    if let Some(problem) = retry_value_problem(key, v) {
                        out.push(err(
                            "retry_value",
                            format!("step '{step}': `retry.{key}` {problem}"),
                        ));
                    }
                    let Some(slot) = retry_slot(key, v) else {
                        continue;
                    };
                    if let Some((_, prev)) = slots.iter().find(|(s, _)| *s == slot) {
                        let hint = if slot == "retry count" {
                            " (max_attempts = total runs = max_retries + 1)"
                        } else {
                            ""
                        };
                        out.push(err(
                            "retry_count_conflict",
                            format!(
                                "step '{step}': `retry` keys '{prev}' and '{key}' both set \
                                 the {slot}; use only one{hint}"
                            ),
                        ));
                    } else {
                        slots.push((slot, key));
                    }
                }

                // Values noetl-tools accepts but clamps.
                let get = |k: &str| map.get(serde_yaml::Value::from(k));
                let retries = get("max_retries").and_then(retry_u64).or_else(|| {
                    get("max_attempts")
                        .and_then(retry_u64)
                        .map(|n| n.saturating_sub(1))
                });
                if retries.is_some_and(|n| n > RETRY_MAX_RETRIES_CAP) {
                    out.push(warn(
                        "retry_clamped",
                        format!(
                            "step '{step}': the worker caps retries at {RETRY_MAX_RETRIES_CAP} \
                             (max_attempts {})",
                            RETRY_MAX_RETRIES_CAP + 1
                        ),
                    ));
                }
                let max_delay_ms = get("max_delay_ms").and_then(retry_u64).or_else(|| {
                    get("max_delay")
                        .and_then(retry_f64)
                        .map(|s| (s * 1000.0).round() as u64)
                });
                if max_delay_ms.is_some_and(|n| n > RETRY_MAX_DELAY_MS_CAP) {
                    out.push(warn(
                        "retry_clamped",
                        format!(
                            "step '{step}': the worker caps the retry delay at \
                             {RETRY_MAX_DELAY_MS_CAP} ms"
                        ),
                    ));
                }
            }
            _ if is_template(retry) => {}
            serde_yaml::Value::Bool(_) | serde_yaml::Value::Number(_) => out.push(err(
                "retry_value",
                format!(
                    "step '{step}': `retry: {}` is not supported; write a mapping, e.g. \
                     `retry: {{max_attempts: 3}}` (total runs) or `retry: {{max_retries: 2}}` \
                     (re-runs after the first); `retry: {{}}` uses the defaults (3 retries); \
                     omit `retry:` for none",
                    serde_yaml::to_string(retry).unwrap_or_default().trim()
                ),
            )),
            _ => out.push(err(
                "retry_value",
                format!(
                    "step '{step}': `retry` must be a mapping, e.g. `retry: {{max_attempts: 3}}`"
                ),
            )),
        }

        if RETRY_TRANSFER_KINDS.contains(&kind.as_str()) {
            let mode = block
                .get(serde_yaml::Value::from("mode"))
                .and_then(|v| v.as_str())
                .unwrap_or("append");
            if mode.eq_ignore_ascii_case("append") {
                out.push(warn(
                    "retry_on_append_transfer",
                    format!(
                        "step '{step}': `retry:` on an append-mode transfer can duplicate rows \
                         when a retry follows a partial write; use mode: upsert or replace"
                    ),
                ));
            }
        }
    }
    out
}

/// Reject a playbook whose tool `retry:` blocks are malformed or unsupported
/// (product-fix plan #8). Warnings do not reject.
fn validate_tool_retry(yaml: &serde_yaml::Value) -> AppResult<()> {
    let errors: Vec<String> = tool_retry_findings(yaml)
        .into_iter()
        .filter(|f| f.severity == RetrySeverity::Error)
        .map(|f| f.message)
        .collect();
    if errors.is_empty() {
        return Ok(());
    }
    Err(AppError::Validation(format!(
        "invalid tool retry configuration: {}",
        errors.join("; ")
    )))
}

pub(crate) fn validate_subscription_spec(yaml: &serde_yaml::Value) -> AppResult<()> {
    let spec = yaml
        .get("spec")
        .ok_or_else(|| AppError::Validation("kind: Subscription requires a 'spec' block".into()))?;

    // source — required, from the supported set.
    let source = spec
        .get("source")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::Validation("subscription spec requires 'source'".into()))?;
    if !SUBSCRIPTION_SOURCES.contains(&source) {
        return Err(AppError::Validation(format!(
            "subscription 'source' must be one of {:?}, got '{}'",
            SUBSCRIPTION_SOURCES, source
        )));
    }

    // mode — required, pull | push.
    let mode = spec.get("mode").and_then(|v| v.as_str()).ok_or_else(|| {
        AppError::Validation("subscription spec requires 'mode' (pull | push)".into())
    })?;
    match mode {
        "pull" => {
            // activation defaults to continuous; validate if present.
            if let Some(act) = spec.get("activation").and_then(|v| v.as_str()) {
                if !SUBSCRIPTION_ACTIVATIONS.contains(&act) {
                    return Err(AppError::Validation(format!(
                        "subscription 'activation' must be one of {:?}, got '{}'",
                        SUBSCRIPTION_ACTIVATIONS, act
                    )));
                }
            }
        }
        "push" => {
            // Push ingress (Mode C, noetl/ai-meta#90 Phase 3): the spec must
            // declare how the gateway verifies inbound deliveries before any
            // directive is honored (RFC §6 / §7.5).  Validate the `ingress`
            // block shape here so a misconfigured push subscription is
            // rejected at registration, not at the first webhook.
            validate_push_ingress(spec)?;
        }
        other => {
            return Err(AppError::Validation(format!(
                "subscription 'mode' must be 'pull' or 'push', got '{}'",
                other
            )));
        }
    }

    // dispatch.playbook — required: the ordinary playbook run per message.
    let dispatch = spec.get("dispatch").ok_or_else(|| {
        AppError::Validation("subscription spec requires a 'dispatch' block".into())
    })?;
    dispatch
        .get("playbook")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::Validation("subscription 'dispatch.playbook' is required".into())
        })?;

    // dispatch.batch_dispatch / batch_max (noetl/ai-meta#90 Phase 7) — optional
    // scale knobs.  When `batch_dispatch: true` the continuous runtime drains a
    // backlog via `POST /api/execute/batch` instead of one round-trip per
    // message; `batch_max` caps how many go in one HTTP call.
    if let Some(bd) = dispatch.get("batch_dispatch") {
        if !bd.is_bool() {
            return Err(AppError::Validation(
                "subscription 'dispatch.batch_dispatch' must be a boolean".into(),
            ));
        }
    }
    if let Some(bm) = dispatch.get("batch_max") {
        let n = bm.as_u64().filter(|n| *n > 0).ok_or_else(|| {
            AppError::Validation(
                "subscription 'dispatch.batch_max' must be a positive integer".into(),
            )
        })?;
        if n > 1000 {
            return Err(AppError::Validation(
                "subscription 'dispatch.batch_max' must be <= 1000 (the server batch cap)".into(),
            ));
        }
    }

    // dedup (opt-in exactly-once window, noetl/ai-meta#90 Phase 7, RFC §10
    // OQ1) — optional; structural-only check.  The runtime stamps the dedup
    // block onto each /api/execute only when `dedup.enabled: true`.
    if let Some(dedup) = spec.get("dedup") {
        validate_dedup_config(dedup)?;
    }

    // limits (per-subscription rate limit / backpressure, noetl/ai-meta#90
    // Phase 7, RFC §9) — optional; structural-only check.  The runtime
    // enforces these on its fetch side so an over-limit subscription stops
    // fetching (source redelivers) rather than dropping.
    if let Some(limits) = spec.get("limits") {
        validate_limits_config(limits)?;
    }

    // headers (directive allowlist) — optional; structural-only check here.
    // The strict allowlist/value validation lives in the worker's
    // noetl-tools directive engine (RFC §7); the server only checks shape so
    // a malformed block is caught early.
    if let Some(headers) = spec.get("headers") {
        if !headers.is_mapping() {
            return Err(AppError::Validation(
                "subscription 'headers' must be a mapping".into(),
            ));
        }
        if let Some(directives) = headers.get("directives") {
            let seq = directives.as_sequence().ok_or_else(|| {
                AppError::Validation("subscription 'headers.directives' must be a list".into())
            })?;
            for (i, d) in seq.iter().enumerate() {
                let has_header = d.get("header").and_then(|v| v.as_str()).is_some();
                let has_controls = d.get("controls").and_then(|v| v.as_str()).is_some();
                if !has_header || !has_controls {
                    return Err(AppError::Validation(format!(
                        "subscription 'headers.directives[{}]' requires 'header' and 'controls'",
                        i
                    )));
                }
            }
        }
    }

    // spool (store-and-forward) — optional; structural check (noetl/ai-meta#90
    // Phase 4, RFC §8).  The strict cross-field validation lives in the
    // worker's noetl-tools `SpoolSpec::parse`; the server rejects an
    // obviously-malformed block at registration so a broken outage buffer is
    // caught before the first downstream failure, not during one.
    if let Some(spool) = spec.get("spool") {
        validate_spool_config(spool)?;
    }

    Ok(())
}

/// `spool.mode` values (RFC §8.2).
const SPOOL_MODES: &[&str] = &["off", "buffer_and_ack", "hybrid"];
/// `spool.backend` values (RFC §8.3).
const SPOOL_BACKENDS: &[&str] = &["nats_object", "local_disk", "gcs", "s3"];
/// `spool.ordering` values (RFC §8.3).
const SPOOL_ORDERINGS: &[&str] = &["global", "per_key", "none"];

/// Validate the `spec.spool` block (noetl/ai-meta#90 Phase 4).
///
/// Structural guarantees the worker runtime needs to stand the spool up:
/// a valid `mode`/`backend`/`ordering`, and the backend's required target
/// (a `bucket` for `nats_object`/`gcs`/`s3`, a `path` for `local_disk`).
///
/// For `gcs`/`s3` the `credential` keychain alias is **optional**: present →
/// a tenant-owned external bucket resolved by alias (`data-access-boundary.md`);
/// absent → the platform's own bucket reached via "already-in-place trust" —
/// ADC / Workload Identity (gcs) or the instance profile (s3) — which is the
/// out-of-cluster Cloud Run path (RFC #90 Phase 5, `execution-model.md`).
fn validate_spool_config(spool: &serde_yaml::Value) -> AppResult<()> {
    if !spool.is_mapping() {
        return Err(AppError::Validation(
            "subscription 'spool' must be a mapping".into(),
        ));
    }
    let mode = spool.get("mode").and_then(|v| v.as_str()).unwrap_or("off");
    if !SPOOL_MODES.contains(&mode) {
        return Err(AppError::Validation(format!(
            "subscription 'spool.mode' must be one of {:?}, got '{}'",
            SPOOL_MODES, mode
        )));
    }
    // `off` needs no backend config — pure stop-acking.
    if mode == "off" {
        return Ok(());
    }

    let backend = spool
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("nats_object");
    if !SPOOL_BACKENDS.contains(&backend) {
        return Err(AppError::Validation(format!(
            "subscription 'spool.backend' must be one of {:?}, got '{}'",
            SPOOL_BACKENDS, backend
        )));
    }
    let nonempty = |key: &str| -> bool {
        spool
            .get(key)
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    };
    match backend {
        "nats_object" | "gcs" | "s3" => {
            if !nonempty("bucket") {
                return Err(AppError::Validation(format!(
                    "subscription 'spool.backend' '{}' requires a non-empty 'bucket'",
                    backend
                )));
            }
        }
        "local_disk" if !nonempty("path") => {
            return Err(AppError::Validation(
                "subscription 'spool.backend' 'local_disk' requires a non-empty 'path'".into(),
            ));
        }
        _ => {}
    }
    // `credential` is optional for gcs/s3 — absent means ADC / Workload
    // Identity (the Cloud Run platform-bucket path); present means a keychain
    // alias for a tenant-owned external bucket. Either is valid.

    if let Some(ordering) = spool.get("ordering").and_then(|v| v.as_str()) {
        if !SPOOL_ORDERINGS.contains(&ordering) {
            return Err(AppError::Validation(format!(
                "subscription 'spool.ordering' must be one of {:?}, got '{}'",
                SPOOL_ORDERINGS, ordering
            )));
        }
        // interleave drain is order-unsafe with global ordering.
        let on_recovery = spool
            .get("drain")
            .and_then(|d| d.get("on_recovery"))
            .and_then(|v| v.as_str());
        if ordering == "global" && on_recovery == Some("interleave") {
            return Err(AppError::Validation(
                "subscription 'spool.drain.on_recovery: interleave' is unsafe with \
                 'ordering: global'; use 'ordered_then_live' or 'per_key'/'none'"
                    .into(),
            ));
        }
    }
    Ok(())
}

/// Validate the `spec.dedup` block (noetl/ai-meta#90 Phase 7, RFC §10 OQ1).
///
/// Opt-in exactly-once dedup for low-volume critical streams.  Structural
/// only — the runtime owns the key resolution (idempotency_key → message_id)
/// and the server owns the bounded dedup table.
///
/// - `enabled` — optional boolean (defaults false; absent block == off).
/// - `window_secs` — optional positive integer; the bounded window.
fn validate_dedup_config(dedup: &serde_yaml::Value) -> AppResult<()> {
    if !dedup.is_mapping() {
        return Err(AppError::Validation(
            "subscription 'dedup' must be a mapping".into(),
        ));
    }
    if let Some(enabled) = dedup.get("enabled") {
        if !enabled.is_bool() {
            return Err(AppError::Validation(
                "subscription 'dedup.enabled' must be a boolean".into(),
            ));
        }
    }
    if let Some(window) = dedup.get("window_secs") {
        window.as_u64().filter(|n| *n > 0).ok_or_else(|| {
            AppError::Validation(
                "subscription 'dedup.window_secs' must be a positive integer".into(),
            )
        })?;
    }
    Ok(())
}

/// Validate the `spec.limits` block (noetl/ai-meta#90 Phase 7, RFC §9).
///
/// Per-subscription rate-limit / backpressure safety valves so one firehose
/// can't starve the shared control plane or a dedicated pool.  Structural
/// only — the runtime enforces these on its fetch side (stop fetching at the
/// cap → source redelivers, no loss).
///
/// - `max_in_flight` — optional positive integer; the outstanding cap.
/// - `max_dispatch_per_sec` — optional positive integer; the dispatch rate.
fn validate_limits_config(limits: &serde_yaml::Value) -> AppResult<()> {
    if !limits.is_mapping() {
        return Err(AppError::Validation(
            "subscription 'limits' must be a mapping".into(),
        ));
    }
    for key in ["max_in_flight", "max_dispatch_per_sec"] {
        if let Some(v) = limits.get(key) {
            v.as_u64().filter(|n| *n > 0).ok_or_else(|| {
                AppError::Validation(format!(
                    "subscription 'limits.{}' must be a positive integer",
                    key
                ))
            })?;
        }
    }
    Ok(())
}

/// Verify schemes a push `kind: Subscription` ingress may declare (RFC §6).
/// `none` is intentionally absent — push ingress always verifies.
const PUSH_VERIFY_TYPES: &[&str] = &["hmac_sha256", "stripe_signature", "bearer", "pubsub_oidc"];

/// Validate the push-mode `spec.ingress` block (noetl/ai-meta#90 Phase 3).
///
/// The gateway is the only component that terminates untrusted inbound
/// traffic, so a push subscription must declare *how* the gateway verifies a
/// delivery (RFC §6) and *where* a verification secret is resolved from the
/// Secrets Wallet (by alias — never a gateway env var).  This check is
/// structural: it guarantees the gateway's config endpoint
/// (`GET /api/internal/ingress/{listener}`) can build a complete verifier.
///
/// Per-scheme requirements:
/// - `hmac_sha256` — `header` (the signature header) + `secret` (Wallet alias).
/// - `stripe_signature` — `secret` (Wallet alias for the `whsec_…` endpoint
///   secret); `header` optional (default `stripe-signature`); optional
///   positive-integer `tolerance_secs` replay window (default 300); optional
///   `dedup_event_id` (native YAML boolean, default `false`) asks the gateway
///   to drop redeliveries of an already-dispatched Stripe event id; optional
///   `dedup_window_secs` (native positive integer, only together with
///   `dedup_event_id: true`) sets how long an event id is remembered.  The
///   server imposes no upper bound: the gateway defaults the window to
///   259200 s (3 days) and clamps the effective window to 7 days.  The
///   server only validates and passes these through (noetl/gateway#73).
/// - `bearer`      — `secret` (Wallet alias for the expected token).
/// - `pubsub_oidc` — `audience` + `service_account` (Google-signed JWT check;
///   the JWKS is public, so no Wallet secret).
///
/// `dedup_event_id` / `dedup_window_secs` are only valid for
/// `stripe_signature`; any other scheme declaring either is rejected.
///
/// Like every other check here (verify secret, `tolerance_secs`, ...), the
/// dedup validation runs for `mode: push` only: a `mode: pull` row is not
/// validated, yet the ingress endpoint's listener lookup does not check
/// `mode`.  That gap predates the dedup passthrough and is tracked as a
/// follow-up.  For dedup specifically, the endpoint's lenient `parse_dedup`
/// (`src/handlers/ingress.rs`) drops and warns on invalid stored values, so
/// they never reach the gateway.
fn validate_push_ingress(spec: &serde_yaml::Value) -> AppResult<()> {
    let ingress = spec.get("ingress").ok_or_else(|| {
        AppError::Validation(
            "subscription 'mode: push' requires an 'ingress' block (gateway_path + verify)".into(),
        )
    })?;

    let gateway_path = ingress
        .get("gateway_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::Validation("subscription 'ingress.gateway_path' is required for push".into())
        })?;
    if !gateway_path.starts_with('/') {
        return Err(AppError::Validation(format!(
            "subscription 'ingress.gateway_path' must be an absolute path starting with '/', got '{}'",
            gateway_path
        )));
    }

    let verify = ingress.get("verify").ok_or_else(|| {
        AppError::Validation(
            "subscription 'ingress' requires a 'verify' block (push always verifies)".into(),
        )
    })?;
    let vtype = verify.get("type").and_then(|v| v.as_str()).ok_or_else(|| {
        AppError::Validation("subscription 'ingress.verify.type' is required".into())
    })?;
    if !PUSH_VERIFY_TYPES.contains(&vtype) {
        return Err(AppError::Validation(format!(
            "subscription 'ingress.verify.type' must be one of {:?}, got '{}' \
             ('none' is not allowed — push ingress always verifies)",
            PUSH_VERIFY_TYPES, vtype
        )));
    }

    let require = |field: &str| -> AppResult<()> {
        verify
            .get(field)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|_| ())
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "subscription 'ingress.verify.{}' is required for verify.type '{}'",
                    field, vtype
                ))
            })
    };

    match vtype {
        "hmac_sha256" => {
            require("header")?;
            require("secret")?;
        }
        "stripe_signature" => {
            require("secret")?;
            if let Some(t) = verify.get("tolerance_secs") {
                if !t.as_u64().is_some_and(|n| n > 0) {
                    return Err(AppError::Validation(
                        "subscription 'ingress.verify.tolerance_secs' must be a positive integer"
                            .into(),
                    ));
                }
            }
            let dedup_enabled = match verify.get("dedup_event_id").map(|v| v.as_bool()) {
                None => false,
                Some(Some(b)) => b,
                Some(None) => {
                    return Err(AppError::Validation(
                        "subscription 'ingress.verify.dedup_event_id' must be a boolean \
                         (true or false)"
                            .into(),
                    ));
                }
            };
            if let Some(w) = verify.get("dedup_window_secs") {
                if !w.as_u64().is_some_and(|n| n > 0) {
                    return Err(AppError::Validation(
                        "subscription 'ingress.verify.dedup_window_secs' must be a positive \
                         integer"
                            .into(),
                    ));
                }
                if !dedup_enabled {
                    return Err(AppError::Validation(
                        "subscription 'ingress.verify.dedup_window_secs' requires \
                         'ingress.verify.dedup_event_id: true'"
                            .into(),
                    ));
                }
            }
        }
        "bearer" => {
            require("secret")?;
        }
        "pubsub_oidc" => {
            require("audience")?;
            require("service_account")?;
        }
        _ => unreachable!("verify.type already validated against PUSH_VERIFY_TYPES"),
    }

    if vtype != "stripe_signature" {
        for field in ["dedup_event_id", "dedup_window_secs"] {
            if verify.get(field).is_some() {
                return Err(AppError::Validation(format!(
                    "subscription 'ingress.verify.{}' is only valid for verify.type \
                     'stripe_signature', got '{}'",
                    field, vtype
                )));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tool_kind_validation_tests {
    use super::*;

    fn yaml(src: &str) -> serde_yaml::Value {
        serde_yaml::from_str(src).expect("test yaml parses")
    }

    /// A valid playbook registers. Positive control first: without it, a
    /// validator that rejected everything would pass every negative test below.
    #[test]
    fn a_valid_kind_is_accepted() {
        let y = yaml("workflow:\n  - step: a\n    tool:\n      kind: noop\n");
        assert!(validate_tool_kinds(&y).is_ok());
    }

    /// The four kinds noetl/ai-meta#256 found live, plus the issue's own negative
    /// control. Each was ACCEPTED by registration before this change.
    #[test]
    fn the_kinds_found_in_the_live_catalog_are_rejected_with_the_step_named() {
        for bad in [
            "agent",
            "mcp",
            "provider",
            "result_fetch",
            "totally_bogus_kind",
        ] {
            let y = yaml(&format!(
                "workflow:\n  - step: call_thing\n    tool:\n      kind: {bad}\n"
            ));
            let e = validate_tool_kinds(&y).unwrap_err().to_string();
            assert!(
                e.contains(bad),
                "the offending kind must be quoted back: {e}"
            );
            assert!(
                e.contains("call_thing"),
                "the offending STEP must be named, or the author has to hunt: {e}"
            );
            assert!(e.contains("noop"), "the valid set must be offered: {e}");
        }
    }

    /// ⚠ `tool:` is written as a SEQUENCE as well as a mapping, and the sequence
    /// form used to be invisible to the walker — so `validate_tool_kinds` had
    /// nothing to validate and an unknown kind registered cleanly.
    ///
    /// Measured against the e2e fixture corpus before the fix: of **166** files
    /// carrying a `tool:` key, **59** had kinds the walker could not see — roughly
    /// **219 of 1,178**. Hand-verified on
    /// `fixtures/playbooks/vars_test/test_vars_block.yaml`, five list-form blocks
    /// each carrying `kind: python`, from which the walker extracted **zero**.
    ///
    /// noetl/ai-meta#432.
    #[test]
    fn a_list_form_tool_is_validated_and_not_silently_skipped() {
        // The real fixture shape, verbatim in structure.
        let bad_list = yaml(
            "workflow:\n  - step: s\n    tool:\n    - name: t1\n      kind: totally_bogus_kind\n",
        );
        let e = validate_tool_kinds(&bad_list)
            .expect_err(
                "a bogus kind in LIST form must be rejected; before noetl/ai-meta#432 \
                 the walker collected nothing here and registration SUCCEEDED",
            )
            .to_string();
        assert!(
            e.contains("totally_bogus_kind"),
            "the kind must be quoted: {e}"
        );
        assert!(
            e.contains("t1"),
            "the offending TOOL must be named — a step with several tools would \
             otherwise not say which one was wrong: {e}"
        );

        // And the valid list form still registers, so the fix is not "reject lists".
        let good_list = yaml(
            "workflow:\n  - step: s\n    tool:\n    - name: t1\n      kind: noop\n    - name: t2\n      kind: python\n",
        );
        assert!(
            validate_tool_kinds(&good_list).is_ok(),
            "two valid list-form tools must register"
        );

        // Every tool in the list is seen, not just the first or the last. This is the
        // count assertion — a walker that saw only one would still pass the two tests
        // above.
        let mut found = Vec::new();
        collect_tool_kinds(
            good_list
                .get(serde_yaml::Value::from("workflow"))
                .expect("workflow"),
            None,
            &mut found,
        );
        assert_eq!(
            found.len(),
            2,
            "both list items must be collected, got {found:?}"
        );
        let labels: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
        assert!(
            labels.contains(&"t1") && labels.contains(&"t2"),
            "each tool must be labelled by its own name: {found:?}"
        );
    }

    /// A file mixing both shapes must have every kind seen. The fixture corpus has
    /// **37** files using both forms, so this is the common case rather than a
    /// contrived one.
    #[test]
    fn a_playbook_mixing_both_tool_shapes_has_every_kind_collected() {
        let mixed = yaml(
            "workflow:\n\
             \x20 - step: mapping_step\n\
             \x20   tool:\n\
             \x20     kind: noop\n\
             \x20 - step: list_step\n\
             \x20   tool:\n\
             \x20   - name: a\n\
             \x20     kind: python\n\
             \x20   - name: b\n\
             \x20     kind: http\n",
        );
        let mut found = Vec::new();
        collect_tool_kinds(
            mixed
                .get(serde_yaml::Value::from("workflow"))
                .expect("workflow"),
            None,
            &mut found,
        );
        assert_eq!(
            found.len(),
            3,
            "one mapping-form tool plus two list-form tools = 3; got {found:?}. \
             Before the fix this was 1."
        );
        let kinds: std::collections::BTreeSet<&str> =
            found.iter().map(|(_, k)| k.as_str()).collect();
        assert_eq!(
            kinds,
            ["http", "noop", "python"].into_iter().collect(),
            "every kind must survive both shapes: {found:?}"
        );
        assert!(
            validate_tool_kinds(&mixed).is_ok(),
            "all three kinds are valid"
        );
    }

    /// A nested step must not hide behind a clean top level. The consolidated
    /// planner in the live catalog carries NINE bad steps, several inside nested
    /// constructs — a top-level-only scan would have called it clean.
    #[test]
    fn a_nested_bad_kind_is_found() {
        let y = yaml(
            "workflow:\n\
             \x20 - step: outer\n\
             \x20   tool:\n\
             \x20     kind: iterator\n\
             \x20   steps:\n\
             \x20     - step: inner\n\
             \x20       tool:\n\
             \x20         kind: agent\n",
        );
        let e = validate_tool_kinds(&y).unwrap_err().to_string();
        assert!(e.contains("inner"), "the nested step must be named: {e}");
        assert!(e.contains("agent"));
    }

    /// product-fix plan #7: a retired kind (no worker executes it) is refused with the
    /// replacement named. There is no override.
    #[test]
    fn a_retired_kind_is_always_refused() {
        let y = yaml("workflow:\n  - step: walk\n    tool:\n      kind: iterator\n");
        let e = validate_tool_kinds(&y).unwrap_err();
        assert!(matches!(e, AppError::Validation(_)), "{e:?}");
        let e = e.to_string();
        assert!(e.contains("retired") && e.contains("loop:"), "{e}");
        assert!(e.contains("step 'walk'"), "{e}");
        assert!(!e.contains("accepts it"), "{e}");
        assert!(!e.contains("unknown tool kind"), "{e}");
        let valid = e.split("Valid kinds: ").nth(1).expect("valid set offered");
        assert!(!valid.contains("iterator"), "{valid}");

        // Every retired kind is refused, each naming its replacement.
        for k in noetl_orchestrate_core::playbook::ToolKind::ALL
            .iter()
            .filter(|k| k.is_retired())
        {
            let y = yaml(&format!(
                "workflow:\n  - step: s\n    tool:\n      kind: {k}\n"
            ));
            let e = validate_tool_kinds(&y).unwrap_err().to_string();
            assert!(e.contains(k.retirement().unwrap()), "{e}");
        }
    }

    /// Retired kinds are found in every tool shape registration admits: nested
    /// (label-as-key) pipeline items, top-level `workbook[].tool` (which a
    /// `kind: workbook` step or pipeline item is replaced by at execute), and
    /// `workbook[].tool` written as a pipeline. Checked through `registration_checks`,
    /// the function `CatalogService::register` runs.
    #[test]
    fn retired_kinds_are_refused_in_nested_pipelines_and_workbook_tools() {
        let cases: [(&str, &str, &str); 4] = [
            (
                "nested pipeline item",
                "workflow:\n\
                 \x20 - step: s\n\
                 \x20   tool:\n\
                 \x20     - fetch:\n\
                 \x20         kind: gcs\n\
                 \x20     - shape:\n\
                 \x20         kind: python\n",
                "fetch",
            ),
            (
                "workbook task behind a kind: workbook step",
                "workbook:\n\
                 \x20 - name: load\n\
                 \x20   tool:\n\
                 \x20     kind: snowflake_transfer\n\
                 workflow:\n\
                 \x20 - step: s\n\
                 \x20   tool:\n\
                 \x20     kind: workbook\n\
                 \x20     name: load\n",
                "workbook.load",
            ),
            (
                "workbook task behind a kind: workbook pipeline item",
                "workbook:\n\
                 \x20 - name: load\n\
                 \x20   tool:\n\
                 \x20     kind: playbooks\n\
                 workflow:\n\
                 \x20 - step: s\n\
                 \x20   tool:\n\
                 \x20     - name: first\n\
                 \x20       kind: workbook\n",
                "workbook.load",
            ),
            (
                "workbook task written as a nested pipeline",
                "workbook:\n\
                 \x20 - name: load\n\
                 \x20   tool:\n\
                 \x20     - pull:\n\
                 \x20         kind: secrets\n\
                 workflow:\n\
                 \x20 - step: s\n\
                 \x20   tool:\n\
                 \x20     kind: noop\n",
                "pull",
            ),
        ];
        for (what, src, label) in cases {
            let y = yaml(src);
            let e = registration_checks(&y, "playbook")
                .expect_err(what)
                .to_string();
            assert!(e.contains("retired tool kind(s)"), "{what}: {e}");
            assert!(!e.contains(".."), "{what}: {e}");
            assert!(e.contains(&format!("step '{label}'")), "{what}: {e}");
            let off = tool_kind_offenders(&y);
            assert_eq!(off.len(), 1, "{what}: {off:?}");
            assert_eq!(off[0].step, label, "{what}");
            assert!(
                matches!(off[0].refusal, ToolKindRefusal::Retired(_)),
                "{what}"
            );
        }
    }

    /// `workflow:` is optional at registration; `workbook[]` tools are still walked.
    #[test]
    fn workbook_only_playbooks_are_checked_too() {
        let y = yaml(
            "workbook:\n\
             \x20 - name: load\n\
             \x20   tool:\n\
             \x20     kind: iterator\n",
        );
        let e = registration_checks(&y, "playbook").unwrap_err().to_string();
        assert!(
            e.contains("retired tool kind") && e.contains("step 'workbook.load'"),
            "{e}"
        );
        let ok = yaml("workbook:\n  - name: load\n    tool:\n      kind: python\n");
        assert!(registration_checks(&ok, "playbook").is_ok());
    }

    /// The new shapes are walked for unknown kinds too.
    #[test]
    fn unknown_kinds_in_nested_pipelines_and_workbook_tools_are_refused() {
        let y = yaml(
            "workbook:\n\
             \x20 - name: load\n\
             \x20   tool:\n\
             \x20     kind: bogus_wb\n\
             workflow:\n\
             \x20 - step: s\n\
             \x20   tool:\n\
             \x20     - fetch:\n\
             \x20         kind: bogus_nested\n",
        );
        let e = registration_checks(&y, "playbook").unwrap_err().to_string();
        assert!(
            e.contains("unknown tool kind")
                && e.contains("step 'fetch' has kind 'bogus_nested'")
                && e.contains("step 'workbook.load' has kind 'bogus_wb'"),
            "{e}"
        );
        // Clean nested and workbook shapes stay accepted.
        let ok = yaml(
            "workbook:\n\
             \x20 - name: load\n\
             \x20   tool:\n\
             \x20     kind: python\n\
             workflow:\n\
             \x20 - step: s\n\
             \x20   tool:\n\
             \x20     - fetch:\n\
             \x20         kind: http\n\
             \x20     - name: wb\n\
             \x20       kind: workbook\n",
        );
        assert!(registration_checks(&ok, "playbook").is_ok());
    }

    /// An unknown kind next to a retired one: both are refused, the joined message
    /// takes the unknown-kind framing, and the DSL offenders agree with registration.
    #[test]
    fn an_unknown_kind_next_to_a_retired_one_refuses_both() {
        let y = yaml(
            "workflow:\n\
             \x20 - step: a\n\
             \x20   tool:\n\
             \x20     kind: secrets\n\
             \x20 - step: b\n\
             \x20   tool:\n\
             \x20     kind: totally_bogus_kind\n",
        );
        let e = validate_tool_kinds(&y).unwrap_err().to_string();
        assert!(
            e.contains("unknown tool kind(s)")
                && e.contains("totally_bogus_kind")
                && e.contains("step 'a' uses tool kind 'secrets'"),
            "{e}"
        );
        let off = tool_kind_offenders(&y);
        assert_eq!(off.len(), 2);
        assert_eq!(off[0].step, "a");
        assert_eq!(
            off[0].refusal,
            ToolKindRefusal::Retired("use a `keychain:` entry")
        );
        assert_eq!(off[1].refusal, ToolKindRefusal::Unknown);
        assert_eq!(off[1].kind, "totally_bogus_kind");
    }

    /// A playbook with no workflow (a Subscription, a resource) is not a step DAG
    /// and must not be rejected for having no tool kinds.
    #[test]
    fn no_workflow_is_not_an_error() {
        assert!(validate_tool_kinds(&yaml("kind: Subscription\nspec: {}\n")).is_ok());
    }

    /// Every step is reported, not just the first — an author fixing one at a
    /// time across nine steps is nine round trips.
    #[test]
    fn all_offending_steps_are_reported_not_only_the_first() {
        let y = yaml(
            "workflow:\n\
             \x20 - step: one\n\
             \x20   tool:\n\
             \x20     kind: agent\n\
             \x20 - step: two\n\
             \x20   tool:\n\
             \x20     kind: mcp\n",
        );
        let e = validate_tool_kinds(&y).unwrap_err().to_string();
        assert!(e.contains("one") && e.contains("two"), "{e}");
    }

    /// With the gates closed (the default), a gated kind is still REJECTED at
    /// registration — the #256 property is unchanged — but the message names the flag
    /// instead of implying the kind does not exist, and a truly unknown kind gets no
    /// such hint.
    #[test]
    fn a_gated_off_kind_is_rejected_and_names_its_flag() {
        use noetl_orchestrate_core::playbook::{ToolKindGates, TOOL_KIND_MCP_ENV};
        if ToolKindGates::current() != ToolKindGates::OFF {
            eprintln!("skipping: NOETL_TOOL_KIND_* is set in this test environment");
            return;
        }
        let y = yaml(
            "workflow:\n\
             \x20 - step: call_mcp\n\
             \x20   tool:\n\
             \x20     kind: mcp\n\
             \x20 - step: bogus\n\
             \x20   tool:\n\
             \x20     kind: totally_bogus_kind\n",
        );
        let e = validate_tool_kinds(&y).unwrap_err().to_string();
        assert!(
            e.contains("call_mcp") && e.contains(TOOL_KIND_MCP_ENV),
            "{e}"
        );
        assert!(e.contains("recognised but disabled"), "{e}");
        let bogus_clause = e
            .split("; ")
            .find(|c| c.contains("totally_bogus_kind"))
            .expect("the bogus step is reported");
        assert!(
            !bogus_clause.contains("NOETL_TOOL_KIND"),
            "an unknown kind must not be told a flag will fix it: {bogus_clause}"
        );
        let valid = e
            .split("Valid kinds: ")
            .nth(1)
            .and_then(|rest| rest.split(". ").next())
            .expect("the valid set is offered");
        assert!(
            !valid.split(", ").any(|k| k == "mcp" || k == "agent"),
            "a gated-off kind must not appear in the advertised valid set: {valid}"
        );
    }

    /// A one-step playbook whose `tool:` is the given flow-style YAML.
    fn step_with_tool(tool: &str) -> serde_yaml::Value {
        yaml(&format!("workflow:\n  - step: s\n    tool: {tool}\n"))
    }

    /// The registration error of a one-step playbook, which must be refused.
    fn refused(tool: &str) -> String {
        registration_checks(&step_with_tool(tool), "playbook")
            .expect_err(tool)
            .to_string()
    }

    /// Every `label=kind` the workflow collector sees in a one-step playbook.
    fn kinds_of(tool: &str) -> Vec<String> {
        let y = step_with_tool(tool);
        let mut found = Vec::new();
        collect_tool_kinds(y.get("workflow").expect("workflow"), None, &mut found);
        found.iter().map(|(l, k)| format!("{l}={k}")).collect()
    }

    #[test]
    fn valid_kinds_nested_in_a_task_sequence_are_accepted() {
        for key in ["tool_config", "tasks"] {
            let tool = format!(
                "{{kind: task_sequence, {key}: [{{a: {{kind: python}}}}, {{b: {{kind: http}}}}]}}"
            );
            let y = step_with_tool(&tool);
            assert!(registration_checks(&y, "playbook").is_ok(), "{key}");
            // Accepted because they were checked, not because they were missed.
            assert_eq!(
                kinds_of(&tool),
                [
                    "s=task_sequence".to_string(),
                    format!("s.{key}.a=python"),
                    format!("s.{key}.b=http"),
                ]
            );
        }
    }

    #[test]
    fn unknown_and_retired_kinds_nested_in_a_task_sequence_are_refused() {
        for key in ["tool_config", "tasks"] {
            for (kind, framing) in [
                ("result_fetch", "unknown tool kind(s)"),
                ("totally_bogus_kind", "unknown tool kind(s)"),
                ("secrets", "retired tool kind(s)"),
            ] {
                let e = refused(&format!(
                    "{{kind: task_sequence, {key}: [{{ok: {{kind: noop}}}}, {{bad: {{kind: {kind}}}}}]}}"
                ));
                assert!(
                    e.contains(framing)
                        && e.contains(&format!("step 's.{key}.bad'"))
                        && e.contains(&format!("kind '{kind}'")),
                    "{key}/{kind}: {e}"
                );
            }
        }
    }

    /// A templated kind is refused at the top level, so it is refused nested too, with
    /// the same wording.
    #[test]
    fn a_templated_nested_kind_is_refused_like_a_top_level_one() {
        let top = refused("{kind: '{{ workload.k }}'}");
        let nested = refused("{kind: task_sequence, tasks: [{a: {kind: '{{ workload.k }}'}}]}");
        assert!(
            top.contains("step 's' has kind '{{ workload.k }}'"),
            "{top}"
        );
        assert_eq!(nested, top.replace("step 's'", "step 's.tasks.a'"));
    }

    #[test]
    fn a_gated_kind_nested_in_a_task_sequence_is_refused_and_names_its_flag() {
        use noetl_orchestrate_core::playbook::{ToolKind, ToolKindGates, TOOL_KIND_MCP_ENV};
        let tool = "{kind: task_sequence, tasks: [{call: {kind: mcp}}]}";

        // Under explicit closed gates, so this half runs whatever the environment says.
        assert_eq!(kinds_of(tool), ["s=task_sequence", "s.tasks.call=mcp"]);
        let refusal = ToolKind::Mcp
            .admission_error("s.tasks.call", ToolKindGates::OFF)
            .expect("mcp is refused with its gate closed");
        assert!(
            refusal.contains("step 's.tasks.call'") && refusal.contains(TOOL_KIND_MCP_ENV),
            "{refusal}"
        );

        // Registration reads the process-wide gates.
        if ToolKindGates::current() != ToolKindGates::OFF {
            eprintln!("skipping: NOETL_TOOL_KIND_* is set in this test environment");
            return;
        }
        let e = refused(tool);
        assert!(e.contains(&refusal), "{e}");
    }

    #[test]
    fn deeper_task_sequence_nesting_is_checked() {
        let e = refused(
            "{kind: task_sequence, tasks: [{outer: {kind: task_sequence, \
             tool_config: [{inner: {kind: result_fetch}}]}}]}",
        );
        assert!(
            e.contains("step 's.tasks.outer.tool_config.inner' has kind 'result_fetch'"),
            "{e}"
        );
    }

    #[test]
    fn a_task_sequence_in_a_workbook_tool_is_checked() {
        let doc = |kind: &str| {
            yaml(&format!(
                "workbook:\n  - name: load\n    tool: {{kind: task_sequence, tasks: [{{a: {{kind: {kind}}}}}]}}\n"
            ))
        };
        assert!(registration_checks(&doc("python"), "playbook").is_ok());
        let e = registration_checks(&doc("result_fetch"), "playbook")
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("step 'workbook.load.tasks.a' has kind 'result_fetch'"),
            "{e}"
        );
    }

    /// A `task_sequence` that is itself an outer pipeline item, flat or labelled.
    #[test]
    fn a_task_sequence_in_an_outer_pipeline_is_checked() {
        for tool in [
            "[{name: seq, kind: task_sequence, tasks: [{a: {kind: result_fetch}}]}]",
            "[{seq: {kind: task_sequence, tasks: [{a: {kind: result_fetch}}]}}]",
        ] {
            let e = refused(tool);
            assert!(
                e.contains("step 'seq.tasks.a' has kind 'result_fetch'"),
                "{tool}: {e}"
            );
        }
    }

    /// `tool_config` wins over `tasks` whenever it is present, as on the worker: the
    /// list the worker ignores is not checked, even when `tool_config` is unusable.
    #[test]
    fn tool_config_takes_precedence_over_tasks() {
        let e = refused(
            "{kind: task_sequence, tasks: [{a: {kind: noop}}], tool_config: [{b: {kind: bogus}}]}",
        );
        assert!(e.contains("step 's.tool_config.b' has kind 'bogus'"), "{e}");
        for tool_config in ["[{b: {kind: noop}}]", "null", "{b: {kind: noop}}", "text"] {
            let y = step_with_tool(&format!(
                "{{kind: task_sequence, tasks: [{{a: {{kind: bogus}}}}], tool_config: {tool_config}}}"
            ));
            assert!(
                registration_checks(&y, "playbook").is_ok(),
                "tool_config: {tool_config}"
            );
        }
    }

    /// `kind` inside ordinary data is not a tool kind.
    #[test]
    fn unrelated_data_is_not_read_as_nested_tasks() {
        for tool in [
            // Not a task_sequence.
            "{kind: python, tasks: [{a: {kind: bogus}}], tool_config: [{b: {kind: bogus}}]}",
            // `tasks` below another key of a task_sequence, or data in a task's arguments.
            "{kind: task_sequence, input: {tasks: [{a: {kind: bogus}}]}, tasks: [{b: {kind: noop}}]}",
            "{kind: task_sequence, tasks: [{a: {kind: python, args: {rec: {kind: bogus}}}}]}",
        ] {
            let y = step_with_tool(tool);
            assert!(registration_checks(&y, "playbook").is_ok(), "{tool}");
        }
    }

    /// An outer pipeline item may be labelled `kind`; its inner spec is the tool.
    #[test]
    fn an_outer_pipeline_item_labelled_kind_is_checked() {
        let ok = "[{kind: {kind: python}}]";
        assert!(registration_checks(&step_with_tool(ok), "playbook").is_ok());
        assert_eq!(kinds_of(ok), ["s=python"]);
        let e = refused("[{kind: {kind: result_fetch}}]");
        assert!(e.contains("step 's' has kind 'result_fetch'"), "{e}");
        let e = refused("[{kind: {kind: task_sequence, tasks: [{a: {kind: bogus}}]}}]");
        assert!(e.contains("step 's.tasks.a' has kind 'bogus'"), "{e}");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_playbook_with_tool_eval_still_passes_the_registration_checks() {
        let doc: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: t\n  path: t/p\nworkflow:\n  - step: start\n    tool:\n      kind: noop\n      eval:\n        - expr: \"true\"\n          do: continue\n",
        )
        .unwrap();
        // Warned about (counted), never refused.
        assert_eq!(warn_inert_tool_eval("t/p", "playbook", &doc), 1);
        assert!(registration_checks(&doc, "playbook").is_ok());
        // Nothing to warn about: zero.
        let none: serde_yaml::Value = serde_yaml::from_str(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: t\n  path: t/p\nworkflow:\n  - step: start\n    tool:\n      kind: noop\n",
        )
        .unwrap();
        assert_eq!(warn_inert_tool_eval("t/p", "playbook", &none), 0);
    }

    #[test]
    fn inert_tool_eval_is_found_at_every_tool_position() {
        let doc = |body: &str| -> serde_yaml::Value {
            serde_yaml::from_str(&format!(
                "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: t\n  path: t/p\nworkflow:\n{body}"
            ))
            .unwrap()
        };
        // Single tool with an eval block.
        let one = doc("  - step: a\n    tool:\n      kind: noop\n      eval:\n        - expr: \"true\"\n          do: continue\n");
        assert_eq!(inert_tool_eval_paths(&one, "playbook").len(), 1);
        // A pipeline of two tools, one with eval.
        let two = doc("  - step: a\n    tool:\n      - name: x\n        kind: noop\n      - name: y\n        kind: noop\n        eval:\n          - expr: \"true\"\n            do: continue\n");
        assert_eq!(inert_tool_eval_paths(&two, "playbook").len(), 1);
        // No eval: nothing to warn about; other kinds are never scanned.
        let none = doc("  - step: a\n    tool:\n      kind: noop\n");
        assert!(inert_tool_eval_paths(&none, "playbook").is_empty());
        assert!(inert_tool_eval_paths(&one, "subscription").is_empty());
    }

    use super::*;

    fn yaml(s: &str) -> serde_yaml::Value {
        serde_yaml::from_str(s).unwrap()
    }

    #[test]
    fn valid_pull_continuous_subscription() {
        let v = yaml(
            r#"
apiVersion: noetl.io/v1
kind: Subscription
metadata: { name: iot, path: subscriptions/iot }
spec:
  source: pubsub
  mode: pull
  activation: continuous
  auth: pubsub_iot
  subscription: "projects/acme/subscriptions/sensors"
  dispatch: { playbook: domain/ingest, payload_from: message.json, execution_pool: iot }
  headers:
    directives:
      - header: x-noetl-pool
        controls: dispatch.execution_pool
        allowed: ["iot"]
"#,
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn valid_pull_with_spool_buffer_and_ack() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: nats
  mode: pull
  stream: IOT
  consumer: iot-drain
  dispatch: { playbook: domain/ingest, execution_pool: iot }
  spool:
    mode: buffer_and_ack
    backend: nats_object
    bucket: noetl_spool_iot
    ordering: per_key
    ordering_key: device_id
    circuit:
      trip_after: 3
      probe_after_ms: 5000
      downstream:
        - { name: warehouse, type: http, target: "http://wh/health" }
    drain: { on_recovery: ordered_then_live }
"#,
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn spool_off_needs_no_backend() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  spool: { mode: off }\n",
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn spool_buffer_and_ack_requires_bucket() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  spool: { mode: buffer_and_ack, backend: nats_object }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("bucket"));
    }

    #[test]
    fn spool_gcs_requires_bucket() {
        // gcs (like nats_object/s3) requires a bucket...
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  spool: { mode: buffer_and_ack, backend: gcs }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("bucket"));
    }

    #[test]
    fn spool_gcs_without_credential_is_valid_adc() {
        // ...but `credential` is optional: a gcs spool with just a bucket is
        // valid (ADC / Workload Identity — the Cloud Run path, #90 Phase 5).
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  spool: { mode: buffer_and_ack, backend: gcs, bucket: b }\n",
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn spool_interleave_global_rejected() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  spool: { mode: buffer_and_ack, backend: local_disk, path: /tmp/s, ordering: global, drain: { on_recovery: interleave } }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("interleave"));
    }

    #[test]
    fn spool_bad_mode_rejected() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  spool: { mode: bogus }\n",
        );
        assert!(validate_subscription_spec(&v).is_err());
    }

    #[test]
    fn valid_push_subscription_hmac() {
        let v = yaml(
            r#"
kind: Subscription
metadata: { name: stripe, path: subscriptions/stripe }
spec:
  source: webhook
  mode: push
  ingress:
    gateway_path: /ingress/stripe
    verify:
      type: hmac_sha256
      header: "Stripe-Signature"
      secret: "stripe_webhook_secret"
  dispatch: { playbook: domain/handle_stripe }
"#,
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn valid_push_subscription_stripe_signature() {
        let v = yaml(
            r#"
kind: Subscription
metadata: { name: stripe-test, path: muno/subscriptions/stripe-test }
spec:
  source: webhook
  mode: push
  ingress:
    gateway_path: /ingress/stripe-test
    verify:
      type: stripe_signature
      header: stripe-signature
      secret: stripe_webhook_test
      tolerance_secs: 300
  dispatch: { playbook: muno/playbooks/payments-webhook }
"#,
        );
        assert!(validate_subscription_spec(&v).is_ok());
        // header is optional for stripe_signature (gateway defaults it).
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: webhook
  mode: push
  ingress: { gateway_path: /ingress/s, verify: { type: stripe_signature, secret: a } }
  dispatch: { playbook: p }
"#,
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn push_stripe_signature_missing_secret_or_bad_tolerance_rejected() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: webhook
  mode: push
  ingress: { gateway_path: /ingress/s, verify: { type: stripe_signature } }
  dispatch: { playbook: p }
"#,
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("verify.secret"));
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: webhook
  mode: push
  ingress:
    gateway_path: /ingress/s
    verify: { type: stripe_signature, secret: a, tolerance_secs: 0 }
  dispatch: { playbook: p }
"#,
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("tolerance_secs"));
    }

    fn stripe_dedup_spec(verify_extra: &str) -> serde_yaml::Value {
        yaml(&format!(
            r#"
kind: Subscription
spec:
  source: webhook
  mode: push
  ingress:
    gateway_path: /ingress/s
    verify: {{ type: stripe_signature, secret: a{verify_extra} }}
  dispatch: {{ playbook: p }}
"#
        ))
    }

    #[test]
    fn push_stripe_dedup_fields_accepted() {
        for extra in [
            "",
            ", dedup_event_id: true",
            ", dedup_event_id: false",
            ", dedup_event_id: true, dedup_window_secs: 3600",
            ", dedup_event_id: true, dedup_window_secs: 259200, tolerance_secs: 300",
            // No server upper bound: the gateway clamps (u64::MAX is safe there).
            ", dedup_event_id: true, dedup_window_secs: 18446744073709551615",
        ] {
            let v = stripe_dedup_spec(extra);
            assert!(
                validate_subscription_spec(&v).is_ok(),
                "expected accept for {extra:?}: {:?}",
                validate_subscription_spec(&v)
            );
        }
    }

    #[test]
    fn push_stripe_bad_dedup_event_id_rejected() {
        for extra in [
            ", dedup_event_id: ~",
            ", dedup_event_id: null",
            ", dedup_event_id: 'true'",
            ", dedup_event_id: \"false\"",
            ", dedup_event_id: 1",
            // YAML 1.1 booleans are plain strings under serde_yaml 0.9 (YAML 1.2).
            ", dedup_event_id: yes",
            ", dedup_event_id: on",
        ] {
            let err = validate_subscription_spec(&stripe_dedup_spec(extra)).unwrap_err();
            let msg = format!("{err}");
            assert!(msg.contains("dedup_event_id"), "{extra:?}: {msg}");
            assert!(msg.contains("boolean"), "{extra:?}: {msg}");
        }
    }

    #[test]
    fn push_stripe_bad_dedup_window_rejected() {
        for extra in [
            ", dedup_event_id: true, dedup_window_secs: 0",
            ", dedup_event_id: true, dedup_window_secs: -1",
            ", dedup_event_id: true, dedup_window_secs: '300'",
            ", dedup_event_id: true, dedup_window_secs: 1.5",
            ", dedup_event_id: true, dedup_window_secs: ~",
        ] {
            let err = validate_subscription_spec(&stripe_dedup_spec(extra)).unwrap_err();
            let msg = format!("{err}");
            assert!(msg.contains("dedup_window_secs"), "{extra:?}: {msg}");
            assert!(msg.contains("positive integer"), "{extra:?}: {msg}");
        }
    }

    #[test]
    fn push_stripe_dedup_window_above_u64_max_rejected_at_parse() {
        // serde_yaml 0.9 refuses an integer above u64::MAX outright, so the
        // registration fails as invalid YAML before spec validation runs.
        let src = "kind: Subscription\nmetadata: { path: s }\nspec:\n  source: webhook\n  \
                   mode: push\n  ingress:\n    gateway_path: /ingress/s\n    verify: { type: \
                   stripe_signature, secret: a, dedup_event_id: true, \
                   dedup_window_secs: 18446744073709551616 }\n  dispatch: { playbook: p }\n";
        let err = registration_identity(src, "playbook").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("Invalid YAML"), "{msg}");
        assert!(msg.contains("dedup_window_secs"), "{msg}");
    }

    #[test]
    fn push_stripe_dedup_window_without_dedup_enabled_rejected() {
        for extra in [
            ", dedup_window_secs: 3600",
            ", dedup_event_id: false, dedup_window_secs: 3600",
        ] {
            let err = validate_subscription_spec(&stripe_dedup_spec(extra)).unwrap_err();
            let msg = format!("{err}");
            assert!(
                msg.contains("dedup_window_secs") && msg.contains("dedup_event_id: true"),
                "{extra:?}: {msg}"
            );
        }
    }

    #[test]
    fn push_dedup_fields_rejected_on_non_stripe_types() {
        let bases = [
            "type: hmac_sha256, header: X-Sig, secret: a",
            "type: bearer, secret: a",
            "type: pubsub_oidc, audience: aud, service_account: sa@x.iam.gserviceaccount.com",
        ];
        let extras = [
            ("dedup_event_id", "dedup_event_id: true"),
            ("dedup_event_id", "dedup_event_id: false"),
            ("dedup_event_id", "dedup_event_id: ~"),
            ("dedup_window_secs", "dedup_window_secs: 3600"),
            ("dedup_window_secs", "dedup_window_secs: ~"),
        ];
        for base in bases {
            // Positive control: the base subscription is valid without dedup.
            let ok = yaml(&format!(
                "kind: Subscription\nspec:\n  source: webhook\n  mode: push\n  ingress:\n    \
                 gateway_path: /ingress/s\n    verify: {{ {base} }}\n  dispatch: {{ playbook: p }}\n"
            ));
            assert!(validate_subscription_spec(&ok).is_ok(), "{base}");
            for (field, extra) in extras {
                let v = yaml(&format!(
                    "kind: Subscription\nspec:\n  source: webhook\n  mode: push\n  ingress:\n    \
                     gateway_path: /ingress/s\n    verify: {{ {base}, {extra} }}\n  \
                     dispatch: {{ playbook: p }}\n"
                ));
                let err = validate_subscription_spec(&v).unwrap_err();
                let msg = format!("{err}");
                assert!(
                    msg.contains(field) && msg.contains("stripe_signature"),
                    "{base} + {extra}: {msg}"
                );
            }
        }
    }

    #[test]
    fn valid_push_subscription_bearer() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: webhook
  mode: push
  ingress: { gateway_path: /ingress/hook, verify: { type: bearer, secret: "hook_token" } }
  dispatch: { playbook: domain/handle }
"#,
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn valid_push_subscription_pubsub_oidc() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: pubsub
  mode: push
  ingress:
    gateway_path: /ingress/billing
    verify:
      type: pubsub_oidc
      audience: "https://gw.noetl.acme/ingress/billing"
      service_account: "pubsub-push@acme.iam.gserviceaccount.com"
  dispatch: { playbook: domain/handle_billing }
"#,
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn push_without_ingress_rejected() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: webhook\n  mode: push\n  dispatch: { playbook: p }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("ingress"));
    }

    #[test]
    fn push_verify_none_rejected() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: webhook
  mode: push
  ingress: { gateway_path: /ingress/x, verify: { type: none } }
  dispatch: { playbook: p }
"#,
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("verify.type"));
    }

    #[test]
    fn push_hmac_missing_secret_rejected() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: webhook
  mode: push
  ingress: { gateway_path: /ingress/x, verify: { type: hmac_sha256, header: X-Sig } }
  dispatch: { playbook: p }
"#,
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("verify.secret"));
    }

    #[test]
    fn push_oidc_missing_audience_rejected() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: pubsub
  mode: push
  ingress: { gateway_path: /ingress/x, verify: { type: pubsub_oidc, service_account: sa@x.iam } }
  dispatch: { playbook: p }
"#,
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("verify.audience"));
    }

    #[test]
    fn push_relative_gateway_path_rejected() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: webhook
  mode: push
  ingress: { gateway_path: ingress/x, verify: { type: bearer, secret: t } }
  dispatch: { playbook: p }
"#,
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("absolute path"));
    }

    #[test]
    fn missing_spec_rejected() {
        let v = yaml("kind: Subscription\nmetadata: { name: x, path: p }\n");
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("'spec'"));
    }

    #[test]
    fn bad_source_rejected() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: rabbitmq\n  mode: pull\n  dispatch: { playbook: p }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("source"));
    }

    #[test]
    fn missing_dispatch_playbook_rejected() {
        let v = yaml("kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  dispatch: {}\n");
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("dispatch.playbook"));
    }

    #[test]
    fn bad_mode_rejected() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: streaming\n  dispatch: { playbook: p }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("mode"));
    }

    #[test]
    fn bad_activation_rejected() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  activation: bogus\n  dispatch: { playbook: p }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("activation"));
    }

    // -----------------------------------------------------------------------
    // Phase 7 — dedup / limits / batch-dispatch validation
    // -----------------------------------------------------------------------

    #[test]
    fn valid_dedup_and_limits_and_batch() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: nats
  mode: pull
  stream: ORDERS
  consumer: orders-drain
  dispatch: { playbook: domain/order, batch_dispatch: true, batch_max: 200 }
  dedup: { enabled: true, window_secs: 600 }
  limits: { max_in_flight: 1000, max_dispatch_per_sec: 200 }
"#,
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }

    #[test]
    fn dedup_bad_window_rejected() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  dedup: { enabled: true, window_secs: 0 }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("dedup.window_secs"));
    }

    #[test]
    fn dedup_enabled_must_be_bool() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  dedup: { enabled: \"yes\" }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("dedup.enabled"));
    }

    #[test]
    fn limits_bad_rate_rejected() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p }\n  limits: { max_dispatch_per_sec: 0 }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("limits.max_dispatch_per_sec"));
    }

    #[test]
    fn batch_max_must_be_positive_and_bounded() {
        let zero = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p, batch_max: 0 }\n",
        );
        assert!(
            format!("{}", validate_subscription_spec(&zero).unwrap_err()).contains("batch_max")
        );
        let huge = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p, batch_max: 5000 }\n",
        );
        assert!(
            format!("{}", validate_subscription_spec(&huge).unwrap_err()).contains("batch_max")
        );
    }

    #[test]
    fn batch_dispatch_must_be_bool() {
        let v = yaml(
            "kind: Subscription\nspec:\n  source: nats\n  mode: pull\n  stream: S\n  consumer: C\n  dispatch: { playbook: p, batch_dispatch: 1 }\n",
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("batch_dispatch"));
    }

    #[test]
    fn malformed_directives_rejected() {
        let v = yaml(
            r#"
kind: Subscription
spec:
  source: nats
  mode: pull
  dispatch: { playbook: p }
  headers:
    directives:
      - controls: dispatch.playbook
"#,
        );
        let err = validate_subscription_spec(&v).unwrap_err();
        assert!(format!("{err}").contains("header"));
    }

    #[test]
    fn no_workflow_dag_required() {
        // A subscription with NO workflow/steps block validates fine — the
        // type does not require a step DAG.
        let v = yaml(
            "kind: Subscription\nspec:\n  source: kafka\n  mode: pull\n  dispatch: { playbook: domain/x }\n",
        );
        assert!(validate_subscription_spec(&v).is_ok());
    }
}

#[cfg(test)]
mod catalog_paging {
    use super::*;

    fn req() -> CatalogEntriesRequest {
        CatalogEntriesRequest::default()
    }

    /// ⭐ noetl/server#436. The defaults must preserve the historical result
    /// SET while dropping the historical result SIZE.
    #[test]
    fn the_defaults_keep_every_record_and_drop_only_the_bodies() {
        let o = resolve_catalog_paging(&req()).expect("defaults are valid");
        assert_eq!(o.limit, None, "no default page — see CatalogEntries::total");
        assert_eq!(o.offset, 0);
        assert!(
            !o.latest_only,
            "defaulting to latest_only would silently drop every superseded \
             version — 2539 entries -> 346 on prod — without the caller asking"
        );
        assert!(
            !o.include_content,
            "bodies are 97.4% of the response and are the actual defect"
        );
    }

    /// Negatives are rejected with a message that names the offender, matching
    /// `services::execution::resolve_paging`.
    #[test]
    fn a_negative_window_is_rejected_not_silently_clamped() {
        let mut r = req();
        r.limit = Some(-1);
        let e = resolve_catalog_paging(&r).expect_err("a negative limit is invalid");
        assert!(e.contains("-1"), "the error must name the value, got: {e}");

        let mut r = req();
        r.offset = Some(-5);
        let e = resolve_catalog_paging(&r).expect_err("a negative offset is invalid");
        assert!(e.contains("-5"), "the error must name the value, got: {e}");
    }

    /// Explicit values pass through unchanged — there is no cap to apply.
    #[test]
    fn an_explicit_window_is_honoured_as_asked() {
        let mut r = req();
        r.limit = Some(5000);
        r.offset = Some(10);
        r.latest_only = true;
        r.include_content = true;
        let o = resolve_catalog_paging(&r).unwrap();
        assert_eq!(
            o.limit,
            Some(5000),
            "a caller that asks for 5000 gets 5000: capping rows does not bound \
             this response (the largest single prod entry is 509 KB), and a cap \
             that pretended otherwise would be false reassurance"
        );
        assert_eq!(o.offset, 10);
        assert!(o.latest_only && o.include_content);
    }
}

#[cfg(test)]
mod tool_retry_validation_tests {
    use super::*;

    fn pb(tool: &str) -> serde_yaml::Value {
        let src = format!("workflow:\n  - step: call_api\n    tool:\n{tool}");
        serde_yaml::from_str(&src).expect("test yaml parses")
    }

    fn errors(y: &serde_yaml::Value) -> Vec<RetryFinding> {
        tool_retry_findings(y)
            .into_iter()
            .filter(|f| f.severity == RetrySeverity::Error)
            .collect()
    }

    /// Positive controls: every shape noetl-tools `RetryConfig::from_value`
    /// accepts registers (the two legacy shapes live playbooks carry, the
    /// canonical shape, and each alias / lenient value form the parser allows).
    #[test]
    fn every_shape_the_tools_parser_accepts_is_accepted() {
        for tool in [
            // legacy: ops troubleshoot agents / amadeus, and the e2e regression suite
            "      kind: http\n      retry:\n        max_attempts: 3\n        retry_on_status: [429, 500, 502, 503, 504]\n        backoff_seconds: 2\n",
            "      kind: python\n      retry:\n        max_attempts: 2\n        retry_on: [\"timeout\", \"connection_error\"]\n        backoff: 5\n",
            // canonical
            "      kind: http\n      retry:\n        max_retries: 3\n        initial_delay_ms: 500\n        backoff_multiplier: 2.0\n        max_delay_ms: 10000\n",
            // second-based aliases
            "      kind: http\n      retry:\n        initial_delay: 0.5\n        max_delay: 30\n",
            // strategy names, any case, plus `constant`; a strategy does not claim the delay
            "      kind: http\n      retry:\n        max_attempts: 3\n        backoff: exponential\n",
            "      kind: http\n      retry:\n        backoff: FIXED\n",
            "      kind: http\n      retry:\n        backoff: constant\n",
            "      kind: http\n      retry:\n        backoff: linear\n        backoff_seconds: 2\n",
            // empty block = defaults; max_attempts 0 / 1 = no retry
            "      kind: http\n      retry: {}\n",
            "      kind: http\n      retry:\n        max_attempts: 0\n",
            "      kind: http\n      retry:\n        max_attempts: 1\n",
            // numeric strings and integral floats
            "      kind: http\n      retry:\n        max_attempts: \"4\"\n        backoff_seconds: \"0.5\"\n",
            "      kind: http\n      retry:\n        max_retries: 2.0\n",
            "      kind: http\n      retry:\n        backoff: \"5\"\n",
            // a scalar is a one-element list
            "      kind: http\n      retry:\n        retry_on_status: 503\n        retry_on: timeout\n",
            "      kind: http\n      retry:\n        retry_on_status: \"503\"\n",
            // every category and alias, case/space-insensitive
            "      kind: http\n      retry:\n        retry_on: [timeout, http, database, io, process, execution, connection, connection_error, \" Timeout \"]\n",
            // templates are only known after rendering
            "      kind: http\n      retry:\n        max_attempts: \"{{ workload.attempts }}\"\n",
            "      kind: http\n      retry: \"{{ workload.retry }}\"\n",
            // explicit null = no retry
            "      kind: http\n      retry: null\n",
        ] {
            let y = pb(tool);
            assert!(tool_retry_findings(&y).is_empty(), "{tool}: {:?}", tool_retry_findings(&y));
            assert!(validate_tool_retry(&y).is_ok(), "{tool}");
            assert!(registration_checks(&y, "playbook").is_ok(), "{tool}");
        }
    }

    /// The tools parser rejects a non-mapping `retry:` (`true`, `false`, an
    /// integer), so registration does too, and the message gives the mapping form.
    #[test]
    fn a_non_mapping_retry_is_rejected_with_the_mapping_form() {
        for value in ["true", "false", "4", "0", "[1]", "often"] {
            let y = pb(&format!("      kind: http\n      retry: {value}\n"));
            let errs = errors(&y);
            assert_eq!(errs.len(), 1, "{value}: {errs:?}");
            assert_eq!(errs[0].rule, "retry_value", "{value}");
            assert!(
                errs[0].message.contains("retry: {max_attempts: 3}"),
                "{value}: {}",
                errs[0].message
            );
            assert!(registration_checks(&y, "playbook").is_err(), "{value}");
        }
    }

    /// Values the worker accepts but clamps are warned about, not rejected.
    #[test]
    fn clamped_values_are_warnings() {
        for tool in [
            "        max_retries: 50\n",
            "        max_attempts: 12\n",
            "        max_delay_ms: 600000\n",
            "        max_delay: 61\n",
        ] {
            let y = pb(&format!("      kind: http\n      retry:\n{tool}"));
            let all = tool_retry_findings(&y);
            assert_eq!(all.len(), 1, "{tool}: {all:?}");
            assert_eq!(all[0].severity, RetrySeverity::Warning, "{tool}");
            assert_eq!(all[0].rule, "retry_clamped", "{tool}");
            assert!(validate_tool_retry(&y).is_ok(), "{tool}");
        }
        let y =
            pb("      kind: http\n      retry:\n        max_attempts: 11\n        max_delay: 60\n");
        assert!(tool_retry_findings(&y).is_empty());
    }

    #[test]
    fn an_unknown_key_is_rejected_naming_step_and_key() {
        let y = pb("      kind: http\n      retry:\n        max_attempt: 3\n");
        let e = validate_tool_retry(&y).unwrap_err().to_string();
        assert!(e.contains("call_api"), "{e}");
        assert!(e.contains("max_attempt'"), "{e}");
        assert!(
            e.contains("max_attempts"),
            "the allowed keys are offered: {e}"
        );
        assert!(registration_checks(&y, "playbook").is_err());

        // retry_when / stop_when are not implemented; refused rather than ignored,
        // pointing at the policy-rule alternative.
        for key in ["retry_when", "stop_when"] {
            let y = pb(&format!(
                "      kind: http\n      retry:\n        {key}: \"{{{{ true }}}}\"\n"
            ));
            let errs = errors(&y);
            assert_eq!(errs.len(), 1, "{key}: {errs:?}");
            assert_eq!(errs[0].rule, "retry_unknown_key");
            assert!(
                errs[0].message.contains("spec.policy.rules"),
                "{}",
                errs[0].message
            );
        }
    }

    /// Same conflict slots as the tools parser's `claim`.
    #[test]
    fn two_keys_for_the_same_setting_are_rejected() {
        for pair in [
            "max_retries: 2\n        max_attempts: 3",
            "initial_delay_ms: 1\n        backoff_seconds: 2",
            "initial_delay_ms: 1\n        initial_delay: 2",
            "initial_delay: 1\n        backoff_seconds: 2",
            "backoff: 1\n        backoff_seconds: 2",
            "backoff: \"1\"\n        initial_delay_ms: 2",
            "max_delay_ms: 1000\n        max_delay: 2",
        ] {
            let y = pb(&format!("      kind: http\n      retry:\n        {pair}\n"));
            let errs = errors(&y);
            assert_eq!(errs.len(), 1, "{pair}: {errs:?}");
            assert_eq!(errs[0].rule, "retry_count_conflict", "{pair}");
            assert!(errs[0].message.contains("call_api"));
        }
    }

    #[test]
    fn wrong_value_types_are_rejected() {
        for (tool, key) in [
            ("max_attempts: three", "max_attempts"),
            ("max_attempts: true", "max_attempts"),
            ("max_retries: -1", "max_retries"),
            ("max_retries: 1.5", "max_retries"),
            ("initial_delay_ms: 1.5", "initial_delay_ms"),
            ("initial_delay: -1", "initial_delay"),
            ("max_delay: soon", "max_delay"),
            ("backoff_seconds: soon", "backoff_seconds"),
            ("backoff_seconds: .inf", "backoff_seconds"),
            ("backoff: wobbly", "backoff"),
            ("backoff: -2", "backoff"),
            ("backoff_multiplier: 0", "backoff_multiplier"),
            ("backoff_multiplier: 0.5", "backoff_multiplier"),
            ("retry_on_status: [200, 99]", "retry_on_status"),
            ("retry_on_status: [600]", "retry_on_status"),
            ("retry_on_status: \"abc\"", "retry_on_status"),
            ("retry_on: [1, 2]", "retry_on"),
            ("retry_on: [timout]", "retry_on"),
            ("retry_on: rate_limit", "retry_on"),
        ] {
            let y = pb(&format!("      kind: http\n      retry:\n        {tool}\n"));
            let errs = errors(&y);
            assert_eq!(errs.len(), 1, "{tool}: {errs:?}");
            assert_eq!(errs[0].rule, "retry_value", "{tool}");
            assert!(errs[0].message.contains(key), "{tool}: {}", errs[0].message);
        }
        let y = pb("      kind: http\n      retry: [1]\n");
        assert_eq!(errors(&y)[0].rule, "retry_value");
    }

    #[test]
    fn retry_on_a_child_dispatching_kind_is_rejected() {
        for kind in ["playbook", "playbooks", "agent"] {
            let y = pb(&format!(
                "      kind: {kind}\n      path: x/y\n      retry:\n        max_attempts: 2\n        retry_on: [\"timeout\"]\n"
            ));
            let errs = errors(&y);
            assert_eq!(errs.len(), 1, "{kind}: {errs:?}");
            assert_eq!(errs[0].rule, "retry_on_child_kind");
            assert!(
                errs[0].message.contains("second child execution"),
                "{}",
                errs[0].message
            );
            assert!(validate_tool_retry(&y).is_err());
        }
    }

    /// The list form of `tool:` (and nested task sequences) is walked too, and the
    /// tool item's own name is reported.
    #[test]
    fn list_form_tools_are_checked() {
        let y: serde_yaml::Value = serde_yaml::from_str(
            "workflow:\n  - step: s\n    tool:\n      - name: fetch\n        kind: http\n        retry:\n          bogus: 1\n",
        )
        .unwrap();
        let errs = errors(&y);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(errs[0].step, "fetch");
    }

    /// Both pipeline item shapes `PipelineItem` decodes — flat (`- name: a` +
    /// `kind:`) and nested label-as-key (`- a: {kind: ...}`) — are walked, each
    /// reported under its own label, for every rule: unknown keys, child-kind
    /// retries, and the append-transfer warning. Checked through
    /// `registration_checks`, the function `CatalogService::register` runs.
    #[test]
    fn both_pipeline_item_forms_are_checked() {
        for (form, src) in [
            (
                "flat",
                "workflow:\n\
                 \x20 - step: s\n\
                 \x20   tool:\n\
                 \x20     - name: fetch\n\
                 \x20       kind: http\n\
                 \x20       retry:\n\
                 \x20         bogus: 1\n\
                 \x20     - name: child\n\
                 \x20       kind: playbook\n\
                 \x20       path: x/y\n\
                 \x20       retry:\n\
                 \x20         max_attempts: 2\n\
                 \x20     - name: load\n\
                 \x20       kind: transfer\n\
                 \x20       retry:\n\
                 \x20         max_attempts: 2\n",
            ),
            (
                "nested",
                "workflow:\n\
                 \x20 - step: s\n\
                 \x20   tool:\n\
                 \x20     - fetch:\n\
                 \x20         kind: http\n\
                 \x20         retry:\n\
                 \x20           bogus: 1\n\
                 \x20     - child:\n\
                 \x20         kind: playbook\n\
                 \x20         path: x/y\n\
                 \x20         retry:\n\
                 \x20           max_attempts: 2\n\
                 \x20     - load:\n\
                 \x20         kind: transfer\n\
                 \x20         retry:\n\
                 \x20           max_attempts: 2\n",
            ),
        ] {
            let y: serde_yaml::Value = serde_yaml::from_str(src).unwrap();
            let all = tool_retry_findings(&y);
            let got: Vec<(&str, &str)> = all.iter().map(|f| (f.step.as_str(), f.rule)).collect();
            assert_eq!(
                got,
                [
                    ("fetch", "retry_unknown_key"),
                    ("child", "retry_on_child_kind"),
                    ("load", "retry_on_append_transfer"),
                ],
                "{form}: {all:?}"
            );
            assert_eq!(all[2].severity, RetrySeverity::Warning, "{form}");
            let e = registration_checks(&y, "playbook")
                .expect_err(form)
                .to_string();
            assert!(e.contains("fetch") && e.contains("child"), "{form}: {e}");
        }

        // Clean nested and flat items, mixed in one pipeline, register.
        let ok: serde_yaml::Value = serde_yaml::from_str(
            "workflow:\n\
             \x20 - step: s\n\
             \x20   tool:\n\
             \x20     - fetch:\n\
             \x20         kind: http\n\
             \x20         retry:\n\
             \x20           max_attempts: 3\n\
             \x20     - name: shape\n\
             \x20       kind: python\n\
             \x20       retry:\n\
             \x20         retry_on: [timeout]\n",
        )
        .unwrap();
        assert!(tool_retry_findings(&ok).is_empty());
        assert!(registration_checks(&ok, "playbook").is_ok());
    }

    /// Top-level `workbook[].tool` blocks are checked too — a `kind: workbook` step
    /// is replaced by the task's tool before dispatch — in mapping and pipeline
    /// form, reported as `workbook.<task>` (or the pipeline item's own label), for
    /// every rule. Referenced or not, every task is checked.
    #[test]
    fn workbook_tool_retry_blocks_are_checked() {
        let y: serde_yaml::Value = serde_yaml::from_str(
            "workbook:\n\
             \x20 - name: fetch\n\
             \x20   tool:\n\
             \x20     kind: http\n\
             \x20     retry:\n\
             \x20       bogus: 1\n\
             \x20 - name: child\n\
             \x20   tool:\n\
             \x20     kind: playbook\n\
             \x20     path: x/y\n\
             \x20     retry:\n\
             \x20       max_attempts: 2\n\
             \x20 - name: load\n\
             \x20   tool:\n\
             \x20     kind: transfer\n\
             \x20     retry:\n\
             \x20       max_attempts: 2\n\
             \x20 - name: piped\n\
             \x20   tool:\n\
             \x20     - inner:\n\
             \x20         kind: http\n\
             \x20         retry: true\n\
             workflow:\n\
             \x20 - step: start\n\
             \x20   tool:\n\
             \x20     kind: workbook\n\
             \x20     name: fetch\n",
        )
        .unwrap();
        let all = tool_retry_findings(&y);
        let got: Vec<(&str, &str)> = all.iter().map(|f| (f.step.as_str(), f.rule)).collect();
        assert_eq!(
            got,
            [
                ("workbook.fetch", "retry_unknown_key"),
                ("workbook.child", "retry_on_child_kind"),
                ("workbook.load", "retry_on_append_transfer"),
                ("inner", "retry_value"),
            ],
            "{all:?}"
        );
        assert_eq!(all[2].severity, RetrySeverity::Warning);
        let e = registration_checks(&y, "playbook").unwrap_err().to_string();
        assert!(
            e.contains("workbook.fetch") && e.contains("workbook.child") && e.contains("inner"),
            "{e}"
        );
        assert!(
            !e.contains("workbook.load"),
            "a warning must not reject: {e}"
        );

        // A clean workbook task registers.
        let ok: serde_yaml::Value = serde_yaml::from_str(
            "workbook:\n\
             \x20 - name: fetch\n\
             \x20   tool:\n\
             \x20     kind: http\n\
             \x20     retry:\n\
             \x20       max_attempts: 3\n\
             workflow:\n\
             \x20 - step: start\n\
             \x20   tool:\n\
             \x20     kind: workbook\n\
             \x20     name: fetch\n",
        )
        .unwrap();
        assert!(tool_retry_findings(&ok).is_empty());
        assert!(registration_checks(&ok, "playbook").is_ok());
    }

    /// The kind check shares the walk, so a bad kind in a nested pipeline item is
    /// refused too, named by its label.
    #[test]
    fn a_bad_kind_in_a_nested_pipeline_item_is_refused() {
        let y: serde_yaml::Value = serde_yaml::from_str(
            "workflow:\n\
             \x20 - step: s\n\
             \x20   tool:\n\
             \x20     - fetch:\n\
             \x20         kind: bogus_nested\n",
        )
        .unwrap();
        let e = registration_checks(&y, "playbook").unwrap_err().to_string();
        assert!(e.contains("step 'fetch' has kind 'bogus_nested'"), "{e}");
    }

    #[test]
    fn append_transfer_with_retry_is_a_warning_not_an_error() {
        for mode in ["", "      mode: append\n"] {
            let y = pb(&format!(
                "      kind: transfer\n{mode}      retry:\n        max_attempts: 2\n"
            ));
            let all = tool_retry_findings(&y);
            assert_eq!(all.len(), 1, "{all:?}");
            assert_eq!(all[0].severity, RetrySeverity::Warning);
            assert_eq!(all[0].rule, "retry_on_append_transfer");
            assert!(validate_tool_retry(&y).is_ok(), "a warning must not reject");
        }
        for mode in ["upsert", "replace"] {
            let y = pb(&format!(
                "      kind: transfer\n      mode: {mode}\n      retry:\n        max_attempts: 2\n"
            ));
            assert!(tool_retry_findings(&y).is_empty(), "{mode}");
        }
    }

    #[test]
    fn no_retry_or_null_retry_is_ignored() {
        for tool in [
            "      kind: playbook\n      path: x\n",
            "      kind: playbook\n      path: x\n      retry: null\n",
        ] {
            assert!(tool_retry_findings(&pb(tool)).is_empty(), "{tool}");
        }
    }
}
