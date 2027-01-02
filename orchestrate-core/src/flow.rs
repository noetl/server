//! Control flow as an ordered list of facts, and what may run next.
//!
//! The engine stamps every routing decision on the event that carries it
//! ([`EngineMeta`]). [`Flow`] is the fold over those stamps: one [`Fact`] per
//! stamped event, in order. Nothing else is stored about control flow. That a
//! join waits, is ready or was released follows from the facts.
//!
//! [`Plan`] replays the facts over the workflow [`Graph`]. A *visit* is one
//! entry or skip of a step, identified by the sequence number of its fact
//! (`start` is visit 0). A chosen arc is an *offer* until the visit that
//! consumes it. All offers for the same [`Key`] (a step, in one turn of each
//! loop around it) are consumed together by one visit, once nothing that is
//! still going on can add another.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::evaluator::is_exclusive;
use crate::event::Event;
use crate::playbook::{NextSpec, Step};

/// An execution-local visit number. `start`'s first visit is 0.
pub type Vid = u64;
/// One chosen arc: the visit that chose it and the arc's position in `next`.
pub type Port = (Vid, usize);
/// Arcs taken, as (step, arc position), from an executed step onwards.
pub type Path = Vec<(String, usize)>;

/// The version of [`Stamp`] this build reads and writes.
const STAMP_VERSION: u8 = 1;
/// `meta.emitted_by` of the rows the engine wrote.
const ENGINE: &str = "orchestrator";
/// How often one step may be passed in a row without any command being issued.
const MAX_SILENT_VISITS: usize = 4096;

/// Engine-owned metadata, stored in the emitted event's `meta`. Never add the
/// keys `attempt` or `command_id`: the server reads those from `meta` itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<Stamp>,
}

impl EngineMeta {
    /// The `meta` object a writer stores for an engine event. Every adapter
    /// (server, compiled playbook, test simulator) goes through this: a stamp
    /// without the engine's mark is not read back.
    pub fn stored(meta: Option<&EngineMeta>) -> Value {
        let mut out = match meta.map(serde_json::to_value) {
            Some(Ok(Value::Object(map))) => map,
            _ => serde_json::Map::new(),
        };
        out.insert("emitted_by".to_string(), Value::from(ENGINE));
        Value::Object(out)
    }

    /// Remove the engine's keys from `meta` supplied by an API client.
    pub fn strip_reserved(meta: &mut serde_json::Map<String, Value>) {
        meta.remove("flow");
        meta.remove("flow_visit");
        if meta.get("emitted_by").and_then(Value::as_str) == Some(ENGINE) {
            meta.remove("emitted_by");
        }
    }

    /// Did the engine write this row?
    pub(crate) fn is_engine(meta: Option<&Value>) -> bool {
        meta.and_then(|m| m.get("emitted_by"))
            .and_then(Value::as_str)
            == Some(ENGINE)
    }

    /// Is this the meta of the exit of a loop that the engine ended itself?
    /// Nothing else reports it, so it has to start the next drive.
    pub fn is_loop_exit(meta: Option<&Value>) -> bool {
        matches!(Self::stamp(meta), Some(Ok(stamp)) if matches!(stamp.op, Op::Exit(_)))
    }

    /// The stamp of a stored event, if the engine put one there.
    pub(crate) fn stamp(meta: Option<&Value>) -> Option<Result<Stamp, String>> {
        let stamp = meta?.get("flow").filter(|_| Self::is_engine(meta))?;
        let stamp: Stamp = match serde_json::from_value(stamp.clone()) {
            Ok(stamp) => stamp,
            Err(e) => return Some(Err(format!("unreadable flow stamp: {e}"))),
        };
        Some(if stamp.v != STAMP_VERSION {
            Err(format!("unsupported flow stamp version {}", stamp.v))
        } else if stamp.seq == 0 {
            Err("flow stamp without a sequence number".to_string())
        } else {
            Ok(stamp)
        })
    }
}

/// The position of one operation in the execution's control flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stamp {
    pub v: u8,
    pub seq: u64,
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    rename_all = "snake_case",
    tag = "kind",
    content = "data",
    deny_unknown_fields
)]
pub enum Op {
    /// `step.enter`: the step runs.
    Enter(Land),
    /// `step.skipped` by the step's own `when`.
    Walk(Walk),
    /// `step.skipped` of a target nobody chose. Reporting only.
    Exclude(Port),
    /// `ctx.updated`: what a finished step chose, see [`Routed`].
    Route,
    /// The engine's own `step.exit` of an empty or drained loop.
    Exit(Vid),
}

/// A visit begins at `step`, consuming `inputs`, the winning one first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Land {
    pub step: String,
    pub inputs: Vec<Port>,
}

/// A chosen arc: its position in `next`, and its target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pick {
    pub arc: usize,
    pub to: String,
}

/// A skipped step. Its visit begins and ends here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Walk {
    pub land: Land,
    /// The winning input's path, through the arc into `land.step`.
    pub route: Path,
    /// Where the walk goes on; `None` when it ends here.
    pub next: Option<Pick>,
}

/// The decision of a finished visit. `gen` is its completing event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routed {
    pub step: String,
    pub visit: Vid,
    pub gen: i64,
    pub arcs: Vec<Pick>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fact {
    pub op: Op,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed: Option<Routed>,
}

/// What workers reported about the commands of one visit, by event id.
///
/// The decision of the visit names the event that completed it. Rows can reach
/// a server in another order than their ids, and a command can be reported more
/// than once, the repetition with the lower id. A drive decides from the reports
/// it has; a later fold may have more of them, never fewer. So a decision is
/// held against the earliest moment at which the visit can have been complete,
/// see [`Outcomes::complete_at`]: any report from then on may have been the one
/// that the drive saw complete it.
///
/// Unknown fields are ignored: snapshots written by earlier builds also hold
/// `last` and `resumed_by`, which the reports have made redundant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcomes {
    /// Command (or the callback that ended it) -> the events that reported it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reports: BTreeMap<String, BTreeSet<i64>>,
}

impl Outcomes {
    pub(crate) fn is_empty(&self) -> bool {
        self.reports.is_empty()
    }

    pub(crate) fn report(&mut self, by: String, event_id: i64) {
        self.reports.entry(by).or_default().insert(event_id);
    }

    /// Is this one of the reports?
    pub(crate) fn has(&self, event_id: i64) -> bool {
        self.reports.values().any(|ids| ids.contains(&event_id))
    }

    /// The event by which each of a loop's `commands` had finished, going by
    /// the first report of each. `callback` gives the callback that ended a
    /// parked command. Another report can only move this to a lower id.
    pub(crate) fn complete_at<'a>(
        &self,
        commands: impl Iterator<Item = &'a String>,
        callback: impl Fn(&str) -> Option<&'a String>,
    ) -> Option<i64> {
        let first = |by: &str| self.reports.get(by)?.first();
        // A parked command needs both its own row and the callback.
        let done = commands.filter_map(|cid| match callback(cid) {
            None => first(cid),
            Some(by) => first(by).max(first(cid)),
        });
        done.max().copied()
    }
}

/// The fold over the stamped events of an execution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    /// The fact with sequence number `n` is at `n - 1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<Fact>,
    /// Ids of the unstamped events already folded.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub seen: BTreeSet<i64>,
    /// Which visit each issued command belongs to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owners: BTreeMap<String, Vid>,
    /// What completed the visits which have not routed yet.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outcomes: BTreeMap<Vid, Outcomes>,
    /// Why the recorded control flow cannot be trusted. Nothing is dispatched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
    #[serde(skip)]
    index: Index,
}

/// Lookups over `Flow::facts`, rebuilt when missing.
#[derive(Debug, Clone, Default)]
struct Index {
    /// How many facts are indexed.
    built: usize,
    consumed: HashSet<Port>,
    /// Visit -> position of its `Route` fact.
    routes: HashMap<Vid, usize>,
    exits: HashSet<Vid>,
    /// Step -> its newest visit.
    newest: HashMap<String, Vid>,
}

/// Derived from `facts`, so it never makes two flows different.
impl PartialEq for Index {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Index {}

impl Fact {
    /// The visit this fact begins, if it begins one.
    fn land(&self) -> Option<&Land> {
        match &self.op {
            Op::Enter(land) => Some(land),
            Op::Walk(walk) => Some(&walk.land),
            _ => None,
        }
    }
}

impl Flow {
    /// A copy to plan on: the facts, without the lifecycle bookkeeping.
    pub(crate) fn scratch(&self) -> Self {
        Self {
            facts: self.facts.clone(),
            index: self.index.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn next_seq(&self) -> u64 {
        self.facts.len() as u64 + 1
    }

    fn fact(&self, seq: u64) -> Option<&Fact> {
        self.facts.get(usize::try_from(seq).ok()?.checked_sub(1)?)
    }

    /// The step of a visit, `None` if there is no such visit.
    pub(crate) fn step_of(&self, visit: Vid) -> Option<&str> {
        match visit {
            0 => Some("start"),
            _ => Some(self.fact(visit)?.land()?.step.as_str()),
        }
    }

    fn sync(&mut self) {
        for at in self.index.built..self.facts.len() {
            let (fact, seq) = (&self.facts[at], at as u64 + 1);
            if let Some(land) = fact.land() {
                self.index.consumed.extend(&land.inputs);
                self.index.newest.insert(land.step.clone(), seq);
            }
            match &fact.op {
                Op::Exit(visit) => drop(self.index.exits.insert(*visit)),
                Op::Route => {
                    let visit = fact.routed.as_ref().map(|r| r.visit);
                    self.index.routes.extend(visit.map(|v| (v, at)));
                }
                _ => {}
            }
        }
        self.index.built = self.facts.len();
    }

    /// Append `fact` if it fits everything recorded so far. Used for the
    /// durable fold and for a drive's own scratch copy alike. What needs the
    /// playbook is checked by [`Plan`].
    pub(crate) fn accept(&mut self, fact: Fact) -> Result<Vid, String> {
        self.sync();
        self.check(&fact)?;
        self.facts.push(fact);
        self.sync();
        Ok(self.facts.len() as u64)
    }

    fn check(&self, fact: &Fact) -> Result<(), String> {
        if matches!(fact.op, Op::Route) != fact.routed.is_some() {
            return Err("only a route carries a decision".to_string());
        }
        if let Some(land) = fact.land() {
            self.check_land(land)?;
        }
        match &fact.op {
            Op::Enter(_) => Ok(()),
            Op::Walk(walk) => {
                let winner = self.path(walk.land.inputs[0]);
                if winner.as_ref() != Some(&walk.route) {
                    return Err(format!("route into '{}' is not connected", walk.land.step));
                }
                Ok(())
            }
            Op::Exclude((visit, arc)) => match self.decision(*visit) {
                Some(routed) if routed.arcs.iter().all(|p| p.arc != *arc) => Ok(()),
                _ => Err(format!("visit {visit} did not leave arc {arc}")),
            },
            Op::Exit(visit) => {
                self.check_open(*visit)?;
                if self.index.exits.contains(visit) {
                    return Err(format!("visit {visit} exited twice"));
                }
                Ok(())
            }
            Op::Route => {
                let routed = fact.routed.as_ref().expect("checked above");
                self.check_open(routed.visit)?;
                if self.step_of(routed.visit) != Some(&routed.step) {
                    return Err(format!(
                        "visit {} is not of '{}'",
                        routed.visit, routed.step
                    ));
                }
                if routed.arcs.windows(2).any(|w| w[0].arc >= w[1].arc) {
                    return Err(format!("arcs of '{}' are not in order", routed.step));
                }
                Ok(())
            }
        }
    }

    fn check_land(&self, land: &Land) -> Result<(), String> {
        let step = &land.step;
        if land.inputs.is_empty() {
            return Err(format!("'{step}' starts without an input"));
        }
        let mut unique = HashSet::new();
        for port in &land.inputs {
            if self.target(*port) != Some(step) {
                return Err(format!("nobody chose '{step}' by arc {port:?}"));
            }
            if self.index.consumed.contains(port) || !unique.insert(port) {
                return Err(format!("arc {port:?} into '{step}' was already used"));
            }
        }
        let newest = self.index.newest.get(step).copied();
        match newest.or((step == "start").then_some(0)) {
            Some(visit) if self.check_open(visit).is_ok() => {
                Err(format!("'{step}' starts again during visit {visit}"))
            }
            _ => Ok(()),
        }
    }

    /// Is this a visit that ran and has not routed yet?
    fn check_open(&self, visit: Vid) -> Result<(), String> {
        let entered =
            visit == 0 || matches!(self.fact(visit), Some(f) if matches!(f.op, Op::Enter(_)));
        if !entered {
            return Err(format!("visit {visit} never ran"));
        }
        if self.index.routes.contains_key(&visit) {
            return Err(format!("visit {visit} has already routed"));
        }
        Ok(())
    }

    pub(crate) fn has_routed(&mut self, visit: Vid) -> bool {
        self.sync();
        self.index.routes.contains_key(&visit)
    }

    /// Does the row carry the event type and step that `fact` belongs on?
    pub(crate) fn check_row(&self, event: &Event, fact: &Fact) -> Result<(), String> {
        let (kind, step) = match &fact.op {
            Op::Enter(land) => ("step.enter", Some(land.step.as_str())),
            Op::Walk(walk) => ("step.skipped", Some(walk.land.step.as_str())),
            Op::Exclude(_) => ("step.skipped", event.node_name.as_deref()),
            Op::Exit(visit) => ("step.exit", self.step_of(*visit)),
            Op::Route => ("ctx.updated", None),
        };
        if event.event_type == kind && event.node_name.as_deref() == step {
            return Ok(());
        }
        Err(format!("{} row with the stamp of {kind}", event.event_type))
    }

    fn decision(&self, visit: Vid) -> Option<&Routed> {
        self.facts[*self.index.routes.get(&visit)?].routed.as_ref()
    }

    fn walk(&self, visit: Vid) -> Option<&Walk> {
        match &self.fact(visit)?.op {
            Op::Walk(walk) => Some(walk),
            _ => None,
        }
    }

    /// The target of a chosen arc, `None` if it was not chosen.
    fn target(&self, (visit, arc): Port) -> Option<&String> {
        let picks = match self.walk(visit) {
            Some(walk) => walk.next.as_slice(),
            None => self.decision(visit)?.arcs.as_slice(),
        };
        picks.iter().find(|p| p.arc == arc).map(|p| &p.to)
    }

    /// The path of a chosen arc, from the last step that ran.
    fn path(&self, (visit, arc): Port) -> Option<Path> {
        let mut path = self.walk(visit).map_or_else(Path::new, |w| w.route.clone());
        path.push((self.step_of(visit)?.to_string(), arc));
        Some(path)
    }

    /// How often `step` was visited behind `port` without a command in between:
    /// follows the winning inputs back over skips and loops over nothing, to
    /// the last visit that gave a worker something to do.
    pub(crate) fn silent_visits(
        &self,
        step: &str,
        port: Port,
        is_cursor: impl Fn(&str) -> bool,
    ) -> usize {
        let (mut visit, mut count) = (port.0, 0);
        while let Some(fact) = self.fact(visit) {
            let Some(land) = fact.land() else { break };
            // A drained cursor loop had at least its claim command.
            if matches!(fact.op, Op::Enter(_))
                && (!self.index.exits.contains(&visit) || is_cursor(&land.step))
            {
                break;
            }
            count += usize::from(land.step == step);
            visit = land.inputs[0].0;
        }
        count
    }
}

/// Every target a step's `next` names, by arc position.
pub(crate) fn collect_arc_targets(step: &Step) -> Vec<String> {
    match &step.next {
        None => Vec::new(),
        Some(NextSpec::Single(name)) => vec![name.clone()],
        Some(NextSpec::List(names)) => names.clone(),
        Some(NextSpec::Router(router)) => router.arcs.iter().map(|a| a.step.clone()).collect(),
        Some(NextSpec::Targets(targets)) => targets.iter().map(|t| t.step.clone()).collect(),
    }
}

/// A step, by its position in the workflow.
pub(crate) type Node = usize;
/// A set of steps on common cycles, see [`Graph::region`].
type Region = usize;

/// The workflow's arcs and its loops.
///
/// A *region* is a strongly connected component with a cycle. Each time the
/// execution comes into one, the step it lands on becomes the region's
/// *pivot*. Without the pivot the region falls apart into inner regions, and
/// so on. Cutting the arcs from inside each region back to its pivot leaves no
/// cycle, so within one turn of every loop a step is visited at most once.
pub(crate) struct Graph {
    names: Vec<String>,
    by_name: HashMap<String, Node>,
    /// Target names, by arc position.
    targets: Vec<Vec<String>>,
    /// Defined targets, each once.
    succ: Vec<Vec<Node>>,
    /// No `next` at all.
    last: Vec<bool>,
    /// Takes at most one of its arcs.
    exclusive: Vec<bool>,
    /// Skipped whatever the context, and always goes on the same way.
    inert: Vec<bool>,
    /// Arcs from `start`.
    distance: Vec<usize>,
    regions: RefCell<Regions>,
}

/// Which region each step is in.
type Members = HashMap<Node, Region>;

#[derive(Default)]
struct Regions {
    members: Vec<Rc<BTreeSet<Node>>>,
    /// The regions inside another one without its pivot, by member.
    inner: HashMap<Option<(Region, Node)>, Members>,
}

impl Graph {
    pub(crate) fn new(workflow: &[Step]) -> Self {
        let names: Vec<String> = workflow.iter().map(|s| s.step.clone()).collect();
        let by_name: HashMap<String, Node> = names.iter().cloned().zip(0..).collect();
        let targets: Vec<Vec<String>> = workflow.iter().map(collect_arc_targets).collect();
        let defined = |names: &Vec<String>| {
            let nodes = names.iter().filter_map(|t| by_name.get(t).copied());
            nodes.collect::<BTreeSet<Node>>().into_iter().collect()
        };
        let mut graph = Self {
            succ: targets.iter().map(defined).collect(),
            last: workflow.iter().map(|s| s.next.is_none()).collect(),
            exclusive: workflow.iter().map(is_exclusive).collect(),
            inert: workflow.iter().map(is_inert).collect(),
            distance: vec![usize::MAX; names.len()],
            regions: RefCell::default(),
            names,
            by_name,
            targets,
        };
        let mut level: Vec<Node> = graph.node("start").into_iter().collect();
        for steps in 0.. {
            level.retain(|n| graph.distance[*n] == usize::MAX);
            if level.is_empty() {
                break;
            }
            level.iter().for_each(|n| graph.distance[*n] = steps);
            level = level.iter().flat_map(|n| graph.succ[*n].clone()).collect();
        }
        graph
    }

    /// The region `node` is in, within `outer` (a region and its pivot), or in
    /// the whole workflow. `None` if `node` is on no cycle there.
    fn region(&self, outer: Option<(Region, Node)>, node: Node) -> Option<Region> {
        if let Some(inner) = self.regions.borrow().inner.get(&outer) {
            return inner.get(&node).copied();
        }
        let mut left: BTreeSet<Node> = match outer {
            None => (0..self.names.len()).collect(),
            Some((region, pivot)) => {
                let mut members = (*self.regions.borrow().members[region]).clone();
                members.remove(&pivot);
                members
            }
        };
        let mut regions = self.regions.borrow_mut();
        let mut inner = Members::new();
        while let Some(first) = left.first().copied() {
            let members = self.cycle_through(first, &left);
            left.remove(&first);
            left.retain(|n| !members.contains(n));
            if !members.is_empty() {
                inner.extend(members.iter().map(|n| (*n, regions.members.len())));
                regions.members.push(Rc::new(members));
            }
        }
        let found = inner.get(&node).copied();
        regions.inner.insert(outer, inner);
        found
    }

    /// The members of `part` on a common cycle with `node`, within `part`.
    fn cycle_through(&self, node: Node, part: &BTreeSet<Node>) -> BTreeSet<Node> {
        let inside = |n: Node| {
            let next = self.succ[n].iter().copied();
            next.filter(|m| part.contains(m)).collect::<Vec<_>>()
        };
        let ahead = self.reach(inside(node), inside);
        let mut behind: HashMap<Node, Vec<Node>> = HashMap::new();
        for n in &ahead {
            for m in inside(*n) {
                behind.entry(m).or_default().push(*n);
            }
        }
        let before = |n: Node| behind.get(&n).cloned().unwrap_or_default();
        // From what `node` reaches, keep what reaches `node`.
        self.reach(before(node), before)
    }

    fn reach(&self, mut stack: Vec<Node>, next: impl Fn(Node) -> Vec<Node>) -> BTreeSet<Node> {
        let mut seen = BTreeSet::new();
        while let Some(node) = stack.pop() {
            if seen.insert(node) {
                stack.extend(next(node));
            }
        }
        seen
    }

    pub(crate) fn node(&self, name: &str) -> Option<Node> {
        self.by_name.get(name).copied()
    }

    pub(crate) fn name(&self, node: Node) -> &str {
        &self.names[node]
    }

    pub(crate) fn in_loop(&self, node: Node) -> bool {
        self.region(None, node).is_some()
    }

    /// The pivot of a region nothing has come into yet: the member closest to
    /// `start`, then the first declared. Decides who goes first when several
    /// branches are about to enter it.
    fn expected_pivot(&self, region: Region) -> Node {
        let members = self.regions.borrow().members[region].clone();
        let nearest = members.iter().min_by_key(|n| (self.distance[**n], **n));
        *nearest.expect("a region has members")
    }

    /// Does a walk along `path` into `to` close a ring of steps that are
    /// skipped every time? It would go round for ever, so it stops there.
    fn closes_inert_ring(&self, path: &Path, to: &str) -> bool {
        // The first entry ran; only those after it were skipped.
        let ring = path.iter().skip(1).rposition(|(step, _)| step == to);
        ring.is_some_and(|at| {
            let mut steps = path[at + 1..]
                .iter()
                .filter_map(|(step, _)| self.node(step));
            steps.all(|n| self.inert[n])
        })
    }
}

/// A literally false `when`, and one plain arc.
fn is_inert(step: &Step) -> bool {
    let guard = step.when.as_deref().unwrap_or_default();
    let literal = guard
        .trim()
        .strip_prefix("{{")
        .and_then(|g| g.strip_suffix("}}"))
        .unwrap_or(guard);
    matches!(literal.trim(), "false" | "False")
        && match &step.next {
            Some(NextSpec::Single(_)) => true,
            Some(NextSpec::List(names)) => names.len() == 1,
            Some(NextSpec::Targets(targets)) => {
                targets.len() == 1 && targets[0].when.is_none() && targets[0].args.is_none()
            }
            Some(NextSpec::Router(router)) => {
                let arcs = &router.arcs;
                arcs.len() == 1 && arcs[0].when.is_none() && arcs[0].set_vars.is_none()
            }
            None => false,
        }
}

/// Which turn of a loop: `None` for the first, `Some(h)` for the one right
/// after visit `h` of its pivot.
type Turn = Option<Vid>;
/// A step, in one turn of each loop around it.
pub(crate) type Key = (Node, Vec<Turn>);

/// Where in the loops something is. The vectors are parallel, outermost loop
/// first. The list stops at the region whose pivot the step itself is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct Line {
    key: Key,
    /// The pivot visit this descends from, in the current turn of each loop.
    /// `None` after entering the loop beside its pivot.
    via: Vec<Turn>,
    regions: Vec<(Region, Node)>,
}

impl Line {
    fn is_pivot(&self) -> bool {
        matches!(self.regions.last(), Some((_, pivot)) if *pivot == self.key.0)
    }

    /// What leaves a pivot descends from this visit of it.
    fn pass_pivot(&mut self, visit: Vid) {
        if self.is_pivot() {
            *self.via.last_mut().expect("a pivot is in its region") = Some(visit);
        }
    }
}

/// An arc somebody chose and no visit has consumed yet.
#[derive(Debug, Clone)]
pub(crate) struct Offer {
    pub port: Port,
    pub path: Path,
    /// The fact that made it.
    born: u64,
    line: Line,
}

impl Offer {
    fn rank(&self) -> (u64, usize) {
        (self.born, self.port.1)
    }
}

/// Stands for the visit a waiting pivot will get; no real visit has this id.
const PROSPECTIVE: Vid = Vid::MAX;

struct Visit {
    line: Line,
    /// Chosen arcs, once the visit has routed. Not set for a skip.
    routed: Option<Vec<usize>>,
    /// The fact that ended it: its `Route`, or the skip itself.
    ended: Option<u64>,
}

/// The facts, replayed over the workflow.
pub(crate) struct Plan<'g> {
    graph: &'g Graph,
    /// The recorded facts, then those of this drive.
    flow: Flow,
    visits: BTreeMap<Vid, Visit>,
    /// Visits that ran and have not routed.
    open: BTreeSet<Vid>,
    /// Waiting arcs, the winner first.
    offers: BTreeMap<Key, Vec<Offer>>,
    /// The visit of each key that had one.
    admitted: BTreeMap<Key, Vid>,
    /// The pivot of each region somebody came into, per turn of the loops
    /// around it.
    pivots: HashMap<(Region, Vec<Turn>), Node>,
    /// Steps that had a visit, or were reported as not chosen.
    settled_names: HashSet<Node>,
    /// Some branch came to an end.
    ended: bool,
}

impl<'g> Plan<'g> {
    pub(crate) fn replay(graph: &'g Graph, flow: &Flow) -> Result<Self, String> {
        let start = graph.node("start").ok_or("no step 'start'")?;
        let mut plan = Self {
            graph,
            flow: flow.scratch(),
            visits: BTreeMap::new(),
            open: BTreeSet::new(),
            offers: BTreeMap::new(),
            admitted: BTreeMap::new(),
            pivots: HashMap::new(),
            settled_names: HashSet::new(),
            ended: false,
        };
        plan.elect(start, &Line::default());
        let line = plan.send(&Line::default(), start);
        plan.begin(0, line);
        plan.open.insert(0);
        for (fact, seq) in flow.facts.iter().zip(1..) {
            if let Some(land) = fact.land() {
                plan.check_ready(land)?;
            }
            plan.apply(seq, fact)?;
        }
        Ok(plan)
    }

    /// Decide one more fact. Returns its sequence number and the meta of the
    /// event that has to carry it.
    pub(crate) fn commit(
        &mut self,
        op: Op,
        routed: Option<Routed>,
    ) -> Result<(Vid, EngineMeta), String> {
        let fact = Fact { op, routed };
        let seq = self.flow.accept(fact.clone())?;
        self.apply(seq, &fact)?;
        let flow = Some(Stamp {
            v: STAMP_VERSION,
            seq,
            op: fact.op,
        });
        Ok((seq, EngineMeta { flow }))
    }

    /// Has `step` come round too often behind `port` with nothing to run?
    pub(crate) fn is_spinning(
        &self,
        step: &str,
        port: Port,
        is_cursor: impl Fn(&str) -> bool,
    ) -> bool {
        self.flow.silent_visits(step, port, is_cursor) >= MAX_SILENT_VISITS
    }

    /// Advance by one fact accepted by [`Flow::accept`].
    fn apply(&mut self, seq: u64, fact: &Fact) -> Result<(), String> {
        match &fact.op {
            Op::Enter(land) => {
                self.land(seq, land)?;
                self.open.insert(seq);
            }
            Op::Walk(walk) => {
                let node = self.land(seq, &walk.land)?;
                if let Some(skipped) = self.visits.get_mut(&seq) {
                    skipped.ended = Some(seq);
                }
                match &walk.next {
                    None => self.ended = true,
                    // `end` runs only when a step that ran chose it.
                    Some(pick) if pick.to == "end" => {
                        self.check_pick(node, pick)?;
                        self.ended = true;
                    }
                    Some(pick) => self.offer(seq, node, pick, seq, walk.route.clone())?,
                }
            }
            Op::Route => {
                let routed = fact.routed.as_ref().ok_or("route without a decision")?;
                let visit = routed.visit;
                self.open.remove(&visit);
                let known = self.visits.get_mut(&visit).ok_or("route of no visit")?;
                known.routed = Some(routed.arcs.iter().map(|p| p.arc).collect());
                known.ended = Some(seq);
                let node = known.line.key.0;
                if self.graph.exclusive[node] && routed.arcs.len() > 1 {
                    return Err(format!("'{}' chose more than one arc", routed.step));
                }
                self.ended |= self.graph.last[node] || routed.step == "end";
                for pick in &routed.arcs {
                    self.ended |= pick.to == "end";
                    self.offer(visit, node, pick, seq, Path::new())?;
                }
            }
            Op::Exclude((visit, arc)) => {
                let node = self.visits.get(visit).map(|v| v.line.key.0);
                let target = node
                    .and_then(|n| self.graph.targets[n].get(*arc))
                    .and_then(|name| self.graph.node(name))
                    .ok_or_else(|| format!("no arc {arc} on visit {visit}"))?;
                self.settled_names.insert(target);
            }
            Op::Exit(_) => {}
        }
        Ok(())
    }

    fn begin(&mut self, visit: Vid, mut line: Line) {
        self.admitted.insert(line.key.clone(), visit);
        self.settled_names.insert(line.key.0);
        line.pass_pivot(visit);
        let visited = Visit {
            line,
            routed: None,
            ended: None,
        };
        self.visits.insert(visit, visited);
    }

    fn land(&mut self, seq: Vid, land: &Land) -> Result<Node, String> {
        let first = land.inputs.first();
        let mut group = self
            .offers
            .iter()
            .find(|(_, offers)| offers.first().map(|o| &o.port) == first)
            .map(|(_, offers)| offers[0].line.clone());
        if let Some(line) = &mut group {
            if self.elect(line.key.0, line) {
                // Arcs into the region may have arrived in other loops now.
                for mut offer in std::mem::take(&mut self.offers).into_values().flatten() {
                    let from = &self.visits[&offer.port.0].line;
                    offer.line = self.arrive(from, offer.line.key.0, offer.born);
                    if Some(&offer.port) == first {
                        *line = offer.line.clone();
                    }
                    self.wait(offer)?;
                }
            }
        }
        let offers = group.and_then(|line| self.offers.remove(&line.key));
        let Some(offers) = offers else {
            return Err(format!("nothing led to '{}'", land.step));
        };
        let node = offers[0].line.key.0;
        let ports = offers.iter().map(|o| o.port);
        if !ports.eq(land.inputs.iter().copied()) || self.graph.name(node) != land.step {
            return Err(format!("'{}' did not take all that led to it", land.step));
        }
        let line = self.merge(&offers)?;
        self.begin(seq, line);
        Ok(node)
    }

    /// `node` is landed on at `line`. If that is the first landing in a region
    /// there, `node` becomes its pivot. Returns whether that moved the pivot.
    fn elect(&mut self, node: Node, line: &Line) -> bool {
        let mut outer = None;
        for depth in 0.. {
            let Some(region) = self.graph.region(outer, node) else {
                break;
            };
            let turns = line.key.1.get(..depth).unwrap_or_default().to_vec();
            let known = self.pivots.get(&(region, turns.clone())).copied();
            let pivot = known.unwrap_or(node);
            if known.is_none() {
                self.pivots.insert((region, turns), node);
                return self.graph.expected_pivot(region) != node;
            }
            if pivot == node {
                break;
            }
            outer = Some((region, pivot));
        }
        false
    }

    /// The position of a visit that consumes `offers`. It descends from every
    /// pivot visit one of them descends from, whichever offer wins.
    fn merge(&self, offers: &[Offer]) -> Result<Line, String> {
        let mut line = offers[0].line.clone();
        for other in &offers[1..] {
            for (mine, theirs) in line.via.iter_mut().zip(&other.line.via) {
                match (&mine, theirs) {
                    (Some(a), Some(b)) if a != b => {
                        let name = self.graph.name(line.key.0);
                        return Err(format!("'{name}' joins two turns of one loop"));
                    }
                    (None, Some(_)) => *mine = *theirs,
                    _ => {}
                }
            }
        }
        Ok(line)
    }

    fn check_pick(&self, node: Node, pick: &Pick) -> Result<(), String> {
        if self.graph.targets[node].get(pick.arc) == Some(&pick.to) {
            return Ok(());
        }
        let name = self.graph.name(node);
        Err(format!(
            "arc {} of '{name}' does not lead to '{}' in this playbook",
            pick.arc, pick.to
        ))
    }

    fn offer(
        &mut self,
        visit: Vid,
        node: Node,
        pick: &Pick,
        born: u64,
        mut path: Path,
    ) -> Result<(), String> {
        self.check_pick(node, pick)?;
        // An undefined target cannot run. `end` ends the branch; any other
        // name is a mistake in the playbook and proves nothing.
        let Some(target) = self.graph.node(&pick.to) else {
            return Ok(());
        };
        path.push((self.graph.name(node).to_string(), pick.arc));
        if self.graph.closes_inert_ring(&path, &pick.to) {
            return Ok(());
        }
        let line = self.arrive(&self.visits[&visit].line, target, born);
        self.wait(Offer {
            port: (visit, pick.arc),
            path,
            born,
            line,
        })
    }

    fn wait(&mut self, offer: Offer) -> Result<(), String> {
        if let Some(visit) = self.admitted.get(&offer.line.key) {
            // The step was at work when the arc was chosen: that visit covers
            // it. An arc must never get lost in any other way.
            return match self.was_over(*visit, offer.born) {
                false => Ok(()),
                true => Err(format!(
                    "arc {:?} came to '{}' after visit {visit} was over",
                    offer.port,
                    self.graph.name(offer.line.key.0)
                )),
            };
        }
        let group = self.offers.entry(offer.line.key.clone()).or_default();
        group.push(offer);
        group.sort_by_key(Offer::rank);
        Ok(())
    }

    /// Had `visit` routed before fact `born`?
    fn was_over(&self, visit: Vid, born: u64) -> bool {
        self.visits[&visit].ended.is_some_and(|ended| ended < born)
    }

    /// Where an arc chosen by fact `born` arrives. Coming to the pivot of a
    /// loop from a branch that entered the loop beside it, the arc asks for the
    /// pivot's first turn. If that turn is over, the arc is a return like any
    /// other and asks for the turn after it.
    fn arrive(&self, from: &Line, target: Node, born: u64) -> Line {
        let mut line = self.send(from, target);
        self.catch_up(&mut line, |visit| self.was_over(visit, born));
        line
    }

    /// Move `line`, if it is at a pivot, past the turns that are `over`.
    fn catch_up(&self, line: &mut Line, over: impl Fn(Vid) -> bool) {
        while line.is_pivot() {
            let Some(visit) = self.admitted.get(&line.key).filter(|v| over(**v)) else {
                return;
            };
            *line.key.1.last_mut().expect("a pivot is in its region") = Some(*visit);
        }
    }

    /// Where an arc from `from` to `target` arrives. Loops left behind drop
    /// out, loops entered start their first turn, and an arc back to the pivot
    /// of a loop asks for the turn after the pivot visit it descends from, so
    /// all returns of one turn ask for the same one.
    fn send(&self, from: &Line, target: Node) -> Line {
        let mut line = Line {
            key: (target, Vec::new()),
            ..Line::default()
        };
        let (mut outer, mut inside) = (None, true);
        while let Some(region) = self.graph.region(outer, target) {
            let depth = line.regions.len();
            inside &= matches!(from.regions.get(depth), Some((r, _)) if *r == region);
            let known = self.pivots.get(&(region, line.key.1.clone())).copied();
            let pivot = known.unwrap_or_else(|| self.graph.expected_pivot(region));
            let (mut turn, mut via) = match inside {
                true => (from.key.1[depth], from.via[depth]),
                false => (None, None),
            };
            if pivot == target && via.is_some() {
                turn = via.take();
            }
            line.key.1.push(turn);
            line.via.push(via);
            line.regions.push((region, pivot));
            if pivot == target {
                break;
            }
            outer = Some((region, pivot));
        }
        line
    }

    pub(crate) fn open(&self) -> impl Iterator<Item = (Vid, Node)> + '_ {
        self.open.iter().map(|v| (*v, self.visits[v].line.key.0))
    }

    /// The waiting arcs of `key`, the winner first.
    pub(crate) fn offers(&self, key: &Key) -> &[Offer] {
        &self.offers[key]
    }

    /// What a visit of `name` would consume now, ready or not.
    #[cfg(test)]
    pub(crate) fn landing(&self, name: &str) -> (Land, Path) {
        let named = |key: &&Key| self.graph.name(key.0) == name;
        let key = self.offers.keys().find(named);
        let offers = &self.offers[key.unwrap_or_else(|| panic!("nothing led to '{name}'"))];
        let inputs = offers.iter().map(|o| o.port).collect();
        let step = name.to_string();
        (Land { step, inputs }, offers[0].path.clone())
    }

    /// The steps that wait, and in which turns, for a diagnostic.
    pub(crate) fn waiting(&self) -> Vec<String> {
        let keys = self.offers.keys();
        keys.map(|(node, turns)| format!("{} {turns:?}", self.graph.name(*node)))
            .collect()
    }

    /// Nothing runs, is undecided or waits.
    pub(crate) fn is_drained(&self) -> bool {
        self.open.is_empty() && self.offers.is_empty()
    }

    pub(crate) fn ended(&self) -> bool {
        self.ended
    }

    /// The next key that may be visited: the one with the oldest winning arc
    /// among those nothing still going on can add an arc to.
    pub(crate) fn ready(&self) -> Result<Option<Key>, String> {
        let roots = self.roots()?;
        let busy: HashSet<Node> = self.open().map(|(_, node)| node).collect();
        let free = self.offers.iter().filter(|(key, _)| !busy.contains(&key.0));
        let mut waiting: Vec<(&Key, &Offer)> = free.map(|(key, all)| (key, &all[0])).collect();
        waiting.sort_by_key(|(key, offer)| (offer.rank(), *key));
        let ready = waiting
            .into_iter()
            .find(|(_, offer)| !self.is_held(&roots, &offer.line));
        Ok(ready.map(|(key, _)| key.clone()))
    }

    /// Everything that may still choose arcs: open visits, and waiting steps
    /// seen as if they had been visited already.
    fn roots(&self) -> Result<Vec<(Option<&Key>, Line)>, String> {
        let open = self.open.iter().map(|v| self.visits[v].line.clone());
        let mut roots: Vec<(Option<&Key>, Line)> = open.map(|line| (None, line)).collect();
        for (key, offers) in &self.offers {
            let mut line = self.merge(offers)?;
            line.pass_pivot(PROSPECTIVE);
            roots.push((Some(key), line));
        }
        Ok(roots)
    }

    /// Can any root but `to` itself still add an arc to it?
    fn is_held(&self, roots: &[(Option<&Key>, Line)], to: &Line) -> bool {
        let mut others = roots.iter().filter(|(own, _)| *own != Some(&to.key));
        others.any(|(_, line)| self.can_reach(line, to))
    }

    /// Was the recorded visit `land` allowed to begin at this point? The same
    /// question [`Self::ready`] answers for a new one.
    fn check_ready(&self, land: &Land) -> Result<(), String> {
        if self.open.is_empty() && self.offers.len() <= 1 {
            return Ok(());
        }
        let first = land.inputs.first();
        let mut groups = self.offers.values();
        let Some(group) = groups.find(|g| g.first().map(|o| &o.port) == first) else {
            return Ok(()); // for `land` to report
        };
        match self.is_held(&self.roots()?, &group[0].line) {
            true => Err(format!(
                "'{}' began while another branch could still lead to it",
                land.step
            )),
            false => Ok(()),
        }
    }

    /// Could something at `from` still choose an arc into `to`, in the turns
    /// `to` is in?
    ///
    /// An arc arrives as in [`Self::arrive`], by when every turn so far may be
    /// over. So a sibling that descends from the same pivot visit as `to`, and
    /// a branch that came into the loop beside the pivot, can both still ask
    /// for the turn `to` is. Any other arc back to the pivot of a loop around
    /// `to` is not followed: it leads to a later turn. Nor does the pivot's
    /// first turn wait for branches inside its loop, they would wait for each
    /// other. Other loops may go on turning on the way.
    fn can_reach(&self, from: &Line, to: &Line) -> bool {
        let mut seen = HashSet::new();
        let mut todo = vec![from.clone()];
        while let Some(line) = todo.pop() {
            for next in &self.graph.succ[line.key.0] {
                let mut sent = self.send(&line, *next);
                self.catch_up(&mut sent, |_| true);
                if sent.is_pivot() {
                    let own = sent.regions.len() - 1;
                    let around_both =
                        |all: &[(Region, Node)]| all.get(own) == Some(&sent.regions[own]);
                    if around_both(&to.regions) && around_both(&line.regions) {
                        if sent.key == to.key && to.key.1[own].is_some() {
                            return true;
                        }
                        continue;
                    }
                }
                if sent.key == to.key {
                    return true;
                }
                // What came of a visited key is among the roots.
                if self.admitted.contains_key(&sent.key) {
                    continue;
                }
                sent.pass_pivot(PROSPECTIVE);
                if seen.insert(sent.clone()) {
                    todo.push(sent);
                }
            }
        }
        false
    }

    /// Arcs not chosen, whose target nobody has come to and nobody can any
    /// more: one per target, in order of the decisions.
    pub(crate) fn exclusions(&self) -> Vec<(Port, Node)> {
        let waiting = self.offers.keys().map(|k| k.0);
        let seeds: Vec<Node> = self.open().map(|(_, n)| n).chain(waiting).collect();
        let mut closed = self.graph.reach(seeds, |n| self.graph.succ[n].clone());
        closed.extend(&self.settled_names);
        let mut out = Vec::new();
        for (visit, known) in &self.visits {
            let Some(chosen) = &known.routed else {
                continue;
            };
            for (arc, name) in self.graph.targets[known.line.key.0].iter().enumerate() {
                let Some(target) = self.graph.node(name) else {
                    continue;
                };
                if !chosen.contains(&arc) && closed.insert(target) {
                    out.push(((*visit, arc), target));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot as builds wrote it that still kept `last` and `resumed_by`.
    #[test]
    fn outcomes_of_an_earlier_snapshot_are_read() {
        let reports = serde_json::json!({"c1": [4, 9], "cb": [7]});
        let old = serde_json::json!({"reports": reports, "last": "c1", "resumed_by": "cb"});
        let read: Outcomes = serde_json::from_value(old.clone()).unwrap();
        assert!(read.has(9) && read.has(7));
        let now = serde_json::json!({ "reports": reports });
        assert_eq!(serde_json::to_value(&read).unwrap(), now);

        // Inside the flow, and for a plain step: that one's key is empty.
        let plain = serde_json::json!({"reports": {"": [3]}, "last": ""});
        let flow = serde_json::json!({"outcomes": {"0": plain, "2": old}});
        let flow: Flow = serde_json::from_value(flow).unwrap();
        assert!(flow.outcomes[&0].has(3));
        assert_eq!(flow.outcomes[&2], read);
    }
}
