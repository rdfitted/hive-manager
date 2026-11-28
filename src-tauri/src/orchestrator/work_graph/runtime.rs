//! Runtime graph reconstruction for issue #214, owned by WS-5.
//!
//! Execution evidence is replayed from the existing event log and run journal.
//! Structural changes are captured separately as in-memory, append-only deltas;
//! no claim or spawn path gains another persistent write.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::fmt;
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::domain::event::{Event, EventType};
use crate::domain::run_journal::{Confidence, LedgerEntry, RunJournalEntry, StepKind, StepStatus};
use crate::http::handlers::workers::ExecutedAs;
use crate::orchestrator::org_graph::adjudication::{
    adjudicate_contradiction, AdjudicationDeclaration, AdjudicationError, AdjudicationRecord,
    AdjudicationResolution, SourceVerdict, SourceVerdictValue,
};

use super::archetypes::{
    instantiate_named_archetype_into, reconcile_planner_graph, stamp_checkpoint_waves,
    ArchetypeError, ArchetypeLineage, RepoShapeFactsProvider,
};
use super::codegraph::{derive_codegraph_touches, CodegraphDerivationReport};
use super::completion_ledger::NodeCompletionFact;
use super::context::{
    build_knowledge_touch_coverage, derive_project_context_from_knowledge,
    is_stale_knowledge_omission, prepare_knowledge_candidate_selection,
    ContextDerivationReport, KnowledgeAttachmentConfig, KnowledgeTouchCoverage,
    TouchCoverageReport, TouchesResolver,
};
use super::plan_parse::promote_initial_ready_nodes;
use super::review::{
    instantiate_checkpoint_wave, instantiate_review_templates, route_failed_verdict,
    CheckpointWave, ReviewExpansion, ReviewExpansionSidecar, ReviewGraphError,
    ReviewRoundExpansion, ReviewTemplate,
};
use super::schema::{
    BindingRef, EdgeKind, EdgeProvenance, NodeContract, NodeKind, NodeStatus, TaskGraph, TaskId,
    OmissionProducer, WorkEdge, WorkGraph, WorkGraphOmission, WorkGraphOmissionReason, WorkNode,
};

pub const RUNTIME_OBSERVATION_PREFIX: &str = "runtime:";
const MAX_OMISSION_EXAMPLES: usize = 5;

/// One authoritative composition value passed through every plan-time stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphCompositionState {
    pub graph: TaskGraph,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<ArchetypeLineage>,
    pub codegraph: CodegraphDerivationReport,
    pub context: ContextDerivationReport,
    pub reviews: ReviewExpansionSidecar,
}

#[derive(Debug)]
pub enum GraphCompositionError {
    Archetype(ArchetypeError),
    Review(ReviewGraphError),
}

impl fmt::Display for GraphCompositionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Archetype(error) => {
                write!(formatter, "graph archetype composition failed: {error}")
            }
            Self::Review(error) => write!(formatter, "graph review composition failed: {error}"),
        }
    }
}

impl Error for GraphCompositionError {}

impl From<ArchetypeError> for GraphCompositionError {
    fn from(error: ArchetypeError) -> Self {
        Self::Archetype(error)
    }
}

impl From<ReviewGraphError> for GraphCompositionError {
    fn from(error: ReviewGraphError) -> Self {
        Self::Review(error)
    }
}

/// Compose the complete plan-time graph in the required order. The resolver
/// is the already-loaded artifact/coverage source and also supplies repo facts.
pub fn compose_initial_work_graph<R>(
    base_graph: TaskGraph,
    project_path: &Path,
    institutional_wiki_root: Option<&Path>,
    archetype_id: Option<&str>,
    session_parameters: &BTreeMap<String, String>,
    resolver: &R,
) -> Result<GraphCompositionState, GraphCompositionError>
where
    R: TouchesResolver + RepoShapeFactsProvider,
{
    let (mut graph, lineage, review_templates, checkpoints) =
        if let Some(archetype_id) = archetype_id {
            let stage = instantiate_named_archetype_into(
                base_graph,
                project_path,
                institutional_wiki_root,
                archetype_id,
                session_parameters,
                resolver,
            )?;
            (
                stage.instance.graph,
                Some(stage.instance.lineage),
                stage.review_templates,
                stage.checkpoints,
            )
        } else {
            (base_graph, None, Vec::new(), Vec::new())
        };
    let codegraph = derive_codegraph_touches(&mut graph, resolver);
    let context = derive_knowledge_attachments(
        &mut graph,
        project_path,
        institutional_wiki_root,
        project_path,
        resolver,
        &codegraph.coverage(),
        None,
    );
    let expansions = instantiate_review_templates(&mut graph, &review_templates)?;
    let reviews = ReviewExpansionSidecar::from_expansions(&review_templates, expansions)?;
    stamp_checkpoint_waves(&mut graph, &checkpoints)?;
    promote_initial_ready_nodes(&mut graph);
    dedupe_graph_omissions(&mut graph);
    Ok(GraphCompositionState {
        graph,
        lineage,
        codegraph,
        context,
        reviews,
    })
}

pub(crate) fn derive_knowledge_attachments<R: TouchesResolver>(
    graph: &mut TaskGraph,
    project_path: &Path,
    institutional_wiki_root: Option<&Path>,
    inventory_root: &Path,
    resolver: &R,
    declared_coverage: &TouchCoverageReport,
    file_inventory: Option<&BTreeSet<String>>,
) -> ContextDerivationReport {
    let config = KnowledgeAttachmentConfig::production();
    derive_knowledge_attachments_with_config_result(
        graph,
        project_path,
        institutional_wiki_root,
        inventory_root,
        resolver,
        declared_coverage,
        file_inventory,
        config,
    )
    .context
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlanReadyKnowledgeAttachmentResult {
    pub context: ContextDerivationReport,
    pub transient_declared_touches: BTreeMap<TaskId, BTreeSet<String>>,
    pub knowledge_attachment_touches: BTreeMap<TaskId, BTreeSet<String>>,
}

struct KnowledgeAttachmentDerivation {
    context: ContextDerivationReport,
    knowledge: KnowledgeTouchCoverage,
}

/// Attach project knowledge to a reconciled planner graph without deriving
/// scheduling or ownership coverage. Empty plans deliberately preserve their
/// source-only omissions and skip all knowledge I/O.
pub(crate) fn derive_plan_ready_knowledge_attachments<R: TouchesResolver>(
    graph: &mut TaskGraph,
    project_path: &Path,
    institutional_wiki_root: Option<&Path>,
    inventory_root: &Path,
    resolver: &R,
    file_inventory: Option<&BTreeSet<String>>,
) -> Option<PlanReadyKnowledgeAttachmentResult> {
    graph
        .nodes
        .iter()
        .any(|node| node.kind == NodeKind::Task)
        .then(|| {
            let derivation = derive_knowledge_attachments_with_config_result(
                graph,
                project_path,
                institutional_wiki_root,
                inventory_root,
                resolver,
                &TouchCoverageReport::unavailable(),
                file_inventory,
                KnowledgeAttachmentConfig::production(),
            );
            PlanReadyKnowledgeAttachmentResult {
                context: derivation.context,
                transient_declared_touches: derivation.knowledge.declared_touches,
                knowledge_attachment_touches: derivation
                    .knowledge
                    .knowledge_attachment_touches,
            }
        })
}

// The resolver, coverage, inventory, and policy inputs are intentionally independent seams.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn derive_knowledge_attachments_with_config<R: TouchesResolver>(
    graph: &mut TaskGraph,
    project_path: &Path,
    institutional_wiki_root: Option<&Path>,
    inventory_root: &Path,
    resolver: &R,
    declared_coverage: &TouchCoverageReport,
    file_inventory: Option<&BTreeSet<String>>,
    config: KnowledgeAttachmentConfig,
) -> ContextDerivationReport {
    derive_knowledge_attachments_with_config_result(
        graph,
        project_path,
        institutional_wiki_root,
        inventory_root,
        resolver,
        declared_coverage,
        file_inventory,
        config,
    )
    .context
}

// The resolver, coverage, inventory, and policy inputs are intentionally independent seams.
#[allow(clippy::too_many_arguments)]
fn derive_knowledge_attachments_with_config_result<R: TouchesResolver>(
    graph: &mut TaskGraph,
    project_path: &Path,
    institutional_wiki_root: Option<&Path>,
    inventory_root: &Path,
    resolver: &R,
    declared_coverage: &TouchCoverageReport,
    file_inventory: Option<&BTreeSet<String>>,
    config: KnowledgeAttachmentConfig,
) -> KnowledgeAttachmentDerivation {
    graph
        .omissions
        .retain(|omission| !is_stale_knowledge_omission(omission));
    let selection = prepare_knowledge_candidate_selection(
        resolver,
        inventory_root,
        file_inventory,
        config,
    );
    if let Some(detail) = selection.inventory_omission() {
        let mut omission = WorkGraphOmission::new(
            WorkGraphOmissionReason::ResolutionIncomplete,
            1,
            vec!["git ls-files".to_string()],
        );
        omission.detail = detail.to_string();
        omission.producer = Some(OmissionProducer::KnowledgeDerivation);
        graph.omissions.push(omission);
    }
    let knowledge = build_knowledge_touch_coverage(
        graph,
        declared_coverage,
        &selection,
        config,
    );
    graph
        .omissions
        .extend(knowledge.resolution_omissions.clone());
    let context = derive_project_context_from_knowledge(
        graph,
        project_path,
        institutional_wiki_root,
        declared_coverage,
        &knowledge,
        selection.path_resolver(),
        config,
    );
    KnowledgeAttachmentDerivation { context, knowledge }
}

/// Idempotently overlay planner output onto the persisted skeleton while
/// retaining lineage, derived nodes, omissions, coverage and review sidecars.
pub fn reconcile_composed_work_graph(
    persisted: &GraphCompositionState,
    planner_graph: &TaskGraph,
) -> Result<GraphCompositionState, GraphCompositionError> {
    let mut reconciled = persisted.clone();
    reconciled.graph = reconcile_planner_graph(&persisted.graph, planner_graph)?;
    promote_initial_ready_nodes(&mut reconciled.graph);
    dedupe_graph_omissions(&mut reconciled.graph);
    Ok(reconciled)
}

pub(crate) fn dedupe_graph_omissions(graph: &mut TaskGraph) {
    let mut unique = Vec::new();
    for omission in graph.omissions.drain(..) {
        if !unique.contains(&omission) {
            unique.push(omission);
        }
    }
    graph.omissions = unique;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphMutationType {
    Split,
    Merge,
    Reorder,
    CompositeExpanded,
    ReviewRoundAdded,
    ReviewVerdictRecorded,
    RemediationDetour,
    ContradictionAdjudicated,
    CheckpointInserted,
    Other,
}

/// An exact, invertible graph edit. Full before/after snapshots intentionally
/// preserve ordering and duplicate edges, which a fragment-only format cannot
/// reconstruct reliably because `WorkEdge` has no identity field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphMutationDelta {
    pub sequence: u64,
    pub observed_at: DateTime<Utc>,
    pub mutation_type: GraphMutationType,
    pub before: WorkGraph,
    pub after: WorkGraph,
    #[serde(default)]
    pub source_refs: Vec<String>,
}

static MUTATION_LOGS: OnceLock<Mutex<HashMap<String, Vec<GraphMutationDelta>>>> = OnceLock::new();

fn mutation_logs() -> &'static Mutex<HashMap<String, Vec<GraphMutationDelta>>> {
    MUTATION_LOGS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationLogError {
    pub session_id: String,
    pub previous_sequence: u64,
}

impl fmt::Display for MutationLogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "mutation for session {} does not continue delta {}",
            self.session_id, self.previous_sequence
        )
    }
}

impl Error for MutationLogError {}

#[derive(Debug)]
pub enum GraphMutationError<E> {
    Mutation(E),
    Log(MutationLogError),
}

impl<E: fmt::Display> fmt::Display for GraphMutationError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mutation(error) => write!(formatter, "graph mutation failed: {error}"),
            Self::Log(error) => write!(formatter, "graph mutation was not recorded: {error}"),
        }
    }
}

impl<E: Error + 'static> Error for GraphMutationError<E> {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationLogSnapshot {
    /// False means this process never observed a mutation boundary for the
    /// session. It must not be interpreted as a proven zero-mutation run.
    pub tracked: bool,
    pub deltas: Vec<GraphMutationDelta>,
}

fn ensure_mutation_tracking(session_id: &str) {
    mutation_logs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(session_id.to_string())
        .or_default();
}

/// Append one structural change to the session's in-memory mutation log.
/// Returns `None` for a true no-op.
pub fn record_graph_change(
    session_id: &str,
    mutation_type: GraphMutationType,
    before: &WorkGraph,
    after: &WorkGraph,
    source_refs: Vec<String>,
) -> Result<Option<GraphMutationDelta>, MutationLogError> {
    let mut logs = mutation_logs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let log = logs.entry(session_id.to_string()).or_default();
    if before == after {
        return Ok(None);
    }
    if let Some(previous) = log.last() {
        if previous.after != *before {
            return Err(MutationLogError {
                session_id: session_id.to_string(),
                previous_sequence: previous.sequence,
            });
        }
    }
    let delta = GraphMutationDelta {
        sequence: log
            .last()
            .map(|previous| previous.sequence.saturating_add(1))
            .unwrap_or(1),
        observed_at: Utc::now(),
        mutation_type,
        before: before.clone(),
        after: after.clone(),
        source_refs,
    };
    log.push(delta.clone());
    Ok(Some(delta))
}

/// Run a graph mutation and record its exact before/after state if it changed.
/// Review expansion/remediation callers can use this wrapper without changing
/// the frozen review implementation.
pub fn mutate_and_record<T, E, F>(
    session_id: &str,
    graph: &mut WorkGraph,
    mutation_type: GraphMutationType,
    source_refs: Vec<String>,
    mutate: F,
) -> Result<(T, Option<GraphMutationDelta>), GraphMutationError<E>>
where
    F: FnOnce(&mut WorkGraph) -> Result<T, E>,
{
    ensure_mutation_tracking(session_id);
    let before = graph.clone();
    let value = match mutate(graph) {
        Ok(value) => value,
        Err(error) => {
            *graph = before;
            return Err(GraphMutationError::Mutation(error));
        }
    };
    mark_new_edges_runtime(&before, graph);
    let delta = match record_graph_change(session_id, mutation_type, &before, graph, source_refs) {
        Ok(delta) => delta,
        Err(error) => {
            *graph = before;
            return Err(GraphMutationError::Log(error));
        }
    };
    Ok((value, delta))
}

fn mark_new_edges_runtime(before: &WorkGraph, after: &mut WorkGraph) {
    let mut consumed = vec![false; before.edges.len()];
    for edge in &mut after.edges {
        let prior = before
            .edges
            .iter()
            .enumerate()
            .position(|(index, candidate)| {
                !consumed[index]
                    && candidate.source == edge.source
                    && candidate.target == edge.target
                    && candidate.kind == edge.kind
            });
        if let Some(index) = prior {
            consumed[index] = true;
        } else {
            edge.provenance = EdgeProvenance::Runtime;
        }
    }
}

/// Review-template boundary that guarantees the graph edit and its delta are
/// atomic from the caller's perspective while leaving the frozen producer
/// implementation unchanged.
pub fn instantiate_review_templates_and_record(
    session_id: &str,
    graph: &mut WorkGraph,
    templates: &[ReviewTemplate],
) -> Result<(Vec<ReviewExpansion>, Option<GraphMutationDelta>), GraphMutationError<ReviewGraphError>>
{
    let refs = templates
        .iter()
        .map(|template| format!("review-template:{}", template.id))
        .collect();
    mutate_and_record(
        session_id,
        graph,
        GraphMutationType::ReviewRoundAdded,
        refs,
        |graph| instantiate_review_templates(graph, templates),
    )
}

pub fn route_failed_verdict_and_record(
    session_id: &str,
    graph: &mut WorkGraph,
    template: &ReviewTemplate,
    expansion: &mut ReviewExpansion,
) -> Result<(ReviewRoundExpansion, Option<GraphMutationDelta>), GraphMutationError<ReviewGraphError>>
{
    let before_expansion = expansion.clone();
    let verdict = expansion
        .rounds
        .last()
        .map(|round| round.verdict_id.clone())
        .unwrap_or_else(|| expansion.target_id.clone());
    let result = mutate_and_record(
        session_id,
        graph,
        GraphMutationType::RemediationDetour,
        vec![format!("verdict:{verdict}")],
        |graph| {
            graph
                .nodes
                .iter_mut()
                .find(|node| node.id == verdict)
                .ok_or_else(|| ReviewGraphError::UnknownNode(verdict.clone()))?
                .status = NodeStatus::Failed;
            route_failed_verdict(graph, template, expansion)
        },
    );
    if result.is_err() {
        *expansion = before_expansion;
    }
    result
}

pub fn record_review_verdict_and_record(
    session_id: &str,
    graph: &mut WorkGraph,
    verdict_id: &str,
    verdict: ReviewVerdict,
) -> Result<Option<GraphMutationDelta>, GraphMutationError<ReviewGraphError>> {
    let (_, delta) = mutate_and_record(
        session_id,
        graph,
        GraphMutationType::ReviewVerdictRecorded,
        vec![format!("verdict:{verdict_id}")],
        |graph| {
            graph
                .nodes
                .iter_mut()
                .find(|node| node.id == verdict_id)
                .ok_or_else(|| ReviewGraphError::UnknownNode(verdict_id.to_string()))?
                .status = match verdict {
                ReviewVerdict::Passed => NodeStatus::Completed,
                ReviewVerdict::Failed => NodeStatus::Failed,
            };
            Ok(())
        },
    )?;
    Ok(delta)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdjudicationGraphError {
    Decision(AdjudicationError),
    UnknownReviewVerdict(TaskId),
    DuplicateRuntimeNode(TaskId),
}

impl fmt::Display for AdjudicationGraphError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decision(error) => write!(formatter, "review adjudication failed: {error}"),
            Self::UnknownReviewVerdict(id) => {
                write!(formatter, "review verdict node {id} does not exist")
            }
            Self::DuplicateRuntimeNode(id) => {
                write!(formatter, "runtime adjudication node {id} already exists")
            }
        }
    }
}

impl Error for AdjudicationGraphError {}

impl From<AdjudicationError> for AdjudicationGraphError {
    fn from(error: AdjudicationError) -> Self {
        Self::Decision(error)
    }
}

/// Record a contradictory source-verdict set and its separate adjudication.
/// Ordinary FAIL continues through `route_failed_verdict_and_record`; this path
/// deliberately emits a different mutation type and never creates remediation.
pub fn route_contradictory_verdicts_and_record(
    session_id: &str,
    graph: &mut WorkGraph,
    review_verdict_id: &str,
    declaration: &AdjudicationDeclaration,
    verdicts: &[SourceVerdict],
) -> Result<
    (AdjudicationRecord, Option<GraphMutationDelta>),
    GraphMutationError<AdjudicationGraphError>,
> {
    let mut source_refs = verdicts
        .iter()
        .map(|verdict| format!("source-verdict:{}", verdict.source_id))
        .collect::<Vec<_>>();
    source_refs.sort();
    mutate_and_record(
        session_id,
        graph,
        GraphMutationType::ContradictionAdjudicated,
        source_refs,
        |graph| {
            let record = adjudicate_contradiction(declaration, verdicts)?;
            let review_position = graph
                .nodes
                .iter()
                .position(|node| node.id == review_verdict_id)
                .ok_or_else(|| {
                    AdjudicationGraphError::UnknownReviewVerdict(review_verdict_id.to_string())
                })?;
            let mut known_ids = graph
                .nodes
                .iter()
                .map(|node| node.id.clone())
                .collect::<std::collections::BTreeSet<_>>();
            let source_nodes = record
                .source_verdicts
                .iter()
                .map(|verdict| {
                    (
                        verdict.clone(),
                        format!("{review_verdict_id}::source-verdict::{}", verdict.source_id),
                    )
                })
                .collect::<Vec<_>>();
            let adjudication_id = format!("{review_verdict_id}::adjudication");
            for (_, id) in &source_nodes {
                if !known_ids.insert(id.clone()) {
                    return Err(AdjudicationGraphError::DuplicateRuntimeNode(id.clone()));
                }
            }
            if !known_ids.insert(adjudication_id.clone()) {
                return Err(AdjudicationGraphError::DuplicateRuntimeNode(
                    adjudication_id.clone(),
                ));
            }

            // A contradiction is not a failed aggregate verdict. It pauses at
            // the explicit adjudication boundary instead of activating Prince
            // remediation.
            graph.nodes[review_position].status = NodeStatus::Blocked;
            for (verdict, id) in &source_nodes {
                let mut parameters = BTreeMap::new();
                parameters.insert("source_id".to_string(), verdict.source_id.clone());
                parameters.insert(
                    "verdict".to_string(),
                    serde_json::to_string(&verdict.verdict)
                        .expect("source verdict value is serializable"),
                );
                parameters.insert("rationale".to_string(), verdict.rationale.clone());
                let mut node = WorkNode::new(
                    id,
                    NodeKind::Review,
                    format!("{} source verdict", verdict.source_id),
                    NodeContract {
                        inputs: vec![format!("{}:evidence", verdict.source_id)],
                        outputs: vec![format!("{id}:verdict")],
                        acceptance: vec!["retain the source verdict unchanged".to_string()],
                    },
                    BindingRef::Role("evaluator".to_string()),
                    match verdict.verdict {
                        SourceVerdictValue::Pass => NodeStatus::Completed,
                        SourceVerdictValue::Fail => NodeStatus::Failed,
                    },
                );
                node.expansion = Some(super::schema::CompositeExpansion {
                    template: "source-review-verdict".to_string(),
                    parameters,
                });
                graph.nodes.push(node);
            }

            let mut parameters = BTreeMap::new();
            parameters.insert(
                "policy".to_string(),
                serde_json::to_string(&record.policy).expect("adjudication policy is serializable"),
            );
            parameters.insert(
                "adjudicator".to_string(),
                serde_json::to_string(&record.adjudicator)
                    .expect("declared adjudicator is serializable"),
            );
            parameters.insert(
                "resolution".to_string(),
                serde_json::to_string(&record.resolution)
                    .expect("adjudication resolution is serializable"),
            );
            parameters.insert(
                "source_verdicts".to_string(),
                serde_json::to_string(&record.source_verdicts)
                    .expect("source verdict records are serializable"),
            );
            let adjudication_status = match &record.resolution {
                AdjudicationResolution::ConsensusPass | AdjudicationResolution::Findings { .. } => {
                    NodeStatus::Completed
                }
                AdjudicationResolution::ConsensusFail => NodeStatus::Failed,
                AdjudicationResolution::ConsensusUnresolved { .. }
                | AdjudicationResolution::Escalated { .. }
                | AdjudicationResolution::HumanGate => NodeStatus::Blocked,
            };
            let mut adjudication_node = WorkNode::new(
                &adjudication_id,
                NodeKind::Join,
                format!("Adjudication for {review_verdict_id}"),
                NodeContract {
                    inputs: source_nodes
                        .iter()
                        .map(|(_, id)| format!("{id}:verdict"))
                        .collect(),
                    outputs: vec![format!("{adjudication_id}:resolution")],
                    acceptance: vec![
                        "apply the declared policy without arrival-order bias".to_string()
                    ],
                },
                BindingRef::Role(record.adjudicator.role_id.clone()),
                adjudication_status,
            );
            adjudication_node.expansion = Some(super::schema::CompositeExpansion {
                template: "review-adjudication".to_string(),
                parameters,
            });
            graph.nodes.push(adjudication_node);
            for (_, source_id) in &source_nodes {
                graph.edges.push(
                    WorkEdge::new(
                        source_id,
                        &adjudication_id,
                        EdgeKind::Informs,
                        EdgeProvenance::Runtime,
                    )
                    .with_rationale(
                        "the adjudication retains this source verdict as independent evidence",
                    ),
                );
            }
            Ok(record)
        },
    )
}

pub fn instantiate_checkpoint_wave_and_record(
    session_id: &str,
    graph: &mut WorkGraph,
    wave: &CheckpointWave,
) -> Result<(Option<TaskId>, Option<GraphMutationDelta>), GraphMutationError<ReviewGraphError>> {
    mutate_and_record(
        session_id,
        graph,
        GraphMutationType::CheckpointInserted,
        vec![format!("checkpoint-wave:{}", wave.id)],
        |graph| instantiate_checkpoint_wave(graph, wave),
    )
}

/// Snapshot the append-only log. The archive path deliberately does not drain
/// it, so repeated terminal calls are safe and observe the same history.
pub fn mutation_log(session_id: &str) -> Vec<GraphMutationDelta> {
    mutation_log_snapshot(session_id).deltas
}

pub fn mutation_log_snapshot(session_id: &str) -> MutationLogSnapshot {
    mutation_logs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(session_id)
        .map(|deltas| MutationLogSnapshot {
            tracked: true,
            deltas: deltas.clone(),
        })
        .unwrap_or_else(|| MutationLogSnapshot {
            tracked: false,
            deltas: Vec::new(),
        })
}

/// Reconstruct every structural graph state from the delta chain. The final
/// graph is used as an integrity check, not as a substitute for a missing delta.
pub fn reconstruct_structural_history(
    final_runtime_graph: &WorkGraph,
    deltas: &[GraphMutationDelta],
) -> Result<Vec<WorkGraph>, String> {
    if deltas.is_empty() {
        return Ok(vec![structural_projection(final_runtime_graph)]);
    }

    if deltas[0].sequence != 1 {
        return Err("mutation delta sequence must begin at 1".to_string());
    }

    for pair in deltas.windows(2) {
        if pair[1].sequence != pair[0].sequence.saturating_add(1) {
            return Err("mutation delta sequence is not contiguous".to_string());
        }
        if pair[0].after != pair[1].before {
            return Err(format!(
                "mutation delta {} does not connect to delta {}",
                pair[0].sequence, pair[1].sequence
            ));
        }
    }

    let final_structural = structural_projection(final_runtime_graph);
    let last = deltas.last().expect("non-empty deltas have a last item");
    if !same_structural_state(&last.after, &final_structural) {
        return Err(format!(
            "final runtime graph does not match mutation delta {}",
            last.sequence
        ));
    }

    let mut history = Vec::with_capacity(deltas.len() + 1);
    history.push(deltas[0].before.clone());
    history.extend(deltas.iter().map(|delta| delta.after.clone()));
    Ok(history)
}

fn same_structural_state(left: &WorkGraph, right: &WorkGraph) -> bool {
    if left.nodes.len() != right.nodes.len() || left.edges != right.edges {
        return false;
    }
    let left_nodes: BTreeMap<_, _> = left
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let right_nodes: BTreeMap<_, _> = right
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    left_nodes.len() == left.nodes.len()
        && right_nodes.len() == right.nodes.len()
        && left_nodes.iter().all(|(node_id, left_node)| {
            right_nodes.get(node_id).is_some_and(|right_node| {
                left_node.kind == right_node.kind
                    && left_node.title == right_node.title
                    && left_node.contract == right_node.contract
                    && left_node.binding == right_node.binding
                    && left_node.expansion == right_node.expansion
            })
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeObservationKind {
    Claim,
    ClaimFailed,
    Spawn,
    Retry,
    Stop,
    Completion,
    Failure,
    Finalization,
    Artifact,
    JournalStep,
    LedgerEffect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeOutcomeStatus {
    Running,
    Completed,
    Failed,
    Interrupted,
    Unknown,
    Skipped,
    Finalized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionEvidenceClass {
    Observed,
    Inferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Passed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeEffect {
    pub kind: String,
    pub reference: Option<String>,
    pub confirmed: bool,
    pub confidence: Confidence,
    pub source_ref: String,
}

/// Structured archive evidence for one task, agent, or journal step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeOutcome {
    pub subject_id: String,
    pub task_id: Option<TaskId>,
    #[serde(default)]
    pub agent_ids: Vec<String>,
    #[serde(default)]
    pub(crate) executed_as: Option<ExecutedAs>,
    pub status: RuntimeOutcomeStatus,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub attempt_count: usize,
    #[serde(default)]
    pub effects: Vec<RuntimeEffect>,
    #[serde(default)]
    pub source_refs: Vec<String>,
    #[serde(default)]
    pub completion_evidence: Option<CompletionEvidenceClass>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeDerivation {
    pub runtime_graph: WorkGraph,
    pub outcomes: Vec<RuntimeOutcome>,
}

/// Replay immutable sources into an evidence graph. The function is pure: it
/// cannot append to events.jsonl, update SQLite, or persist graph state.
pub fn derive_runtime_graph(
    plan_graph: Option<&TaskGraph>,
    events: &[Event],
    journal: &[RunJournalEntry],
    ledger: &[LedgerEntry],
    deltas: &[GraphMutationDelta],
) -> RuntimeDerivation {
    derive_runtime_graph_with_principals(
        plan_graph,
        events,
        journal,
        ledger,
        deltas,
        &BTreeMap::new(),
    )
}

pub fn derive_runtime_graph_with_principals(
    plan_graph: Option<&TaskGraph>,
    events: &[Event],
    journal: &[RunJournalEntry],
    ledger: &[LedgerEntry],
    deltas: &[GraphMutationDelta],
    agent_principals: &BTreeMap<String, String>,
) -> RuntimeDerivation {
    derive_runtime_graph_with_completion_facts(
        plan_graph,
        events,
        journal,
        ledger,
        deltas,
        &[],
        agent_principals,
    )
}

pub fn derive_runtime_graph_with_completion_facts(
    plan_graph: Option<&TaskGraph>,
    events: &[Event],
    journal: &[RunJournalEntry],
    ledger: &[LedgerEntry],
    deltas: &[GraphMutationDelta],
    completion_facts: &[NodeCompletionFact],
    agent_principals: &BTreeMap<String, String>,
) -> RuntimeDerivation {
    let mut graph = plan_graph.cloned().unwrap_or_default();
    if plan_graph.is_none() {
        record_omission(
            &mut graph,
            WorkGraphOmissionReason::SourceUnreadable,
            "state/work-graph.json",
        );
    }

    for delta in deltas {
        graph = delta.after.clone();
    }

    let structural_nodes: BTreeMap<_, _> = graph
        .nodes
        .iter()
        .map(|node| (node.id.clone(), node.clone()))
        .collect();
    let structural_ids: std::collections::BTreeSet<_> = structural_nodes.keys().cloned().collect();
    let mut last_agent_observation = BTreeMap::<String, String>::new();
    let mut latest_agent_launch = BTreeMap::<String, DateTime<Utc>>::new();
    let mut current_task = BTreeMap::<String, TaskId>::new();
    let mut outcomes = BTreeMap::<String, RuntimeOutcome>::new();
    let declared_agents = completion_facts
        .iter()
        .map(|fact| fact.agent_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for delta in deltas {
        update_mutation_outcomes(&mut outcomes, delta);
    }

    let mut terminal_queue_failures = BTreeMap::new();
    for event in events {
        let kind = match observation_kind(event) {
            Some(kind) => kind,
            None => continue,
        };
        let observation_id = format!("{RUNTIME_OBSERVATION_PREFIX}event:{}", event.id);
        let agent_id = event.agent_id.clone().or_else(|| {
            event
                .payload
                .get("worker_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
        let task_id = event
            .payload
            .get("task_id")
            .and_then(|value| value.as_str())
            .map(str::to_string);
        if let Some(task_id) = task_id.as_ref() {
            if matches!(event.event_type, EventType::WorkerClaimed | EventType::WorkerReclaimed | EventType::WorkerFinalized) {
                terminal_queue_failures.remove(task_id);
                if event.event_type == EventType::WorkerFinalized && kind == RuntimeObservationKind::Failure {
                    terminal_queue_failures.insert(task_id.clone(), event.timestamp);
                }
            }
        }
        let status = observation_status(kind);

        graph.nodes.push(observation_node(
            &observation_id,
            kind,
            event.timestamp,
            status,
            agent_id.as_deref(),
        ));

        if let Some(agent_id) = agent_id.as_deref() {
            if let Some(previous) = last_agent_observation.get(agent_id) {
                graph.edges.push(
                    WorkEdge::new(
                        previous,
                        &observation_id,
                        EdgeKind::DependsOn,
                        EdgeProvenance::Runtime,
                    )
                    .with_rationale(format!("ordered runtime observations for agent {agent_id}")),
                );
            }
            last_agent_observation.insert(agent_id.to_string(), observation_id.clone());
        }

        match event.event_type {
            EventType::WorkerClaimed | EventType::WorkerClaimFailed => {
                let resolved = task_id
                    .as_ref()
                    .filter(|task_id| structural_ids.contains(*task_id));
                if let Some(task_id) = resolved {
                    graph.edges.push(
                        WorkEdge::new(
                            task_id,
                            &observation_id,
                            EdgeKind::Consumes,
                            EdgeProvenance::Runtime,
                        )
                        .with_rationale(format!(
                            "{} claimed planned task {task_id}",
                            agent_id.as_deref().unwrap_or("unknown worker")
                        )),
                    );
                    if matches!(event.event_type, EventType::WorkerClaimed) {
                        if let Some(agent_id) = agent_id.as_deref() {
                            current_task.insert(agent_id.to_string(), task_id.clone());
                        }
                    }
                } else {
                    record_omission(
                        &mut graph,
                        WorkGraphOmissionReason::ResolutionIncomplete,
                        &format!(
                            "claim:{}:{}",
                            agent_id.as_deref().unwrap_or("unknown"),
                            task_id.as_deref().unwrap_or("null-task-id")
                        ),
                    );
                    if let Some(agent_id) = agent_id.as_deref() {
                        current_task.remove(agent_id);
                    }
                }
            }
            EventType::WorkerReclaimed => {
                if let Some(task_id) = task_id
                    .as_ref()
                    .filter(|task_id| structural_ids.contains(*task_id))
                {
                    graph.edges.push(
                        WorkEdge::new(
                            task_id,
                            &observation_id,
                            EdgeKind::Informs,
                            EdgeProvenance::Runtime,
                        )
                        .with_rationale(format!(
                            "{} requeued planned task {task_id} for retry",
                            agent_id.as_deref().unwrap_or("unknown worker")
                        )),
                    );
                    if let Some(agent_id) = agent_id.as_deref() {
                        current_task.insert(agent_id.to_string(), task_id.clone());
                    }
                } else {
                    record_omission(
                        &mut graph,
                        WorkGraphOmissionReason::ResolutionIncomplete,
                        &format!(
                            "retry:{}:{}",
                            agent_id.as_deref().unwrap_or("unknown"),
                            task_id.as_deref().unwrap_or("null-task-id")
                        ),
                    );
                }
            }
            EventType::ArtifactUpdated => {
                if let Some(agent_id) = agent_id.as_deref() {
                    if let Some(task_id) = current_task.get(agent_id) {
                        graph.edges.push(
                            WorkEdge::new(
                                task_id,
                                &observation_id,
                                EdgeKind::Produces,
                                EdgeProvenance::Runtime,
                            )
                            .with_rationale("artifact observed after the task claim"),
                        );
                    }
                }
            }
            _ => {}
        }

        if let Some(agent_id) = agent_id {
            if kind == RuntimeObservationKind::Spawn {
                let latest = latest_agent_launch.entry(agent_id.clone()).or_insert(event.timestamp);
                *latest = (*latest).max(event.timestamp);
            }
            if kind == RuntimeObservationKind::Stop && latest_agent_launch.get(&agent_id)
                .is_some_and(|launched| *launched > event.timestamp) {
                // Resume can launch the same ID without a new queue claim. A late
                // stop from its prior generation remains history, not current state.
                continue;
            }
            let resolved_event_task = task_id
                .filter(|task_id| structural_ids.contains(task_id))
                .or_else(|| current_task.get(&agent_id).cloned());
            update_event_outcome(
                &mut outcomes,
                &agent_id,
                resolved_event_task.clone(),
                kind,
                event,
            );
            if kind == RuntimeObservationKind::Stop {
                // A principal can own lane nodes without queue claim events. Release
                // only work that was running; stopping never completes pending work.
                if let Some(binding) = completion_role_binding(&agent_id, agent_principals) {
                    for node in structural_nodes.values().filter(|node| node.binding == binding) {
                        if node.status == NodeStatus::Running || outcomes.get(&node.id)
                            .is_some_and(|outcome| outcome.status == RuntimeOutcomeStatus::Running) {
                            update_event_outcome(&mut outcomes, &agent_id, Some(node.id.clone()), kind, event);
                        }
                    }
                }
            }
            if kind == RuntimeObservationKind::Completion
                && event.event_type != EventType::WorkNodeCompleted
                && !declared_agents.contains(agent_id.as_str())
            {
                let resolved = update_lane_completion_outcomes(
                    &mut outcomes,
                    &structural_nodes,
                    agent_principals,
                    &agent_id,
                    resolved_event_task.as_deref(),
                    event,
                );
                match resolved {
                    LaneCompletionResolution::Resolved => {}
                    LaneCompletionResolution::BindingMissing => record_omission(
                        &mut graph,
                        WorkGraphOmissionReason::ResolutionIncomplete,
                        &format!("binding:{agent_id}"),
                    ),
                    LaneCompletionResolution::LaneMissing => record_omission(
                        &mut graph,
                        WorkGraphOmissionReason::CompletionUnresolved,
                        &format!("event:{}:agent:{agent_id}", event.id),
                    ),
                }
            }
        }
    }

    for fact in completion_facts {
        if structural_ids.contains(&fact.task_id) {
            update_declared_completion_outcome(&mut outcomes, fact);
        } else {
            record_omission(
                &mut graph,
                WorkGraphOmissionReason::CompletionUnresolved,
                &format!("{}:task:{}", fact.source_ref(), fact.task_id),
            );
        }
    }

    // Explicit declarations cannot upgrade a failed queue finalization in this attempt.
    for (task_id, failed_at) in terminal_queue_failures {
        if let Some(outcome) = outcomes.get_mut(&task_id) {
            // Same reopen fence as the event and declaration updates: a failure observed
            // before a later graph reopen must not clobber the reopened outcome.
            if outcome.started_at.is_some_and(|start| failed_at < start) {
                continue;
            }
            outcome.status = RuntimeOutcomeStatus::Failed;
            outcome.finished_at = Some(failed_at);
            outcome.completion_evidence = None;
        }
    }
    let journal_step_ids: std::collections::BTreeSet<_> =
        journal.iter().map(|entry| entry.step_id.as_str()).collect();
    for entry in journal {
        let node_id = format!("{RUNTIME_OBSERVATION_PREFIX}journal:{}", entry.step_id);
        graph.nodes.push(journal_node(&node_id, entry));
        let matched_effects: Vec<_> = ledger
            .iter()
            .filter(|effect| effect.step_id == entry.step_id)
            .map(|effect| {
                let effect_node_id = format!(
                    "{RUNTIME_OBSERVATION_PREFIX}ledger:{}:{}",
                    effect.step_id, effect.effect_kind
                );
                graph.nodes.push(ledger_node(&effect_node_id, effect));
                graph.edges.push(
                    WorkEdge::new(
                        &node_id,
                        effect_node_id,
                        EdgeKind::Produces,
                        EdgeProvenance::Runtime,
                    )
                    .with_rationale("journaled step produced this recorded side effect"),
                );
                runtime_effect(effect)
            })
            .collect();
        outcomes.insert(
            node_id.clone(),
            RuntimeOutcome {
                subject_id: node_id,
                task_id: None,
                agent_ids: if entry.kind == StepKind::GitCommit {
                    entry.detail.clone().into_iter().collect()
                } else {
                    Vec::new()
                },
                executed_as: None,
                status: journal_outcome_status(entry.status),
                started_at: Some(entry.started_at),
                finished_at: entry.finished_at,
                attempt_count: 1,
                effects: matched_effects,
                source_refs: vec![format!("journal:step:{}", entry.step_id)],
                completion_evidence: None,
            },
        );
    }
    for effect in ledger
        .iter()
        .filter(|effect| !journal_step_ids.contains(effect.step_id.as_str()))
    {
        let effect_node_id = format!(
            "{RUNTIME_OBSERVATION_PREFIX}ledger:{}:{}",
            effect.step_id, effect.effect_kind
        );
        graph.nodes.push(ledger_node(&effect_node_id, effect));
        record_omission(
            &mut graph,
            WorkGraphOmissionReason::ResolutionIncomplete,
            &format!("orphan-ledger-step:{}", effect.step_id),
        );
        outcomes.insert(
            effect_node_id.clone(),
            RuntimeOutcome {
                subject_id: effect_node_id,
                task_id: None,
                agent_ids: Vec::new(),
                executed_as: None,
                status: if effect.confirmed {
                    RuntimeOutcomeStatus::Completed
                } else {
                    RuntimeOutcomeStatus::Unknown
                },
                started_at: Some(effect.recorded_at),
                finished_at: Some(effect.recorded_at),
                attempt_count: 1,
                effects: vec![runtime_effect(effect)],
                source_refs: vec![format!("ledger:step:{}", effect.step_id)],
                completion_evidence: None,
            },
        );
    }

    project_outcome_statuses(&mut graph, &outcomes, &structural_ids);

    RuntimeDerivation {
        runtime_graph: graph,
        outcomes: outcomes.into_values().collect(),
    }
}

/// Remove execution-observation nodes and their incident edges, leaving only
/// the graph structure used for plan-vs-actual divergence and mutation replay.
pub fn structural_projection(graph: &WorkGraph) -> WorkGraph {
    let nodes: Vec<_> = graph
        .nodes
        .iter()
        .filter(|node| !is_runtime_observation_node(node))
        .cloned()
        .collect();
    let ids: std::collections::BTreeSet<_> = nodes.iter().map(|node| node.id.as_str()).collect();
    let edges = graph
        .edges
        .iter()
        .filter(|edge| ids.contains(edge.source.as_str()) && ids.contains(edge.target.as_str()))
        .cloned()
        .collect();
    WorkGraph {
        nodes,
        edges,
        omissions: graph.omissions.clone(),
    }
}

fn is_runtime_observation_node(node: &WorkNode) -> bool {
    node.id.starts_with(RUNTIME_OBSERVATION_PREFIX)
        && matches!(
            &node.binding,
            BindingRef::Role(role)
                if role == "runtime_observer" || role == "run_journal" || role == "run_ledger"
        )
}

pub fn record_omission(graph: &mut WorkGraph, reason: WorkGraphOmissionReason, example: &str) {
    let omission = if let Some(existing) = graph
        .omissions
        .iter_mut()
        .find(|omission| omission.reason == reason)
    {
        existing
    } else {
        graph
            .omissions
            .push(WorkGraphOmission::new(reason, 0, Vec::new()));
        graph
            .omissions
            .last_mut()
            .expect("an omission was just appended")
    };
    omission.count = omission.count.saturating_add(1);
    if omission.examples.len() < MAX_OMISSION_EXAMPLES
        && !omission.examples.iter().any(|seen| seen == example)
    {
        omission.examples.push(example.to_string());
    }
}

fn observation_kind(event: &Event) -> Option<RuntimeObservationKind> {
    match event.event_type {
        EventType::WorkerClaimed => Some(RuntimeObservationKind::Claim),
        EventType::WorkerClaimFailed => Some(RuntimeObservationKind::ClaimFailed),
        EventType::AgentLaunched => Some(RuntimeObservationKind::Spawn),
        EventType::WorkerReclaimed => Some(RuntimeObservationKind::Retry),
        EventType::AgentCompleted => Some(RuntimeObservationKind::Completion),
        EventType::AgentStopped => Some(RuntimeObservationKind::Stop),
        EventType::AgentFailed => Some(RuntimeObservationKind::Failure),
        EventType::WorkerFinalized if event.payload.get("outcome")
            .is_some_and(|outcome| outcome.as_str() != Some("completed")) => {
                Some(RuntimeObservationKind::Failure)
            }
        EventType::WorkerFinalized => Some(RuntimeObservationKind::Finalization),
        EventType::WorkNodeCompleted => Some(RuntimeObservationKind::Completion),
        EventType::ArtifactUpdated => Some(RuntimeObservationKind::Artifact),
        _ => None,
    }
}

fn observation_status(kind: RuntimeObservationKind) -> NodeStatus {
    match kind {
        RuntimeObservationKind::Claim
        | RuntimeObservationKind::Spawn
        | RuntimeObservationKind::JournalStep => NodeStatus::Running,
        RuntimeObservationKind::ClaimFailed | RuntimeObservationKind::Failure => NodeStatus::Failed,
        RuntimeObservationKind::Retry => NodeStatus::Ready,
        RuntimeObservationKind::Stop => NodeStatus::Cancelled,
        RuntimeObservationKind::Completion
        | RuntimeObservationKind::Finalization
        | RuntimeObservationKind::Artifact
        | RuntimeObservationKind::LedgerEffect => NodeStatus::Completed,
    }
}

fn observation_node(
    id: &str,
    kind: RuntimeObservationKind,
    timestamp: DateTime<Utc>,
    status: NodeStatus,
    agent_id: Option<&str>,
) -> WorkNode {
    WorkNode::new(
        id,
        NodeKind::Context,
        format!("Runtime {kind:?} at {timestamp}"),
        NodeContract {
            inputs: agent_id.into_iter().map(str::to_string).collect(),
            outputs: vec![format!("{id}:observed")],
            acceptance: vec!["observation exists in the immutable event log".to_string()],
        },
        BindingRef::Role("runtime_observer".to_string()),
        status,
    )
}

fn journal_node(id: &str, entry: &RunJournalEntry) -> WorkNode {
    WorkNode::new(
        id,
        NodeKind::Context,
        format!("Journaled {:?} step", entry.kind),
        NodeContract {
            inputs: entry.detail.clone().into_iter().collect(),
            outputs: vec![format!("{id}:status={}", entry.status.as_tag())],
            acceptance: vec!["step exists in the run journal".to_string()],
        },
        BindingRef::Role("run_journal".to_string()),
        match entry.status {
            StepStatus::Started => NodeStatus::Running,
            StepStatus::Completed | StepStatus::Skipped => NodeStatus::Completed,
            StepStatus::Failed => NodeStatus::Failed,
            StepStatus::Interrupted | StepStatus::Unknown => NodeStatus::Blocked,
        },
    )
}

fn ledger_node(id: &str, entry: &LedgerEntry) -> WorkNode {
    WorkNode::new(
        id,
        NodeKind::Context,
        format!("Ledger effect {}", entry.effect_kind),
        NodeContract {
            inputs: vec![entry.step_id.clone()],
            outputs: entry.effect_ref.clone().into_iter().collect(),
            acceptance: vec![format!("confirmed={}", entry.confirmed)],
        },
        BindingRef::Role("run_ledger".to_string()),
        if entry.confirmed {
            NodeStatus::Completed
        } else {
            NodeStatus::Blocked
        },
    )
}

fn runtime_effect(entry: &LedgerEntry) -> RuntimeEffect {
    RuntimeEffect {
        kind: entry.effect_kind.clone(),
        reference: entry.effect_ref.clone(),
        confirmed: entry.confirmed,
        confidence: entry.confidence,
        source_ref: format!("ledger:step:{}", entry.step_id),
    }
}

fn journal_outcome_status(status: StepStatus) -> RuntimeOutcomeStatus {
    match status {
        StepStatus::Started => RuntimeOutcomeStatus::Running,
        StepStatus::Completed => RuntimeOutcomeStatus::Completed,
        StepStatus::Failed => RuntimeOutcomeStatus::Failed,
        StepStatus::Interrupted => RuntimeOutcomeStatus::Interrupted,
        StepStatus::Unknown => RuntimeOutcomeStatus::Unknown,
        StepStatus::Skipped => RuntimeOutcomeStatus::Skipped,
    }
}

fn record_first_finish(outcome: &mut RuntimeOutcome, at: DateTime<Utc>) {
    outcome.finished_at = Some(if matches!(outcome.status,
        RuntimeOutcomeStatus::Completed | RuntimeOutcomeStatus::Finalized) {
        outcome.finished_at.map_or(at, |first| first.min(at))
    } else { at });
}

fn update_mutation_outcomes(
    outcomes: &mut BTreeMap<String, RuntimeOutcome>,
    delta: &GraphMutationDelta,
) {
    for node in &delta.after.nodes {
        let prior_status = delta
            .before
            .nodes
            .iter()
            .find(|prior| prior.id == node.id)
            .map(|prior| prior.status);
        if prior_status.is_none() || prior_status == Some(node.status) {
            continue;
        }
        let task_id = node
            .expansion
            .as_ref()
            .and_then(|expansion| expansion.parameters.get("target"))
            .cloned()
            .or_else(|| (node.kind == NodeKind::Task).then(|| node.id.clone()));
        let status = match node.status {
            NodeStatus::Running => RuntimeOutcomeStatus::Running,
            NodeStatus::Completed => RuntimeOutcomeStatus::Completed,
            NodeStatus::Failed => RuntimeOutcomeStatus::Failed,
            NodeStatus::Cancelled => RuntimeOutcomeStatus::Interrupted,
            NodeStatus::Pending | NodeStatus::Ready | NodeStatus::Blocked => {
                RuntimeOutcomeStatus::Unknown
            }
        };
        let outcome = outcomes
            .entry(node.id.clone())
            .or_insert_with(|| RuntimeOutcome {
                subject_id: node.id.clone(),
                task_id,
                agent_ids: Vec::new(),
                executed_as: None,
                status,
                started_at: None,
                finished_at: None,
                attempt_count: 1,
                effects: Vec::new(),
                source_refs: Vec::new(),
                completion_evidence: None,
            });
        let reopened = matches!(prior_status,
            Some(NodeStatus::Completed | NodeStatus::Failed | NodeStatus::Cancelled))
            && !matches!(node.status, NodeStatus::Completed | NodeStatus::Failed | NodeStatus::Cancelled);
        if reopened {
            outcome.started_at = Some(delta.observed_at);
            outcome.finished_at = None;
            outcome.completion_evidence = None;
            outcome.executed_as = None;
        } else if status == RuntimeOutcomeStatus::Running {
            outcome.started_at.get_or_insert(delta.observed_at);
        } else if status == RuntimeOutcomeStatus::Completed {
            record_first_finish(outcome, delta.observed_at);
        } else if matches!(status, RuntimeOutcomeStatus::Failed | RuntimeOutcomeStatus::Interrupted) {
            outcome.finished_at = Some(delta.observed_at);
        }
        outcome.status = status;
        outcome
            .source_refs
            .push(format!("mutation:delta:{}", delta.sequence));
        outcome
            .source_refs
            .extend(delta.source_refs.iter().cloned());
    }
}

fn update_event_outcome(
    outcomes: &mut BTreeMap<String, RuntimeOutcome>,
    agent_id: &str,
    task_id: Option<TaskId>,
    kind: RuntimeObservationKind,
    event: &Event,
) {
    let subject_id = task_id
        .clone()
        .unwrap_or_else(|| format!("agent:{agent_id}"));
    let outcome = outcomes
        .entry(subject_id.clone())
        .or_insert_with(|| RuntimeOutcome {
            subject_id,
            task_id: task_id.clone(),
            agent_ids: vec![agent_id.to_string()],
            executed_as: None,
            status: RuntimeOutcomeStatus::Running,
            started_at: matches!(
                kind,
                RuntimeObservationKind::Claim
                    | RuntimeObservationKind::ClaimFailed
                    | RuntimeObservationKind::Spawn
                    | RuntimeObservationKind::Retry
            )
            .then_some(event.timestamp),
            finished_at: None,
            attempt_count: 0,
            effects: Vec::new(),
            source_refs: Vec::new(),
            completion_evidence: None,
        });
    if !outcome.agent_ids.iter().any(|known| known == agent_id) {
        outcome.agent_ids.push(agent_id.to_string());
    }
    if outcome.task_id.is_none() {
        outcome.task_id = task_id;
    }
    outcome.source_refs.push(format!("event:{}", event.id));
    if outcome.started_at.is_some_and(|start| event.timestamp < start) {
        if matches!(kind, RuntimeObservationKind::Claim | RuntimeObservationKind::ClaimFailed | RuntimeObservationKind::Retry) {
            outcome.attempt_count = outcome.attempt_count.saturating_add(1);
        }
        return;
    }
    if event.event_type == EventType::WorkNodeCompleted && outcome.executed_as.is_none() {
        outcome.executed_as = event
            .payload
            .get("executed_as")
            .and_then(|value| serde_json::from_value(value.clone()).ok());
    }
    if matches!(
        kind,
        RuntimeObservationKind::Completion | RuntimeObservationKind::Finalization
    ) {
        merge_completion_evidence(outcome, CompletionEvidenceClass::Observed);
    }
    match kind {
        RuntimeObservationKind::Claim => {
            outcome.attempt_count = outcome.attempt_count.saturating_add(1);
            outcome.started_at = Some(event.timestamp);
            outcome.finished_at = None;
            outcome.completion_evidence = None;
            outcome.executed_as = None;
            outcome.status = RuntimeOutcomeStatus::Running;
        }
        RuntimeObservationKind::ClaimFailed => {
            outcome.attempt_count = outcome.attempt_count.saturating_add(1);
            outcome.status = RuntimeOutcomeStatus::Failed;
            outcome.finished_at = Some(event.timestamp);
        }
        RuntimeObservationKind::Spawn => {
            outcome.started_at.get_or_insert(event.timestamp);
        }
        RuntimeObservationKind::Retry => {
            outcome.attempt_count = outcome.attempt_count.saturating_add(1);
            outcome.started_at = Some(event.timestamp);
            outcome.finished_at = None;
            outcome.completion_evidence = None;
            outcome.executed_as = None;
            outcome.status = RuntimeOutcomeStatus::Running;
        }
        RuntimeObservationKind::Stop => {
            // Stopping a finished process does not revoke earned completion facts.
            if !matches!(outcome.status, RuntimeOutcomeStatus::Completed | RuntimeOutcomeStatus::Finalized) {
                outcome.status = RuntimeOutcomeStatus::Interrupted;
                outcome.finished_at = Some(event.timestamp);
            }
        }
        RuntimeObservationKind::Completion => {
            record_first_finish(outcome, event.timestamp);
            outcome.status = RuntimeOutcomeStatus::Completed;
        }
        RuntimeObservationKind::Failure => {
            outcome.status = RuntimeOutcomeStatus::Failed;
            outcome.finished_at = Some(event.timestamp);
        }
        RuntimeObservationKind::Finalization => {
            record_first_finish(outcome, event.timestamp);
            outcome.status = RuntimeOutcomeStatus::Finalized;
        }
        RuntimeObservationKind::Artifact => {
            outcome.effects.push(RuntimeEffect {
                kind: "artifact".to_string(),
                reference: event
                    .payload
                    .get("path")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                confirmed: true,
                confidence: Confidence::High,
                source_ref: format!("event:{}", event.id),
            });
        }
        RuntimeObservationKind::JournalStep | RuntimeObservationKind::LedgerEffect => {}
    }
}

fn update_lane_completion_outcomes(
    outcomes: &mut BTreeMap<String, RuntimeOutcome>,
    structural_nodes: &BTreeMap<TaskId, WorkNode>,
    agent_principals: &BTreeMap<String, String>,
    agent_id: &str,
    anchor_task_id: Option<&str>,
    event: &Event,
) -> LaneCompletionResolution {
    let binding = if let Some(binding) = anchor_task_id
        .and_then(|task_id| structural_nodes.get(task_id))
        .map(|node| node.binding.clone())
    {
        binding
    } else if let Some(binding) = completion_role_binding(agent_id, agent_principals) {
        binding
    } else {
        return LaneCompletionResolution::BindingMissing;
    };

    let source_ref = format!("event:{}", event.id);
    let mut matched = false;
    for node in structural_nodes.values().filter(|node| {
        node.binding == binding && matches!(node.kind, NodeKind::Task | NodeKind::Review)
    }) {
        matched = true;
        let outcome = outcomes
            .entry(node.id.clone())
            .or_insert_with(|| RuntimeOutcome {
                subject_id: node.id.clone(),
                task_id: Some(node.id.clone()),
                agent_ids: Vec::new(),
                executed_as: None,
                status: RuntimeOutcomeStatus::Completed,
                started_at: None,
                finished_at: Some(event.timestamp),
                attempt_count: 1,
                effects: Vec::new(),
                source_refs: Vec::new(),
                completion_evidence: None,
            });
        if !outcome.source_refs.iter().any(|known| known == &source_ref) {
            outcome.source_refs.push(source_ref.clone());
        }
        if outcome.started_at.is_some_and(|start| event.timestamp < start) {
            continue;
        }
        merge_completion_evidence(
            outcome,
            if anchor_task_id == Some(node.id.as_str()) {
                CompletionEvidenceClass::Observed
            } else {
                CompletionEvidenceClass::Inferred
            },
        );
        if !outcome.agent_ids.iter().any(|known| known == agent_id) {
            outcome.agent_ids.push(agent_id.to_string());
        }
        outcome.task_id.get_or_insert_with(|| node.id.clone());
        record_first_finish(outcome, event.timestamp);
        if outcome.status != RuntimeOutcomeStatus::Finalized {
            outcome.status = RuntimeOutcomeStatus::Completed;
        }
        if outcome.attempt_count == 0 {
            outcome.attempt_count = 1;
        }
    }
    if matched {
        LaneCompletionResolution::Resolved
    } else {
        LaneCompletionResolution::LaneMissing
    }
}

fn update_declared_completion_outcome(
    outcomes: &mut BTreeMap<String, RuntimeOutcome>,
    fact: &NodeCompletionFact,
) {
    let outcome = outcomes
        .entry(fact.task_id.clone())
        .or_insert_with(|| RuntimeOutcome {
            subject_id: fact.task_id.clone(),
            task_id: Some(fact.task_id.clone()),
            agent_ids: Vec::new(),
            executed_as: None,
            status: RuntimeOutcomeStatus::Completed,
            started_at: None,
            finished_at: Some(fact.completed_at),
            attempt_count: 1,
            effects: Vec::new(),
            source_refs: Vec::new(),
            completion_evidence: None,
        });
    let source_ref = fact.source_ref();
    if !outcome.source_refs.iter().any(|known| known == &source_ref) {
        outcome.source_refs.push(source_ref);
    }
    if outcome.started_at.is_some_and(|start| fact.completed_at < start) {
        return;
    }
    outcome.task_id = Some(fact.task_id.clone());
    if !outcome
        .agent_ids
        .iter()
        .any(|agent| agent == &fact.agent_id)
    {
        outcome.agent_ids.push(fact.agent_id.clone());
    }
    if fact.executed_as.is_some() && (!fact.confirmation || outcome.executed_as.is_none()) {
        outcome.executed_as = fact.executed_as.clone();
    }
    record_first_finish(outcome, fact.completed_at);
    outcome.status = RuntimeOutcomeStatus::Completed;
    if outcome.attempt_count == 0 {
        outcome.attempt_count = 1;
    }
    merge_completion_evidence(outcome, CompletionEvidenceClass::Observed);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneCompletionResolution {
    Resolved,
    BindingMissing,
    LaneMissing,
}

fn merge_completion_evidence(outcome: &mut RuntimeOutcome, candidate: CompletionEvidenceClass) {
    let current = outcome.completion_evidence;
    if current == Some(CompletionEvidenceClass::Observed) || current == Some(candidate) {
        return;
    }
    outcome.completion_evidence = Some(candidate);
}

fn completion_role_binding(
    agent_id: &str,
    agent_principals: &BTreeMap<String, String>,
) -> Option<BindingRef> {
    agent_principals
        .get(agent_id)
        .cloned()
        .map(BindingRef::Role)
}

fn project_outcome_statuses(
    graph: &mut WorkGraph,
    outcomes: &BTreeMap<String, RuntimeOutcome>,
    structural_ids: &std::collections::BTreeSet<TaskId>,
) {
    for node in &mut graph.nodes {
        if !structural_ids.contains(&node.id) {
            continue;
        }
        let Some(outcome) = outcomes.get(&node.id) else {
            continue;
        };
        node.status = match outcome.status {
            RuntimeOutcomeStatus::Running => NodeStatus::Running,
            RuntimeOutcomeStatus::Completed | RuntimeOutcomeStatus::Finalized => {
                NodeStatus::Completed
            }
            RuntimeOutcomeStatus::Failed => NodeStatus::Failed,
            RuntimeOutcomeStatus::Interrupted | RuntimeOutcomeStatus::Skipped => {
                NodeStatus::Cancelled
            }
            RuntimeOutcomeStatus::Unknown => continue,
        };
    }
}

#[cfg(test)]
mod first_finish_tests {
    use super::*;
    use crate::domain::event::Severity;
    use crate::orchestrator::work_graph::completion_ledger::{
        append_node_completion_facts, read_node_completion_facts, NodeCompletionProvenance,
    };

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + seconds, 0).unwrap()
    }

    fn graph(status: NodeStatus) -> TaskGraph {
        TaskGraph::new(vec![WorkNode::new("T1", NodeKind::Task, "Fixture work",
            NodeContract::default(), BindingRef::Role("backend".into()), status)], vec![])
    }

    fn fact(seconds: i64, confirmation: bool) -> NodeCompletionFact {
        let mut fact = NodeCompletionFact::new("T1", "s-worker-1", NodeCompletionProvenance::Heartbeat)
            .with_confirmation(confirmation);
        fact.completed_at = at(seconds);
        fact
    }

    fn event(kind: EventType, seconds: i64) -> Event {
        Event { id: format!("fixture-{seconds}"), session_id: "s".into(), cell_id: None,
            agent_id: Some("s-worker-1".into()), event_type: kind, timestamp: at(seconds),
            payload: serde_json::json!({"task_id":"T1"}), severity: Severity::Info }
    }

    fn project(events: &[Event], deltas: &[GraphMutationDelta], facts: &[NodeCompletionFact]) -> RuntimeDerivation {
        derive_runtime_graph_with_completion_facts(Some(&graph(NodeStatus::Ready)), events,
            &[], &[], deltas, facts, &BTreeMap::new())
    }

    fn task(result: &RuntimeDerivation) -> &RuntimeOutcome {
        result.outcomes.iter().find(|outcome| outcome.subject_id == "T1").unwrap()
    }

    #[test]
    fn first_finish_worker_time_survives_queen_confirmation_and_all_rows_remain() {
        let directory = tempfile::tempdir().unwrap();
        let facts = vec![fact(1, false), fact(25, true)];
        append_node_completion_facts(directory.path(), &facts).unwrap();
        let stored = read_node_completion_facts(directory.path()).unwrap();
        assert_eq!(stored, facts);
        let result = project(&[event(EventType::WorkerClaimed, 0)], &[], &stored);
        assert_eq!(task(&result).finished_at, Some(at(1)), "G32 keeps the worker's first finish");
        for fact in &facts { assert!(task(&result).source_refs.contains(&fact.source_ref())); }
        assert!(stored[1].confirmation);
    }

    #[test]
    fn first_finish_is_earliest_valid_time_even_when_facts_are_out_of_order() {
        let result = project(&[event(EventType::WorkerClaimed, 0)], &[],
            &[fact(25, true), fact(1, false), fact(10, false)]);
        assert_eq!(task(&result).finished_at, Some(at(1)));
    }

    #[test]
    fn first_finish_fact_provenance_wins_over_event_and_later_confirmation() {
        let provenance = |provider: &str| serde_json::json!({"provider":provider, "tier":"high",
            "model":"fixture-model", "flags":[], "channel":"hive", "source":"node"});
        let mut completion = event(EventType::WorkNodeCompleted, 1);
        completion.payload["executed_as"] = provenance("event-provider");
        let first = fact(1, false).with_executed_as(serde_json::from_value(provenance("fact-provider")).unwrap());
        let later = fact(25, true).with_executed_as(serde_json::from_value(provenance("confirmation-provider")).unwrap());
        let result = project(&[event(EventType::WorkerClaimed, 0), completion], &[], &[first, later]);
        assert_eq!(task(&result).finished_at, Some(at(1)));
        assert_eq!(task(&result).executed_as.as_ref().unwrap().provider, "fact-provider");
    }

    fn reopened() -> GraphMutationDelta {
        GraphMutationDelta { sequence: 1, observed_at: at(30), mutation_type: GraphMutationType::Other,
            before: graph(NodeStatus::Completed), after: graph(NodeStatus::Ready), source_refs: vec!["fixture:qa-rerun".into()] }
    }

    #[test]
    fn exhaustion_before_a_reopen_does_not_fail_the_reopened_node() {
        let exhausted = |seconds| {
            let mut finalized = event(EventType::WorkerFinalized, seconds);
            finalized.payload["outcome"] = serde_json::json!("exhausted");
            finalized
        };
        let reopen = GraphMutationDelta { before: graph(NodeStatus::Failed), ..reopened() };
        let result = project(&[event(EventType::WorkerClaimed, 0), exhausted(1)], &[reopen.clone()], &[]);
        assert_ne!(task(&result).status, RuntimeOutcomeStatus::Failed);
        assert_eq!(task(&result).finished_at, None);
        // Control: exhaustion after the reopen still fails the node.
        let result = project(&[event(EventType::WorkerClaimed, 0), exhausted(40)], &[reopen], &[]);
        assert_eq!(task(&result).status, RuntimeOutcomeStatus::Failed);
        assert_eq!(task(&result).finished_at, Some(at(40)));
    }

    #[test]
    fn first_finish_reopened_node_takes_the_new_finish_and_keeps_old_audit() {
        let facts = vec![fact(1, false), fact(40, false), fact(60, true)];
        let result = project(&[event(EventType::WorkerClaimed, 0)], &[reopened()], &facts);
        assert_eq!(task(&result).started_at, Some(at(30)));
        assert_eq!(task(&result).finished_at, Some(at(40)), "G32 uses the rerun's first finish");
        assert!(task(&result).source_refs.contains(&facts[0].source_ref()));
    }

    #[test]
    fn first_finish_old_rows_do_not_complete_a_reopened_node() {
        let result = project(&[event(EventType::WorkerClaimed, 0)], &[reopened()], &[fact(1, false)]);
        assert_eq!(task(&result).finished_at, None);
        assert_eq!(result.runtime_graph.nodes.iter().find(|node| node.id == "T1").unwrap().status, NodeStatus::Ready);
    }

    #[test]
    fn first_finish_new_claim_fences_old_facts_without_an_in_memory_delta() {
        let events = [event(EventType::WorkerClaimed, 0), event(EventType::WorkerReclaimed, 30),
            event(EventType::WorkerClaimed, 31)];
        let result = project(&events, &[], &[fact(1, false), fact(40, false), fact(60, true)]);
        assert_eq!(task(&result).started_at, Some(at(31)));
        assert_eq!(task(&result).finished_at, Some(at(40)));
    }

    #[test]
    fn first_finish_event_is_not_replaced_by_later_finalization() {
        let result = project(&[event(EventType::WorkerClaimed, 0), event(EventType::AgentCompleted, 1),
            event(EventType::WorkerFinalized, 25)], &[], &[]);
        assert_eq!(task(&result).finished_at, Some(at(1)));
    }

    #[test]
    fn first_finish_failure_does_not_invent_completion() {
        let result = project(&[event(EventType::WorkerClaimed, 0), event(EventType::AgentFailed, 1)], &[], &[]);
        assert_eq!(task(&result).status, RuntimeOutcomeStatus::Failed);
        assert_eq!(result.runtime_graph.nodes.iter().find(|node| node.id == "T1").unwrap().status, NodeStatus::Failed);
    }
}

#[cfg(test)]
mod knowledge_attachment_tests {
    use super::{
        compose_initial_work_graph, dedupe_graph_omissions,
        derive_knowledge_attachments_with_config, derive_plan_ready_knowledge_attachments,
    };
    use crate::actions::git::run_git_in_dir;
    use crate::orchestrator::work_graph::archetypes::{
        RepoShapeFacts, RepoShapeFactsProvider,
    };
    use crate::orchestrator::work_graph::codegraph::CODEGRAPH_MODULE_TEMPLATE;
    use crate::orchestrator::work_graph::context::{
        KnowledgeAttachmentConfig, NoTouchesResolver, TouchCoverageReport, TouchesResolver,
    };
    use crate::orchestrator::work_graph::schema::OmissionProducer;
    use crate::orchestrator::work_graph::{
        BindingRef, EdgeKind, NodeContract, NodeKind, NodeStatus, TaskGraph,
        WorkGraphOmission, WorkGraphOmissionReason, WorkNode,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    struct FixedResolver {
        coverage: TouchCoverageReport,
        candidates: Option<BTreeSet<String>>,
    }

    impl TouchesResolver for FixedResolver {
        fn resolve_touches(&self, _graph: &TaskGraph) -> Result<TouchCoverageReport, String> {
            Ok(self.coverage.clone())
        }

        fn knowledge_candidates(&self) -> Option<BTreeSet<String>> {
            self.candidates.clone()
        }
    }

    impl RepoShapeFactsProvider for FixedResolver {
        fn facts(&self, _project_path: &Path) -> Result<Option<RepoShapeFacts>, String> {
            Ok(None)
        }
    }

    #[test]
    fn compose_to_plan_ready_replaces_only_knowledge_provenance() {
        let root = knowledge_project();
        let resolver = FixedResolver {
            coverage: TouchCoverageReport {
                available: true,
                artifact_languages: BTreeSet::new(),
                touches: BTreeMap::new(),
                unresolved_task_ids: vec!["T1".to_string()],
            },
            candidates: Some(BTreeSet::new()),
        };
        let composed = compose_initial_work_graph(
            graph_with_undeclared_tasks(&["T1"]),
            root.path(),
            None,
            None,
            &BTreeMap::new(),
            &resolver,
        )
        .expect("compose graph");
        let mut graph = composed.graph;
        let stale_missing = graph
            .omissions
            .iter()
            .find(|omission| {
                omission.producer == Some(OmissionProducer::KnowledgeDerivation)
                    && omission.detail == WorkGraphOmissionReason::ResolutionIncomplete.detail()
                    && omission.examples == vec!["T1".to_string()]
            })
            .expect("compose missing-task omission");
        assert_eq!(stale_missing.count, 1);
        graph.nodes.extend(graph_with_undeclared_tasks(&["T2"]).nodes);

        let retained = WorkGraphOmission::new(
            WorkGraphOmissionReason::SourceUnreadable,
            1,
            vec!["plan.md: retained source omission".to_string()],
        );
        graph.omissions.push(retained.clone());
        let legacy = WorkGraphOmission::new(
            WorkGraphOmissionReason::SourceUnreadable,
            1,
            vec![".ai-docs/learnings.jsonl#L1: invalid JSON".to_string()],
        );
        graph.omissions.push(legacy.clone());

        derive_plan_ready_knowledge_attachments(
            &mut graph,
            root.path(),
            None,
            root.path(),
            &resolver,
            None,
        )
        .expect("plan-ready knowledge attachment");
        dedupe_graph_omissions(&mut graph);

        assert!(!graph.omissions.contains(&legacy));
        assert!(graph.omissions.contains(&retained));
        assert!(!graph.omissions.iter().any(|omission| {
            omission.detail == WorkGraphOmissionReason::ResolutionIncomplete.detail()
                && omission.examples == vec!["T1".to_string()]
        }));
        let undeclared: Vec<_> = graph
            .omissions
            .iter()
            .filter(|omission| omission.detail == "explicit task touch intent was not declared")
            .collect();
        assert_eq!(undeclared.len(), 1, "old count must be replaced");
        assert_eq!(undeclared[0].count, 2);

        let unavailable = FixedResolver {
            coverage: TouchCoverageReport::unavailable(),
            candidates: None,
        };
        let mut unavailable_graph = compose_initial_work_graph(
            graph_with_undeclared_tasks(&["T1"]),
            root.path(),
            None,
            None,
            &BTreeMap::new(),
            &unavailable,
        )
        .expect("compose unavailable resolver")
        .graph;
        assert_eq!(touches_resolver_count(&unavailable_graph), 1);
        derive_plan_ready_knowledge_attachments(
            &mut unavailable_graph,
            root.path(),
            None,
            root.path(),
            &unavailable,
            None,
        )
        .expect("plan-ready unavailable resolver");
        dedupe_graph_omissions(&mut unavailable_graph);
        assert_eq!(touches_resolver_count(&unavailable_graph), 1);
    }

    #[test]
    fn legacy_work_graph_omission_without_producer_deserializes() {
        let json = r#"{"nodes":[],"edges":[],"omissions":[{"reason":"source_unreadable","count":1,"detail":"source read failed","examples":["plan.md"]}]}"#;
        let graph: TaskGraph = serde_json::from_str(json).expect("old work-graph.json");
        assert_eq!(graph.omissions[0].producer, None);
        let roundtrip = serde_json::to_value(&graph).expect("serialize graph");
        assert!(roundtrip["omissions"][0].get("producer").is_none());
    }

    fn touches_resolver_count(graph: &TaskGraph) -> usize {
        graph
            .omissions
            .iter()
            .filter(|omission| {
                omission.reason == WorkGraphOmissionReason::CodegraphUnavailable
                    && omission.examples == vec!["touches-resolver".to_string()]
            })
            .count()
    }

    fn graph_with_undeclared_tasks(task_ids: &[&str]) -> TaskGraph {
        TaskGraph::new(
            task_ids
                .iter()
                .map(|task_id| {
                    WorkNode::new(
                        *task_id,
                        NodeKind::Task,
                        format!("Task {task_id}"),
                        NodeContract::default(),
                        BindingRef::Role("backend".to_string()),
                        NodeStatus::Ready,
                    )
                })
                .collect(),
            Vec::new(),
        )
    }

    #[test]
    fn production_file_inventory_fallback_attaches_and_fails_open() {
        let root = knowledge_project();
        fs::create_dir_all(root.path().join("src")).expect("source dir");
        fs::write(root.path().join("src/main.rs"), "fn main() {}\n").expect("source");
        let root_text = root.path().to_string_lossy().into_owned();
        run_git_in_dir(&["init"], &root_text).expect("git init");
        run_git_in_dir(&["add", "--", "src/main.rs"], &root_text).expect("git add");

        let mut graph = graph_with_declared_file();
        let report = derive_knowledge_attachments_with_config(
            &mut graph,
            root.path(),
            None,
            root.path(),
            &NoTouchesResolver,
            &TouchCoverageReport::unavailable(),
            None,
            enabled_config(),
        );
        assert!(report.touches_available);
        assert_eq!(report.knowledge_edge_count, 1);
        assert_eq!(
            graph
                .edges
                .iter()
                .filter(|edge| edge.kind == EdgeKind::Informs)
                .count(),
            1
        );
        assert_eq!(
            graph
                .edges
                .iter()
                .filter(|edge| edge.kind == EdgeKind::Touches)
                .count(),
            0
        );
        assert_eq!(
            graph
                .nodes
                .iter()
                .filter(|node| {
                    node.expansion.as_ref().is_some_and(|expansion| {
                        expansion.template == CODEGRAPH_MODULE_TEMPLATE
                    })
                })
                .count(),
            0
        );
        assert!(graph.edges.iter().any(|edge| edge
            .rationale
            .as_deref()
            .is_some_and(|value| value.contains("fallback"))));

        let outside_repo = knowledge_project();
        let mut fail_open_graph = graph_with_declared_file();
        let fail_open = derive_knowledge_attachments_with_config(
            &mut fail_open_graph,
            outside_repo.path(),
            None,
            outside_repo.path(),
            &NoTouchesResolver,
            &TouchCoverageReport::unavailable(),
            None,
            enabled_config(),
        );
        assert_eq!(fail_open.knowledge_edge_count, 0);
        let inventory_omission = fail_open_graph
            .omissions
            .iter()
            .find(|omission| {
                omission.reason == WorkGraphOmissionReason::ResolutionIncomplete
                    && omission.detail == "tracked file inventory was unavailable"
            })
            .expect("stable inventory omission");
        assert_eq!(inventory_omission.examples, vec!["git ls-files"]);
    }

    fn enabled_config() -> KnowledgeAttachmentConfig {
        KnowledgeAttachmentConfig {
            per_intent: true,
            contract_harvest: true,
            exact: true,
            unique_basename: true,
            path_suffix: true,
            parent_directory: true,
            ambiguous: false,
            resolution_omissions: true,
            inferred_scope: true,
            file_inventory_fallback: true,
        }
    }

    fn graph_with_declared_file() -> TaskGraph {
        TaskGraph::new(
            vec![WorkNode::new(
                "T1",
                NodeKind::Task,
                "Task T1",
                NodeContract {
                    inputs: vec!["file:src/main.rs".to_string()],
                    outputs: Vec::new(),
                    acceptance: Vec::new(),
                },
                BindingRef::Role("backend".to_string()),
                NodeStatus::Ready,
            )],
            Vec::new(),
        )
    }

    fn knowledge_project() -> TempDir {
        let root = TempDir::new().expect("project tempdir");
        let ai_docs = root.path().join(".ai-docs");
        fs::create_dir_all(&ai_docs).expect("knowledge dir");
        fs::write(
            ai_docs.join("project-dna.md"),
            "## Main rule\n**Scope**: `src/main.rs`\nKeep the entry point stable.\n",
        )
        .expect("project DNA");
        fs::write(ai_docs.join("bug-patterns.md"), "").expect("bug patterns");
        fs::write(ai_docs.join("learnings.jsonl"), "").expect("learnings");
        fs::write(
            ai_docs.join("curation-state.json"),
            "{\"last_curated_line\":0}",
        )
        .expect("curation state");
        root
    }
}
