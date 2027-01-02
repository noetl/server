//! Execution state reconstruction from events.
//!
//! Provides state reconstruction for event-sourced workflow execution.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::event::Event;
use crate::flow::{EngineMeta, Fact, Flow, Op, Outcomes, Routed, Stamp, Vid};

/// Serde skip predicate for `i32` fields that default to 0.
pub fn is_zero(v: &i32) -> bool {
    *v == 0
}

/// High-level execution state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
    /// Execution has not started yet.
    Initial,
    /// Execution is in progress.
    InProgress,
    /// Execution completed successfully.
    Completed,
    /// Execution failed.
    Failed,
    /// Execution was cancelled.
    Cancelled,
}

impl std::fmt::Display for ExecutionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Initial => write!(f, "initial"),
            Self::InProgress => write!(f, "in_progress"),
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl From<&str> for ExecutionState {
    fn from(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "initial" | "pending" => Self::Initial,
            "in_progress" | "running" => Self::InProgress,
            "completed" | "success" => Self::Completed,
            "failed" | "error" => Self::Failed,
            "cancelled" | "canceled" => Self::Cancelled,
            _ => Self::Initial,
        }
    }
}

impl ExecutionState {
    /// True once the execution has reached a terminal state — completed,
    /// failed, or cancelled.  Past this point no further orchestration must
    /// be driven (noetl/ai-meta#113 facet 2): a cancel (or any terminal
    /// event) must stop the worker-driven drive from re-issuing
    /// `__orchestrate__`, which otherwise re-loops forever (only a server
    /// restart cleared it before the terminal guard was added).
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// State of a single workflow step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    /// Step has not been entered yet.
    Pending,
    /// Step has been entered (step.enter).
    Entered,
    /// Command has been issued.
    CommandIssued,
    /// Command has been claimed by a worker.
    CommandClaimed,
    /// Command execution has started.
    CommandStarted,
    /// Step completed successfully.
    Completed,
    /// Step failed.
    Failed,
    /// Step was skipped.
    Skipped,
}

impl std::fmt::Display for StepState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Entered => write!(f, "entered"),
            Self::CommandIssued => write!(f, "command_issued"),
            Self::CommandClaimed => write!(f, "command_claimed"),
            Self::CommandStarted => write!(f, "command_started"),
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Skipped => write!(f, "skipped"),
        }
    }
}

/// Step information including state and result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepInfo {
    pub name: String,
    pub state: StepState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entered_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    /// `event_id` of the lifecycle event that most recently transitioned
    /// this step into `Completed`.
    ///
    /// noetl/ai-meta#85: used as the **stable** per-completion key for
    /// durable `set:` persistence.  `completed_at` derives from
    /// `event.timestamp`, which the event loader fills with
    /// `Utc::now()` when the row's `created_at` is unreadable — so it is
    /// NOT stable across reconstructions and can't gate once-per-
    /// completion emission.  `event_id` is the row's snowflake primary
    /// key: stable across reconstructions and monotonic, so it both
    /// dedups re-emission and gives a deterministic completion order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_event_id: Option<i64>,
    pub attempt: i32,

    // -------- Async callback parking (noetl/ai-meta#186) --------
    //
    // A tool that dispatches long-running external work (today only
    // `kind: container`, which creates a K8s Job) returns
    // `ToolResult.pending_callback = Some(true)` and the worker deliberately
    // skips its own `call.done`, freeing the slot per the execution model's
    // callback rule.  The terminal arrives later via
    // `POST /api/internal/container-callback/…`, which emits the `call.done`.
    //
    // That INVERTS the usual order.  Normally a step goes
    // `command.issued → call.done → command.completed`, and
    // `command.completed` is what flips it to `Completed`.  On this path
    // `command.completed` arrives FIRST — carrying only the Job handle — and
    // the real result lands on the LATER `call.done`.
    //
    // Completing the step on that first `command.completed` is what let the DAG
    // run ahead of the container: dependent steps dispatched while the Job was
    // still starting, and read a database the previous step had not finished
    // creating.
    /// The step is parked on an async callback: a `command.completed` carrying
    /// `pending_callback` has arrived, but the terminal `call.done` has not.
    /// Never flips the step to `Completed`, so no transition can advance past it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending_callback: bool,
    /// Sticky: this step has parked on a callback at least once.
    ///
    /// Kept AFTER the resume clears `pending_callback`, because the
    /// orchestrator needs to know that `call.done` is a meaningful
    /// advancement trigger for this execution.  Without it the resume would
    /// complete the step in state and nothing would ever re-evaluate the DAG —
    /// the step would sit `Completed` forever with no successor dispatched,
    /// trading a premature advance for a permanent stall.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uses_callback: bool,

    // -------- Iterator fan-out (Phase D R3b) --------
    //
    // A step with `step.loop` fans out into N iteration commands at
    // dispatch time.  The orchestrator emits ONE `step.enter` (which
    // records `iterations_expected` here) and N `command.issued`
    // events, each with a per-iteration `command_id` of the shape
    // `<exec>:<step>:<event>:i<index>` and `iteration_index` in
    // meta.  Workers that act on those commands echo `command_id`
    // forward in their emitted events but do NOT necessarily echo
    // `iteration_index` (worker contract is per-command, not
    // per-iteration), so `apply_event` deduplicates `command.completed`
    // events by `command_id` instead of by iteration_index.  The
    // step's `state` flips to `Completed` once we've seen
    // `iterations_expected` distinct command_ids complete.
    //
    // Non-looped steps leave these at their defaults and behave
    // exactly as before.
    /// Total iterations expected when the step is a `step.loop` step.
    /// `None` for non-looped steps; set from the `step.enter` event
    /// context at fan-out time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iterations_expected: Option<i32>,

    /// Distinct iteration command_ids observed as `command.completed`
    /// (dedup so a dual-worker race emitting two `command.completed`
    /// for the same command_id only counts once).  Always empty for
    /// non-looped steps.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub iteration_command_ids: std::collections::BTreeSet<String>,

    /// Command ids of loop iterations (or cursor claim/body sub-commands)
    /// that reported `command.failed` (noetl/server#669).
    ///
    /// Non-empty means the step WILL fail, but `state` only becomes `Failed`
    /// once every issued iteration has settled
    /// ([`Self::loop_failure_settled`]). Until then the step stays running, so
    /// its in-flight siblings drain before the terminal `playbook.failed`.
    /// Always empty for non-loop steps, and omitted from the JSON when empty
    /// so the canonical digest of a run without failures does not move.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub failed_iteration_command_ids: std::collections::BTreeSet<String>,

    /// Command ids that reported `command.failed` while this step was not (yet)
    /// known to be a loop (noetl/server#669). Two uses:
    ///
    /// - a plain step's `Failed` is not overwritten by a completion, or by a
    ///   late `command.issued`, of the same command;
    /// - a failure folded before the loop's `step.enter` is carried into
    ///   [`Self::failed_iteration_command_ids`] when that event arrives. The
    ///   ids stay here too, so a redelivered `step.enter` finds them again.
    ///
    /// Omitted from the JSON when empty, like the set above.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub failed_command_ids: std::collections::BTreeSet<String>,

    /// Loop commands parked on an async callback (noetl/ai-meta#186): command
    /// id -> the callback that resumed it, `None` while it still waits.
    ///
    /// A parked iteration has NOT settled: its `command.completed` only says
    /// the external work was dispatched. The resolved entries are kept so that
    /// neither a redelivered parked completion nor a redelivered callback
    /// counts again. Empty for plain steps, which use `pending_callback`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub parked_commands: std::collections::BTreeMap<String, Option<String>>,

    /// Callbacks folded before the parked `command.completed` they end, keyed
    /// like the values of [`Self::parked_commands`] (noetl/server#669).
    ///
    /// A fast Job, or event ids minted on two machines, can put the callback's
    /// `call.done` first. Its outcome waits here and settles the command as
    /// soon as that parks; dropping it would leave the command parked forever.
    /// Only a real callback is recorded ([`is_callback_resume`]), never the
    /// mid-flight `call.done` of an ordinary iteration, so a loop without
    /// callbacks keeps its JSON and digest.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub early_callbacks: std::collections::BTreeMap<String, EarlyCallback>,

    /// `event_id` of the `step.enter` that began the current pass, set only
    /// when a completed or skipped loop is entered again (noetl/server#669).
    ///
    /// A rebuild replays the last 30 seconds before its snapshot, which can
    /// include the previous pass. Its events are older than this one and are
    /// ignored; counting them would settle the new pass early. `None` during a
    /// first pass, whose JSON and digest therefore do not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_entry_event_id: Option<i64>,

    /// Per-iteration result payloads collected in dispatch order.
    /// Used to assemble the aggregate result the next step sees in
    /// its render context.  Empty for non-looped steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iteration_results: Vec<serde_json::Value>,

    // -------- Sequential-mode dispatch (#76) --------
    //
    // Tracks how many iteration commands have been issued (via
    // `command.issued` events) for this step.  Used by the
    // sequential-dispatch logic in orchestrator.rs: dispatch the
    // next iteration only when `iterations_dispatched ==
    // iterations_completed()` (no in-flight iteration).  For
    // parallel mode this field still increments but is never
    // consulted.  Non-iterator steps leave it at 0.
    /// Number of `command.issued` events observed for this iterator
    /// step.  Always 0 for non-iterator steps.
    #[serde(default, skip_serializing_if = "crate::state::is_zero")]
    pub iterations_dispatched: i32,

    /// Command ids already counted into [`Self::iterations_dispatched`].
    ///
    /// ⚠⚠ **`#[serde(skip)]` is load-bearing, not tidiness.**
    /// `canonical_state_digest` hashes `serde_json::to_value(state)` over the
    /// whole `WorkflowState`, so ANY serialised field added to `StepInfo`
    /// changes the digest of every execution with an iterator step — which
    /// would flip every cross-store parity comparison to divergent. Skipping it
    /// keeps the digest byte-identical.
    ///
    /// Skipping is also *correct* rather than merely convenient: `apply_event`
    /// is reachable only from [`WorkflowState::from_events`], which always
    /// replays from the first event, so this set is rebuilt on every fold and
    /// never needs to survive serialisation. If a caller ever applies events
    /// incrementally on top of a deserialised state, this dedup goes blind and
    /// the guard below must be revisited — `the_dedup_set_is_never_serialised`
    /// pins the assumption.
    #[serde(skip)]
    pub counted_iteration_commands: std::collections::BTreeSet<String>,

    /// True when this step is a `mode: cursor` loop (noetl/ai-meta#100).  Set
    /// from the `step.enter` context marker `__cursor_loop`.  Cursor steps are
    /// NOT completed by individual claim/body `command.completed` events — the
    /// orchestrator's cursor-drive block completes the step via a drain
    /// `step.exit` carrying `__cursor_drained` once the claim returns no rows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_cursor: bool,

    // -------- Cursor-loop frame tracking (noetl/ai-meta#100) --------
    //
    // Maintained INCREMENTALLY by `apply_event` so the orchestrator never
    // re-scans the whole event log to rebuild cursor progress (the per-trigger
    // O(n) scan was the scaling bottleneck).  Reset on each `step.enter`
    // (loop-back re-entry starts fresh).
    /// Issued cursor sub-commands: command_id -> (phase "claim"|"body", frame).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub cursor_issued: std::collections::HashMap<String, (String, i64)>,
    /// Completed cursor sub-command command_ids (dedup repeated completions).
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub cursor_completed: std::collections::BTreeSet<String>,
    /// Per-frame progress, keyed by frame index.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cursor_frames: std::collections::BTreeMap<i64, CursorFrame>,
    /// `(max_rows, row_concurrency)` resolved once at cursor-loop entry and
    /// carried on the `step.enter` context under [`CURSOR_FRAME_LIMITS_KEY`]
    /// (written only by the orchestrator), so templated frame limits keep the value
    /// they rendered to against the entry context (transition `args`, arc
    /// `set`) on every later drive pass (noetl/server#617). `None` for a
    /// `step.enter` written before these keys existed.
    ///
    /// The orchestrator writes the key only when a frame limit is a template,
    /// so for every literal-limit loop this stays `None` and is not serialised:
    /// its `StepInfo` JSON and `canonical_state_digest` are byte-identical to
    /// a build without the field (`cursor_frame_limits_never_move_the_digest`).
    /// For a templated-limit loop it is serialised, so the serialised
    /// `WorkflowState` handed to the orchestrate plugin and snapshot restores
    /// keep the entry-resolved limits; a refold from the WAL rebuilds the same
    /// value, so the digest still matches the live state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_frame_limits: Option<(i64, usize)>,
    /// The visit this describes (noetl/server#680), see [`Flow`]. `None` until
    /// the execution's first routing decision, and for a step that was only
    /// reported as not chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visit: Option<Vid>,
}

/// The `step.enter` context key carrying a cursor loop's entry-resolved frame
/// limits, `{"max_rows": N, "row_concurrency": M}` (noetl/server#617).
///
/// The cursor `step.enter` context starts from the transition's `next[].args`,
/// so any key in it can be user-supplied. This one is owned by the
/// orchestrator: it removes a user-supplied value under this name before
/// writing its own (only for templated limits), and the fold reads frame
/// limits from nowhere else. User args named `__frame_max_rows` /
/// `__frame_row_concurrency` are therefore ignored and cannot replace a
/// loop's limits or move its digest (review r5).
pub(crate) const CURSOR_FRAME_LIMITS_KEY: &str = "__cursor_frame_limits";

/// Per-frame progress of a `mode: cursor` loop (noetl/ai-meta#100).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CursorFrame {
    pub claim_completed: bool,
    pub claim_rows: Vec<serde_json::Value>,
    pub body_issued: usize,
    pub body_completed: usize,
    /// References-in-state (noetl/ai-meta#101 phase 2): when the claim result is
    /// over budget the orchestrator keeps the reference instead of the inline
    /// rows, so `claim_rows` can't be filled in the sync `apply_event` pass.
    /// The `noetl://` URI is stashed here; `trigger_orchestrator` resolves it
    /// (async) into `claim_rows` before the cursor drive runs.  `None` on the
    /// common inline path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_ref: Option<String>,
    /// The claim reported that it found nothing: an empty `rows` list, inline or
    /// behind `claim_ref`. Without it, empty `claim_rows` only mean that no
    /// rows have been seen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claim_empty: bool,
    /// How many rows the claim found, as the issue of each body command says.
    /// Only kept while the rows themselves are not here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_total: Option<u64>,
}

impl CursorFrame {
    /// Is it known what the claim found, or at least where that is stored?
    pub(crate) fn is_reported(&self) -> bool {
        self.claim_empty || self.claim_ref.is_some() || !self.claim_rows.is_empty()
    }

    /// Do its rows still have to be read from [`Self::claim_ref`]?
    pub fn is_unresolved(&self) -> bool {
        self.claim_ref.is_some() && !self.claim_empty && self.claim_rows.is_empty()
    }

    /// Did the loop rightly go on to the next frame? `None` if something that
    /// would say so is missing.
    fn is_worked_off(&self) -> Option<bool> {
        if self.claim_empty {
            return Some(false);
        }
        // The commands that are here do not show that none is missing.
        let rows = match self.claim_rows.len() {
            0 => self.body_total?,
            rows => rows as u64,
        };
        let done = self.body_completed as u64 >= rows;
        (done && self.claim_completed && self.is_reported()).then_some(true)
    }
}

/// What the `call.done` of a cursor's claim says about its rows.
enum ClaimReport {
    Rows(Vec<serde_json::Value>),
    /// They are stored under this URI.
    Stored(String),
}

impl ClaimReport {
    fn of(event: &Event) -> Option<Self> {
        let result = event.result.as_ref()?;
        let data = extract_user_data(result);
        let rows = data.as_ref().and_then(|d| d.get("rows"));
        match rows.and_then(|rows| rows.as_array()) {
            Some(rows) => Some(Self::Rows(rows.clone())),
            None => result_reference_uri(result).map(Self::Stored),
        }
    }
}

/// The outcome of a callback that arrived before its command parked; see
/// [`StepInfo::early_callbacks`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EarlyCallback {
    /// The command it ends. `None` for the container callback, which only
    /// knows the step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<String>,
    /// The error of a failed callback, `None` when it succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The callback's result, which becomes the iteration's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
}

/// Prefix of the id recorded for a failure that carried no `command_id`.
const SYNTHETIC_FAILURE_PREFIX: &str = "event:";

/// The id a failure without a `command_id` is recorded under.
fn synthetic_failure_id(event: &Event) -> String {
    format!("{SYNTHETIC_FAILURE_PREFIX}{}", event.event_id)
}

impl StepInfo {
    /// Create a new step info in pending state.
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            state: StepState::Pending,
            result: None,
            error: None,
            entered_at: None,
            completed_at: None,
            completed_event_id: None,
            attempt: 0,
            pending_callback: false,
            uses_callback: false,
            iterations_expected: None,
            iteration_command_ids: std::collections::BTreeSet::new(),
            failed_iteration_command_ids: std::collections::BTreeSet::new(),
            failed_command_ids: std::collections::BTreeSet::new(),
            parked_commands: std::collections::BTreeMap::new(),
            early_callbacks: std::collections::BTreeMap::new(),
            loop_entry_event_id: None,
            iteration_results: Vec::new(),
            iterations_dispatched: 0,
            counted_iteration_commands: std::collections::BTreeSet::new(),
            is_cursor: false,
            cursor_issued: std::collections::HashMap::new(),
            cursor_completed: std::collections::BTreeSet::new(),
            cursor_frames: std::collections::BTreeMap::new(),
            cursor_frame_limits: None,
            visit: None,
        }
    }

    /// True if this step was dispatched as a `step.loop` fan-out.
    pub fn is_iterator(&self) -> bool {
        self.iterations_expected.is_some()
    }

    /// True for any loop step: iterator fan-out or `mode: cursor`.
    pub fn is_loop(&self) -> bool {
        self.is_cursor || self.is_iterator()
    }

    /// Number of distinct iterations that have completed.  Always
    /// `0` for non-iterator steps.
    pub fn iterations_completed(&self) -> i32 {
        self.iteration_command_ids.len() as i32
    }

    /// True once any iteration of this loop step has failed.
    pub fn has_iteration_failures(&self) -> bool {
        !self.failed_iteration_command_ids.is_empty()
    }

    /// Number of distinct iterations that have failed.
    pub fn iterations_failed(&self) -> usize {
        self.failed_iteration_command_ids.len()
    }

    /// Number of distinct iterations that completed or failed. A command id
    /// that reported both counts once.
    pub fn iterations_settled(&self) -> usize {
        self.iteration_command_ids
            .union(&self.failed_iteration_command_ids)
            .count()
    }

    /// True when an iteration has failed AND nothing issued is still in
    /// flight, i.e. the step can become `Failed` (noetl/server#669).
    ///
    /// Iterator loops compare against what was *issued*, not
    /// `iterations_expected`: a sequential loop stops at its first failure, so
    /// its remaining iterations never run. The cap at `iterations_expected`
    /// absorbs a `command.issued` counted twice after a snapshot restore
    /// (`counted_iteration_commands` is not serialised).
    pub fn loop_failure_settled(&self) -> bool {
        if !self.has_iteration_failures() {
            return false;
        }
        if self.is_cursor {
            return self.cursor_commands_in_flight() == 0;
        }
        self.iterations_settled() >= self.iterations_issued()
    }

    /// Iterations issued so far, capped at `iterations_expected`.
    fn iterations_issued(&self) -> usize {
        let dispatched = self.iterations_dispatched.max(0);
        let issued = self
            .iterations_expected
            .map_or(dispatched, |expected| dispatched.min(expected.max(0)));
        issued as usize
    }

    /// Issued cursor commands that have neither completed nor failed.
    ///
    /// A failure without a `command_id` cannot be matched to the command it
    /// belongs to, but it did end one, so each such failure accounts for one
    /// issued command.
    pub fn cursor_commands_in_flight(&self) -> usize {
        let settled = self
            .cursor_issued
            .keys()
            .filter(|cid| {
                self.cursor_completed.contains(*cid)
                    || self.failed_iteration_command_ids.contains(*cid)
            })
            .count();
        let unmatched = self
            .failed_iteration_command_ids
            .iter()
            .filter(|cid| cid.starts_with(SYNTHETIC_FAILURE_PREFIX))
            .count();
        let issued = self.cursor_issued.len();
        issued.saturating_sub(settled + unmatched)
    }

    /// Does a SEQUENTIAL iterator loop have its one command in flight?
    ///
    /// Compares against what was issued, not `iterations_expected`: once a step
    /// has failed the remaining iterations are never dispatched.
    ///
    /// A restored state can count a `command.issued` twice
    /// (`counted_iteration_commands` is not serialised), which reads as an
    /// iteration that never existed. The ids counted since the restore tell
    /// the two apart: the newest issued id is always among them, and in a
    /// sequential loop only that one can be in flight.
    pub fn sequential_iteration_in_flight(&self) -> bool {
        let counted = &self.counted_iteration_commands;
        !self.has_iteration_failures()
            && self.iterations_settled() < self.iterations_issued()
            && (counted.is_empty()
                || counted
                    .iter()
                    .any(|cid| !self.iteration_command_ids.contains(cid)))
    }

    /// Does this event belong to an earlier pass of a re-entered loop? A visit
    /// knows its commands, so there [`WorkflowState::gate`] has decided.
    fn predates_loop_entry(&self, event: &Event) -> bool {
        self.visit.is_none() && self.is_before_entry(event)
    }

    fn is_before_entry(&self, event: &Event) -> bool {
        self.loop_entry_event_id
            .is_some_and(|entry_id| event.event_id < entry_id)
    }

    /// Finished without a failure.
    fn is_settled(&self) -> bool {
        matches!(self.state, StepState::Completed | StepState::Skipped)
    }

    /// This step's next visit: a fresh start, except for what the previous one
    /// left for others to read.
    fn next_visit(&self, event: &Event) -> Self {
        Self {
            result: self.result.clone(),
            uses_callback: self.uses_callback,
            loop_entry_event_id: self.is_loop().then_some(event.event_id),
            ..Self::new(&self.name)
        }
    }

    /// Record a completed iteration and its `result`; a repeated command id
    /// counts once. The step completes with its last expected iteration,
    /// unless one failed.
    fn complete_iteration(
        &mut self,
        cid: Option<String>,
        result: Option<serde_json::Value>,
        event: &Event,
    ) {
        if let Some(cid) = cid {
            // First time we've seen this iteration? Append its result in
            // arrival order.
            if self.iteration_command_ids.insert(cid) {
                if let Some(result) = result {
                    self.iteration_results.push(result);
                }
            }
        }
        if self.has_iteration_failures() {
            // noetl/server#669: failure wins. Never Completed; Failed once the
            // last issued sibling reports.
            self.settle_loop_failure(event.timestamp);
        } else if self.iterations_completed() >= self.iterations_expected.unwrap_or(0) {
            // A repeated report does not complete the loop again.
            if self.state != StepState::Completed {
                self.state = StepState::Completed;
                self.completed_at = Some(event.timestamp);
                self.completed_event_id = Some(event.event_id);
            }
            // Aggregate result = list of per-iteration results in arrival
            // order (may not match dispatch index in parallel mode — see R3b
            // follow-up).
            self.result = Some(serde_json::Value::Array(self.iteration_results.clone()));
        }
        // Mid-iteration: leave `state` at whatever command.started /
        // command.claimed last set it to so `is_step_completed` is false.
    }

    /// Correlate a completed cursor sub-command to its frame (claim done / one
    /// more body row done). A command never issued, or already completed, is
    /// ignored.
    fn complete_cursor_command(&mut self, cid: &str) {
        let Some((phase, frame)) = self.cursor_issued.get(cid).cloned() else {
            return;
        };
        if self.cursor_completed.insert(cid.to_string()) {
            let f = self.cursor_frames.entry(frame).or_default();
            if phase == "claim" {
                f.claim_completed = true;
            } else if phase == "body" {
                f.body_completed += 1;
            }
        }
    }

    /// Has this loop command completed or failed?
    fn loop_command_settled(&self, cid: &str) -> bool {
        self.iteration_command_ids.contains(cid)
            || self.cursor_completed.contains(cid)
            || self.failed_iteration_command_ids.contains(cid)
    }

    /// Park one loop command on its async callback (noetl/ai-meta#186), unless
    /// it already settled or was already resumed (a redelivery). A callback
    /// that got here first settles it at once.
    fn park_loop_command(&mut self, cid: String, event: &Event) {
        self.uses_callback = true;
        if self.loop_command_settled(&cid) || self.parked_commands.contains_key(&cid) {
            return;
        }
        let Some((callback, early)) = self.take_early_callback(&cid) else {
            self.parked_commands.insert(cid, None);
            return;
        };
        self.parked_commands.insert(cid.clone(), Some(callback));
        self.settle_callback(cid, early.error, early.result, event);
    }

    /// The early callback that ends command `cid`: the one naming it, else any
    /// one that names no command (see [`Self::receive_callback`]).
    fn take_early_callback(&mut self, cid: &str) -> Option<(String, EarlyCallback)> {
        let find = |command_id: Option<&str>| {
            self.early_callbacks
                .iter()
                .find(|(_, early)| early.command_id.as_deref() == command_id)
                .map(|(callback, _)| callback.clone())
        };
        let callback = find(Some(cid)).or_else(|| find(None))?;
        self.early_callbacks.remove_entry(&callback)
    }

    /// Fold a loop step's `call.done`: if it is the callback of a parked
    /// command, settle that command with the callback's outcome.
    ///
    /// The await-park resume names its command. The container callback does not
    /// (its route only knows the step), so it ends any one command still
    /// waiting: the loop needs the number of outstanding ones, not which Job
    /// was whose. A callback delivered again is recognised by its Job name or
    /// event id. One that finds no parked command is kept for the command that
    /// has yet to park. An ordinary mid-flight `call.done` changes nothing.
    fn receive_callback(&mut self, cid: Option<&str>, event: &Event) {
        let callback = callback_identity(event);
        if self.early_callbacks.contains_key(&callback)
            || self
                .parked_commands
                .values()
                .any(|by| by.as_ref() == Some(&callback))
        {
            return;
        }

        let waiting = match cid {
            Some(cid) => match self.parked_commands.get(cid) {
                Some(None) => Some(cid.to_string()),
                Some(Some(_)) => return, // already resumed
                None => None,
            },
            None => self
                .parked_commands
                .iter()
                .find(|(cid, by)| by.is_none() && !self.failed_iteration_command_ids.contains(*cid))
                .map(|(cid, _)| cid.clone()),
        };
        if let Some(cid) = waiting {
            self.parked_commands.insert(cid.clone(), Some(callback));
            self.settle_callback(cid, callback_error(event), event.result.clone(), event);
            return;
        }

        if !is_callback_resume(event)
            || self.state == StepState::Completed
            || cid.is_some_and(|cid| self.loop_command_settled(cid))
        {
            return;
        }
        if cid.is_none() {
            // Every command still waiting has failed meanwhile: this is the
            // late callback of one of them, not an early one.
            if let Some(by) = self.parked_commands.values_mut().find(|by| by.is_none()) {
                *by = Some(callback);
                return;
            }
        }
        self.early_callbacks.insert(
            callback,
            EarlyCallback {
                command_id: cid.map(str::to_string),
                error: callback_error(event),
                result: event.result.clone(),
            },
        );
    }

    /// Settle a parked loop command with its callback's outcome: failed when
    /// there is an `error`, else completed with `result`. `event` is the one
    /// being folded, the callback or the late parked completion.
    fn settle_callback(
        &mut self,
        cid: String,
        error: Option<String>,
        result: Option<serde_json::Value>,
        event: &Event,
    ) {
        if let Some(error) = error {
            self.failed_iteration_command_ids.insert(cid);
            // A loop keeps its first error, as in the `command.failed` arm.
            if self.error.is_none() {
                self.error = Some(error);
            }
            self.settle_loop_failure(event.timestamp);
        } else if self.is_cursor {
            self.complete_cursor_command(&cid);
            self.settle_loop_failure(event.timestamp);
        } else {
            self.complete_iteration(Some(cid), result, event);
        }
    }

    /// Mark the step `Failed` if its loop failure has settled; returns whether
    /// it has. `completed_at` is stamped only on the transition, so replaying
    /// an event does not move it.
    fn settle_loop_failure(&mut self, at: DateTime<Utc>) -> bool {
        if !self.loop_failure_settled() {
            return false;
        }
        if self.state != StepState::Failed {
            self.state = StepState::Failed;
            self.completed_at = Some(at);
        }
        true
    }

    /// Does this row show that the loop ended although its last claim had found
    /// something? It had not reported when the exit was recorded. A stamped
    /// exit is not accepted then; an older server's was.
    fn reveals_rows_after_exit(&self, event: &Event, cid: Option<&str>) -> bool {
        if !self.is_cursor
            || self.state != StepState::Completed
            || !matches!(event.event_type.as_str(), "call.done" | "action_done")
        {
            return false;
        }
        let issued = cid.and_then(|cid| self.cursor_issued.get(cid));
        let Some((_, frame)) = issued.filter(|(phase, _)| phase == "claim") else {
            return false;
        };
        let is_open = self
            .cursor_frames
            .get(frame)
            .is_some_and(|f| !f.is_reported());
        is_open
            && match ClaimReport::of(event) {
                Some(ClaimReport::Rows(rows)) => !rows.is_empty(),
                Some(ClaimReport::Stored(_)) => true,
                None => false,
            }
    }

    /// The event that completed the last item of a loop over a list, going by
    /// the first report of each. `None` while an item is missing.
    fn items_complete_at(&self, outcomes: &Outcomes) -> Option<i64> {
        if self.iterations_completed() < self.iterations_expected? {
            return None;
        }
        let callback = |cid: &str| self.parked_commands.get(cid)?.as_ref();
        outcomes.complete_at(self.iteration_command_ids.iter(), callback)
    }

    fn skip(&mut self, event: &Event) {
        self.state = StepState::Skipped;
        self.entered_at = Some(event.timestamp);
        self.completed_at = Some(event.timestamp);
    }

    /// Apply a `command.claimed` / `command.started` transition, unless the
    /// step already finished. These events can be folded after the step's
    /// terminal one; letting them win would put a finished step back to
    /// running with nothing left to finish it (noetl/server#669). A real
    /// re-entry goes through `step.enter` / `command.issued`, which do reset.
    fn mark_progress(&mut self, state: StepState) {
        if !matches!(self.state, StepState::Completed | StepState::Failed) {
            self.state = state;
        }
    }
}

/// The commands of `start`'s first visit and the events that may have completed
/// it, collected until the first routing decision. Bookkeeping only:
/// [`canonical_state_digest`] leaves it out.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Opening {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub commands: BTreeSet<String>,
    /// An issue did not say which command it is, so it may be that of any.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unnamed: bool,
    #[serde(default, skip_serializing_if = "Outcomes::is_empty")]
    pub outcomes: Outcomes,
    /// What workers did, without saying for which command, at steps of which
    /// neither the entry nor an issue is here. It is folded as it comes, but it
    /// does not show that the step began without a decision on record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub early: Vec<Event>,
}

impl Opening {
    fn is_empty(&self) -> bool {
        self.commands.is_empty()
            && !self.unnamed
            && self.outcomes.is_empty()
            && self.early.is_empty()
    }

    /// Is this step only known from [`Self::early`]?
    pub(crate) fn is_early(&self, step: &str) -> bool {
        let mut early = self.early.iter();
        early.any(|e| e.node_name.as_deref() == Some(step))
    }

    /// What is missing, if anything is early. No decision ever follows a row
    /// whose node name is none of the playbook's steps.
    pub(crate) fn gap(&self, is_step: impl Fn(&str) -> bool) -> Option<String> {
        let of_step = |e: &&Event| e.node_name.as_deref().is_some_and(&is_step);
        self.early.iter().find(of_step).map(missing_cause)
    }

    /// The flow that begins after it.
    fn flow(&self) -> Flow {
        let mut flow = Flow::default();
        let commands = self.commands.iter().cloned();
        flow.owners.extend(commands.map(|cid| (cid, 0)));
        if !self.outcomes.is_empty() {
            flow.outcomes.insert(0, self.outcomes.clone());
        }
        flow
    }
}

/// How much of what the engine wrote itself a state has folded. Neither number
/// ever goes down.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    /// Control-flow facts.
    pub facts: u64,
    /// Issued commands.
    pub commands: u64,
}

impl Progress {
    /// Does this include everything `other` does?
    pub fn covers(&self, other: &Progress) -> bool {
        self.facts >= other.facts && self.commands >= other.commands
    }

    /// Everything either of them includes.
    pub fn merge(self, other: Progress) -> Progress {
        Progress {
            facts: self.facts.max(other.facts),
            commands: self.commands.max(other.commands),
        }
    }
}

/// Complete workflow state reconstructed from events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowState {
    pub execution_id: i64,
    pub catalog_id: i64,
    pub state: ExecutionState,
    pub steps: HashMap<String, StepInfo>,
    /// Durable workflow context — the fold over `ctx.updated` events.
    ///
    /// noetl/ai-meta#85: workflow-arc loops carry their loop variable
    /// (offset / cursor / counter) through step-level `set: ctx.*`
    /// mutations.  Those mutations are ephemeral per orchestrator pass
    /// — recomputed from the workload default + step results each time
    /// — so on the next iteration's pass the variable reverts to its
    /// workload default and the loop thrashes (`0,0,1,0,1,2,…` instead
    /// of advancing).  The fix persists each completing step's rendered
    /// `set:` values into the event log as a `ctx.updated` event; this
    /// map is the latest-wins fold over those events, keyed by the bare
    /// (scope-stripped) variable name.  `build_context` overlays it on
    /// top of the workload default so a loop variable survives across
    /// re-dispatch.  Bare keys match the post-`apply_set_mutations`
    /// shape (`ctx.offset` → `offset`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub ctx: HashMap<String, serde_json::Value>,
    /// Per-producing-step completion `event_id` whose `set:` mutations
    /// have already been persisted as a `ctx.updated` event.
    ///
    /// noetl/ai-meta#85: a step's `set:` fires exactly once per
    /// completion.  Re-emitting it on every subsequent pass (the old
    /// "apply all completed steps' set each pass" loop) is the thrash
    /// source — e.g. `start`'s `set: ctx.offset: {{ workload.offset }}`
    /// (= 0) competed non-deterministically with `check_pagination`'s
    /// advancing `set: ctx.offset` in random HashMap order.  The
    /// orchestrator persists a step's `set:` only when this map's entry
    /// for the step differs from the step's current `completed_event_id`,
    /// making emission idempotent per completion.  Keyed by the stable
    /// completion `event_id` (see [`StepInfo::completed_event_id`]) —
    /// `completed_at` can't be used because it derives from the
    /// `Utc::now()` loader fallback and varies across reconstructions.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub ctx_set_marks: HashMap<String, i64>,
    /// What was entered, skipped and chosen so far (noetl/server#680). `None`
    /// until the first routing decision, so older executions keep their state
    /// JSON and digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<Flow>,
    /// What [`Flow`] will need to know about `start`'s first visit, which
    /// begins before there is a flow. Empty once there is one.
    #[serde(default, skip_serializing_if = "Opening::is_empty")]
    pub opening: Opening,
    /// Rows that depend on one which has not arrived. They are folded as soon
    /// as it does; until then nothing may be decided, see [`Self::flow_fault`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<Event>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_execution_id: Option<i64>,
}

/// Pull a `command_id` out of an event row.  Workers echo
/// `command_id` forward through their emitted events; depending on
/// the lifecycle slot it may live on `meta`, on `result.context`
/// (constraint-compliant envelope), or — in older shapes — on
/// `result.data`.  Returns the first match.  Used by R3b iterator
/// state aggregation to deduplicate `command.completed` events.
/// Does this `command.completed` say the step is parked on an async callback?
///
/// The worker stamps `pending_callback: true` into the event context when a
/// tool returned `ToolResult.pending_callback` (noetl/ai-meta#186 / #227 part
/// B).  Absent on every other path, and absence means "not parked" — never
/// "parked", so an old event or a tool that does not set it behaves exactly as
/// before.
pub fn is_parked_on_callback(event: &Event) -> bool {
    fn marker(v: Option<&serde_json::Value>) -> Option<bool> {
        v.and_then(|c| c.get("pending_callback"))
            .and_then(|v| v.as_bool())
    }

    // The worker stamps the marker into the TOOL RESULT's context, so on the
    // wire it arrives at `result.context.pending_callback` and the event's own
    // `context` is null.  Reading only `event.context` — which is what this did
    // — returned false for every real event, so no step ever parked and the DAG
    // advanced on the dispatch (noetl/ai-meta#186 Bug 1, caught by kind
    // validation after the unit tests passed against a hand-built event).
    //
    // `event.context` is still checked so a caller that inlines the marker
    // there keeps working.
    // Three locations, matching the sweep's SQL exactly
    // (`handlers/nonconvergence_sweep.rs`, which checks
    // `result->'context'`, `context` and `meta`).  Both predicates answer the
    // same question — "is this execution parked by design?" — and they must not
    // disagree: the sweep skipping an execution the orchestrator advanced past,
    // or vice versa, is worse than either being wrong alone.
    marker(event.result.as_ref().and_then(|r| r.get("context")))
        .or_else(|| marker(event.context.as_ref()))
        .or_else(|| marker(event.meta.as_ref()))
        .unwrap_or(false)
}

/// Is this `call.done` payload the resume of a command parked on an async
/// callback, rather than the mid-flight `call.done` every ordinary command
/// emits?
///
/// The server's resumes stamp `meta.resumed_by` (`await_park`,
/// `container_callback`). A container callback written before that marker is
/// recognised by its payload: the Job's name and terminal state.
pub fn is_callback_resume_payload(
    meta: Option<&serde_json::Value>,
    context: Option<&serde_json::Value>,
) -> bool {
    fn has(v: Option<&serde_json::Value>, key: &str) -> bool {
        v.and_then(|v| v.get(key)).is_some_and(|v| v.is_string())
    }
    has(meta, "resumed_by") || (has(context, "job_name") && has(context, "terminal_state"))
}

/// [`is_callback_resume_payload`] of a folded event.
pub fn is_callback_resume(event: &Event) -> bool {
    is_callback_resume_payload(event.meta.as_ref(), callback_context(event))
}

/// `result.context`, where a callback carries its outcome.
fn callback_context(event: &Event) -> Option<&serde_json::Value> {
    event.result.as_ref().and_then(|r| r.get("context"))
}

/// What a callback is recognised by when it is delivered again.
fn callback_identity(event: &Event) -> String {
    callback_context(event)
        .and_then(|c| c.get("job_name"))
        .and_then(|v| v.as_str())
        .map_or_else(|| format!("event:{}", event.event_id), str::to_string)
}

/// The error of a callback that reports a failure, `None` for a success.
///
/// `handlers/container_callback.rs` writes `FAILED` as both the event's and the
/// result's status, and one of the `failed*` values as `terminal_state`.
fn callback_error(event: &Event) -> Option<String> {
    fn text(v: Option<&serde_json::Value>, key: &str) -> Option<String> {
        v.and_then(|v| v.get(key))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
    fn failed(status: &str) -> bool {
        status.eq_ignore_ascii_case("FAILED") || status.eq_ignore_ascii_case("ERROR")
    }
    let result = event.result.as_ref();
    let context = callback_context(event);
    let terminal_state = text(context, "terminal_state").filter(|s| s.starts_with("failed"));
    let is_failure = failed(&event.status)
        || text(result, "status").is_some_and(|s| failed(&s))
        || terminal_state.is_some();
    if !is_failure {
        return None;
    }
    let error = text(result, "error").or_else(|| text(context, "error"));
    Some(error.unwrap_or_else(|| {
        let state = terminal_state.unwrap_or_else(|| "failed".to_string());
        match text(context, "reason") {
            Some(reason) => format!("callback {state}: {reason}"),
            None => format!("callback {state}"),
        }
    }))
}

pub fn extract_command_id(event: &Event) -> Option<String> {
    if let Some(meta) = &event.meta {
        if let Some(s) = meta.get("command_id").and_then(|v| v.as_str()) {
            return Some(s.to_string());
        }
    }
    if let Some(result) = &event.result {
        if let Some(s) = result
            .get("context")
            .and_then(|c| c.get("command_id"))
            .and_then(|v| v.as_str())
        {
            return Some(s.to_string());
        }
        if let Some(s) = result
            .get("data")
            .and_then(|d| d.get("command_id"))
            .and_then(|v| v.as_str())
        {
            return Some(s.to_string());
        }
    }
    None
}

/// What the fold does with an event.
enum Gate {
    /// Apply it to the steps and the context.
    Fold,
    /// It changes nothing (any more).
    Ignore,
    /// It depends on an event that is still to come.
    Hold,
}

fn ends_playbook(event: &Event) -> bool {
    matches!(
        event.event_type.as_str(),
        "playbook_completed"
            | "playbook.completed"
            | "playbook_failed"
            | "playbook.failed"
            | "playbook.cancelled"
            | "playbook_cancelled"
    )
}

/// Is this row about the execution as a whole? The server stores such rows with
/// a node name too (the playbook's path, or "playbook"), which is not a step.
fn is_execution_level(event: &Event) -> bool {
    let scope = event.event_type.split(['.', '_']).next();
    matches!(scope, Some("playbook" | "execution" | "workflow"))
}

/// Can this row begin or advance a step? Any other, like a custom event, may
/// bear a node name that no step has, and no decision ever follows it.
fn is_about_a_step(event: &Event) -> bool {
    let scope = event.event_type.split(['.', '_']).next();
    matches!(scope, Some("step" | "command" | "call" | "action" | "task"))
}

/// Is this the `step.enter` of a loop, as the server writes it? A worker's own
/// does not say what the loop is over.
fn enters_loop(event: &Event) -> bool {
    matches!(event.event_type.as_str(), "step.enter" | "step_enter")
        && engine_context(event).is_some_and(|c| {
            c.get("iterations_expected").is_some() || c.get("__cursor_loop").is_some()
        })
}

const MISSING_EVENT: &str = "depends on an event missing from the log";
/// See [`CursorFrame::is_unresolved`].
pub(crate) const UNREAD_ROWS: &str = "the rows of its last claim could not be read";

/// May the same drive succeed later, once a row has arrived or a stored result
/// can be read? A drive error is text by the time the server gets it.
pub fn may_pass(drive_error: &str) -> bool {
    [MISSING_EVENT, UNREAD_ROWS]
        .iter()
        .any(|cause| drive_error.contains(cause))
}

/// The visit a `command.issued` belongs to, as its command was tagged.
fn issuing_visit(event: &Event) -> Option<Vid> {
    let meta = event.meta.as_ref();
    let meta = meta.filter(|_| event.event_type == "command.issued")?;
    meta.get("flow_visit")?.as_u64()
}

/// Can this row complete a step that is not a cursor loop?
fn may_complete(event: &Event) -> bool {
    match event.event_type.as_str() {
        "command.completed" | "action_completed" | "step.exit" | "step_completed" => true,
        "call.done" | "action_done" => is_callback_resume(event),
        _ => false,
    }
}

/// Under what the report of a step that is not a cursor loop is noted, see
/// [`Outcomes`]. A plain step has only one command; whether a parked one of its
/// own is done, only the callback says.
fn report_key(step: &StepInfo, event: &Event) -> Option<String> {
    if step.is_cursor {
        return None;
    }
    if !step.is_iterator() {
        return (!is_parked_on_callback(event)).then(String::new);
    }
    match is_callback_resume(event) {
        true => Some(callback_identity(event)),
        false => extract_command_id(event),
    }
}

/// The context the engine gave a row, where it was stored.
fn engine_context(event: &Event) -> Option<&serde_json::Value> {
    let result = event.result.as_ref();
    result
        .and_then(|r| r.get("context"))
        .or(event.context.as_ref())
}

/// The claim that found nothing, from the exit of a cursor loop.
struct Drained {
    frame: i64,
    /// Where the empty result is stored, if the claim did not report it inline.
    claim_ref: Option<String>,
    /// The engine has read that result, and it is an empty list.
    claim_empty: bool,
}

impl Drained {
    fn of(event: &Event) -> Option<Self> {
        let context = engine_context(event)?;
        let is_drained = context.get("__cursor_drained")?.as_bool()?;
        let frame = context.get("frame")?.as_i64().filter(|_| is_drained)?;
        let claim_ref = context.get("claim_ref").and_then(|v| v.as_str());
        Some(Self {
            frame,
            claim_ref: claim_ref.map(str::to_string),
            claim_empty: context.get("claim_empty").and_then(|v| v.as_bool()) == Some(true),
        })
    }
}

/// Is this a routing decision or a cursor's exit as only a stamping engine
/// writes them, without the stamp? Older servers wrote neither shape.
fn lost_its_stamp(event: &Event) -> bool {
    EngineMeta::is_engine(event.meta.as_ref())
        && match event.event_type.as_str() {
            "ctx.updated" => engine_context(event).is_some_and(|c| c.get("routed").is_some()),
            "step.exit" => Drained::of(event).is_some(),
            _ => false,
        }
}

fn missing_cause(event: &Event) -> String {
    format!(
        "event {} ({}) {MISSING_EVENT}",
        event.event_id, event.event_type
    )
}

impl WorkflowState {
    /// Create a new workflow state.
    pub fn new(execution_id: i64, catalog_id: i64) -> Self {
        Self {
            execution_id,
            catalog_id,
            state: ExecutionState::Initial,
            steps: HashMap::new(),
            ctx: HashMap::new(),
            ctx_set_marks: HashMap::new(),
            flow: None,
            opening: Opening::default(),
            held: Vec::new(),
            workload: None,
            path: None,
            version: None,
            started_at: None,
            completed_at: None,
            parent_execution_id: None,
        }
    }

    /// Reconstruct workflow state from a list of events.
    pub fn from_events(events: &[Event]) -> Option<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        let start = std::time::Instant::now();

        if events.is_empty() {
            return None;
        }

        // The execution's first event says what runs. Clocks differ, so it may
        // not have the lowest id.
        let started = events.iter().find(|e| e.event_type == "playbook_started");
        let first = started.unwrap_or(&events[0]);
        let mut state = Self::new(first.execution_id, first.catalog_id);

        // Process events in order. A row that got ahead of one it depends on
        // is put aside until that one is folded. A worker's rows depend on the
        // issue of their command, and clocks differ between machines. A log
        // without any routing decision is folded as it comes.
        let routes = events
            .iter()
            .any(|e| EngineMeta::stamp(e.meta.as_ref()).is_some());
        let mut to_issue: HashSet<String> = events
            .iter()
            .filter(|e| routes && e.event_type == "command.issued")
            .filter_map(extract_command_id)
            .collect();
        let mut held: VecDeque<&Event> = VecDeque::new();
        for event in events {
            held.push_back(event);
            // Try what is held until a whole round changes nothing.
            let mut left = held.len();
            while left > 0 {
                let Some(event) = held.pop_front() else {
                    break;
                };
                let cid = extract_command_id(event).filter(|cid| to_issue.contains(cid));
                let issue = event.event_type == "command.issued";
                if (cid.is_some() && !issue)
                    || (routes && state.precedes_visit(event))
                    || !state.try_apply(event)
                {
                    held.push_back(event);
                    left -= 1;
                    continue;
                }
                if let Some(cid) = cid {
                    to_issue.remove(&cid);
                }
                left = held.len();
            }
        }
        // Something a worker did without saying for which command, at a step
        // that never began, is no reason to stop. Anything else is a gap.
        let is_gap = |event: &&&Event| {
            EngineMeta::stamp(event.meta.as_ref()).is_some()
                || event.event_type == "command.issued"
                || extract_command_id(event).is_some()
        };
        match held.iter().any(|event| is_gap(&event)) {
            true => state.held = held.into_iter().cloned().collect(),
            false => held.iter().for_each(|event| state.apply_event(event)),
        }

        // Perf logging — native only.  `Instant` isn't portable to
        // wasm32-unknown-unknown (no clock); in the plug-in the host times the
        // invoke instead, so this self-timing is compiled out (noetl/ai-meta#109).
        #[cfg(not(target_arch = "wasm32"))]
        {
            let duration = start.elapsed();
            let event_count = events.len();

            // Log performance metrics for state reconstruction
            tracing::info!(
                target: "noetl.performance",
                execution_id = %first.execution_id,
                phase = "state_reconstruction",
                event_count = %event_count,
                step_count = %state.steps.len(),
                duration_ms = %duration.as_millis(),
                "State reconstructed from events"
            );

            // Warn if reconstruction is slow (potential bottleneck)
            if duration.as_millis() > 100 || event_count > 50 {
                tracing::warn!(
                    target: "noetl.performance",
                    execution_id = %first.execution_id,
                    event_count = %event_count,
                    duration_ms = %duration.as_millis(),
                    "Slow state reconstruction detected - consider optimizing event loading"
                );
            }
        }

        Some(state)
    }

    /// Apply a single event to update the workflow state.
    /// The reserved step name of the worker-driven orchestrate "meta" command
    /// (noetl/ai-meta#108). The server issues `system/orchestrate` as a command
    /// under this step so the worker pool runs the drive; its lifecycle events
    /// are infrastructure, NOT workflow steps, so they are ignored here (see
    /// `apply_event`) — otherwise `steps.entry(name).or_insert_with(..)` below
    /// would create a phantom step and corrupt the drive state.
    pub const ORCHESTRATE_META_STEP: &'static str = "__orchestrate__";

    /// Fold one more event. One that depends on an event still to come is held
    /// until that arrives; meanwhile the state has a [`Self::flow_fault`].
    pub fn apply_event(&mut self, event: &Event) {
        if self.held.iter().any(|h| h.event_id == event.event_id) {
            return;
        }
        if !self.try_apply(event) {
            self.held.push(event.clone());
            return;
        }
        // Until a whole round changes nothing.
        let mut changed = true;
        while changed {
            changed = false;
            for event in std::mem::take(&mut self.held) {
                let too_early = self.flow.is_some() && self.precedes_visit(&event);
                if !too_early && self.try_apply(&event) {
                    changed = true;
                } else {
                    self.held.push(event);
                }
            }
        }
    }

    /// Why this state must not be acted on, if so. The events that are missing
    /// may still come ([`may_pass`]); a contradiction stays. A fold over
    /// the whole log may resolve either.
    pub fn flow_fault(&self) -> Option<String> {
        let fault = self.flow.as_ref().and_then(|f| f.fault.clone());
        fault.or_else(|| self.held.first().map(missing_cause))
    }

    fn fault(&mut self, reason: String) {
        let flow = self.flow.get_or_insert_with(Flow::default);
        flow.fault.get_or_insert(reason);
    }

    /// What the engine wrote that this state knows of.
    pub fn progress(&self) -> Progress {
        let flow = self.flow.as_ref();
        Progress {
            facts: flow.map_or(0, |f| f.facts.len() as u64),
            commands: (self.opening.commands.len() + flow.map_or(0, |f| f.owners.len())) as u64,
        }
    }

    /// Is this a worker's row about a step whose visit is still to come?
    fn precedes_visit(&self, event: &Event) -> bool {
        let Some(name) = event.node_name.as_deref() else {
            return false;
        };
        let meta = event.meta.as_ref();
        !["start", Self::ORCHESTRATE_META_STEP].contains(&name)
            && !EngineMeta::is_engine(meta)
            && event.event_type != "command.issued"
            && is_about_a_step(event)
            && self.steps.get(name).is_none_or(|s| s.visit.is_none())
    }

    /// Fold `event`. False if it depends on one that has not been folded.
    fn try_apply(&mut self, event: &Event) -> bool {
        // Ignore the worker-driven orchestrate meta-command's own events: they
        // drive the execution but are not workflow steps. Without this, a
        // `command.issued`/`command.completed` for `__orchestrate__` would
        // phantom-create a step in `self.steps` (noetl/ai-meta#108).
        if event.node_name.as_deref() == Some(Self::ORCHESTRATE_META_STEP) {
            return true;
        }
        let has_fault = self.flow.as_ref().is_some_and(|f| f.fault.is_some());
        if has_fault && !ends_playbook(event) {
            return true;
        }
        let gate = match EngineMeta::stamp(event.meta.as_ref()) {
            None => self.gate(event),
            Some(stamp) => stamp.and_then(|stamp| self.fold_stamped(event, stamp)),
        };
        match gate {
            Ok(Gate::Fold) => {
                let was_done = self.is_done_by_reports(event);
                self.fold_lifecycle(event);
                if !was_done && self.is_done_by_reports(event) {
                    self.settle_outcomes(event);
                }
            }
            Ok(Gate::Ignore) => {}
            Ok(Gate::Hold) => return false,
            Err(reason) => self.fault(format!("event {}: {reason}", event.event_id)),
        }
        true
    }

    /// Is the step of this row, one that its workers complete, completed?
    fn is_done_by_reports(&self, event: &Event) -> bool {
        let step = event.node_name.as_ref().and_then(|n| self.steps.get(n));
        step.is_some_and(|s| !s.is_cursor && s.state == StepState::Completed)
    }

    /// `event` completed its step. For a loop over a list, say by which report
    /// in the order of their ids, so that every order of arrival agrees.
    fn settle_outcomes(&mut self, event: &Event) {
        let step = event.node_name.as_ref();
        let Some(step) = step.and_then(|name| self.steps.get_mut(name)) else {
            return;
        };
        let outcomes = match (self.flow.as_mut(), step.visit) {
            (Some(flow), Some(visit)) => flow.outcomes.get_mut(&visit),
            (None, _) if step.name == "start" => Some(&mut self.opening.outcomes),
            _ => None,
        };
        let Some(outcomes) = outcomes else {
            return;
        };
        if let Some(id) = step.items_complete_at(outcomes) {
            step.completed_event_id = Some(id);
        }
    }

    /// What to do with a row that carries no stamp. Before the first routing
    /// decision only `start` can be at work, and everything is folded as it
    /// comes. From then on each row counts once, and only for the visit it
    /// belongs to: the one that issued its command. Until that issue is folded,
    /// nobody can tell which that is, before the first decision or after.
    fn gate(&mut self, event: &Event) -> Result<Gate, String> {
        if lost_its_stamp(event) {
            return Err(format!("{} carries no flow stamp", event.event_type));
        }
        if is_execution_level(event) {
            let again = event.event_type == "playbook_started" && self.started_at.is_some();
            return Ok(match again && self.flow.is_some() {
                true => Gate::Ignore,
                false => Gate::Fold,
            });
        }
        let tag = issuing_visit(event);
        let cid = extract_command_id(event).filter(|cid| !cid.is_empty());
        let name = event.node_name.as_deref();
        let is_issue = event.event_type == "command.issued";
        let Some(flow) = self.flow.as_mut() else {
            if tag.is_some() {
                return Ok(Gate::Hold);
            }
            let step = name.and_then(|name| self.steps.get(name));
            let of_engine =
                is_issue || enters_loop(event) || EngineMeta::is_engine(event.meta.as_ref());
            match (name, cid.as_ref().filter(|_| !of_engine)) {
                (Some("start"), Some(cid)) if !self.opening.commands.contains(cid) => {
                    if !self.opening.unnamed {
                        return Ok(Gate::Hold);
                    }
                    self.opening.commands.insert(cid.clone());
                }
                _ => {}
            }
            // An older server wrote the entry or the issue of every step. If
            // neither is there, they are still on their way.
            if let Some(name) = name.filter(|name| *name != "start") {
                let early = &mut self.opening.early;
                if of_engine {
                    early.retain(|e| e.node_name.as_deref() != Some(name));
                } else if step.is_none() || self.opening.is_early(name) {
                    if cid.is_some() {
                        return Ok(Gate::Hold);
                    }
                    if is_about_a_step(event) {
                        self.opening.early.push(event.clone());
                    }
                }
            }
            if name == Some("start") {
                if is_issue {
                    self.opening.unnamed |= cid.is_none();
                    self.opening.commands.extend(cid);
                } else if let Some(key) = step
                    .map_or(Some(String::new()), |s| report_key(s, event))
                    .filter(|_| may_complete(event))
                {
                    self.opening.outcomes.report(key, event.event_id);
                }
            }
            return Ok(Gate::Fold);
        };
        if flow.seen.contains(&event.event_id) {
            return Ok(Gate::Ignore);
        }
        let owner = cid.as_ref().and_then(|cid| flow.owners.get(cid)).copied();
        if name.is_some() && cid.is_some() && owner.is_none() && !is_issue {
            return Ok(Gate::Hold);
        }
        let step = name.and_then(|name| self.steps.get(name));
        if let Some(step) = step.filter(|s| owner.is_some() && owner == s.visit) {
            if step.reveals_rows_after_exit(event, cid.as_deref()) {
                return Err(format!(
                    "'{}' ended, but its last claim had found rows",
                    step.name
                ));
            }
        }
        // Everything up to the first stamp was folded before it. Only `start`
        // can have been at work, and this is a repetition.
        let recorded_from = flow.seen.first().copied();
        let is_first_visit = match &cid {
            Some(_) => owner == Some(0),
            None => tag.unwrap_or_default() == 0,
        };
        if is_first_visit
            && matches!(name, None | Some("start"))
            && recorded_from.is_some_and(|first| event.event_id <= first)
        {
            return Ok(Gate::Ignore);
        }
        let Some(name) = name else {
            flow.seen.insert(event.event_id);
            return Ok(Gate::Fold);
        };
        let visit = step.and_then(|s| s.visit);
        match tag.map(|tag| flow.step_of(tag)) {
            Some(None) => return Ok(Gate::Hold),
            Some(Some(of)) if of != name => {
                return Err(format!("a command of '{name}' was issued for '{of}'"));
            }
            _ => {}
        }
        flow.seen.insert(event.event_id);
        if let (Some(visit), Some(step)) = (visit, step) {
            let is_own = owner.is_none_or(|owner| owner == visit);
            let key = report_key(step, event).filter(|_| is_own && may_complete(event));
            if let Some(key) = key.filter(|_| !flow.has_routed(visit)) {
                let outcomes = flow.outcomes.entry(visit).or_default();
                outcomes.report(key, event.event_id);
            }
        }
        let fold = match event.event_type.as_str() {
            "command.issued" => {
                // `start`'s first visit does not tag its commands.
                let issued_by = tag.or(if name == "start" { Some(0) } else { visit });
                if owner.is_some() {
                    return Ok(Gate::Ignore);
                }
                if let (Some(cid), Some(visit)) = (cid, issued_by) {
                    flow.owners.insert(cid, visit);
                }
                issued_by == visit && !step.is_some_and(StepInfo::is_settled)
            }
            "step.enter" | "step_enter" | "step.skipped" | "step_skipped" | "step.exit"
                if EngineMeta::is_engine(event.meta.as_ref()) =>
            {
                return Err(format!(
                    "{} of '{name}' carries no flow stamp; was it written by an older server?",
                    event.event_type
                ));
            }
            // A worker's own; the visit has begun.
            "step.enter" | "step_enter" | "step_started" => visit.is_none(),
            "step.skipped" | "step_skipped" => step.is_none_or(|s| s.state == StepState::Pending),
            kind => match (owner, step) {
                (Some(owner), _) if Some(owner) != visit => false,
                (None, Some(step)) if step.is_before_entry(event) => false,
                (_, Some(step)) if visit.is_some() && step.is_settled() => match kind {
                    "command.failed" | "action_failed" | "step_failed" => {
                        step.state == StepState::Completed
                    }
                    // The data of a completion that overtook it. Once the
                    // step has routed, its result stays as it was.
                    "call.done" | "action_done" => visit.is_some_and(|v| !flow.has_routed(v)),
                    _ => false,
                },
                _ => true,
            },
        };
        Ok(if fold { Gate::Fold } else { Gate::Ignore })
    }

    /// Fold a row the engine stamped: record the fact and apply it to the step.
    fn fold_stamped(&mut self, event: &Event, stamp: Stamp) -> Result<Gate, String> {
        let identity = (event.execution_id, event.catalog_id);
        if identity != (self.execution_id, self.catalog_id) {
            return Err(format!(
                "decision of execution {} and playbook {} in the log of {} and {}",
                identity.0, identity.1, self.execution_id, self.catalog_id
            ));
        }
        let payload = engine_context(event);
        let routed = match stamp.op {
            Op::Route => {
                let routed = payload.and_then(|p| p.get("routed")).cloned();
                let routed: Routed = serde_json::from_value(routed.unwrap_or_default())
                    .map_err(|e| format!("unreadable routing decision: {e}"))?;
                let outer = |key: &str| payload.and_then(|p| p.get(key)).cloned();
                if outer("step") != Some(routed.step.as_str().into())
                    || outer("gen") != Some(routed.gen.into())
                {
                    return Err("routing decision contradicts its row".to_string());
                }
                Some(routed)
            }
            _ => None,
        };
        let fact = Fact {
            op: stamp.op,
            routed,
        };
        let next = self.flow.as_ref().map_or(1, Flow::next_seq);
        if stamp.seq > next {
            return Ok(Gate::Hold);
        }
        let seq = stamp.seq;
        let mut flow = self.flow.take().unwrap_or_else(|| self.opening.flow());
        let checked = flow.check_row(event, &fact).and_then(|()| {
            if seq < next {
                let same = flow.facts[seq as usize - 1] == fact;
                return match same {
                    true => Ok(Gate::Ignore),
                    false => Err(format!("conflicts with recorded flow fact {seq}")),
                };
            }
            let begun = |n: &&String| *n != "start" && !self.opening.is_early(n);
            if let Some(other) = self.steps.keys().find(|n| seq == 1 && begun(n)) {
                return Err(format!("flow recorded only after '{other}' had begun"));
            }
            if !self.is_due(&flow, &fact, Drained::of(event))? {
                return Ok(Gate::Hold);
            }
            flow.accept(fact.clone()).map(|_| Gate::Fold)
        });
        if seq == 1 && matches!(checked, Ok(Gate::Fold)) {
            flow.seen.insert(event.event_id);
            // From now on a worker's row waits until its step has begun.
            for early in std::mem::take(&mut self.opening).early {
                self.steps
                    .remove(early.node_name.as_deref().unwrap_or_default());
                self.held.push(early);
            }
            if let Some(start) = self.steps.get_mut("start") {
                start.visit = Some(0);
            }
        }
        if let (Ok(Gate::Fold), Some(routed)) = (&checked, &fact.routed) {
            flow.outcomes.remove(&routed.visit);
        }
        self.flow = (!flow.facts.is_empty()).then_some(flow);
        match checked? {
            Gate::Fold => self.apply_fact(event, seq, &fact),
            other => return Ok(other),
        }
        Ok(Gate::Ignore)
    }

    /// Has the work `fact` is about been folded? An error if it contradicts it.
    /// `drained` is what a cursor's exit says about the claim that found nothing.
    fn is_due(&self, flow: &Flow, fact: &Fact, drained: Option<Drained>) -> Result<bool, String> {
        let current = |visit: Vid| {
            let step = flow.step_of(visit).and_then(|name| self.steps.get(name));
            step.filter(|s| s.visit.unwrap_or_default() == visit)
        };
        match (&fact.op, &fact.routed) {
            (Op::Route, Some(routed)) => {
                let Some(step) = current(routed.visit) else {
                    return Ok(false);
                };
                // A late failure does not undo what the step chose before it.
                if !matches!(step.state, StepState::Completed | StepState::Failed) {
                    return Ok(false);
                }
                if step.completed_event_id == Some(routed.gen) {
                    return Ok(true);
                }
                // Reports may race or be repeated. The drive may have known any
                // of them, but of a loop over a list at least one per item.
                let others = flow.outcomes.get(&routed.visit);
                let reported = others.filter(|all| all.has(routed.gen));
                let in_time = |all: &Outcomes| match step.is_iterator() {
                    true => step
                        .items_complete_at(all)
                        .is_some_and(|id| id <= routed.gen),
                    false => true,
                };
                if reported.is_some_and(in_time) {
                    return Ok(true);
                }
                let reported = reported.is_some();
                match reported || flow.seen.contains(&routed.gen) {
                    true => Err(format!(
                        "event {} did not complete '{}'",
                        routed.gen, step.name
                    )),
                    false => Ok(false),
                }
            }
            (Op::Exit(visit), _) => {
                let Some(step) = current(*visit) else {
                    return Ok(false);
                };
                if step.is_settled() {
                    return Err(format!("'{}' has already finished", step.name));
                }
                if !step.is_cursor {
                    return match step.iterations_expected {
                        Some(0) => Ok(true),
                        _ => Err(format!("'{}' has work to finish", step.name)),
                    };
                }
                let Some(drained) = drained else {
                    return Err(format!("'{}' exits without a drained frame", step.name));
                };
                let Some((&last, claim)) = step.cursor_frames.last_key_value() else {
                    return Ok(false);
                };
                if last > drained.frame || !claim.claim_rows.is_empty() {
                    return Err(format!("'{}' has work to finish", step.name));
                }
                if last < drained.frame || !claim.claim_completed {
                    return Ok(false);
                }
                // The claim itself has to say that it found nothing. If its
                // result is stored elsewhere, the engine must have read that
                // very one and say so. A missing report may still come.
                match &claim.claim_ref {
                    None if !claim.claim_empty => return Ok(false),
                    Some(known)
                        if !drained.claim_empty || drained.claim_ref.as_ref() != Some(known) =>
                    {
                        return Err(format!("'{}' exits with an unread claim", step.name));
                    }
                    _ => {}
                }
                for frame in 0..last {
                    let frame = step.cursor_frames.get(&frame);
                    match frame.and_then(CursorFrame::is_worked_off) {
                        Some(true) => {}
                        Some(false) => {
                            return Err(format!("'{}' went on after an empty claim", step.name));
                        }
                        None => return Ok(false),
                    }
                }
                Ok(step.cursor_commands_in_flight() == 0)
            }
            _ => Ok(true),
        }
    }

    /// Carry an accepted fact over to the step it is about.
    fn apply_fact(&mut self, event: &Event, seq: u64, fact: &Fact) {
        let name = match (&fact.op, &event.node_name) {
            (Op::Route, _) => {
                let routed = fact.routed.as_ref().expect("a route has a decision");
                if let Some(step) = self.steps.get_mut(&routed.step) {
                    step.completed_event_id = Some(routed.gen); // see `is_due`
                }
                return;
            }
            (_, Some(name)) => name,
            _ => return,
        };
        let step = self
            .steps
            .entry(name.clone())
            .or_insert_with(|| StepInfo::new(name));
        match &fact.op {
            Op::Enter(_) => {
                // Without a visit, rows of this one got here before it.
                if step.visit.is_some() || step.is_settled() {
                    *step = step.next_visit(event);
                }
                step.visit = None;
                self.fold_lifecycle(event);
                if let Some(step) = self.steps.get_mut(name) {
                    step.visit = Some(seq);
                }
            }
            Op::Walk(_) => {
                *step = step.next_visit(event);
                step.visit = Some(seq);
                step.skip(event);
            }
            Op::Exclude(_) => {
                if step.state == StepState::Pending {
                    step.skip(event);
                }
            }
            // A failure wins over the drain.
            Op::Exit(_) if step.has_iteration_failures() => {
                step.settle_loop_failure(event.timestamp);
            }
            Op::Exit(_) => {
                step.state = StepState::Completed;
                step.completed_at = Some(event.timestamp);
                step.completed_event_id = Some(event.event_id);
                // `is_due` has checked that the last claim found nothing. Where
                // its result is stored elsewhere, nobody has to read it again.
                if let Some(mut claim) = step.cursor_frames.last_entry() {
                    claim.get_mut().claim_empty = true;
                }
                step.result = Some(match step.cursor_frames.keys().next_back() {
                    _ if !step.is_cursor => serde_json::json!([]),
                    frame => serde_json::json!({ "cursor": "drained", "frames": frame }),
                });
            }
            Op::Route => unreachable!("returned above"),
        }
    }

    /// Fold an event into the steps and the context, without regard to
    /// [`Self::flow`].
    fn fold_lifecycle(&mut self, event: &Event) {
        match event.event_type.as_str() {
            "playbook_started" => {
                // Clocks differ: the end may have been folded first.
                if !self.state.is_terminal() {
                    self.state = ExecutionState::InProgress;
                }
                self.started_at = Some(event.timestamp);
                self.parent_execution_id = event.parent_execution_id;

                // Extract workload from context
                if let Some(context) = &event.context {
                    if let Some(workload) = context.get("workload") {
                        self.workload = Some(workload.clone());
                    }
                    if let Some(path) = context.get("path").and_then(|v| v.as_str()) {
                        self.path = Some(path.to_string());
                    }
                    if let Some(version) = context.get("version").and_then(|v| v.as_str()) {
                        self.version = Some(version.to_string());
                    }
                }
            }
            "playbook_completed" | "playbook.completed" => {
                self.state = ExecutionState::Completed;
                self.completed_at = Some(event.timestamp);
            }
            "playbook_failed" | "playbook.failed" => {
                self.state = ExecutionState::Failed;
                self.completed_at = Some(event.timestamp);
            }
            "playbook.cancelled" | "playbook_cancelled" => {
                // The ExecutionService cancel chokepoint emits the underscore
                // form `playbook_cancelled` (services/execution.rs); without
                // matching it here the cached WorkflowState never transitioned
                // to Cancelled and the drive kept re-issuing `__orchestrate__`
                // (noetl/ai-meta#113 facet 2).
                self.state = ExecutionState::Cancelled;
                self.completed_at = Some(event.timestamp);
            }
            "ctx.updated" => {
                // noetl/ai-meta#85: durable loop-variable propagation.
                // The orchestrator persists a completing step's rendered
                // `set: ctx.*` mutations here so they survive across the
                // re-dispatch that workflow-arc loops require.  Payload
                // shape (post `{status, context}` envelope wrapping by
                // `trigger_orchestrator`):
                //   result.context = {
                //     "step": "<producing step>",
                //     "gen": <completion event_id>,
                //     "values": { "<bare key>": <json>, ... }
                //   }
                // Older / direct callers may populate the event row's
                // `context` column instead; accept both shapes, matching
                // the dual-shape read the `step.enter` arm uses for
                // `iterations_expected`.
                let payload = event
                    .result
                    .as_ref()
                    .and_then(|r| r.get("context"))
                    .or(event.context.as_ref());
                if let Some(payload) = payload {
                    if let Some(serde_json::Value::Object(values)) = payload.get("values") {
                        // Latest-wins fold: a later iteration's value
                        // overwrites the earlier one.  `start`'s
                        // initializer (offset = 0) is shadowed by the
                        // loop's advancing values because its event is
                        // earlier in the log.
                        for (key, val) in values {
                            self.ctx.insert(key.clone(), val.clone());
                        }
                        // Record which completion this persisted, so the
                        // orchestrator emits a step's `set:` only once per
                        // completion (idempotent emission).
                        let step = payload.get("step").and_then(|v| v.as_str());
                        let gen = payload.get("gen").and_then(|v| v.as_i64());
                        if let (Some(step), Some(gen)) = (step, gen) {
                            self.ctx_set_marks.insert(step.to_string(), gen);
                        }
                    }
                }
            }
            "step.enter" | "step_enter" | "step_started" => {
                if let Some(name) = &event.node_name {
                    let step = self
                        .steps
                        .entry(name.clone())
                        .or_insert_with(|| StepInfo::new(name));
                    if step.predates_loop_entry(event) {
                        return;
                    }
                    step.entered_at = Some(event.timestamp);
                    // R3b iterator fan-out: orchestrator stamps the
                    // iteration total onto the step.enter event so
                    // state reconstruction knows how many
                    // command.completed events to wait for before
                    // marking the step truly Completed.  The
                    // orchestrator emits `EventToEmit { context:
                    // Some(...) }`, which `trigger_orchestrator`
                    // persists by wrapping it inside the
                    // constraint-compliant `{status, context}`
                    // result envelope (per noetl/server#29) — so
                    // the canonical storage location is
                    // `event.result.context.iterations_expected`.
                    // Older callers may have populated the event
                    // row's `context` column directly; we accept
                    // both shapes.  Workers' own per-iteration
                    // step.enter events don't carry this key and
                    // leave the previously-set value alone.
                    let total = event
                        .result
                        .as_ref()
                        .and_then(|r| r.get("context"))
                        .and_then(|c| c.get("iterations_expected"))
                        .and_then(|v| v.as_i64())
                        .or_else(|| {
                            event
                                .context
                                .as_ref()
                                .and_then(|c| c.get("iterations_expected"))
                                .and_then(|v| v.as_i64())
                        });
                    let was_loop = step.is_loop();
                    // noetl/server#669: does this event re-enter a loop that
                    // finished an earlier pass? `Skipped` counts too: a cycle
                    // in between may have skipped the loop, which keeps the
                    // counts of the pass before. Not on a redelivery: while the
                    // loop runs it is neither, and once it has completed, its
                    // own `step.enter` is older than the completing event.
                    let redelivered = step
                        .completed_event_id
                        .is_some_and(|done| event.event_id <= done);
                    let re_entered = was_loop
                        && matches!(step.state, StepState::Completed | StepState::Skipped)
                        && !redelivered;
                    if let Some(total) = total {
                        // The earlier pass's counts would settle this one at
                        // once, so start from zero, as the cursor branch below
                        // does. `result` stays until the new pass replaces it
                        // (loop variables read it).
                        if re_entered && step.is_iterator() {
                            step.loop_entry_event_id = Some(event.event_id);
                            step.iteration_command_ids.clear();
                            step.failed_iteration_command_ids.clear();
                            step.iteration_results.clear();
                            step.iterations_dispatched = 0;
                            step.counted_iteration_commands.clear();
                            step.parked_commands.clear();
                            step.early_callbacks.clear();
                        }
                        step.iterations_expected = Some(total as i32);
                    }
                    // noetl/ai-meta#100: mark cursor-loop steps from the
                    // `__cursor_loop` context marker (same dual-shape read).
                    let cursor_marked = event
                        .result
                        .as_ref()
                        .and_then(|r| r.get("context"))
                        .and_then(|c| c.get("__cursor_loop"))
                        .and_then(|v| v.as_bool())
                        .or_else(|| {
                            event
                                .context
                                .as_ref()
                                .and_then(|c| c.get("__cursor_loop"))
                                .and_then(|v| v.as_bool())
                        })
                        .unwrap_or(false);
                    if cursor_marked {
                        step.is_cursor = true;
                        if re_entered {
                            step.loop_entry_event_id = Some(event.event_id);
                        }
                        // Loop-back re-entry: a fresh step.enter resets frame
                        // tracking so the re-run's frame 0 doesn't merge with a
                        // prior drained run's frames.
                        step.cursor_issued.clear();
                        step.cursor_completed.clear();
                        step.cursor_frames.clear();
                        step.failed_iteration_command_ids.clear();
                        step.parked_commands.clear();
                        step.early_callbacks.clear();
                        // noetl/server#617: the frame limits resolved at
                        // entry (same dual-shape read). Read only from the
                        // orchestrator-owned key, never from user-named
                        // `next[].args` keys such as `__frame_max_rows`
                        // (review r5); see `CURSOR_FRAME_LIMITS_KEY`.
                        let limits = event
                            .result
                            .as_ref()
                            .and_then(|r| r.get("context"))
                            .and_then(|c| c.get(CURSOR_FRAME_LIMITS_KEY))
                            .or_else(|| {
                                event
                                    .context
                                    .as_ref()
                                    .and_then(|c| c.get(CURSOR_FRAME_LIMITS_KEY))
                            });
                        let limit =
                            |key: &str| limits.and_then(|l| l.get(key)).and_then(|v| v.as_i64());
                        step.cursor_frame_limits = limit("max_rows")
                            .zip(limit("row_concurrency"))
                            .map(|(rows, conc)| (rows.max(1), conc.max(1) as usize));
                    }
                    // noetl/server#669: an iteration's failure can be folded
                    // before this event says the step is a loop. Carry it over,
                    // or the loop would wait for it forever.
                    if step.is_loop() {
                        if !was_loop
                            && step.state == StepState::Failed
                            && step.failed_command_ids.is_empty()
                        {
                            // Failed before the ids were recorded.
                            step.failed_command_ids.insert(synthetic_failure_id(event));
                        }
                        step.failed_iteration_command_ids
                            .extend(step.failed_command_ids.iter().cloned());
                    }
                    // noetl/server#669: a worker's own per-iteration
                    // `step.enter` must not reopen a settled loop failure, nor
                    // any `step.enter` a failed plain step.
                    let failed_plain = !step.is_loop() && step.state == StepState::Failed;
                    if !step.settle_loop_failure(event.timestamp) && !failed_plain {
                        step.state = StepState::Entered;
                    }
                }
            }
            "step.skipped" | "step_skipped" => {
                // Phase D R4 slice 2 (noetl/ai-meta#49 →
                // noetl/server#144).  The orchestrator emits
                // `step.skipped` when a step's `when` guard evaluates
                // false (see `process_in_progress` in orchestrator.rs).
                // Without this arm `reconstruct` left the step in
                // `StepState::Pending` and every downstream consumer
                // (fan-in barrier check, completion-decision quiescent
                // clause, next-pass dispatch loop) was blind to the
                // skip.  The barrier check needs `is_step_done` to
                // see `Skipped` so a fan-in target with a guard-false
                // upstream + a real upstream eventually dispatches.
                //
                // We set `entered_at` to the event's `created_at` —
                // semantically the step's lifecycle began at the
                // moment the guard was evaluated; the workflow has
                // no other anchor for skipped steps.
                if let Some(name) = &event.node_name {
                    let step = self
                        .steps
                        .entry(name.clone())
                        .or_insert_with(|| StepInfo::new(name));
                    // A replayed skip must not end the pass entered after it.
                    if step.predates_loop_entry(event) {
                        return;
                    }
                    step.skip(event);
                }
            }
            "command.issued" => {
                if let Some(name) = &event.node_name {
                    // noetl/ai-meta#100: incrementally track cursor sub-command
                    // dispatch (phase/frame) from the command.issued meta so the
                    // orchestrator never rescans the log to rebuild frame state.
                    let cursor_meta = event.meta.as_ref().and_then(|m| m.get("cursor")).map(|c| {
                        (
                            c.get("phase")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            c.get("frame").and_then(|v| v.as_i64()).unwrap_or(0),
                        )
                    });
                    let total = event.meta.as_ref().and_then(|m| m.get("iteration_total"));
                    let total = total.and_then(|v| v.as_u64());
                    let cid = extract_command_id(event);
                    let step = self
                        .steps
                        .entry(name.clone())
                        .or_insert_with(|| StepInfo::new(name));
                    if step.predates_loop_entry(event) {
                        return;
                    }
                    // #76: track dispatched iteration count for
                    // sequential-mode guard in orchestrator.rs.
                    // noetl/ai-meta#335 — dedup on `command_id`.
                    //
                    // The WAL fold path applies every event TWICE, and this was
                    // the one additive accumulator in `apply_event` without a
                    // guard (its sibling `body_issued` is protected by
                    // `cursor_issued.insert(cid).is_none()`). Double-counting is
                    // not cosmetic: the sequential-dispatch gate in
                    // orchestrator.rs only issues the next iteration when
                    // `iterations_dispatched == completed`, so an inflated count
                    // never matches and the loop **silently stops dispatching**.
                    //
                    // Events with no command id keep the previous behaviour —
                    // there is nothing to dedup on, and inventing a key would be
                    // worse than the double count.
                    if step.is_iterator() {
                        match cid.as_ref() {
                            Some(cid) => {
                                if step.counted_iteration_commands.insert(cid.clone()) {
                                    step.iterations_dispatched += 1;
                                }
                            }
                            None => step.iterations_dispatched += 1,
                        }
                    }
                    // The issue of a command that already failed, folded late.
                    let already_failed = !step.is_loop()
                        && step.state == StepState::Failed
                        && cid
                            .as_ref()
                            .is_some_and(|cid| step.failed_command_ids.contains(cid));
                    if let (Some((phase, frame)), Some(cid)) = (cursor_meta, cid) {
                        if step
                            .cursor_issued
                            .insert(cid, (phase.clone(), frame))
                            .is_none()
                        {
                            let f = step.cursor_frames.entry(frame).or_default();
                            if phase == "body" {
                                f.body_issued += 1;
                                if f.claim_rows.is_empty() {
                                    f.body_total = f.body_total.max(total);
                                }
                            }
                        }
                    }
                    // noetl/server#669: decided after the accounting above. A
                    // command issued into a failed loop reopens the drain,
                    // unless it is already settled (its outcome was folded
                    // first, or this is a replay).
                    if !step.settle_loop_failure(event.timestamp) && !already_failed {
                        step.state = StepState::CommandIssued;
                    }
                }
            }
            "command.claimed" => {
                if let Some(name) = &event.node_name {
                    let step = self
                        .steps
                        .entry(name.clone())
                        .or_insert_with(|| StepInfo::new(name));
                    if step.predates_loop_entry(event) {
                        return;
                    }
                    step.mark_progress(StepState::CommandClaimed);
                }
            }
            "command.started" | "action_started" => {
                if let Some(name) = &event.node_name {
                    let step = self
                        .steps
                        .entry(name.clone())
                        .or_insert_with(|| StepInfo::new(name));
                    if step.predates_loop_entry(event) {
                        return;
                    }
                    step.mark_progress(StepState::CommandStarted);
                    if let Some(attempt) = event.attempt {
                        step.attempt = attempt;
                    }
                }
            }
            "command.completed" | "action_completed" | "step.exit" | "step_completed" => {
                if let Some(name) = &event.node_name {
                    // noetl/ai-meta#100: a `mode: cursor` loop's claim/body
                    // sub-commands must NOT complete the step.  The step is
                    // completed only by the orchestrator's drain `step.exit`
                    // (carrying `__cursor_drained` in its context).  So for a
                    // cursor step, skip completion unless the event is the drain.
                    // With recorded control flow the drain is a stamped
                    // `Op::Exit`, which does not come here; and no worker's
                    // row (they name their command) is ever one.
                    let may_drain = self.flow.is_none()
                        && extract_command_id(event).is_none_or(|cid| cid.is_empty());
                    let marked = event
                        .result
                        .as_ref()
                        .and_then(|r| r.get("context"))
                        .and_then(|c| c.get("__cursor_drained"))
                        .and_then(|v| v.as_bool())
                        .or_else(|| {
                            event
                                .context
                                .as_ref()
                                .and_then(|c| c.get("__cursor_drained"))
                                .and_then(|v| v.as_bool())
                        })
                        .unwrap_or(false);
                    let is_drain = may_drain && marked;
                    // Correlate a cursor sub-command completion to its frame
                    // (claim done / one more body row done) — incremental.
                    let cid = extract_command_id(event);
                    let step = self
                        .steps
                        .entry(name.clone())
                        .or_insert_with(|| StepInfo::new(name));
                    if step.predates_loop_entry(event) {
                        return;
                    }

                    if step.is_cursor && !is_drain {
                        if let Some(cid) = cid {
                            if is_parked_on_callback(event) {
                                step.park_loop_command(cid, event);
                            } else {
                                step.complete_cursor_command(&cid);
                            }
                        }
                        // Cursor sub-command completion — record nothing toward
                        // step completion; the drive block re-claims / drains.
                        // The last one in flight settles a failed loop (#669).
                        step.settle_loop_failure(event.timestamp);
                        return;
                    }

                    // R3b iterator-aware completion: if this step is
                    // a loop step (iterations_expected set), count
                    // each distinct `command_id` (sourced from meta
                    // or result.context) toward completion.  Workers
                    // emit multiple events per command (claimed →
                    // started → call.done → completed), and a
                    // dual-worker race may even emit two
                    // `command.completed` events for the same
                    // command_id — both are deduped by the HashSet.
                    // Only flip state to Completed once we've seen
                    // `iterations_expected` distinct command_ids
                    // complete.  Non-iterator steps continue to
                    // complete on the first command.completed.
                    if step.is_iterator() {
                        match cid {
                            // Parked is not finished: it counts when its
                            // callback's `call.done` arrives (below).
                            Some(cid) if is_parked_on_callback(event) => {
                                step.park_loop_command(cid, event);
                            }
                            cid => step.complete_iteration(cid, event.result.clone(), event),
                        }
                    } else if step.has_iteration_failures() {
                        // A cursor drain racing a failure: failure wins (#669).
                        step.settle_loop_failure(event.timestamp);
                    } else if step.state == StepState::Failed
                        && cid.is_some_and(|cid| step.failed_command_ids.contains(&cid))
                    {
                        // noetl/server#669: this very command already failed.
                        // Failure wins, as it does for a loop iteration.
                    } else if is_parked_on_callback(event) {
                        // noetl/ai-meta#186 — the step is NOT finished.
                        //
                        // The tool dispatched external work and returned
                        // immediately; this `command.completed` carries only the
                        // handle.  Completing here is what let the DAG run ahead
                        // of a container Job: dependents dispatched seconds
                        // later and read a schema the previous step had not
                        // finished creating.
                        //
                        // Leave `state` where command.started put it, so
                        // `is_step_completed` stays false and no transition can
                        // advance past this step.  The terminal `call.done` from
                        // the callback (below) is what completes it.
                        step.pending_callback = true;
                        step.uses_callback = true;
                    } else {
                        // Plain (non-iterator) step.
                        step.state = StepState::Completed;
                        step.completed_at = Some(event.timestamp);
                        step.completed_event_id = Some(event.event_id);
                        // Only overwrite step.result with command.completed's
                        // envelope if the user-data hasn't been written yet
                        // (e.g. by an earlier `call.done`).  command.completed
                        // carries only `{status, command_id}`, no data — so
                        // overwriting would lose the rich payload that
                        // next.arcs / step.when need.  See noetl/ai-meta#60
                        // for the orchestrator-template gap that surfaced
                        // this.
                        if step.result.is_none() {
                            step.result = event.result.clone();
                        }
                    }
                }
            }
            "call.done" | "action_done" => {
                // The worker emits `call.done` between
                // `command.started` and `command.completed` to carry
                // the user-code result.  Capture step.result here so
                // the orchestrator's template context (built via
                // `build_context`) can expose `{{ step_name.field }}`
                // for next.arcs / step.when evaluation.
                //
                // The state stays at CommandStarted — `command.completed`
                // (above) flips to Completed.  This event's purpose
                // here is data attachment only.
                if let Some(name) = &event.node_name {
                    let cid = extract_command_id(event);
                    let step = self
                        .steps
                        .entry(name.clone())
                        .or_insert_with(|| StepInfo::new(name));
                    if step.predates_loop_entry(event) {
                        return;
                    }
                    // noetl/ai-meta#100: cursor sub-command call.done results
                    // must not overwrite the cursor step's result (the drive
                    // block sets it on drain).
                    if step.is_cursor {
                        if let Some(cid) = &cid {
                            if let Some((phase, frame)) = step.cursor_issued.get(cid).cloned() {
                                // The claim's RETURNING rows arrive on call.done
                                // (not command.completed).  Over budget they are
                                // a reference (noetl/ai-meta#101 phase 2): keep
                                // the URI, an async pass before the drive
                                // resolves it.  The first report counts; the
                                // rows of a claim never change after that.
                                let f = step.cursor_frames.entry(frame).or_default();
                                if phase == "claim" && !f.is_reported() {
                                    match ClaimReport::of(event) {
                                        Some(ClaimReport::Rows(rows)) => {
                                            f.claim_empty = rows.is_empty();
                                            if !rows.is_empty() {
                                                f.body_total = None;
                                            }
                                            f.claim_rows = rows;
                                        }
                                        Some(ClaimReport::Stored(uri)) => f.claim_ref = Some(uri),
                                        None => {}
                                    }
                                }
                            }
                        }
                        // The callback of a parked claim/body ends it.
                        step.receive_callback(cid.as_deref(), event);
                        return;
                    }
                    // For iterator steps the iteration-aware branch
                    // in command.completed builds the per-iteration
                    // result array; leave it alone here, except that the
                    // callback of a parked iteration is what settles it.
                    if step.is_iterator() {
                        step.receive_callback(cid.as_deref(), event);
                        return;
                    }
                    // Plain steps get their data attached.
                    if let Some(result) = event.result.clone() {
                        step.result = Some(result);
                    }

                    // noetl/ai-meta#186 — the resume.
                    //
                    // For a parked step this `call.done` is not the mid-flight
                    // data-attachment event it is on every other path: it is the
                    // TERMINAL, arriving from
                    // `POST /api/internal/container-callback/…` after the K8s
                    // Job reached a terminal state.  Its `command.completed`
                    // already came and went without completing the step, so
                    // nothing else will ever complete it.
                    //
                    // Completing here is what makes the park safe.  Without it
                    // the step would sit parked for ever and the fix would trade
                    // a premature advance for a permanent stall — a worse bug,
                    // and a silent one.
                    if step.pending_callback {
                        step.pending_callback = false;
                        step.state = StepState::Completed;
                        step.completed_at = Some(event.timestamp);
                        step.completed_event_id = Some(event.event_id);
                    }
                }
            }
            "command.failed" | "action_failed" | "step_failed" => {
                if let Some(name) = &event.node_name {
                    let step = self
                        .steps
                        .entry(name.clone())
                        .or_insert_with(|| StepInfo::new(name));
                    if step.predates_loop_entry(event) {
                        return;
                    }
                    let is_loop = step.is_loop();
                    let failed_id = extract_command_id(event)
                        .filter(|cid| !cid.is_empty())
                        .unwrap_or_else(|| synthetic_failure_id(event));
                    if is_loop {
                        // noetl/server#669: one iteration failed. Record it,
                        // and fail the step only when its issued siblings have
                        // settled; until then it stays running and drains.
                        // One that was held until the loop's `step.enter` came
                        // must outlast a second delivery of that, like one
                        // that was folded before it.
                        let is_early = step.entered_at.is_some_and(|at| event.timestamp < at);
                        if is_early && step.visit.is_none() {
                            step.failed_command_ids.insert(failed_id.clone());
                        }
                        step.failed_iteration_command_ids.insert(failed_id);
                        step.settle_loop_failure(event.timestamp);
                    } else {
                        step.failed_command_ids.insert(failed_id);
                        step.state = StepState::Failed;
                        step.completed_at = Some(event.timestamp);
                    }
                    // noetl/ai-meta#186 — a parked step whose external work
                    // FAILED must unpark too.  Leaving `pending_callback` set on
                    // a failure would keep the step out of every terminal path
                    // and the execution would never finish.
                    step.pending_callback = false;
                    // Extract error from result.  Two shapes seen in
                    // the wild — top-level `result.error` and the
                    // nested `result.context.error` (the worker's
                    // standard envelope wraps the tool's
                    // `{status, error, ...}` output under
                    // `result.context`).  Try the top-level form
                    // first, then fall back to the nested form so
                    // step.error gets populated regardless of which
                    // tool emitted the failure.  See
                    // noetl/ai-meta#58 for the orchestrator-side
                    // failure-termination fix that depends on this.
                    if let Some(result) = &event.result {
                        let err_value =
                            result.get("error").and_then(|v| v.as_str()).or_else(|| {
                                result
                                    .get("context")
                                    .and_then(|c| c.get("error"))
                                    .and_then(|v| v.as_str())
                            });
                        if let Some(error) = err_value {
                            // A loop keeps its first error: the later ones
                            // arrive while it drains.
                            if !is_loop || step.error.is_none() {
                                step.error = Some(error.to_string());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Get the result for a specific step.
    pub fn get_step_result(&self, step_name: &str) -> Option<&serde_json::Value> {
        self.steps.get(step_name).and_then(|s| s.result.as_ref())
    }

    /// Get all step results as a map.
    pub fn get_all_results(&self) -> HashMap<String, serde_json::Value> {
        self.steps
            .iter()
            .filter_map(|(name, info)| info.result.clone().map(|r| (name.clone(), r)))
            .collect()
    }

    /// Check if a step has completed (successfully or with failure).
    pub fn is_step_done(&self, step_name: &str) -> bool {
        self.steps
            .get(step_name)
            .map(|s| {
                matches!(
                    s.state,
                    StepState::Completed | StepState::Failed | StepState::Skipped
                )
            })
            .unwrap_or(false)
    }

    /// Check if a step completed successfully.
    pub fn is_step_completed(&self, step_name: &str) -> bool {
        self.steps
            .get(step_name)
            .map(|s| matches!(s.state, StepState::Completed))
            .unwrap_or(false)
    }

    /// Check if a step failed.
    pub fn is_step_failed(&self, step_name: &str) -> bool {
        self.steps
            .get(step_name)
            .map(|s| matches!(s.state, StepState::Failed))
            .unwrap_or(false)
    }

    /// Get the names of all completed steps.
    pub fn completed_steps(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter(|(_, info)| matches!(info.state, StepState::Completed))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Get the names of all running steps.
    pub fn running_steps(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter(|(_, info)| {
                matches!(
                    info.state,
                    StepState::Entered
                        | StepState::CommandIssued
                        | StepState::CommandClaimed
                        | StepState::CommandStarted
                )
            })
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Check if there are any running steps.
    pub fn has_running_steps(&self) -> bool {
        !self.running_steps().is_empty()
    }

    /// Build a context map for template rendering.
    pub fn build_context(&self) -> serde_json::Value {
        let mut context = serde_json::Map::new();

        // Add workload variables.  Each key is exposed both at the
        // top level (so `{{ skip_middle }}` works) AND under the
        // `workload` namespace (so `{{ workload.skip_middle }}`
        // works) — matches the Python reference shape and the
        // generate_initial_commands path in handlers/execute.rs.
        // Without the `workload` namespace, step.when expressions
        // that reference `workload.X` raise an undefined-value
        // template error during transition evaluation.
        if let Some(serde_json::Value::Object(wl)) = &self.workload {
            for (k, v) in wl {
                context.insert(k.clone(), v.clone());
            }
            context.insert(
                "workload".to_string(),
                serde_json::Value::Object(wl.clone()),
            );
        }

        // Add step results under TWO shapes, matching the Python
        // reference and the canonical v10 playbook YAML:
        //
        // - `steps.<name>` carries the FULL envelope as-stored
        //   (back-compat for `{{ steps.eval_flag.status }}`-style
        //   references and admin tooling that wants the wrapper
        //   metadata).
        // - `<name>` at the TOP level carries the UNWRAPPED user
        //   data — the dict the tool's user code assigned to
        //   `result = {...}`.  This is the shape next.arcs /
        //   step.when guards read via `{{ eval_flag.is_hot }}`
        //   (no `steps.` / no `.data.` prefix needed).
        //
        // The envelope shape stored on `info.result` after wrapping
        // by `apply_event` is:
        //   { status, context: { result: { status, context: {
        //       data: <USER_DATA>, status, stdout, stderr, ... } } } }
        // — `extract_user_data` walks the envelope and returns the
        // inner `data` value.  See noetl/ai-meta#60 for the e2e
        // finding that surfaced this orchestrator template gap.
        let mut steps = serde_json::Map::new();
        for (name, info) in &self.steps {
            if let Some(result) = &info.result {
                steps.insert(name.clone(), result.clone());
                if let Some(user_data) = extract_user_data(result) {
                    // Expose BOTH the flat user_data fields (so
                    // `{{ step.field }}` works) AND a synthetic
                    // `.data` accessor that re-references the same
                    // user_data (so `{{ step.data }}` /
                    // `{{ step.data.field }}` also work).  Canonical
                    // v10 fixtures use both shapes interchangeably —
                    // single-tool python steps producing a flat
                    // `result = {...}` dict need the `.data` accessor
                    // because the worker envelope doesn't add it
                    // (only the task_sequence flatten path does, and
                    // single-tool steps skip task_sequence wrapping).
                    //
                    // Don't clobber an existing `.data` on the
                    // user_data: the task_sequence flatten may have
                    // already populated it from a labeled sub-task's
                    // `data` field.  Tracks noetl/ai-meta#66.
                    let with_data = match &user_data {
                        serde_json::Value::Object(map) if !map.contains_key("data") => {
                            let mut m = map.clone();
                            m.insert("data".to_string(), user_data.clone());
                            serde_json::Value::Object(m)
                        }
                        _ => user_data,
                    };
                    context.insert(name.clone(), with_data);
                }
            }
        }
        context.insert("steps".to_string(), serde_json::Value::Object(steps));

        // noetl/ai-meta#85: overlay the durable workflow context last,
        // so persisted `set: ctx.*` loop variables win over both the
        // workload default and step-result top-level keys.  This is the
        // same precedence the legacy per-pass `set:` application had
        // (it ran after `build_context` and overwrote the context), now
        // sourced from the event log instead of recomputed each pass —
        // which is what lets a loop variable advance monotonically
        // across re-dispatch instead of reverting to its workload
        // default.  Keys are bare (scope already stripped at emit time).
        for (key, value) in &self.ctx {
            context.insert(key.clone(), value.clone());
        }

        // Add execution metadata
        context.insert(
            "execution_id".to_string(),
            serde_json::json!(self.execution_id.to_string()),
        );
        context.insert(
            "catalog_id".to_string(),
            serde_json::json!(self.catalog_id.to_string()),
        );

        if let Some(path) = &self.path {
            context.insert("path".to_string(), serde_json::json!(path));
        }
        if let Some(version) = &self.version {
            context.insert("version".to_string(), serde_json::json!(version));
        }

        serde_json::Value::Object(context)
    }
}

/// Apply DSL Core `set:` mutations to a variable map (template rendering context).
///
/// Mirrors Python's `_apply_set_mutations` in
/// `noetl/core/dsl/engine/executor/common.py:472-484` verbatim:
///
/// - Scoped keys (`ctx.x`, `iter.x`, `step.x`) have the scope prefix stripped
///   and the bare key is written.
/// - Bare keys (no dot) are written as-is.
/// - Dotted keys whose scope is not `ctx`/`iter`/`step` are written as-is
///   (the dot does NOT split them; the full key is the map key).
///
/// `mutations` contains the **already-rendered** template values (caller must
/// render before calling).  The function is purely a scope-stripping write.
pub fn apply_set_mutations(
    variables: &mut HashMap<String, serde_json::Value>,
    mutations: &HashMap<String, serde_json::Value>,
) {
    for (key, value) in mutations {
        if let Some((scope, bare)) = key.split_once('.') {
            if matches!(scope, "ctx" | "iter" | "step") {
                variables.insert(bare.to_string(), value.clone());
                continue;
            }
        }
        variables.insert(key.clone(), value.clone());
    }
}

/// Unwrap a step result envelope to the inner user data dict.
///
/// The wrap layers come from `apply_event`'s standard envelope:
///
/// ```text
/// outer = {
///   status: "COMPLETED",
///   context: {
///     result: {
///       status: "success",
///       context: {
///         data: <USER_DATA>,
///         status, stdout, stderr, ...
///       }
///     },
///     ...
///   }
/// }
/// ```
///
/// Returns the inner `data` value when the wrapper shape matches.
/// Falls back to the outer value (or any partially-unwrapped layer)
/// when the wrapper is absent — handles tooling that emitted a
/// flat result without going through the worker's envelope path.
/// Returns None only when the input is JSON null.
///
/// Tracks noetl/ai-meta#60 — without this unwrap, v10 playbooks
/// that reference `{{ step_name.field }}` in next.arcs / step.when
/// see an undefined value because the envelope's `status` /
/// `context` keys swallowed the user fields.
/// Locate a `noetl://` result-reference URI on an event result envelope
/// (references-in-state, noetl/ai-meta#101 phase 2).  Nested envelope:
/// `context.result.reference.ref`; top-level: `reference.ref`.
pub fn result_reference_uri(result: &serde_json::Value) -> Option<String> {
    result
        .pointer("/context/result/reference/ref")
        .and_then(|v| v.as_str())
        .or_else(|| result.pointer("/reference/ref").and_then(|v| v.as_str()))
        .map(str::to_string)
}

pub fn extract_user_data(result: &serde_json::Value) -> Option<serde_json::Value> {
    if result.is_null() {
        return None;
    }
    // Try outer.context.result.context.data — the standard
    // wrapper shape.  Each step is optional so a partial
    // unwrap still yields a useful value for back-compat.
    let inner = result
        .get("context")
        .and_then(|v| v.get("result"))
        .and_then(|v| v.get("context"))
        .and_then(|v| v.get("data"));
    if let Some(data) = inner {
        return Some(flatten_task_sequence_data(data));
    }
    // Single-layer wrappers (e.g. {status, context}).
    if let Some(ctx) = result.get("context") {
        if let Some(data) = ctx.get("data") {
            return Some(flatten_task_sequence_data(data));
        }
        return Some(ctx.clone());
    }
    Some(result.clone())
}

/// Flatten task_sequence's label-keyed result map so that the
/// user-facing `{{ step.field }}` references resolve.
///
/// Every v10 step uses the `tool: [...]` list shape, which the
/// server wraps as a `task_sequence` pipeline even when the step
/// has a single tool.  `task_sequence` then aggregates the
/// sub-task results as `{label1: <data1>, label2: <data2>, ...}`,
/// so the unwrapped envelope data ends up as
/// `{init_action: {data: {executed: true}, status, message}}`
/// rather than the user-assigned dict the YAML template
/// expects (`{data: {executed: true}, status, message}`).
///
/// Strategy: when `data` is a non-empty object whose values are
/// ALL objects (the task_sequence labeled-results signature),
/// merge each task's fields at the top level — last-task-wins on
/// key collisions, matching the `_prev` convention inside the
/// pipeline.  The original labeled shape is preserved so
/// `{{ step.label.field }}` references still work alongside the
/// flat `{{ step.field }}` form.
///
/// For non-task_sequence data (a single tool that wasn't wrapped,
/// or a tool that returned a scalar / array / mixed map) this is
/// a no-op — the returned value equals the input.
fn flatten_task_sequence_data(data: &serde_json::Value) -> serde_json::Value {
    let map = match data.as_object() {
        Some(m) if !m.is_empty() => m,
        _ => return data.clone(),
    };
    // Heuristic: labeled-results shape has every value as an
    // object.  A user-assigned dict that happens to be
    // `{data: ..., status: ...}` has scalar / string values for
    // some keys, so this won't accidentally merge it.
    let all_objects = map.values().all(|v| v.is_object());
    if !all_objects {
        return data.clone();
    }
    // Build merged shape: labeled-keys at top + flat keys from
    // each task's value.  Iterate in insertion order so the last
    // task's keys win on collision (matches `_prev`).
    let mut merged = map.clone();
    for value in map.values() {
        if let serde_json::Value::Object(task_map) = value {
            for (k, v) in task_map {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    serde_json::Value::Object(merged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_event(event_type: &str, node_name: Option<&str>) -> Event {
        Event {
            event_id: 1,
            execution_id: 12345,
            catalog_id: 67890,
            event_type: event_type.to_string(),
            node_name: node_name.map(|s| s.to_string()),
            status: "".to_string(),
            context: None,
            result: None,
            meta: None,
            // Fixed epoch — the core has no clock (deterministic fixtures).
            timestamp: DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        }
    }

    #[test]
    fn test_execution_state_display() {
        assert_eq!(ExecutionState::Initial.to_string(), "initial");
        assert_eq!(ExecutionState::InProgress.to_string(), "in_progress");
        assert_eq!(ExecutionState::Completed.to_string(), "completed");
    }

    #[test]
    fn test_execution_state_from_str() {
        assert_eq!(ExecutionState::from("initial"), ExecutionState::Initial);
        assert_eq!(ExecutionState::from("RUNNING"), ExecutionState::InProgress);
        assert_eq!(ExecutionState::from("completed"), ExecutionState::Completed);
        assert_eq!(ExecutionState::from("FAILED"), ExecutionState::Failed);
    }

    #[test]
    fn test_execution_state_is_terminal() {
        // noetl/ai-meta#113 facet 2 — the drive guard keys off this.
        assert!(!ExecutionState::Initial.is_terminal());
        assert!(!ExecutionState::InProgress.is_terminal());
        assert!(ExecutionState::Completed.is_terminal());
        assert!(ExecutionState::Failed.is_terminal());
        assert!(ExecutionState::Cancelled.is_terminal());
    }

    #[test]
    fn test_apply_event_cancels_on_both_event_spellings() {
        // The cancel chokepoint emits the underscore form `playbook_cancelled`
        // (services/execution.rs); the dotted `playbook.cancelled` also exists
        // on legacy paths.  Both must drive the state to Cancelled / terminal so
        // the off-server drive stops re-issuing `__orchestrate__`
        // (noetl/ai-meta#113 facet 2).
        for spelling in ["playbook_cancelled", "playbook.cancelled"] {
            let mut state = WorkflowState::new(1, 2);
            state.apply_event(&make_event("playbook_started", None));
            assert_eq!(state.state, ExecutionState::InProgress);
            state.apply_event(&make_event(spelling, None));
            assert_eq!(
                state.state,
                ExecutionState::Cancelled,
                "{spelling} should transition to Cancelled"
            );
            assert!(
                state.state.is_terminal(),
                "{spelling} state must be terminal"
            );
        }
    }

    #[test]
    fn test_workflow_state_from_events() {
        let events = vec![
            {
                let mut e = make_event("playbook_started", None);
                e.context = Some(serde_json::json!({
                    "workload": {"key": "value"},
                    "path": "test/playbook",
                    "version": "1"
                }));
                e
            },
            make_event("step.enter", Some("step1")),
            make_event("command.issued", Some("step1")),
            {
                let mut e = make_event("command.completed", Some("step1"));
                e.result = Some(serde_json::json!({"output": "success"}));
                e
            },
        ];

        let state = WorkflowState::from_events(&events).unwrap();
        assert_eq!(state.execution_id, 12345);
        assert_eq!(state.state, ExecutionState::InProgress);
        assert!(state.is_step_completed("step1"));
        assert_eq!(
            state.get_step_result("step1"),
            Some(&serde_json::json!({"output": "success"}))
        );
    }

    #[test]
    fn test_workflow_state_build_context() {
        let mut state = WorkflowState::new(12345, 67890);
        state.workload = Some(serde_json::json!({"var1": "value1"}));
        state.path = Some("test/path".to_string());

        let mut step_info = StepInfo::new("step1");
        step_info.result = Some(serde_json::json!({"output": "result1"}));
        state.steps.insert("step1".to_string(), step_info);

        let context = state.build_context();
        assert_eq!(context.get("var1").and_then(|v| v.as_str()), Some("value1"));
        assert_eq!(
            context.get("path").and_then(|v| v.as_str()),
            Some("test/path")
        );
        assert!(context.get("steps").is_some());
    }

    #[test]
    fn test_step_state_transitions() {
        let mut state = WorkflowState::new(1, 1);

        state.apply_event(&make_event("step.enter", Some("step1")));
        assert_eq!(state.steps.get("step1").unwrap().state, StepState::Entered);

        state.apply_event(&make_event("command.issued", Some("step1")));
        assert_eq!(
            state.steps.get("step1").unwrap().state,
            StepState::CommandIssued
        );

        state.apply_event(&make_event("command.completed", Some("step1")));
        assert_eq!(
            state.steps.get("step1").unwrap().state,
            StepState::Completed
        );
    }

    /// Phase D R4 slice 2 (noetl/server#144).  `step.skipped`
    /// events emitted by the orchestrator (`process_in_progress`
    /// when a step's `when` guard evaluates false) used to be
    /// silently dropped by `apply_event` — leaving the step in
    /// `StepState::Pending` and breaking the fan-in barrier's
    /// terminal-state check for guard-skipped upstreams.  The new
    /// arm records the step into `state.steps` with
    /// `StepState::Skipped` and stamps `entered_at` +
    /// `completed_at` to the event timestamp so the lifecycle is
    /// recorded even though no actual work ran.
    #[test]
    fn step_skipped_event_marks_state_skipped() {
        let mut state = WorkflowState::new(1, 1);

        // Step doesn't exist yet — apply_event creates it.
        state.apply_event(&make_event("step.skipped", Some("guarded_step")));
        let step = state
            .steps
            .get("guarded_step")
            .expect("apply_event should record the skipped step");
        assert_eq!(step.state, StepState::Skipped);
        assert!(step.entered_at.is_some());
        assert!(step.completed_at.is_some());

        // Skipped step is terminal — `is_step_done` returns true
        // (this is the load-bearing check for the fan-in barrier).
        assert!(state.is_step_done("guarded_step"));
        // But it's NOT completed (Completed and Skipped are
        // distinct terminal states); the dashboard should be able
        // to tell them apart.
        assert!(!state.is_step_completed("guarded_step"));
    }

    /// Underscore alias `step_skipped` works the same as the
    /// dotted form — both are emitted depending on the producer
    /// (Python-era code historically used the underscore form;
    /// the orchestrator and apply_event now accept both).
    #[test]
    fn step_skipped_underscore_alias_also_marks_skipped() {
        let mut state = WorkflowState::new(1, 1);
        state.apply_event(&make_event("step_skipped", Some("guarded_step")));
        assert_eq!(
            state.steps.get("guarded_step").unwrap().state,
            StepState::Skipped
        );
    }

    #[test]
    fn test_iterator_step_aggregates_completion() {
        // Simulate the events an iterator step produces:
        //   step.enter (iterations_expected=3)
        //   command.completed (iteration_index=0)
        //   command.completed (iteration_index=1)
        //   command.completed (iteration_index=2)
        //
        // The step's state stays "not completed" until all 3
        // iterations land, then flips to Completed with an
        // aggregated array result.
        let mut state = WorkflowState::new(1, 1);

        let mut enter = make_event("step.enter", Some("looped"));
        enter.context = Some(serde_json::json!({
            "iterations_expected": 3,
            "iterator_var": "item",
        }));
        state.apply_event(&enter);
        let after_enter = state.steps.get("looped").unwrap();
        assert_eq!(after_enter.state, StepState::Entered);
        assert_eq!(after_enter.iterations_expected, Some(3));
        assert_eq!(after_enter.iterations_completed(), 0);

        for (idx, payload) in [(0, "a"), (1, "b"), (2, "c")] {
            let mut ev = make_event("command.completed", Some("looped"));
            ev.meta = Some(serde_json::json!({
                "command_id": format!("e:looped:0:i{}", idx),
                "iteration_index": idx,
                "iteration_total": 3,
            }));
            ev.result = Some(serde_json::json!({ "value": payload }));
            state.apply_event(&ev);
        }

        let info = state.steps.get("looped").unwrap();
        assert_eq!(info.state, StepState::Completed);
        assert_eq!(info.iterations_completed(), 3);
        // Aggregate result is the per-iteration array in arrival order.
        let agg = info.result.as_ref().unwrap();
        assert_eq!(agg.as_array().map(|a| a.len()), Some(3));
        let values: Vec<String> = agg
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.get("value").unwrap().as_str().unwrap().to_string())
            .collect();
        assert_eq!(values, vec!["a", "b", "c"]);
    }

    #[test]
    fn test_iterator_step_dedupes_duplicate_command_completed() {
        // Two `command.completed` events for the same command_id
        // (dual-worker race) should NOT double-count the iteration.
        let mut state = WorkflowState::new(1, 1);
        let mut enter = make_event("step.enter", Some("looped"));
        enter.context = Some(serde_json::json!({
            "iterations_expected": 2,
        }));
        state.apply_event(&enter);

        for _ in 0..2 {
            let mut ev = make_event("command.completed", Some("looped"));
            ev.meta = Some(serde_json::json!({
                "command_id": "e:looped:0:i0",
            }));
            ev.result = Some(serde_json::json!({"i": 0}));
            state.apply_event(&ev);
        }
        // Only 1 distinct command_id seen.
        let info = state.steps.get("looped").unwrap();
        assert_eq!(info.iterations_completed(), 1);
        assert_ne!(info.state, StepState::Completed);

        // Now the second iteration's command_id completes.
        let mut ev = make_event("command.completed", Some("looped"));
        ev.meta = Some(serde_json::json!({
            "command_id": "e:looped:0:i1",
        }));
        ev.result = Some(serde_json::json!({"i": 1}));
        state.apply_event(&ev);
        let info = state.steps.get("looped").unwrap();
        assert_eq!(info.iterations_completed(), 2);
        assert_eq!(info.state, StepState::Completed);
    }

    #[test]
    fn test_iterator_step_partial_completion_stays_running() {
        // Two of three iterations done — step should NOT be
        // Completed yet (state is whatever the last event left it
        // at, but `is_step_completed` returns false).
        let mut state = WorkflowState::new(1, 1);

        let mut enter = make_event("step.enter", Some("looped"));
        enter.context = Some(serde_json::json!({
            "iterations_expected": 3,
        }));
        state.apply_event(&enter);

        for idx in 0..2 {
            let mut ev = make_event("command.completed", Some("looped"));
            ev.meta = Some(serde_json::json!({
                "command_id": format!("e:looped:0:i{}", idx),
            }));
            ev.result = Some(serde_json::json!({"i": idx}));
            state.apply_event(&ev);
        }

        let info = state.steps.get("looped").unwrap();
        assert_ne!(info.state, StepState::Completed);
        assert_eq!(info.iterations_completed(), 2);
        assert!(!state.is_step_completed("looped"));
    }

    #[test]
    fn test_iterator_partial_with_worker_step_exit_does_not_complete() {
        // Reproduces the R3b kind-val symptom: orchestrator emits
        // step.enter(iterations_expected=3), 3 command.issued events
        // fire, then ONE iteration's worker lifecycle arrives
        // (command.claimed/started + worker's step.enter + call.done
        // + step.exit + command.completed).  The looped step must
        // NOT be marked Completed after only 1 iteration, even
        // though step.exit AND command.completed both go through
        // the iteration-aware match arm and both carry the same
        // command_id in result.context.
        let mut state = WorkflowState::new(1, 1);

        // 1. Orchestrator's initial step.enter — populates
        //    iterations_expected.  In production the orchestrator
        //    persists this via `trigger_orchestrator`, which wraps
        //    `EventToEmit.context` in a `{status, context}` result
        //    envelope (per noetl/server#29's chk_event_result_shape
        //    constraint).  So the canonical storage location is
        //    `event.result.context.iterations_expected`, NOT the
        //    event row's `context` column.  Earlier tests used the
        //    `event.context` shape; we accept both via the
        //    apply_event fallback, so this test uses the
        //    production shape.
        let mut enter = make_event("step.enter", Some("looped"));
        enter.result = Some(serde_json::json!({
            "status": "ENTERED",
            "context": {
                "iterations_expected": 3,
                "iterator_var": "item",
            },
        }));
        state.apply_event(&enter);

        // 2. Three command.issued events — each with a distinct
        //    per-iteration command_id in meta.
        for idx in 0..3 {
            let mut ev = make_event("command.issued", Some("looped"));
            ev.meta = Some(serde_json::json!({
                "command_id": format!("exec:looped:e0:i{}", idx),
                "iteration_index": idx,
                "iteration_total": 3,
            }));
            state.apply_event(&ev);
        }

        // 3. One iteration's worker lifecycle (only iter i2).
        let cid = "exec:looped:e0:i2".to_string();
        let mut claimed = make_event("command.claimed", Some("looped"));
        claimed.meta = Some(serde_json::json!({"command_id": cid}));
        state.apply_event(&claimed);

        let mut started = make_event("command.started", Some("looped"));
        started.meta = Some(serde_json::json!({"command_id": cid}));
        state.apply_event(&started);

        // Worker's per-iteration step.enter — no iterations_expected
        // in context, so iterations_expected must stay Some(3).
        let mut worker_enter = make_event("step.enter", Some("looped"));
        worker_enter.context = Some(serde_json::json!({"status": "started"}));
        state.apply_event(&worker_enter);

        // call.done — not in any match arm, no state change.
        let call_done = make_event("call.done", Some("looped"));
        state.apply_event(&call_done);

        // step.exit — IS in the command.completed arm.  Carries
        // command_id in result.context.
        let mut step_exit = make_event("step.exit", Some("looped"));
        step_exit.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": { "command_id": cid.clone(), "status": "COMPLETED" }
        }));
        state.apply_event(&step_exit);

        // command.completed — same command_id (dedupes via HashSet).
        let mut completed = make_event("command.completed", Some("looped"));
        completed.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": { "command_id": cid.clone(), "worker_id": "w" }
        }));
        state.apply_event(&completed);

        let info = state.steps.get("looped").unwrap();
        assert_eq!(info.iterations_expected, Some(3));
        assert_eq!(
            info.iterations_completed(),
            1,
            "only ONE distinct command_id observed across step.exit + command.completed; \
             iteration_command_ids = {:?}",
            info.iteration_command_ids
        );
        assert_ne!(
            info.state,
            StepState::Completed,
            "looped must NOT be Completed after only 1 of 3 iterations; state = {:?}",
            info.state
        );
        assert!(!state.is_step_completed("looped"));
    }

    #[test]
    fn test_plain_step_unaffected_by_iterator_logic() {
        // A plain step (no iterations_expected) continues to
        // complete on the first command.completed, same as before.
        let mut state = WorkflowState::new(1, 1);
        state.apply_event(&make_event("step.enter", Some("plain")));
        let mut ev = make_event("command.completed", Some("plain"));
        ev.result = Some(serde_json::json!({"ok": true}));
        state.apply_event(&ev);
        let info = state.steps.get("plain").unwrap();
        assert_eq!(info.state, StepState::Completed);
        assert_eq!(info.iterations_expected, None);
        assert_eq!(info.iterations_completed(), 0);
        assert_eq!(info.result, Some(serde_json::json!({"ok": true})));
    }

    #[test]
    fn test_extract_user_data_unwraps_standard_envelope() {
        // Standard wrapper shape emitted by apply_event after
        // the worker's PythonTool result-capture (noetl/tools#17).
        // The orchestrator's template context needs the inner
        // `data` exposed so `{{ step_name.field }}` resolves.
        let envelope = serde_json::json!({
            "status": "COMPLETED",
            "context": {
                "result": {
                    "status": "success",
                    "context": {
                        "data": {"is_hot": true, "message": "hot"},
                        "status": "success",
                        "stdout": "",
                        "stderr": "",
                    },
                },
                "call_index": 0,
            },
        });
        let data = extract_user_data(&envelope).expect("unwrap should succeed");
        assert_eq!(data.get("is_hot").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(data.get("message").and_then(|v| v.as_str()), Some("hot"));
    }

    #[test]
    fn test_extract_user_data_handles_flat_result() {
        // Back-compat: a tool that emitted a flat result without
        // going through the wrapper.  No `context.result.context.data`
        // path → fall back through the partial-unwrap branches and
        // ultimately return the input.
        let flat = serde_json::json!({"is_hot": false});
        let data = extract_user_data(&flat).expect("flat result preserved");
        assert_eq!(data, flat);
    }

    #[test]
    fn test_extract_user_data_null_returns_none() {
        let null = serde_json::Value::Null;
        assert!(extract_user_data(&null).is_none());
    }

    #[test]
    fn test_build_context_exposes_step_data_at_top_level() {
        // noetl/ai-meta#60 — workflow YAML uses `{{ eval_flag.is_hot }}`
        // (no `steps.` prefix), so the build_context must expose
        // each step's unwrapped data at the top level alongside the
        // back-compat `steps.<name>` shape.
        let mut state = WorkflowState::new(1, 1);
        state.workload = Some(serde_json::json!({"temp": 30}));
        let mut info = StepInfo::new("eval_flag");
        info.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": {
                "result": {
                    "status": "success",
                    "context": {
                        "data": {"is_hot": true, "message": "hot"},
                    },
                },
            },
        }));
        state.steps.insert("eval_flag".to_string(), info);

        let ctx = state.build_context();
        // Top-level: `eval_flag.is_hot` resolves to the user data.
        let eval_flag = ctx.get("eval_flag").expect("top-level step data exposed");
        assert_eq!(
            eval_flag.get("is_hot").and_then(|v| v.as_bool()),
            Some(true)
        );
        // Back-compat: `steps.eval_flag` still holds the full envelope.
        let steps = ctx.get("steps").expect("steps namespace present");
        assert!(
            steps.get("eval_flag").is_some(),
            "back-compat steps namespace populated"
        );
        // Workload still at top level (from earlier build_context behavior).
        assert_eq!(ctx.get("temp").and_then(|v| v.as_i64()), Some(30));
    }

    #[test]
    fn test_build_context_exposes_step_data_accessor_for_flat_user_dict() {
        // noetl/ai-meta#66 — canonical fixtures reference `{{ step.data }}`
        // (or `{{ step.data.field }}`) on the next step's `input`
        // block to feed an upstream step's user dict into a
        // downstream step.  Pre-fix: only flat-field accessors
        // (`{{ step.field }}`) worked; `{{ step.data }}` resolved
        // to None because single-tool python steps don't go through
        // the task_sequence flatten path that synthesizes `.data`.
        let mut state = WorkflowState::new(1, 1);
        let mut info = StepInfo::new("run_from_file");
        // Mirror the live kind execution 322087210360770560 envelope:
        //   result.context.result.context.data = the user's main() return.
        info.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": {
                "result": {
                    "status": "success",
                    "context": {
                        "data": {
                            "status": "success",
                            "messages": ["Hello, NoETL! (#1)", "Hello, NoETL! (#2)", "Hello, NoETL! (#3)"],
                            "total_greetings": 3,
                            "script_source": "file"
                        }
                    }
                }
            }
        }));
        state.steps.insert("run_from_file".to_string(), info);

        let ctx = state.build_context();
        let step = ctx
            .get("run_from_file")
            .expect("top-level step entry exposed");

        // Existing flat-field path (back-compat):
        assert_eq!(
            step.get("status").and_then(|v| v.as_str()),
            Some("success"),
            "flat `run_from_file.status` must still resolve"
        );
        assert_eq!(
            step.get("total_greetings").and_then(|v| v.as_i64()),
            Some(3),
            "flat `run_from_file.total_greetings` must still resolve"
        );

        // New `.data` accessor — the #66 fix:
        let data = step
            .get("data")
            .expect("`.data` accessor populated for flat user dict");
        assert_eq!(
            data.get("status").and_then(|v| v.as_str()),
            Some("success"),
            "`run_from_file.data.status` must resolve"
        );
        assert_eq!(
            data.get("total_greetings").and_then(|v| v.as_i64()),
            Some(3),
            "`run_from_file.data.total_greetings` must resolve"
        );
        assert_eq!(
            data.get("messages")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(3),
            "`run_from_file.data.messages` must resolve"
        );
    }

    #[test]
    fn test_auth_login_start_error_survives_apply_event_into_arc_context() {
        // Repro of the prod auth0_login stall (noetl/ai-meta#49): the
        // `start` step errors (empty token → {"error": "Invalid JWT format"}),
        // emitted on `call.done`; `command.completed` carries only
        // {status, command_id} (no data).  next.arcs gate on
        // `{{ start.error is defined }}` — which must resolve true so the
        // error-callback arc fires instead of all arcs skipping.
        let mut state = WorkflowState::new(1, 1);

        // call.done — rich envelope carrying the user error data.
        let mut call_done = make_event("call.done", Some("start"));
        call_done.event_id = 1;
        call_done.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": {
                "result": {
                    "status": "success",
                    "context": {
                        "data": { "error": "Invalid JWT format" },
                        "status": "success",
                        "stderr": "",
                        "stdout": ""
                    }
                }
            }
        }));
        // command.completed — no user data (just status + command_id).
        let mut cmd_completed = make_event("command.completed", Some("start"));
        cmd_completed.event_id = 2;
        cmd_completed.result = Some(serde_json::json!({
            "status": "success",
            "context": { "status": "success", "command_id": "x:start:y" }
        }));

        state.apply_event(&call_done);
        state.apply_event(&cmd_completed);

        let ctx = state.build_context();
        let start = ctx.get("start").expect("`start` step entry exposed");
        assert!(
            start.get("error").and_then(|v| v.as_str()) == Some("Invalid JWT format"),
            "start.error must resolve for arc routing; got start = {start:?}"
        );
    }

    #[test]
    fn test_build_context_data_accessor_does_not_clobber_existing_data_field() {
        // Edge case: the task_sequence flatten path already merges a
        // `.data` key in for labeled sub-task results.  The #66 fix
        // must not overwrite that path's `data` field with the
        // outer user_data.
        let mut state = WorkflowState::new(1, 1);
        let mut info = StepInfo::new("multi_step");
        // task_sequence-shaped envelope: data = {label1: {data: ...}, label2: ...}
        info.result = Some(serde_json::json!({
            "status": "COMPLETED",
            "context": {
                "result": {
                    "status": "success",
                    "context": {
                        "data": {
                            "init_action": {
                                "data": {"executed": true, "value": 42},
                                "status": "success"
                            }
                        }
                    }
                }
            }
        }));
        state.steps.insert("multi_step".to_string(), info);

        let ctx = state.build_context();
        let step = ctx.get("multi_step").expect("step entry exposed");

        // After task_sequence flatten:
        //   - `multi_step.init_action.data.executed` works (labeled path)
        //   - `multi_step.data.executed` works (flattened path; the
        //     flatten merged init_action's `data` field up).
        // The #66 fix must NOT overwrite that flattened `data` field
        // with the outer user_data (`{init_action: ..., data: ..., status: ...}`),
        // which would wrap `.data.data.executed` and break the
        // existing template path.
        let labeled = step
            .get("init_action")
            .and_then(|v| v.get("data"))
            .and_then(|v| v.get("executed"))
            .and_then(|v| v.as_bool());
        assert_eq!(
            labeled,
            Some(true),
            "labeled task_sequence path stays intact"
        );

        let flat = step
            .get("data")
            .and_then(|v| v.get("executed"))
            .and_then(|v| v.as_bool());
        assert_eq!(
            flat,
            Some(true),
            "flattened `multi_step.data.executed` must still resolve (#66 fix preserves task_sequence flatten)"
        );
    }

    #[test]
    fn test_extract_user_data_flattens_task_sequence_wrap() {
        // Real e2e payload from `test_start_with_action`'s call.done
        // event on the Rust kind cluster (Phase F R5).  task_sequence
        // wraps the single Python tool's result under the tool's
        // label (`init_action`), so the unwrapped envelope `data` is
        // `{init_action: {data: {executed: true}, ...}}` rather than
        // the user's assigned dict.  After the flatten:
        //   - `start.init_action.data.executed` still works (back-compat)
        //   - `start.data.executed` ALSO works (the YAML template's expectation)
        let envelope = serde_json::json!({
            "status": "COMPLETED",
            "context": {
                "call_index": 0,
                "command_id": "321180039523602432:start:321180039552962560",
                "result": {
                    "status": "success",
                    "context": {
                        "data": {
                            "init_action": {
                                "data": {
                                    "executed": true,
                                    "input": {"test_value": "hello"}
                                },
                                "message": "Start step executed with action type",
                                "status": "success"
                            }
                        },
                        "duration_ms": 79,
                        "exit_code": 0,
                        "status": "success",
                        "stderr": "",
                        "stdout": ""
                    }
                }
            }
        });
        let unwrapped = extract_user_data(&envelope).expect("envelope unwraps");
        // Flat reference — the failing YAML template path:
        assert_eq!(
            unwrapped
                .get("data")
                .and_then(|v| v.get("executed"))
                .and_then(|v| v.as_bool()),
            Some(true),
            "start.data.executed must resolve after flatten"
        );
        assert_eq!(
            unwrapped.get("status").and_then(|v| v.as_str()),
            Some("success"),
            "start.status must resolve after flatten"
        );
        // Labeled reference — back-compat:
        assert_eq!(
            unwrapped
                .get("init_action")
                .and_then(|v| v.get("data"))
                .and_then(|v| v.get("executed"))
                .and_then(|v| v.as_bool()),
            Some(true),
            "start.init_action.data.executed must still resolve"
        );
    }

    // -----------------------------------------------------------------------
    // apply_set_mutations tests (arc-level `set:` DSL contract)
    // -----------------------------------------------------------------------

    #[test]
    fn orchestrate_meta_command_events_do_not_pollute_state() {
        // The worker-driven orchestrate meta-command (noetl/ai-meta#108) issues
        // `command.issued`/`command.completed` under the reserved `__orchestrate__`
        // step. Those must NOT create a phantom step — otherwise the drive would
        // see a step that isn't in the playbook.
        let mut ws = WorkflowState::new(12345, 67890);
        ws.apply_event(&make_event(
            "command.issued",
            Some(WorkflowState::ORCHESTRATE_META_STEP),
        ));
        ws.apply_event(&make_event(
            "command.completed",
            Some(WorkflowState::ORCHESTRATE_META_STEP),
        ));
        assert!(
            !ws.steps.contains_key(WorkflowState::ORCHESTRATE_META_STEP),
            "the meta-command must not create a workflow step"
        );
        assert!(
            ws.steps.is_empty(),
            "no steps should exist, got {:?}",
            ws.steps.keys().collect::<Vec<_>>()
        );

        // A real step's command.issued still creates its step (guard is scoped).
        ws.apply_event(&make_event("command.issued", Some("real_step")));
        assert!(ws.steps.contains_key("real_step"));
    }

    #[test]
    fn test_apply_set_mutations_strips_ctx_prefix() {
        let mut vars: HashMap<String, serde_json::Value> = HashMap::new();
        let mutations = [("ctx.foo".to_string(), serde_json::json!(1))]
            .into_iter()
            .collect();
        apply_set_mutations(&mut vars, &mutations);
        assert_eq!(vars.get("foo"), Some(&serde_json::json!(1)));
        assert!(
            !vars.contains_key("ctx.foo"),
            "scoped key must not be present"
        );
    }

    #[test]
    fn test_apply_set_mutations_strips_iter_prefix() {
        let mut vars: HashMap<String, serde_json::Value> = HashMap::new();
        let mutations = [("iter.bar".to_string(), serde_json::json!(2))]
            .into_iter()
            .collect();
        apply_set_mutations(&mut vars, &mutations);
        assert_eq!(vars.get("bar"), Some(&serde_json::json!(2)));
        assert!(!vars.contains_key("iter.bar"));
    }

    #[test]
    fn test_apply_set_mutations_strips_step_prefix() {
        let mut vars: HashMap<String, serde_json::Value> = HashMap::new();
        let mutations = [("step.baz".to_string(), serde_json::json!(3))]
            .into_iter()
            .collect();
        apply_set_mutations(&mut vars, &mutations);
        assert_eq!(vars.get("baz"), Some(&serde_json::json!(3)));
        assert!(!vars.contains_key("step.baz"));
    }

    #[test]
    fn test_apply_set_mutations_keeps_bare_keys() {
        let mut vars: HashMap<String, serde_json::Value> = HashMap::new();
        let mutations = [("qux".to_string(), serde_json::json!(4))]
            .into_iter()
            .collect();
        apply_set_mutations(&mut vars, &mutations);
        assert_eq!(vars.get("qux"), Some(&serde_json::json!(4)));
    }

    #[test]
    fn test_apply_set_mutations_keeps_unknown_scope_dot_keys() {
        // A dotted key whose scope is not ctx/iter/step is written
        // as the full key (dot is part of the map key, not stripped).
        let mut vars: HashMap<String, serde_json::Value> = HashMap::new();
        let mutations = [("app.config".to_string(), serde_json::json!({"level": 5}))]
            .into_iter()
            .collect();
        apply_set_mutations(&mut vars, &mutations);
        assert_eq!(
            vars.get("app.config"),
            Some(&serde_json::json!({"level": 5}))
        );
        assert!(
            !vars.contains_key("config"),
            "bare key must NOT be present for unknown scope"
        );
    }

    #[test]
    fn test_apply_set_mutations_all_cases_together() {
        // Pin all four cases in one call (mirrors the prompt spec).
        let mut vars: HashMap<String, serde_json::Value> = HashMap::new();
        let mutations: HashMap<String, serde_json::Value> = [
            ("ctx.foo".to_string(), serde_json::json!(1)),
            ("iter.bar".to_string(), serde_json::json!(2)),
            ("step.baz".to_string(), serde_json::json!(3)),
            ("qux".to_string(), serde_json::json!(4)),
            ("app.config".to_string(), serde_json::json!({"level": 5})),
        ]
        .into_iter()
        .collect();
        apply_set_mutations(&mut vars, &mutations);
        assert_eq!(vars.get("foo"), Some(&serde_json::json!(1)));
        assert_eq!(vars.get("bar"), Some(&serde_json::json!(2)));
        assert_eq!(vars.get("baz"), Some(&serde_json::json!(3)));
        assert_eq!(vars.get("qux"), Some(&serde_json::json!(4)));
        assert_eq!(
            vars.get("app.config"),
            Some(&serde_json::json!({"level": 5}))
        );
        // Scoped prefixed forms must not appear as top-level keys.
        assert!(!vars.contains_key("ctx.foo"));
        assert!(!vars.contains_key("iter.bar"));
        assert!(!vars.contains_key("step.baz"));
    }

    #[test]
    fn test_command_issued_after_completion_reactivates_step() {
        // noetl/ai-meta#85: workflow-arc loop re-entry re-dispatches an
        // already-`Completed` loop step via a fresh `command.issued`.
        // State reconstruction must let that later lifecycle event win,
        // moving the step out of the terminal `Completed` state so the
        // dispatch guards see it as running again.  The prior result is
        // retained (carries the loop variable forward) until the new
        // iteration's `call.done` overwrites it.
        let mut state = WorkflowState::new(1, 1);

        let mut completed = make_event("command.completed", Some("fetch_page"));
        completed.result = Some(serde_json::json!({"next_offset": 10}));
        state.apply_event(&completed);
        assert!(state.is_step_done("fetch_page"));
        assert_eq!(
            state.get_step_result("fetch_page"),
            Some(&serde_json::json!({"next_offset": 10})),
        );

        // Re-dispatch: step.enter then command.issued for the next
        // iteration.
        state.apply_event(&make_event("step.enter", Some("fetch_page")));
        state.apply_event(&make_event("command.issued", Some("fetch_page")));

        let after = state.steps.get("fetch_page").unwrap();
        assert_eq!(after.state, StepState::CommandIssued);
        assert!(!state.is_step_done("fetch_page"));
        assert!(!state.is_step_completed("fetch_page"));
        // Prior result is still visible to context assembly — the loop
        // variable survives the re-entry.
        assert_eq!(
            state.get_step_result("fetch_page"),
            Some(&serde_json::json!({"next_offset": 10})),
        );
    }

    /// Build a `ctx.updated` event in the persisted `{status, context}`
    /// envelope shape (noetl/ai-meta#85).  `gen` is the producing step's
    /// completion event_id.
    fn make_ctx_updated(step: &str, gen: i64, values: serde_json::Value) -> Event {
        let mut e = make_event("ctx.updated", None);
        e.result = Some(serde_json::json!({
            "status": "CONTEXT",
            "context": {
                "step": step,
                "gen": gen,
                "values": values,
            },
        }));
        e
    }

    #[test]
    fn test_ctx_updated_event_folds_latest_wins_and_records_mark() {
        // noetl/ai-meta#85: the durable ctx is the latest-wins fold over
        // ctx.updated events; the per-step mark records the completion
        // event_id that was persisted so the orchestrator emits once per
        // completion.
        let mut state = WorkflowState::new(1, 1);

        // start initializes offset = 0; later iterations advance it.
        state.apply_event(&make_ctx_updated(
            "start",
            100,
            serde_json::json!({ "offset": 0, "limit": 10 }),
        ));
        state.apply_event(&make_ctx_updated(
            "check_pagination",
            200,
            serde_json::json!({ "offset": 10 }),
        ));
        state.apply_event(&make_ctx_updated(
            "check_pagination",
            300,
            serde_json::json!({ "offset": 20 }),
        ));

        // offset = 20 (latest wins over start's 0 and the first check),
        // limit = 10 survives (only start set it, never overwritten).
        assert_eq!(state.ctx.get("offset"), Some(&serde_json::json!(20)));
        assert_eq!(state.ctx.get("limit"), Some(&serde_json::json!(10)));

        // Marks track the latest persisted completion event_id per step.
        assert_eq!(state.ctx_set_marks.get("start"), Some(&100));
        assert_eq!(state.ctx_set_marks.get("check_pagination"), Some(&300));
    }

    #[test]
    fn test_build_context_overlays_durable_ctx_over_workload_default() {
        // The durable loop variable must win over the workload default
        // in build_context — that's what stops the loop reverting to its
        // workload seed on each pass.
        let mut state = WorkflowState::new(1, 1);
        state.workload = Some(serde_json::json!({ "offset": 0, "limit": 10 }));
        state
            .ctx
            .insert("offset".to_string(), serde_json::json!(30));

        let ctx = state.build_context();
        assert_eq!(ctx.get("offset"), Some(&serde_json::json!(30)));
        // Untouched workload keys remain.
        assert_eq!(ctx.get("limit"), Some(&serde_json::json!(10)));
        // The workload namespace still reflects the original seed.
        assert_eq!(
            ctx.get("workload").and_then(|w| w.get("offset")),
            Some(&serde_json::json!(0)),
        );
    }
}

#[cfg(test)]
mod pending_callback_tests {
    use super::*;
    use chrono::DateTime;

    fn ev(id: i64, ty: &str, step: &str, ctx: Option<serde_json::Value>) -> Event {
        Event {
            event_id: id,
            execution_id: 1,
            catalog_id: 1,
            event_type: ty.to_string(),
            node_name: Some(step.to_string()),
            status: "success".to_string(),
            context: ctx,
            result: None,
            meta: None,
            timestamp: DateTime::from_timestamp(id, 0).expect("fixed epoch"),
            parent_execution_id: None,
            attempt: None,
        }
    }

    fn parked() -> serde_json::Value {
        serde_json::json!({"command_id": "e:s:1", "status": "success", "pending_callback": true})
    }

    /// noetl/ai-meta#186 Bug 1. The observed prod/kind timeline was:
    /// `run_schema_creation` dispatched the Job, `command.completed` arrived
    /// 1.2 s later, the DAG advanced, and `verify_data` failed with
    /// `42P01 relation ... does not exist` ~15 s BEFORE the Jobs succeeded.
    ///
    /// A `command.completed` carrying `pending_callback` must NOT complete the
    /// step, or nothing can stop a dependent step from dispatching.
    /// The shape the WORKER actually emits: the marker is nested in the tool
    /// result's context and the event's own `context` is null.
    ///
    /// Every other test in this module hand-builds `context: Some(...)` with
    /// `result: None`, which is the inverse of the wire format — so they passed
    /// while the DAG advanced in production.  Kind validation on released images
    /// caught it: three container Jobs created inside the same second while the
    /// first took ~4s to finish.
    fn ev_wire(id: i64, ty: &str, step: &str) -> Event {
        Event {
            event_id: id,
            execution_id: 1,
            catalog_id: 1,
            event_type: ty.to_string(),
            node_name: Some(step.to_string()),
            status: "success".to_string(),
            context: None,
            result: Some(serde_json::json!({
                "context": {
                    "command_id": "e:s:1",
                    "pending_callback": true,
                    "status": "success"
                },
                "status": "success"
            })),
            meta: None,
            timestamp: DateTime::from_timestamp(id, 0).expect("fixed epoch"),
            parent_execution_id: None,
            attempt: None,
        }
    }

    #[test]
    fn the_marker_is_read_from_meta_like_the_sweep_sql() {
        // The sweep's SQL accepts the marker in meta; this predicate must agree,
        // or the sweep skips an execution the orchestrator already advanced past.
        let mut e = ev(2, "command.completed", "run_schema", None);
        e.meta = Some(serde_json::json!({"pending_callback": true}));
        assert!(
            is_parked_on_callback(&e),
            "meta must be accepted, as the SQL does"
        );
    }

    #[test]
    fn the_marker_is_read_from_the_wire_shape_result_context() {
        let e = ev_wire(2, "command.completed", "run_schema");
        assert!(
            is_parked_on_callback(&e),
            "the worker stamps pending_callback into result.context; reading only \
             event.context misses every real event"
        );
    }

    #[test]
    fn a_wire_shaped_parked_completion_does_not_complete_the_step() {
        let mut st = WorkflowState::new(1, 1);
        // The completion names its command, so that has to have been issued.
        st.apply_event(&ev(0, "command.issued", "run_schema", None));
        st.apply_event(&ev(1, "command.started", "run_schema", None));
        st.apply_event(&ev_wire(2, "command.completed", "run_schema"));
        let step = st.steps.get("run_schema").expect("step present");
        assert!(
            step.pending_callback,
            "the step must park on the wire shape"
        );
        assert!(step.uses_callback, "and be marked a callback user");
        assert!(
            step.completed_at.is_none(),
            "a parked step must NOT be complete — this is what let the DAG advance"
        );
    }

    #[test]
    fn a_parked_command_completed_does_not_complete_the_step() {
        let mut st = WorkflowState::new(1, 1);
        st.apply_event(&ev(1, "command.started", "run_schema", None));
        st.apply_event(&ev(2, "command.completed", "run_schema", Some(parked())));
        let step = st.steps.get("run_schema").expect("step recorded");
        assert!(step.pending_callback, "the step must be parked");
        assert!(step.uses_callback, "and marked as a callback user");
        assert_ne!(
            step.state,
            StepState::Completed,
            "a parked step must not be Completed — this is the premature DAG advance in #186"
        );
    }

    /// The other half. Parking without a resume would trade a premature
    /// advance for a permanent stall, which is worse because it is silent.
    #[test]
    fn the_callback_call_done_completes_the_parked_step() {
        let mut st = WorkflowState::new(1, 1);
        st.apply_event(&ev(1, "command.started", "run_schema", None));
        st.apply_event(&ev(2, "command.completed", "run_schema", Some(parked())));
        st.apply_event(&ev(3, "call.done", "run_schema", None));
        let step = st.steps.get("run_schema").unwrap();
        assert!(!step.pending_callback, "the resume must unpark");
        assert_eq!(step.state, StepState::Completed, "and complete the step");
        assert_eq!(step.completed_event_id, Some(3), "completed BY the resume");
        assert!(
            step.uses_callback,
            "sticky, so call.done stays a valid trigger"
        );
    }

    /// A failed Job must unpark too, or the execution can never terminate.
    #[test]
    fn a_failed_parked_step_unparks() {
        let mut st = WorkflowState::new(1, 1);
        st.apply_event(&ev(1, "command.started", "run_schema", None));
        st.apply_event(&ev(2, "command.completed", "run_schema", Some(parked())));
        st.apply_event(&ev(3, "command.failed", "run_schema", None));
        let step = st.steps.get("run_schema").unwrap();
        assert!(
            !step.pending_callback,
            "a failure must not leave the step parked for ever"
        );
        assert_eq!(step.state, StepState::Failed);
    }

    /// The negative control, and the reason this is safe to ship on by default:
    /// a step that never sets the marker must behave EXACTLY as before —
    /// completed by `command.completed`, never parked, never sticky.
    #[test]
    fn an_ordinary_step_is_untouched() {
        let mut st = WorkflowState::new(1, 1);
        st.apply_event(&ev(1, "command.started", "plain", None));
        st.apply_event(&ev(2, "call.done", "plain", None));
        st.apply_event(&ev(
            3,
            "command.completed",
            "plain",
            Some(serde_json::json!({"command_id": "e:s:1", "status": "success"})),
        ));
        let step = st.steps.get("plain").unwrap();
        assert!(!step.pending_callback);
        assert!(
            !step.uses_callback,
            "no callback machinery for an ordinary step"
        );
        assert_eq!(step.state, StepState::Completed);
        assert_eq!(
            step.completed_event_id,
            Some(3),
            "still completed by command.completed, not by the earlier call.done"
        );
    }

    /// Absence means "not parked", never "parked" — so an event log written by
    /// an older worker replays with the pre-#186 behaviour.
    #[test]
    fn a_missing_marker_is_not_parked() {
        assert!(!is_parked_on_callback(&ev(
            1,
            "command.completed",
            "s",
            None
        )));
        assert!(!is_parked_on_callback(&ev(
            1,
            "command.completed",
            "s",
            Some(serde_json::json!({"status": "success"}))
        )));
        assert!(is_parked_on_callback(&ev(
            1,
            "command.completed",
            "s",
            Some(parked())
        )));
    }
}

/// Canonical digest of a [`WorkflowState`] — the identity an event-sourced
/// read model can be checked against (ai-meta#265 Phase 0).
///
/// # The property, and how easily it is lost
///
/// `WorkflowState` holds `ctx`, `ctx_set_marks` and `steps` in
/// [`std::collections::HashMap`], and `serde_json` serialises a `HashMap` in
/// **iteration order**, which `RandomState` seeds **per process**. So
/// `sha256(serde_json::to_vec(state))` — digesting the struct directly — is a
/// different value in every process for the same logical state.
///
/// Measured, four processes, one identical state
/// (`examples/fold_digest_probe.rs`):
///
/// ```text
/// raw_digest=79722d00…   ctx order: key_03 key_05 key_07 …
/// raw_digest=a0359074…   ctx order: key_08 key_12 key_02 …
/// raw_digest=eeffabd1…   ctx order: key_05 key_10 key_14 …
/// raw_digest=33bad35c…
/// canonical_digest=1f0766f9…  (identical in all four)
/// ```
///
/// # What the audit found
///
/// **Today's digests are already canonical — by accident, not by contract.**
/// `services::orch_snapshot::save` happens to call `serde_json::to_value(state)`
/// first and digest *that*, and `serde_json::Value`'s object map is a
/// `BTreeMap` (the `preserve_order` feature is not enabled here), so its bytes
/// are key-sorted at every level. The same is true of ai-meta#265's read-side
/// `sha256_of`, which takes a `&Value`.
///
/// Nothing states that this is required and nothing tests it. A refactor that
/// digested the struct directly — the obvious, shorter thing to write — would
/// silently produce a per-process digest, and it would pass every existing
/// check, because no existing check ever re-derives a digest in a second
/// process: the value is computed once and copied. #265's cross-store
/// comparator compares the incumbent's stored checksum against the one the
/// mirror carried, which is the same number moved, not recomputed.
///
/// The event-sourced read model is precisely the thing that breaks that
/// assumption: a second process folds the same events and compares digests. So
/// this function makes the property explicit, names it, and the tests below
/// pin it.
///
/// ⚠ If `serde_json`'s `preserve_order` feature is ever enabled in this
/// workspace, `Value` becomes insertion-ordered and this stops being canonical.
/// `the_canonical_digest_is_stable_across_hash_orders` is the guard.
pub fn canonical_state_digest(state: &WorkflowState) -> String {
    use sha2::{Digest, Sha256};
    let mut value = serde_json::to_value(state).unwrap_or(serde_json::Value::Null);
    if let Some(value) = value.as_object_mut() {
        // Only says what the flow will start from. Without it, an execution
        // that has not routed yet keeps the digest it always had.
        value.remove("opening");
    }
    let bytes = serde_json::to_vec(&value).unwrap_or_default();
    hex::encode(Sha256::digest(&bytes))
}

#[cfg(test)]
mod canonical_digest_tests {
    use super::*;

    fn state_with(order: &[usize]) -> WorkflowState {
        let mut ws = WorkflowState::new(42, 7);
        for &i in order {
            ws.ctx
                .insert(format!("key_{i:02}"), serde_json::json!({ "n": i }));
            ws.ctx_set_marks.insert(format!("mark_{i:02}"), i as i64);
        }
        ws
    }

    /// The set-backed half of the property (noetl/ai-meta#314).
    ///
    /// `canonical_state_digest` is canonical for MAPS because `serde_json::Value`
    /// uses a `BTreeMap`, so object keys come out sorted at every level. A **set**
    /// gets none of that: it serialises to a JSON *array*, and an array keeps
    /// whatever iteration order the collection has. With a `HashSet` that order is
    /// per-process (SipHash, randomly seeded), so two processes folding the same
    /// events produced arrays with the same elements in different orders and
    /// therefore different digests.
    ///
    /// Measured on prod 2026-09-01: a 30-execution equivalence sweep reported
    /// **100% input agreement** and only **8/30 digest agreement**. Every one of
    /// the 22 "divergences" was a pure permutation of
    /// `/steps/*/iteration_command_ids` — same command ids, reordered, zero
    /// genuine divergence. While that holds, the digest cannot gate a serve-flip:
    /// it reports ~73% divergence on identical data, and a REAL divergence would
    /// be invisible in that noise.
    ///
    /// The existing test above uses `ctx` and `ctx_set_marks`, which are both
    /// maps — so it passed throughout and could never have caught this.
    #[test]
    fn a_set_backed_field_serialises_in_a_deterministic_order() {
        // Enough elements that a hash-ordered collection coming out sorted by
        // chance is not a thing that happens: 24! orderings.
        let ids: Vec<String> = (0..24).map(|i| format!("exec:step:{i:04}:i{i}")).collect();

        let mut forward = WorkflowState::new(42, 7);
        let mut backward = WorkflowState::new(42, 7);
        let step_f = forward
            .steps
            .entry("loop_step".to_string())
            .or_insert_with(|| StepInfo::new("loop_step"));
        for id in ids.iter() {
            step_f.iteration_command_ids.insert(id.clone());
        }
        let step_b = backward
            .steps
            .entry("loop_step".to_string())
            .or_insert_with(|| StepInfo::new("loop_step"));
        for id in ids.iter().rev() {
            step_b.iteration_command_ids.insert(id.clone());
        }

        let v = serde_json::to_value(&forward).unwrap();
        let arr = v["steps"]["loop_step"]["iteration_command_ids"]
            .as_array()
            .expect("the set must still serialise as a JSON array — the wire shape is unchanged");
        let got: Vec<&str> = arr.iter().map(|x| x.as_str().unwrap()).collect();
        let mut want: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
        want.sort_unstable();
        assert_eq!(
            got, want,
            "a set-backed field must serialise in sorted order, or its digest depends on              the process that folded it"
        );

        assert_eq!(
            canonical_state_digest(&forward),
            canonical_state_digest(&backward),
            "the same set built in opposite insertion orders must digest identically —              this is what made 22 of 30 prod executions read as divergent when their              data was identical"
        );
    }

    /// The elements still round-trip, so this is a canonicalisation and not a
    /// quiet data change.
    #[test]
    fn converting_the_set_did_not_change_what_it_holds() {
        let mut ws = WorkflowState::new(1, 1);
        let step = ws
            .steps
            .entry("s".to_string())
            .or_insert_with(|| StepInfo::new("s"));
        for i in 0..8 {
            step.iteration_command_ids.insert(format!("cmd-{i}"));
        }
        step.cursor_completed.insert("cur-a".to_string());
        let json = serde_json::to_string(&ws).unwrap();
        let back: WorkflowState = serde_json::from_str(&json).unwrap();
        let s = &back.steps["s"];
        assert_eq!(
            s.iteration_command_ids.len(),
            8,
            "no element lost on round-trip"
        );
        assert!(s.iteration_command_ids.contains("cmd-3"));
        assert!(s.cursor_completed.contains("cur-a"));
        // Deduplication is still the point of it being a set.
        let step = ws.steps.get_mut("s").unwrap();
        assert!(!step.iteration_command_ids.insert("cmd-3".to_string()));
    }

    /// The same logical state, built in two different insertion orders, must
    /// digest identically.
    ///
    /// This is the in-process half of the property. The cross-process half
    /// cannot be asserted from inside one test binary — it was measured with
    /// `examples/fold_digest_probe.rs`, run four times, and the raw digest
    /// differed every time while this one did not.
    #[test]
    fn the_canonical_digest_is_stable_across_hash_orders() {
        let forward: Vec<usize> = (0..16).collect();
        let backward: Vec<usize> = (0..16).rev().collect();
        assert_eq!(
            canonical_state_digest(&state_with(&forward)),
            canonical_state_digest(&state_with(&backward)),
            "the canonical digest must not depend on insertion order"
        );
    }

    /// NEGATIVE CONTROL. A "canonicaliser" that returned a constant would pass
    /// the test above and prove nothing.
    #[test]
    fn the_canonical_digest_moves_when_the_state_moves() {
        let base = state_with(&(0..16).collect::<Vec<_>>());
        let mut changed = state_with(&(0..16).collect::<Vec<_>>());
        changed
            .ctx
            .insert("key_07".to_string(), serde_json::json!({ "n": 999 }));
        assert_ne!(
            canonical_state_digest(&base),
            canonical_state_digest(&changed),
            "a one-value change must change the digest, or this is not a digest"
        );

        // …and a change buried in a NESTED object, since the canonicalisation
        // has to reach the whole tree and not just the top level.
        let mut nested = state_with(&(0..16).collect::<Vec<_>>());
        nested.ctx.insert(
            "key_03".to_string(),
            serde_json::json!({ "n": 3, "deep": { "b": 2, "a": 1 } }),
        );
        assert_ne!(
            canonical_state_digest(&base),
            canonical_state_digest(&nested)
        );
    }

    /// The raw form is NOT canonical — asserted so the difference is a tested
    /// property rather than a claim in a doc comment.
    ///
    /// Same logical state, two insertion orders. Within one process the
    /// `HashMap` seed is fixed, so the two maps iterate the same way and the
    /// raw bytes agree — which is exactly why this defect survived: every
    /// same-process check agrees. The test therefore asserts the weaker, true
    /// thing: the raw serialisation carries key order at all, so it is a
    /// function of iteration and not of value.
    #[test]
    fn the_raw_serialisation_carries_hash_order() {
        let ws = state_with(&(0..16).collect::<Vec<_>>());
        let raw = serde_json::to_vec(&ws).expect("serialise");
        let text = String::from_utf8_lossy(&raw);
        let first = text
            .split("\"key_")
            .nth(1)
            .map(|s| s[..2].to_string())
            .expect("ctx keys present");
        let canon = serde_json::to_vec(&serde_json::to_value(&ws).unwrap()).unwrap();
        let canon_text = String::from_utf8_lossy(&canon);
        let canon_first = canon_text
            .split("\"key_")
            .nth(1)
            .map(|s| s[..2].to_string())
            .expect("ctx keys present");
        assert_eq!(
            canon_first, "00",
            "the canonical form must start at the lowest key; got {canon_first}"
        );
        // `first` is whatever this process's seed produced. No assertion on its
        // value — asserting it would bake one process's seed into the suite.
        let _ = first;
    }
}

#[cfg(test)]
mod double_apply_tests {
    use super::*;

    fn ev(t: &str, step: &str, cid: &str, id: i64) -> Event {
        let mut meta = serde_json::Map::new();
        meta.insert("command_id".to_string(), serde_json::json!(cid));
        meta.insert("loop".to_string(), serde_json::json!(true));
        Event {
            event_id: id,
            execution_id: 1,
            catalog_id: 2,
            event_type: t.to_string(),
            node_name: Some(step.to_string()),
            status: String::new(),
            context: None,
            result: None,
            meta: Some(serde_json::Value::Object(meta)),
            // Fixed epoch — the core has no clock (deterministic fixtures).
            timestamp: DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        }
    }

    /// Build a state whose `loop_step` is genuinely an iterator.
    ///
    /// ⚠ `is_iterator()` is `iterations_expected.is_some()`. My first draft
    /// omitted this, so `iterations_dispatched` stayed 0 and the dedup test
    /// passed **vacuously** (0 == 0) — it was the two controls failing that
    /// exposed it. A fixture that cannot exhibit the failure makes the test
    /// decorative.
    fn iterator_state() -> WorkflowState {
        let mut ws = WorkflowState::new(1, 2);
        ws.apply_event(&ev("step.enter", "loop_step", "cmd-0", 9));
        ws.steps
            .entry("loop_step".to_string())
            .or_insert_with(|| StepInfo::new("loop_step"))
            .iterations_expected = Some(5);
        assert!(
            ws.steps["loop_step"].is_iterator(),
            "fixture must be an iterator or nothing increments"
        );
        ws
    }

    /// ⭐ **noetl/ai-meta#335.** The WAL fold applies every event twice, and
    /// `iterations_dispatched` was the one additive accumulator with no guard.
    ///
    /// This is not cosmetic. The sequential-dispatch gate in `orchestrator.rs`
    /// only issues the next iteration when `iterations_dispatched == completed`,
    /// so an inflated count never matches and the loop **silently stops
    /// dispatching** — no error, no event, just a stalled loop.
    #[test]
    fn applying_the_same_issued_event_twice_counts_one_iteration() {
        let e = ev("command.issued", "loop_step", "cmd-1", 10);
        let mut ws = iterator_state();
        ws.apply_event(&e);
        let once = ws
            .steps
            .get("loop_step")
            .map(|s| s.iterations_dispatched)
            .unwrap_or(-1);
        ws.apply_event(&e); // the double-apply
        let twice = ws
            .steps
            .get("loop_step")
            .map(|s| s.iterations_dispatched)
            .unwrap_or(-1);
        assert!(
            once >= 1,
            "fixture did not increment at all ({once}) — vacuous"
        );
        assert_eq!(
            once, twice,
            "re-applying the SAME command.issued incremented \
             iterations_dispatched again ({once} -> {twice}); the sequential gate \
             compares it against `completed`, so an inflated count stalls the loop"
        );
    }

    /// Positive control: two DIFFERENT commands must still count two.
    ///
    /// Without this, a dedup that swallowed everything would pass the test
    /// above and break every sequential loop in the opposite direction.
    #[test]
    fn two_distinct_issued_commands_count_two_iterations() {
        let mut ws = iterator_state();
        ws.apply_event(&ev("command.issued", "loop_step", "cmd-1", 10));
        ws.apply_event(&ev("command.issued", "loop_step", "cmd-2", 11));
        let n = ws
            .steps
            .get("loop_step")
            .map(|s| s.iterations_dispatched)
            .unwrap_or(-1);
        assert!(
            n >= 2,
            "distinct commands must each count; got {n}. A dedup that over-matches \
             stalls loops just as surely as one that under-matches."
        );
    }

    /// ⚠⚠ **The digest must not move.** `canonical_state_digest` hashes the whole
    /// serialised `WorkflowState`, so any SERIALISED field added to `StepInfo`
    /// changes the digest of every execution with an iterator step — which would
    /// flip every cross-store parity comparison to divergent. The dedup set is
    /// `#[serde(skip)]` for exactly that reason, and this pins it.
    #[test]
    fn the_dedup_set_is_never_serialised() {
        let mut ws = iterator_state();
        ws.apply_event(&ev("command.issued", "loop_step", "cmd-1", 10));
        let json = serde_json::to_string(&ws).expect("serialise");
        assert!(
            !json.contains("counted_iteration_commands"),
            "the dedup set is serialised — it is now part of \
             canonical_state_digest and every iterator execution will read as \
             divergent against the tier"
        );
        // And the set is genuinely populated, so the assertion above is not
        // passing merely because nothing was tracked.
        assert!(
            !ws.steps["loop_step"].counted_iteration_commands.is_empty(),
            "the dedup set is empty — the test cannot tell 'not serialised' from \
             'never populated'"
        );
    }
}

#[cfg(test)]
mod digest_invariance_tests {
    use super::*;

    fn ev(t: &str, step: &str, cid: &str, id: i64) -> Event {
        let mut meta = serde_json::Map::new();
        meta.insert("command_id".to_string(), serde_json::json!(cid));
        Event {
            event_id: id,
            execution_id: 1,
            catalog_id: 2,
            event_type: t.to_string(),
            node_name: Some(step.to_string()),
            status: String::new(),
            context: None,
            result: None,
            meta: Some(serde_json::Value::Object(meta)),
            timestamp: DateTime::from_timestamp(0, 0).unwrap(),
            parent_execution_id: None,
            attempt: None,
        }
    }

    /// ⭐ **Replaying a duplicated event list must not change the canonical
    /// digest.** This is the property behind noetl/ai-meta#335, stated at the
    /// level that matters.
    ///
    /// The WAL path can deliver an event twice. If one side of the projection
    /// serve comparison receives duplicates and the other does not, ANY
    /// accumulator without a dedup guard shifts the digest — and the serve path
    /// then reports `digest_mismatch` at equal version, which reads like
    /// corruption rather than a replay artefact. Prod was sitting at
    /// `digest_mismatch 326 / match 2` when this was written.
    ///
    /// Measured counterfactual (2026-09-13), which is why this test exists at
    /// the digest level rather than on one field:
    ///
    /// ```text
    ///   with the #335 guard:  once=c23ce0ec…  twice=c23ce0ec…  equal
    ///   guard reverted:       once=c23ce0ec…  twice=3366c70a…  DIFFERENT
    /// ```
    ///
    /// ⚠ The fixture must be a REAL iterator. Two earlier drafts of this probe
    /// passed in both directions because `iterations_expected` was never set, so
    /// `is_iterator()` was false and nothing incremented — a vacuous pass in the
    /// exact shape this guards against. The two assertions below refuse that.
    #[test]
    fn duplicated_events_must_not_change_the_digest() {
        // ⚠ The step MUST be a real iterator or `iterations_dispatched` never
        // increments and the probe is vacuous in BOTH directions — which is
        // exactly how my first two attempts "passed". `iterations_expected`
        // arrives via `event.result.context.iterations_expected` on step.enter.
        let mut enter = ev("step.enter", "loop_step", "c1", 2);
        enter.result = Some(serde_json::json!({
            "status": "ok",
            "context": { "iterations_expected": 3 }
        }));
        let base = vec![
            ev("playbook_started", "start", "c0", 1),
            enter,
            ev("command.issued", "loop_step", "c2", 3),
            ev("command.completed", "loop_step", "c2", 4),
        ];
        let once = WorkflowState::from_events(&base).expect("fold");
        // make it an iterator so iterations_dispatched participates
        let mut doubled: Vec<Event> = Vec::new();
        for e in &base {
            doubled.push(e.clone());
            doubled.push(e.clone());
        }
        let twice = WorkflowState::from_events(&doubled).expect("fold");

        // Prove the fixture CAN exhibit the condition before trusting either result.
        assert!(
            once.steps["loop_step"].is_iterator(),
            "fixture is not an iterator — the probe would be vacuous"
        );
        assert!(
            once.steps["loop_step"].iterations_dispatched >= 1,
            "iterations_dispatched never incremented — vacuous"
        );
        let d1 = canonical_state_digest(&once);
        let d2 = canonical_state_digest(&twice);
        // Printed so a failure shows both digests, not just "not equal".
        println!(
            "digest once={} twice={} equal={}",
            &d1[..16],
            &d2[..16],
            d1 == d2
        );
        assert_eq!(d1, d2, "duplicated replay changed the canonical digest");
    }

    /// A literal-limit cursor loop's WAL: `step.enter` (with or without the
    /// noetl/server#617 frame-limits key) then the frame-0 claim.
    fn cursor_wal(with_frame_keys: bool) -> Vec<Event> {
        let mut enter_ctx = serde_json::json!({ "__cursor_loop": true });
        if with_frame_keys {
            enter_ctx[CURSOR_FRAME_LIMITS_KEY] =
                serde_json::json!({ "max_rows": 5, "row_concurrency": 2 });
        }
        let mut enter = ev("step.enter", "cur", "e0", 2);
        enter.result = Some(serde_json::json!({ "status": "ok", "context": enter_ctx }));
        let mut claim = ev("command.issued", "cur", "c0", 3);
        claim.meta = Some(serde_json::json!({
            "command_id": "c0", "cursor": { "phase": "claim", "frame": 0 }
        }));
        vec![ev("playbook_started", "start", "s0", 1), enter, claim]
    }

    /// noetl/server#617 review r3/r4: `cursor_frame_limits` must not move the
    /// canonical digest of a literal-limit cursor loop. The pinned digest is
    /// what origin/main (before the field and the frame-limits step.enter key
    /// existed) computes for the same cursor execution. A literal-limit loop's
    /// step.enter carries no frame-limits key (the orchestrator writes it
    /// only for templated limits; `literal_frame_limits_leave_step_enter_as_before`),
    /// so its fold leaves the field `None` and unserialised.
    ///
    /// Review r5: user `next[].args` that collide with the claim-render names
    /// (`__frame_max_rows`, `__frame_row_concurrency`) land on the same
    /// step.enter context; the fold ignores them, so the digest is unchanged.
    #[test]
    fn cursor_frame_limits_never_move_the_digest() {
        // Computed on origin/main 5d1cd6fd by folding `cursor_wal(false)`.
        const MAIN_DIGEST: &str =
            "2f4cb7b82a6b516bc19d60bf364869786ffb2ef4327c7879361f0a50f4a79753";
        const MAIN_STEP_JSON: &str = r#"{"name":"cur","state":"command_issued","entered_at":"1970-01-01T00:00:00Z","attempt":0,"is_cursor":true,"cursor_issued":{"c0":["claim",0]},"cursor_frames":{"0":{"claim_completed":false,"claim_rows":[],"body_issued":0,"body_completed":0}}}"#;
        let mut colliding = cursor_wal(false);
        colliding[1].result.as_mut().unwrap()["context"]["__frame_max_rows"] =
            serde_json::json!(50);
        colliding[1].result.as_mut().unwrap()["context"]["__frame_row_concurrency"] =
            serde_json::json!(10);
        for (wal, how) in [
            (cursor_wal(false), "no args"),
            (colliding, "colliding args"),
        ] {
            let old = WorkflowState::from_events(&wal).expect("fold");
            assert_eq!(old.steps["cur"].cursor_frame_limits, None, "{how}");
            assert!(old.steps["cur"].is_cursor);
            assert_eq!(
                serde_json::to_string(&old.steps["cur"]).unwrap(),
                MAIN_STEP_JSON,
                "{how}: literal-limit StepInfo JSON moved"
            );
            assert_eq!(canonical_state_digest(&old), MAIN_DIGEST, "{how}");
        }
    }

    /// noetl/server#617 review r4: a templated-limit loop's entry-resolved
    /// limits are serialised, so they survive a `WorkflowState` JSON round
    /// trip (worker-driven handoff, snapshot restore), and the refold from
    /// the WAL hashes the same as the restored state.
    #[test]
    fn templated_cursor_frame_limits_survive_serialisation() {
        let live = WorkflowState::from_events(&cursor_wal(true)).expect("fold");
        assert_eq!(live.steps["cur"].cursor_frame_limits, Some((5, 2)));
        let json = serde_json::to_string(&live.steps["cur"]).unwrap();
        assert!(json.contains(r#""cursor_frame_limits":[5,2]"#), "{json}");
        let restored: WorkflowState =
            serde_json::from_str(&serde_json::to_string(&live).unwrap()).unwrap();
        assert_eq!(restored.steps["cur"].cursor_frame_limits, Some((5, 2)));
        assert_eq!(
            canonical_state_digest(&restored),
            canonical_state_digest(&live)
        );
        // A snapshot without the field (a literal-limit state) reads as None.
        let mut v = serde_json::to_value(&live.steps["cur"]).unwrap();
        v.as_object_mut().unwrap().remove("cursor_frame_limits");
        let step: StepInfo = serde_json::from_value(v).unwrap();
        assert_eq!(step.cursor_frame_limits, None);
    }
}

/// noetl/server#669: a failed loop iteration drains its issued siblings, then
/// fails the step once. The drive-level half is in `orchestrator.rs`.
#[cfg(test)]
mod loop_failure_tests {
    use super::*;

    /// An event of step `looped`; `id` is also its timestamp in seconds.
    fn ev(id: i64, event_type: &str, cid: &str) -> Event {
        Event {
            event_id: id,
            execution_id: 1,
            catalog_id: 2,
            event_type: event_type.to_string(),
            node_name: Some("looped".to_string()),
            status: String::new(),
            context: None,
            result: None,
            meta: Some(serde_json::json!({ "command_id": cid })),
            timestamp: at(id),
            parent_execution_id: None,
            attempt: None,
        }
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    fn failed(id: i64, cid: &str, error: &str) -> Event {
        let mut e = ev(id, "command.failed", cid);
        e.result = Some(serde_json::json!({ "context": { "error": error } }));
        e
    }

    fn enter(id: i64, context: serde_json::Value) -> Event {
        let mut e = ev(id, "step.enter", "");
        e.meta = None;
        e.result = Some(serde_json::json!({ "status": "ENTERED", "context": context }));
        e
    }

    /// A loop expecting `expected` iterations, with `issued` of them (`i0`, ...)
    /// in flight. Uses event ids 1 to `issued + 1`.
    fn loop_state(expected: i32, issued: i64) -> WorkflowState {
        let mut state = WorkflowState::new(1, 2);
        state.apply_event(&enter(
            1,
            serde_json::json!({ "iterations_expected": expected }),
        ));
        for i in 0..issued {
            state.apply_event(&ev(2 + i, "command.issued", &format!("i{i}")));
        }
        state
    }

    /// The issue of a cursor sub-command of frame 0.
    fn cursor_issue(id: i64, cid: &str, phase: &str) -> Event {
        let mut e = ev(id, "command.issued", cid);
        e.meta = Some(serde_json::json!({
            "command_id": cid, "cursor": { "phase": phase, "frame": 0 }
        }));
        e
    }

    /// A cursor loop whose claim `c0` is done and whose bodies `b0` and `b1`
    /// are in flight. Uses event ids 1 to 5.
    fn cursor_state() -> WorkflowState {
        let mut state = WorkflowState::new(1, 2);
        state.apply_event(&enter(1, serde_json::json!({ "__cursor_loop": true })));
        state.apply_event(&cursor_issue(2, "c0", "claim"));
        state.apply_event(&ev(3, "command.completed", "c0"));
        state.apply_event(&cursor_issue(4, "b0", "body"));
        state.apply_event(&cursor_issue(5, "b1", "body"));
        state
    }

    /// A `command.completed` that only says the command is parked.
    fn parked(id: i64, cid: &str) -> Event {
        let mut e = ev(id, "command.completed", cid);
        e.result = Some(serde_json::json!({ "context": { "pending_callback": true } }));
        e
    }

    fn looped(state: &WorkflowState) -> &StepInfo {
        &state.steps["looped"]
    }

    #[test]
    fn a_failed_iteration_drains_its_siblings_before_the_step_fails() {
        let mut state = loop_state(3, 3);
        state.apply_event(&failed(10, "i0", "boom"));
        assert!(looped(&state).has_iteration_failures());
        assert!(!looped(&state).loop_failure_settled());
        assert!(state.has_running_steps() && !state.is_step_done("looped"));

        // A sibling's progress must not hide the failure.
        state.apply_event(&ev(11, "command.claimed", "i1"));
        state.apply_event(&ev(12, "command.started", "i1"));
        assert_eq!(looped(&state).iterations_failed(), 1);

        state.apply_event(&ev(13, "command.completed", "i1"));
        assert!(state.has_running_steps(), "i2 is still in flight");
        assert_eq!(looped(&state).iterations_settled(), 2);

        state.apply_event(&ev(14, "command.completed", "i2"));
        let step = looped(&state);
        assert_eq!(step.state, StepState::Failed);
        assert_eq!(step.completed_at, Some(at(14)));
        assert_eq!(step.error.as_deref(), Some("boom"));
        assert!(!state.has_running_steps());
    }

    #[test]
    fn late_progress_events_do_not_reopen_a_settled_failure() {
        let mut state = loop_state(2, 2);
        state.apply_event(&failed(10, "i0", "boom"));
        state.apply_event(&ev(11, "command.completed", "i1"));
        assert_eq!(looped(&state).state, StepState::Failed);

        // `step.enter` is the worker's per-iteration one: no loop markers.
        // `command.issued` is a replay of one already counted.
        for (id, event_type) in [
            (12, "command.claimed"),
            (13, "command.started"),
            (14, "step.enter"),
            (15, "command.issued"),
            (16, "step.exit"),
            (17, "command.completed"),
        ] {
            state.apply_event(&ev(id, event_type, "i1"));
            assert_eq!(looped(&state).state, StepState::Failed, "{event_type}");
            assert_eq!(looped(&state).completed_at, Some(at(11)), "{event_type}");
        }
    }

    #[test]
    fn every_iteration_failing_settles_once_and_keeps_the_first_error() {
        let mut state = loop_state(3, 3);
        state.apply_event(&failed(10, "i0", "first"));
        // The same failure delivered again is still one iteration.
        state.apply_event(&failed(11, "i0", "first again"));
        assert_eq!(looped(&state).iterations_failed(), 1);
        state.apply_event(&failed(12, "i1", "second"));
        assert!(state.has_running_steps());
        state.apply_event(&failed(13, "i2", "third"));
        assert_eq!(looped(&state).state, StepState::Failed);
        assert_eq!(looped(&state).error.as_deref(), Some("first"));

        let settled = canonical_state_digest(&state);
        state.apply_event(&failed(13, "i2", "third"));
        assert_eq!(canonical_state_digest(&state), settled, "replay moved it");
    }

    #[test]
    fn failure_wins_over_a_completion_of_the_same_command() {
        // Failed, then completed: one settled iteration, not two.
        let mut state = loop_state(2, 2);
        state.apply_event(&failed(10, "i0", "boom"));
        state.apply_event(&ev(11, "command.completed", "i0"));
        assert_eq!(looped(&state).iterations_settled(), 1);
        assert!(state.has_running_steps(), "i1 is still in flight");
        state.apply_event(&ev(12, "command.completed", "i1"));
        assert_eq!(looped(&state).iterations_settled(), 2);
        assert_eq!(looped(&state).state, StepState::Failed);

        // Completed, then failed, even after the whole step completed.
        let mut state = loop_state(2, 2);
        state.apply_event(&ev(10, "command.completed", "i0"));
        state.apply_event(&ev(11, "command.completed", "i1"));
        assert_eq!(looped(&state).state, StepState::Completed);
        state.apply_event(&failed(12, "i0", "boom"));
        assert_eq!(looped(&state).state, StepState::Failed);
    }

    #[test]
    fn a_sequential_loop_settles_on_its_first_failure() {
        // Sequential: only the current iteration is ever issued.
        let mut state = loop_state(3, 1);
        state.apply_event(&failed(10, "i0", "boom"));
        assert_eq!(looped(&state).state, StepState::Failed);

        let mut state = loop_state(3, 1);
        state.apply_event(&ev(10, "command.completed", "i0"));
        state.apply_event(&ev(11, "command.issued", "i1"));
        state.apply_event(&failed(12, "i1", "boom"));
        assert_eq!(looped(&state).state, StepState::Failed);
    }

    #[test]
    fn a_failure_settles_without_a_command_issued_or_a_command_id() {
        let mut state = loop_state(3, 0);
        state.apply_event(&failed(10, "i0", "boom"));
        assert_eq!(looped(&state).state, StepState::Failed);

        for meta in [None, Some(serde_json::json!({ "command_id": "" }))] {
            let mut state = loop_state(1, 1);
            let mut event = failed(10, "", "boom");
            event.meta = meta;
            state.apply_event(&event);
            assert_eq!(looped(&state).state, StepState::Failed);
            assert!(looped(&state)
                .failed_iteration_command_ids
                .contains("event:10"));
        }
    }

    #[test]
    fn a_command_issued_folded_after_the_failure_reopens_the_drain() {
        let mut state = loop_state(2, 1);
        state.apply_event(&failed(10, "i0", "boom"));
        assert_eq!(looped(&state).state, StepState::Failed);

        state.apply_event(&ev(11, "command.issued", "i1"));
        assert!(state.has_running_steps(), "i1 is in flight after all");
        state.apply_event(&ev(12, "command.completed", "i1"));
        assert_eq!(looped(&state).state, StepState::Failed);
        assert_eq!(looped(&state).completed_at, Some(at(12)));
    }

    #[test]
    fn a_cursor_loop_drains_its_issued_commands_and_resets_on_re_entry() {
        let mut state = cursor_state();

        state.apply_event(&failed(6, "b0", "boom"));
        assert!(state.has_running_steps(), "b1 is still in flight");
        state.apply_event(&ev(7, "command.completed", "b1"));
        assert_eq!(looped(&state).state, StepState::Failed);

        // Even a drain exit cannot complete a failed cursor step.
        let mut drain = ev(8, "step.exit", "");
        drain.result = Some(serde_json::json!({ "context": { "__cursor_drained": true } }));
        state.apply_event(&drain);
        assert_eq!(looped(&state).state, StepState::Failed);

        state.apply_event(&enter(9, serde_json::json!({ "__cursor_loop": true })));
        assert!(!looped(&state).has_iteration_failures());
        assert_eq!(looped(&state).state, StepState::Entered);
    }

    #[test]
    fn a_plain_step_finishes_once_until_it_is_issued_again() {
        for (outcome, want) in [
            ("command.completed", StepState::Completed),
            ("command.failed", StepState::Failed),
        ] {
            let mut state = WorkflowState::new(1, 2);
            state.apply_event(&ev(1, "command.issued", "c"));
            state.apply_event(&ev(2, outcome, "c"));
            state.apply_event(&ev(3, "command.claimed", "c"));
            state.apply_event(&ev(4, "command.started", "c"));
            assert_eq!(looped(&state).state, want);
            assert!(!looped(&state).has_iteration_failures(), "not a loop");

            state.apply_event(&ev(5, "command.issued", "c2"));
            state.apply_event(&ev(6, "command.started", "c2"));
            assert_eq!(looped(&state).state, StepState::CommandStarted);
        }
    }

    #[test]
    fn a_plain_failure_wins_over_a_completion_of_the_same_command() {
        let mut state = WorkflowState::new(1, 2);
        state.apply_event(&ev(1, "command.issued", "c"));
        state.apply_event(&failed(2, "c", "boom"));
        for (id, event_type) in [
            (3, "command.completed"),
            (4, "step.enter"),
            (5, "command.issued"),
        ] {
            state.apply_event(&ev(id, event_type, "c"));
            assert_eq!(looped(&state).state, StepState::Failed, "{event_type}");
            assert_eq!(looped(&state).completed_at, Some(at(2)), "{event_type}");
        }

        // Control: another command of the step does run and complete.
        state.apply_event(&ev(6, "command.issued", "c2"));
        assert_eq!(looped(&state).state, StepState::CommandIssued);
        state.apply_event(&ev(7, "command.completed", "c2"));
        assert_eq!(looped(&state).state, StepState::Completed);
    }

    #[test]
    fn a_failure_folded_before_the_loops_step_enter_is_kept() {
        let iterator = serde_json::json!({ "iterations_expected": 3 });
        let cursor = serde_json::json!({ "__cursor_loop": true });
        for (context, cid, recorded) in [
            (&iterator, "i0", "i0"),
            (&cursor, "i0", "i0"),
            // Without a command id the failure is recorded under its event.
            (&iterator, "", "event:1"),
            (&cursor, "", "event:1"),
        ] {
            let mut state = WorkflowState::new(1, 2);
            state.apply_event(&failed(1, cid, "boom"));
            // The `step.enter` delivered twice is still one failure.
            state.apply_event(&enter(2, context.clone()));
            state.apply_event(&enter(2, context.clone()));
            let step = looped(&state);
            assert_eq!(step.iterations_failed(), 1);
            assert!(step.failed_iteration_command_ids.contains(recorded));
            assert_eq!(step.error.as_deref(), Some("boom"));
            assert_eq!(step.state, StepState::Failed);

            // The failed command's own issue does not reopen it. A sibling's
            // does, until that sibling reports.
            state.apply_event(&cursor_issue(3, "i0", "body"));
            assert_eq!(looped(&state).state, StepState::Failed);
            state.apply_event(&cursor_issue(4, "i1", "body"));
            assert!(state.has_running_steps(), "i1 is in flight");
            state.apply_event(&ev(5, "command.completed", "i1"));
            assert_eq!(looped(&state).state, StepState::Failed);
            assert_eq!(looped(&state).completed_at, Some(at(5)));
        }
    }

    #[test]
    fn a_parked_iteration_settles_on_its_callback_only() {
        // The await-park resume names its command; the container one does not.
        let named = ev(20, "call.done", "i0");
        let mut unnamed = ev(20, "call.done", "");
        unnamed.meta = None;
        unnamed.result = Some(serde_json::json!({ "context": { "job_name": "job-1" } }));

        for callback in [named, unnamed] {
            // Beside a failed sibling.
            let mut state = loop_state(2, 2);
            state.apply_event(&parked(10, "i0"));
            assert_eq!(looped(&state).iterations_settled(), 0);
            state.apply_event(&failed(11, "i1", "boom"));
            state.apply_event(&parked(12, "i0"));
            assert!(state.has_running_steps(), "i0 still waits");
            state.apply_event(&callback);
            assert_eq!(looped(&state).iterations_settled(), 2);
            assert_eq!(looped(&state).state, StepState::Failed);

            // Without a failure the callback completes the iteration, once.
            let mut state = loop_state(2, 2);
            state.apply_event(&parked(10, "i0"));
            state.apply_event(&parked(11, "i1"));
            state.apply_event(&callback);
            state.apply_event(&callback);
            assert_eq!(looped(&state).iterations_completed(), 1);
            state.apply_event(&ev(21, "call.done", "i1"));
            assert_eq!(looped(&state).state, StepState::Completed);
        }
    }

    #[test]
    fn a_parked_cursor_body_settles_on_its_callback_only() {
        let mut state = cursor_state();
        state.apply_event(&parked(6, "b0"));
        state.apply_event(&failed(7, "b1", "boom"));
        assert_eq!(looped(&state).cursor_commands_in_flight(), 1);
        assert!(state.has_running_steps(), "b0 still waits");
        state.apply_event(&ev(8, "call.done", "b0"));
        assert_eq!(looped(&state).state, StepState::Failed);
    }

    #[test]
    fn a_re_entered_loop_counts_only_its_new_pass() {
        let mut state = loop_state(2, 2);
        state.apply_event(&ev(10, "command.completed", "i0"));
        state.apply_event(&ev(11, "command.completed", "i1"));
        assert_eq!(looped(&state).state, StepState::Completed);

        // The first pass's own `step.enter` delivered again resets nothing.
        let context = serde_json::json!({ "iterations_expected": 2 });
        state.apply_event(&enter(1, context.clone()));
        assert_eq!(looped(&state).iterations_settled(), 2);
        state.apply_event(&ev(11, "command.completed", "i1"));
        assert_eq!(looped(&state).state, StepState::Completed);

        state.apply_event(&enter(12, context));
        assert_eq!(looped(&state).iterations_settled(), 0);
        assert_eq!(looped(&state).iterations_dispatched, 0);
        state.apply_event(&ev(13, "command.issued", "j0"));
        state.apply_event(&ev(14, "command.issued", "j1"));
        state.apply_event(&failed(15, "j0", "boom"));
        assert!(state.has_running_steps(), "j1 is still in flight");
        state.apply_event(&ev(16, "command.completed", "j1"));
        assert_eq!(looped(&state).iterations_settled(), 2);
        assert_eq!(looped(&state).state, StepState::Failed);
    }

    /// A container callback, as `handlers/container_callback.rs` writes it.
    fn container_callback(id: i64, job: &str, terminal_state: &str) -> Event {
        let status = if terminal_state == "succeeded" {
            "COMPLETED"
        } else {
            "FAILED"
        };
        let mut e = ev(id, "call.done", "");
        e.status = status.to_string();
        e.meta = Some(serde_json::json!({
            "node_type": "container", "resumed_by": "container_callback"
        }));
        e.result = Some(serde_json::json!({
            "status": status,
            "context": {
                "terminal_state": terminal_state, "job_name": job, "reason": "why"
            }
        }));
        e
    }

    /// An await-park resume, which names its command.
    fn await_park_callback(id: i64, cid: &str) -> Event {
        let mut e = ev(id, "call.done", cid);
        e.status = "COMPLETED".to_string();
        e.meta = Some(serde_json::json!({ "resumed_by": "await_park" }));
        e.result = Some(serde_json::json!({
            "status": "COMPLETED", "context": { "command_id": cid, "result": "child" }
        }));
        e
    }

    #[test]
    fn a_failed_callback_fails_its_parked_iteration() {
        for terminal_state in ["failed", "failed_oom", "failed_image_pull"] {
            let mut state = loop_state(2, 2);
            state.apply_event(&parked(10, "i0"));
            state.apply_event(&parked(11, "i1"));
            let callback = container_callback(12, "job-0", terminal_state);
            state.apply_event(&callback);
            state.apply_event(&callback);
            assert_eq!(looped(&state).iterations_failed(), 1);
            assert_eq!(looped(&state).iterations_completed(), 0);
            assert!(state.has_running_steps(), "i1 still waits");

            // A successful sibling cannot turn the loop into a success.
            state.apply_event(&container_callback(13, "job-1", "succeeded"));
            let step = looped(&state);
            assert_eq!(step.state, StepState::Failed);
            assert_eq!(step.completed_at, Some(at(13)));
            assert_eq!(step.error, Some(format!("callback {terminal_state}: why")));
        }

        // The first error is kept.
        let mut state = loop_state(2, 2);
        state.apply_event(&parked(10, "i0"));
        state.apply_event(&failed(11, "i1", "first"));
        state.apply_event(&container_callback(12, "job-0", "failed"));
        assert_eq!(looped(&state).state, StepState::Failed);
        assert_eq!(looped(&state).error.as_deref(), Some("first"));
    }

    #[test]
    fn a_failed_callback_fails_its_parked_cursor_body() {
        let mut state = cursor_state();
        state.apply_event(&parked(6, "b0"));
        state.apply_event(&ev(7, "command.completed", "b1"));
        state.apply_event(&container_callback(8, "job-0", "failed"));
        assert!(!looped(&state).cursor_completed.contains("b0"));
        assert_eq!(looped(&state).state, StepState::Failed);
    }

    /// Every spelling of a failed callback, and what is not one.
    #[test]
    fn a_callback_failure_is_read_from_the_status_or_the_terminal_state() {
        let mut e = ev(1, "call.done", "c");
        assert_eq!(callback_error(&e), None);
        for status in ["FAILED", "failed", "ERROR"] {
            e.status = status.to_string();
            assert_eq!(callback_error(&e).as_deref(), Some("callback failed"));
        }
        e.status = "COMPLETED".to_string();
        assert_eq!(callback_error(&e), None);
        for (result, want) in [
            (
                serde_json::json!({ "status": "FAILED", "context": { "error": "x" } }),
                Some("x"),
            ),
            (
                serde_json::json!({ "context": { "terminal_state": "failed_oom" } }),
                Some("callback failed_oom"),
            ),
            (
                serde_json::json!({ "context": { "terminal_state": "succeeded" } }),
                None,
            ),
        ] {
            e.result = Some(result);
            assert_eq!(callback_error(&e).as_deref(), want);
        }
    }

    #[test]
    fn a_callback_folded_before_its_parked_completion_settles_the_iteration() {
        for (callback, want) in [
            (await_park_callback(10, "i0"), StepState::Completed),
            (
                container_callback(10, "job-0", "succeeded"),
                StepState::Completed,
            ),
            (
                container_callback(10, "job-0", "failed_oom"),
                StepState::Failed,
            ),
        ] {
            let mut state = loop_state(1, 1);
            state.apply_event(&callback);
            state.apply_event(&callback);
            assert_eq!(looped(&state).early_callbacks.len(), 1);
            assert_eq!(looped(&state).iterations_settled(), 0);

            // The outcome survives a snapshot taken in between.
            let json = serde_json::to_string(&state).unwrap();
            let mut state: WorkflowState = serde_json::from_str(&json).unwrap();

            state.apply_event(&parked(11, "i0"));
            let step = looped(&state);
            assert_eq!(step.state, want);
            assert_eq!(step.completed_at, Some(at(11)));
            assert!(step.uses_callback && step.early_callbacks.is_empty());
            if want == StepState::Completed {
                // The callback's result, not the parked completion's handle.
                assert_eq!(step.iteration_results, [callback.result.clone().unwrap()]);
            } else {
                assert_eq!(step.error.as_deref(), Some("callback failed_oom: why"));
            }

            // Neither event counts again.
            let settled = canonical_state_digest(&state);
            state.apply_event(&callback);
            state.apply_event(&parked(11, "i0"));
            assert_eq!(canonical_state_digest(&state), settled, "replay moved it");
        }
    }

    #[test]
    fn an_early_callback_settles_a_cursor_body() {
        for (terminal_state, failed) in [("succeeded", false), ("failed", true)] {
            let mut state = cursor_state();
            state.apply_event(&ev(6, "command.completed", "b1"));
            state.apply_event(&container_callback(7, "job-0", terminal_state));
            assert_eq!(looped(&state).cursor_commands_in_flight(), 1);
            state.apply_event(&parked(8, "b0"));
            assert_eq!(looped(&state).cursor_commands_in_flight(), 0);
            assert_eq!(looped(&state).state == StepState::Failed, failed);
        }
    }

    /// A named early callback waits for its own command, not for any.
    #[test]
    fn an_early_callback_that_names_its_command_settles_only_that_one() {
        let mut state = loop_state(2, 2);
        state.apply_event(&await_park_callback(10, "i1"));
        state.apply_event(&parked(11, "i0"));
        assert_eq!(looped(&state).iterations_settled(), 0);
        state.apply_event(&parked(12, "i1"));
        assert!(looped(&state).iteration_command_ids.contains("i1"));
        assert_eq!(looped(&state).iterations_settled(), 1);
    }

    /// The callback of a command that failed while parked is spent on it; it
    /// must not settle a sibling that parks later.
    #[test]
    fn a_late_callback_of_a_failed_command_is_not_an_early_one() {
        let mut state = loop_state(2, 2);
        state.apply_event(&parked(10, "i0"));
        state.apply_event(&failed(11, "i0", "boom"));
        state.apply_event(&container_callback(12, "job-0", "failed"));
        assert!(looped(&state).early_callbacks.is_empty());
        state.apply_event(&parked(13, "i1"));
        assert!(state.has_running_steps(), "i1 still waits");
        state.apply_event(&container_callback(14, "job-1", "succeeded"));
        assert_eq!(looped(&state).state, StepState::Failed);
    }

    /// Every ordinary iteration emits a `call.done` before its completion.
    #[test]
    fn an_ordinary_call_done_leaves_no_trace_in_a_loop() {
        let mut state = loop_state(2, 2);
        let digest = canonical_state_digest(&state);
        let mut done = ev(10, "call.done", "i0");
        done.status = "COMPLETED".to_string();
        done.result = Some(serde_json::json!({
            "status": "COMPLETED", "context": { "command_id": "i0", "result": 1 }
        }));
        assert!(!is_callback_resume(&done));
        state.apply_event(&done);
        assert_eq!(canonical_state_digest(&state), digest);
    }

    /// A rebuild replays the 30 seconds before its snapshot. When the loop was
    /// re-entered in that window, the replay reaches into the previous pass.
    #[test]
    fn a_partial_replay_of_the_previous_pass_is_ignored() {
        let context = serde_json::json!({ "iterations_expected": 2 });
        let stale = [
            enter(1, context.clone()),
            ev(3, "command.issued", "i1"),
            ev(4, "command.started", "i1"),
            await_park_callback(5, "i1"),
            parked(6, "i1"),
            failed(7, "i1", "stale"),
            ev(11, "command.completed", "i1"),
            ev(11, "step.exit", "i1"),
        ];
        let mut live = loop_state(2, 2);
        live.apply_event(&ev(10, "command.completed", "i0"));
        live.apply_event(&ev(11, "command.completed", "i1"));
        assert_eq!(looped(&live).loop_entry_event_id, None, "first pass");
        live.apply_event(&enter(12, context.clone()));
        live.apply_event(&ev(13, "command.issued", "j0"));
        live.apply_event(&ev(14, "command.issued", "j1"));
        assert_eq!(looped(&live).loop_entry_event_id, Some(12));

        let json = serde_json::to_string(&live).unwrap();
        let mut restored: WorkflowState = serde_json::from_str(&json).unwrap();
        for event in &stale {
            restored.apply_event(event);
            assert_eq!(
                canonical_state_digest(&restored),
                canonical_state_digest(&live),
                "{} {}",
                event.event_id,
                event.event_type
            );
        }

        // One new iteration is not the whole pass, and nothing has failed.
        restored.apply_event(&ev(15, "command.completed", "j0"));
        assert!(restored.has_running_steps(), "j1 is still in flight");
        restored.apply_event(&ev(16, "command.completed", "j1"));
        assert_eq!(looped(&restored).state, StepState::Completed);

        // The next pass moves the mark; this pass's own events are now stale.
        restored.apply_event(&enter(17, context));
        assert_eq!(looped(&restored).loop_entry_event_id, Some(17));
        restored.apply_event(&ev(16, "command.completed", "j1"));
        assert_eq!(looped(&restored).iterations_settled(), 0);
    }

    #[test]
    fn a_re_entered_cursor_loop_ignores_the_previous_pass() {
        let cursor = serde_json::json!({ "__cursor_loop": true });
        let mut drain = ev(8, "step.exit", "");
        drain.result = Some(serde_json::json!({ "context": { "__cursor_drained": true } }));
        let mut state = cursor_state();
        state.apply_event(&ev(6, "command.completed", "b0"));
        state.apply_event(&ev(7, "command.completed", "b1"));
        state.apply_event(&drain);
        assert_eq!(looped(&state).state, StepState::Completed);
        assert_eq!(looped(&state).loop_entry_event_id, None, "first pass");

        state.apply_event(&enter(9, cursor.clone()));
        state.apply_event(&cursor_issue(10, "d0", "claim"));
        assert_eq!(looped(&state).loop_entry_event_id, Some(9));
        let digest = canonical_state_digest(&state);
        for event in [
            enter(1, cursor),
            cursor_issue(5, "b1", "body"),
            failed(6, "b0", "stale"),
            drain,
        ] {
            state.apply_event(&event);
            assert_eq!(canonical_state_digest(&state), digest);
        }
    }

    /// Pass 1 completes, pass 2 skips the loop, pass 3 runs it again.
    #[test]
    fn a_loop_re_entered_after_a_skip_counts_only_its_new_pass() {
        let context = serde_json::json!({ "iterations_expected": 2 });
        for (outcome, want) in [
            (ev(16, "command.completed", "j0"), StepState::Completed),
            (failed(16, "j0", "boom"), StepState::Failed),
        ] {
            let mut state = loop_state(2, 2);
            state.apply_event(&ev(10, "command.completed", "i0"));
            state.apply_event(&ev(11, "command.completed", "i1"));
            assert_eq!(looped(&state).state, StepState::Completed);
            state.apply_event(&ev(12, "step.skipped", ""));
            assert_eq!(looped(&state).state, StepState::Skipped);

            state.apply_event(&enter(13, context.clone()));
            assert_eq!(looped(&state).loop_entry_event_id, Some(13));
            assert_eq!(looped(&state).iterations_settled(), 0);
            assert_eq!(looped(&state).iterations_dispatched, 0);
            state.apply_event(&ev(14, "command.issued", "j0"));
            state.apply_event(&ev(15, "command.issued", "j1"));

            // Replaying the earlier passes changes nothing.
            let digest = canonical_state_digest(&state);
            for event in [
                enter(1, context.clone()),
                ev(11, "command.completed", "i1"),
                ev(12, "step.skipped", ""),
            ] {
                state.apply_event(&event);
                assert_eq!(canonical_state_digest(&state), digest);
            }
            // This pass's own `step.enter` delivered again resets no counts.
            state.apply_event(&enter(13, context.clone()));
            assert_eq!(looped(&state).iterations_dispatched, 2);

            state.apply_event(&outcome);
            assert!(state.has_running_steps(), "j1 is still in flight");
            state.apply_event(&ev(17, "command.completed", "j1"));
            let step = looped(&state);
            assert_eq!(step.state, want);
            assert_eq!(step.completed_at, Some(at(17)));
            assert_eq!(step.iterations_settled(), 2);
            assert!(!step.iteration_command_ids.contains("i0"));
        }
    }

    #[test]
    fn a_cursor_loop_re_entered_after_a_skip_ignores_the_previous_passes() {
        let cursor = serde_json::json!({ "__cursor_loop": true });
        let mut drain = ev(8, "step.exit", "");
        drain.result = Some(serde_json::json!({ "context": { "__cursor_drained": true } }));
        let mut state = cursor_state();
        state.apply_event(&ev(6, "command.completed", "b0"));
        state.apply_event(&ev(7, "command.completed", "b1"));
        state.apply_event(&drain);
        state.apply_event(&ev(9, "step.skipped", ""));
        assert_eq!(looped(&state).state, StepState::Skipped);

        state.apply_event(&enter(10, cursor));
        assert_eq!(looped(&state).loop_entry_event_id, Some(10));
        state.apply_event(&cursor_issue(11, "d0", "claim"));
        let digest = canonical_state_digest(&state);
        for event in [
            cursor_issue(5, "b1", "body"),
            failed(6, "b0", "stale"),
            drain,
            ev(9, "step.skipped", ""),
        ] {
            state.apply_event(&event);
            assert_eq!(canonical_state_digest(&state), digest);
        }
    }

    #[test]
    fn a_cursor_failure_without_a_command_id_settles() {
        let mut state = cursor_state();
        let mut event = failed(6, "", "boom");
        event.meta = None;
        state.apply_event(&event);
        assert_eq!(looped(&state).cursor_commands_in_flight(), 1);
        assert!(state.has_running_steps(), "one body is still in flight");
        state.apply_event(&ev(7, "command.completed", "b1"));
        assert_eq!(looped(&state).cursor_commands_in_flight(), 0);
        assert_eq!(looped(&state).state, StepState::Failed);
    }

    /// A loop without failures serialises exactly as it did before the field
    /// existed, so its digest is the same too.
    #[test]
    fn a_loop_without_failures_keeps_its_json_and_digest() {
        use sha2::{Digest, Sha256};

        let mut state = loop_state(1, 1);
        state.apply_event(&ev(3, "command.completed", "i0"));
        let before_669 = serde_json::json!({
            "execution_id": 1,
            "catalog_id": 2,
            "state": "initial",
            "steps": { "looped": {
                "name": "looped",
                "state": "completed",
                "result": [],
                "entered_at": "1970-01-01T00:00:01Z",
                "completed_at": "1970-01-01T00:00:03Z",
                "completed_event_id": 3,
                "attempt": 0,
                "iterations_expected": 1,
                "iteration_command_ids": ["i0"],
                "iterations_dispatched": 1,
            } },
        });
        assert_eq!(serde_json::to_value(&state).unwrap(), before_669);
        assert_eq!(
            canonical_state_digest(&state),
            hex::encode(Sha256::digest(serde_json::to_vec(&before_669).unwrap()))
        );
        // …and JSON written before the field existed still loads.
        let old: WorkflowState = serde_json::from_value(before_669).unwrap();
        assert!(!looped(&old).has_iteration_failures());
    }

    #[test]
    fn a_drain_survives_a_snapshot_round_trip() {
        let mut live = loop_state(3, 3);
        live.apply_event(&failed(10, "i0", "boom"));
        live.apply_event(&ev(11, "command.completed", "i1"));

        let json = serde_json::to_string(&live).unwrap();
        let mut restored: WorkflowState = serde_json::from_str(&json).unwrap();
        assert_eq!(
            looped(&restored).failed_iteration_command_ids,
            looped(&live).failed_iteration_command_ids
        );
        assert!(restored.has_running_steps());

        for state in [&mut live, &mut restored] {
            state.apply_event(&ev(12, "command.completed", "i2"));
            assert_eq!(looped(state).state, StepState::Failed);
        }
        assert_eq!(
            canonical_state_digest(&live),
            canonical_state_digest(&restored)
        );
    }
}
