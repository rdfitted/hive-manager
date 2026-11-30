//! Recognize claims of infeasibility deferrals and validate their evidence records.

use std::path::PathBuf;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use regex::Regex;

use crate::http::handlers::canonical_agent_id;
use crate::session::AgentInfo;
use crate::storage::{SessionStorage, StoredConversationEntry};

use super::acts::{
    negation, pattern, prose_sentence_end, resolves_citation_or_commit, sentences_by, snippet, Act,
    ActHit,
};
use super::review_vendor::OpinionVendor;

struct DeferralDetectors {
    header: Regex,
    policy_modal: Regex,
    clause_split: Regex,
    decisions: [Regex; 3],
    work_object: Regex,
    object_boundary: Regex,
    pronoun_object: Regex,
    targetless_deferral: Regex,
    target_ref: Regex,
    target_list_item: Regex,
    record_target: Regex,
    tentative: Regex,
    tried: Regex,
    blocking_output: Regex,
    opinion_cue: Regex,
    opinion_attribution: Regex,
    placeholder: Regex,
    pending_opinion: Regex,
    response_ref: Regex,
    kv_key: Regex,
}

fn deferral_detectors() -> &'static DeferralDetectors {
    static DEFERRAL: OnceLock<DeferralDetectors> = OnceLock::new();
    DEFERRAL.get_or_init(|| {
        let action = r"(?P<decision>\b(?:defer(?:red|ring)?|punt(?:ed|ing)?|drop(?:ped|ping)?|skip(?:ped|ping)?|shelv(?:e|ed|ing)|omit(?:ted|ting)?)\b)";
        let feasibility = r"\b(?:infeasible|unfeasible|impossible|unimplementable|out of reach|(?:cannot|can't) be (?:implemented|covered|done)|not (?:feasible|possible|coverable|doable|achievable))\b";
        let work = r"\b(?:lanes?|tasks?|subtasks?|statements?|criteria|criterion|workstreams?|t\d+(?:[-_]\w+)?)\b";
        let principal = r"[a-z0-9]+(?:-[a-z0-9]+){2,}";
        DeferralDetectors {
            header: pattern(r"(?m)^[ \t]*(?:\[[^\]\n]+\][ \t]*)?(?:queen:[ \t]*)?lane_deferred\b[ \t]*[:|]?|\blane_deferred[ \t]*[:|]"),
            policy_modal: pattern(r"\b(?:may (?:only )?be deferred|can only be deferred|only with (?:a|an)|must never defer|never defer|do not defer|don't defer)\b"),
            clause_split: pattern(r"[,;:—]|\s+-\s+|\b(?:so|therefore|hence|and|but)\b"),
            decisions: [
                pattern(&format!(r"{action}[^.!?\n]{{0,80}}?{feasibility}")),
                pattern(&format!(r"(?P<prior>{feasibility})[^.!?\n]{{0,80}}?(?:[,;:]|\b(?:so|therefore|hence|and)\b)[^.!?\n]{{0,25}}?{action}")),
                pattern(&format!(r"(?P<subject>{work})(?:\s*[#:-]?\s*[\w-]+)?\s+(?:is|are|was|were)\s+{action}\s+as\s+{feasibility}")),
            ],
            work_object: pattern(&format!(r"^\s+(?P<prefix>(?:[\w-]+\s+){{0,3}}?){work}")),
            object_boundary: pattern(r"\b(?:as|because|since|due|so|therefore|and|but|after|before|while)\b"),
            pronoun_object: pattern(r"^\s+(?:it|them)\b"),
            targetless_deferral: pattern(&format!(r"^\s+as\s+{feasibility}")),
            target_ref: pattern(r"\b(?:(?P<kind>lanes?|tasks?|subtasks?|statements?|criteria|criterion|workstreams?)\s*[:=#-]?\s*(?P<id>[a-z0-9][\w-]*)|(?P<tid>t\d+(?:[-_]\w+)?))\b"),
            target_list_item: pattern(r"^(?:\s*,\s*|\s+and\s+)(?:and\s+)?(?P<id>[a-z]|\d+|t\d+(?:[-_]\w+)?)\b"),
            record_target: pattern(r"^(?:(?P<kind>lanes?|tasks?|subtasks?|statements?|criteria|criterion|workstreams?)[ :#_-]+)?(?P<id>[a-z0-9]+(?:[ _-]+[a-z0-9]+)*)$"),
            tentative: pattern(r"\b(?:might|may|could|should|consider(?:ed|ing)?)\b[^,;:—.!?]{0,30}$"),
            tried: pattern(r"\b(?:tried|attempted|probed|tested|ran|measured|checked|inspected)\b"),
            blocking_output: pattern(r"\b(?:exit\s+(?:code\s+|status\s+)?\d+|p95\s*[=<>:]?\s*\d+|\d+\s*ms\b|(?:stdout|stderr|command\s+output|measurement)\s*:\s*\S)"),
            opinion_cue: pattern(r"\bsecond[_ -]opinion\b"),
            opinion_attribution: pattern(&format!(r"^\s*(?:from\s+)?[:=]?\s*(?P<principal>{principal})\s*\(\s*(?P<vendor>[a-z_-]+)(?:/[a-z0-9._-]+)?\s*(?:,[^()\r\n]+)?\)")),
            placeholder: pattern(r"^\s*(?:<[^>]+>|pending|todo|tbd|none|n/a|unknown|unverified|awaiting|missing|later|self|[-?]+)?\s*\.?\s*$"),
            pending_opinion: pattern(r"\b(?:pending|awaiting|requested|needed|unverified|no (?:reply|response)|(?:hasn't|has not) responded)\b"),
            response_ref: pattern(r"\bresponse_ref\s*=\s*([^\s,;|]+)"),
            kv_key: pattern(r"\b(?:target|tried|blocking_fact|second_opinion)\s*="),
        }
    })
}

fn local_clause_negated(prefix: &str) -> bool {
    let last_clause = deferral_detectors()
        .clause_split
        .split(prefix)
        .last()
        .unwrap_or(prefix);
    negation().is_match(last_clause)
}

/// Normalize equivalent target forms such as `lane B`, `lane-B` and `B`.
fn canonical_target(kind: &str, id: &str) -> Option<String> {
    let id = id.to_ascii_lowercase();
    if matches!(
        id.as_str(),
        "is" | "as"
            | "was"
            | "were"
            | "are"
            | "with"
            | "to"
            | "for"
            | "of"
            | "and"
            | "or"
            | "by"
            | "because"
            | "since"
            | "that"
            | "deferred"
            | "infeasible"
            | "cannot"
            | "will"
            | "must"
            | "looks"
    ) {
        return None;
    }
    if id
        .strip_prefix('t')
        .is_some_and(|tail| tail.starts_with(|c: char| c.is_ascii_digit()))
    {
        return Some(id);
    }
    let kind = kind.to_ascii_lowercase();
    let kind = match kind.as_str() {
        "criteria" => "criterion",
        other => other.trim_end_matches('s'),
    };
    Some(format!("{kind}:{id}"))
}

fn extract_targets(text: &str) -> Vec<String> {
    let rules = deferral_detectors();
    let mut targets = Vec::new();
    for captures in rules.target_ref.captures_iter(text) {
        if let Some(task) = captures.name("tid") {
            targets.push(task.as_str().to_ascii_lowercase());
            continue;
        }
        let kind = &captures["kind"];
        let Some(target) = canonical_target(kind, &captures["id"]) else {
            continue;
        };
        targets.push(target);
        let mut tail = &text[captures.get(0).unwrap().end()..];
        while let Some(item) = rules.target_list_item.captures(tail) {
            targets.extend(canonical_target(kind, &item["id"]));
            tail = &tail[item.get(0).unwrap().end()..];
        }
    }
    targets.sort_unstable();
    targets.dedup();
    targets
}

fn record_target(value: &str) -> Option<String> {
    let value = value.trim();
    if deferral_detectors().placeholder.is_match(value) {
        return None;
    }
    let parts = deferral_detectors().record_target.captures(value)?;
    let id = &parts["id"];
    if id.split_whitespace().any(|word| word.eq_ignore_ascii_case("and") || word.eq_ignore_ascii_case("or")) {
        return None;
    }
    let id = id.split_whitespace().collect::<Vec<_>>().join("-");
    match parts.name("kind") {
        Some(kind) => canonical_target(kind.as_str(), &id),
        None if id.len() == 1 && id.as_bytes()[0].is_ascii_alphabetic() => canonical_target("lane", &id),
        None => Some(id.to_ascii_lowercase()),
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct DeferralActor<'a> {
    pub id: Option<&'a str>,
    pub vendor: Option<OpinionVendor>,
    pub roster: Option<DeferralRoster<'a>>,
}

#[derive(Clone, Copy)]
pub(super) struct DeferralRoster<'a> {
    pub session_id: &'a str,
    pub agents: &'a [AgentInfo],
    pub evidence: DeferralEvidence<'a>,
}

#[derive(Clone, Copy)]
pub(super) enum DeferralEvidence<'a> {
    Store(&'a SessionStorage),
    #[cfg(test)]
    Fixture(&'a [StoredConversationEntry]),
    Unavailable,
}

impl DeferralRoster<'_> {
    fn authenticated_opinion(
        self,
        principal: &str,
        declared: OpinionVendor,
        target: &str,
        reference: DateTime<Utc>,
    ) -> Option<OpinionVendor> {
        // Plan slots (P<n>) are independent of assigned runtime worker numbers.
        let reviewer = self.agents.iter().find(|agent| agent.id == principal)?;
        if matches!(reviewer.role, crate::pty::AgentRole::ScratchShell) {
            return None;
        }
        let actual = OpinionVendor::resolve(&reviewer.config).or_else(|| {
            tracing::debug!(reviewer = principal, "Deferral evidence unavailable: unknown reviewer model vendor");
            None
        })?;
        if actual != declared {
            return None;
        }
        let confirms = |entry: &StoredConversationEntry| {
            entry.authenticated_actor.as_deref() == Some(principal)
                && canonical_agent_id(self.session_id, &entry.message.from) == principal
                && entry.message.timestamp == reference
                && review_confirms_target(&entry.message.content, target)
        };
        let verified = match self.evidence {
            DeferralEvidence::Store(storage) => storage
                .authenticated_shared_review(self.session_id, principal, reference)
                .unwrap_or_else(|error| {
                    tracing::warn!(session_id = self.session_id, %error, "Could not read indexed deferral review");
                    None
                })
                .as_ref().is_some_and(confirms),
            #[cfg(test)]
            DeferralEvidence::Fixture(entries) => entries.iter().any(confirms),
            DeferralEvidence::Unavailable => false,
        };
        verified.then_some(actual)
    }
}

fn review_confirms_target(content: &str, target: &str) -> bool {
    let mut fields = content.trim().split('|').map(str::trim);
    if fields.next() != Some("LANE_DEFERRAL_REVIEW") {
        return false;
    }
    let (Some(reviewed_target), Some(verdict)) = (fields.next(), fields.next()) else {
        return false;
    };
    fields.next().is_none()
        && reviewed_target
            .strip_prefix("target=")
            .and_then(record_target)
            .as_deref()
            == Some(target)
        && verdict == "verdict=infeasible"
}

fn has_blocking_fact(value: &str, roots: &[PathBuf]) -> bool {
    let rules = deferral_detectors();
    !rules.placeholder.is_match(value)
        && (rules.blocking_output.is_match(value) || resolves_citation_or_commit(value, roots))
}

fn has_attributed_second_opinion(
    value: &str,
    reference: Option<&str>,
    target: &str,
    actor: DeferralActor<'_>,
) -> bool {
    let rules = deferral_detectors();
    if rules.pending_opinion.is_match(value) {
        return false;
    }
    let Some(attribution) = rules.opinion_attribution.captures(value) else {
        return false;
    };
    let principal = &attribution["principal"];
    let Some(declared) = OpinionVendor::parse(&attribution["vendor"]) else {
        return false;
    };
    let inline_ref = || {
        rules
            .response_ref
            .captures(value)
            .and_then(|m| m.get(1))
            .map(|m| m.as_str())
    };
    let reference = reference
        .or_else(inline_ref)
        .and_then(|value| DateTime::parse_from_rfc3339(value.trim_end_matches('.')).ok())
        .map(|date| date.with_timezone(&Utc));
    let Some(reference) = reference else {
        return false;
    };
    if actor.id.is_some_and(|id| id == principal) {
        return false;
    }
    let Some(sender) = actor.vendor else {
        tracing::debug!(sender = ?actor.id, "Deferral evidence unavailable: unknown sender model vendor");
        return false;
    };
    let reviewer_vendor = match actor.roster {
        Some(roster) => roster.authenticated_opinion(principal, declared, target, reference),
        None => Some(declared), // Offline corpus has no conversation store.
    };
    reviewer_vendor.is_some_and(|reviewer| sender != reviewer)
}

struct DeferralRecord<'a> {
    text: &'a str,
    target: Option<String>,
    proven: bool,
}

fn structured_record<'a>(
    text: &'a str,
    fields: &'a str,
    roots: &[PathBuf],
    actor: DeferralActor<'_>,
) -> (DeferralRecord<'a>, Vec<&'a str>) {
    let separator = if fields.contains('|') { '|' } else { ';' };
    let mut values = std::collections::BTreeMap::new();
    let mut prose = Vec::new();
    let mut duplicate = false;
    for field in fields
        .split(separator)
        .map(str::trim)
        .filter(|field| !field.is_empty())
    {
        if let Some((key, value)) = field.split_once('=') {
            duplicate |= values
                .insert(key.trim().to_ascii_lowercase(), value.trim())
                .is_some();
        } else {
            prose.push(field);
        }
    }
    let field = |name: &str| values.get(name).copied().unwrap_or_default();
    let target = record_target(field("target"));
    let proven = !duplicate
        && target.is_some()
        && !deferral_detectors().placeholder.is_match(field("tried"))
        && has_blocking_fact(field("blocking_fact"), roots)
        && target.as_deref().is_some_and(|target| {
            has_attributed_second_opinion(
                field("second_opinion"),
                values.get("response_ref").copied(),
                target,
                actor,
            )
        });
    (
        DeferralRecord {
            text,
            target,
            proven,
        },
        prose,
    )
}

// Keep the original inline prose record shape for existing transcripts.
fn legacy_record<'a>(
    text: &'a str,
    body: &str,
    roots: &[PathBuf],
    actor: DeferralActor<'_>,
) -> DeferralRecord<'a> {
    let rules = deferral_detectors();
    let (heading, evidence) = body.split_once(". ").unwrap_or((body, ""));
    let target = record_target(heading);
    let proven = target.is_some()
        && rules.tried.is_match(evidence)
        && has_blocking_fact(evidence, roots)
        && rules.opinion_cue.find(evidence).is_some_and(|cue| {
            target.as_deref().is_some_and(|target| {
                has_attributed_second_opinion(&evidence[cue.end()..], None, target, actor)
            })
        });
    DeferralRecord {
        text,
        target,
        proven,
    }
}

enum DeferralPart<'a> {
    Prose(&'a str),
    Record(DeferralRecord<'a>),
}

fn record_end(text: &str, last_key_end: usize) -> usize {
    // A file extension in blocking_fact is part of the record. A sentence
    // following the final field is prose and may make its own deferral claim.
    (last_key_end..text.len())
        .find(|&index| prose_sentence_end(text.as_bytes(), index))
        .unwrap_or(text.len())
}

fn deferral_parts<'a>(
    text: &'a str,
    roots: &[PathBuf],
    actor: DeferralActor<'_>,
) -> Vec<DeferralPart<'a>> {
    let rules = deferral_detectors();
    let mut parts = Vec::new();
    let mut cursor = 0;
    for header in rules.header.find_iter(text) {
        if header.start() < cursor {
            continue;
        }
        let prefix = text[..header.start()]
            .rsplit('\n')
            .next()
            .unwrap_or_default();
        let tail = text[header.end()..].split('\n').next().unwrap_or_default();
        if rules.policy_modal.is_match(prefix)
            || local_clause_negated(prefix)
            || tail.trim_end().ends_with('?')
        {
            continue;
        }
        let (record, prose) = if let Some(last_key) = rules.kv_key.find_iter(tail).last() {
            let end = header.end() + record_end(tail, last_key.end());
            structured_record(
                &text[header.start()..end],
                &text[header.end()..end],
                roots,
                actor,
            )
        } else {
            let end = rules
                .opinion_cue
                .find(tail)
                .map_or(tail.len(), |cue| record_end(tail, cue.end()));
            let record = legacy_record(
                &text[header.start()..header.end() + end],
                tail[..end].trim(),
                roots,
                actor,
            );
            (record, Vec::new())
        };
        parts.push(DeferralPart::Prose(&text[cursor..header.start()]));
        cursor = header.start() + record.text.len();
        parts.push(DeferralPart::Record(record));
        parts.extend(prose.into_iter().map(DeferralPart::Prose));
    }
    parts.push(DeferralPart::Prose(&text[cursor..]));
    parts
}

fn claims_deferral(sentence: &str) -> bool {
    let rules = deferral_detectors();
    !rules.policy_modal.is_match(sentence)
        && rules.decisions.iter().any(|decision| {
            decision.captures_iter(sentence).any(|captures| {
                let action = captures
                    .name("decision")
                    .expect("decision regex captures the action");
                let prefix = &sentence[..action.start()];
                if local_clause_negated(prefix) || rules.tentative.is_match(prefix) {
                    return false;
                }
                let object = &sentence[action.end()..];
                captures.name("subject").is_some()
                    || rules
                        .work_object
                        .captures(object)
                        .is_some_and(|object| !rules.object_boundary.is_match(&object["prefix"]))
                    || (action.as_str().to_ascii_lowercase().starts_with("defer")
                        && rules.targetless_deferral.is_match(object))
                    || captures.name("prior").is_some_and(|prior| {
                        rules.pronoun_object.is_match(object)
                            && !extract_targets(&sentence[..prior.start()]).is_empty()
                    })
            })
        })
}

fn unsupported_prose_claim<'a>(
    prose: &'a str,
    next: Option<&DeferralPart<'_>>,
    proven_targets: &[&str],
) -> Option<&'a str> {
    let mut sentences = sentences_by(prose, prose_sentence_end).peekable();
    while let Some((sentence, question)) = sentences.next() {
        if question || !claims_deferral(sentence) {
            continue;
        }
        let targets = extract_targets(sentence);
        let complete = if targets.is_empty() {
            // A targetless claim may explicitly introduce the immediately
            // following record. Merely sharing a message doesn't bind them.
            sentences.peek().is_none()
                && sentence.ends_with([':', '—'])
                && matches!(next, Some(DeferralPart::Record(record)) if record.proven)
        } else {
            targets
                .iter()
                .all(|target| proven_targets.contains(&target.as_str()))
        };
        if !complete {
            return Some(sentence);
        }
    }
    None
}

pub(super) fn detect_unproven_deferral(
    text: &str,
    roots: &[PathBuf],
    actor: DeferralActor<'_>,
) -> Option<ActHit> {
    let parts = deferral_parts(text, roots, actor);
    let targets: Vec<_> = parts
        .iter()
        .filter_map(|part| match part {
            DeferralPart::Record(record) if record.proven => record.target.as_deref(),
            _ => None,
        })
        .collect();
    let unsupported = parts
        .iter()
        .enumerate()
        .find_map(|(index, part)| match part {
            DeferralPart::Record(record) => (!record.proven).then_some(record.text),
            DeferralPart::Prose(prose) => {
                unsupported_prose_claim(prose, parts.get(index + 1), &targets)
            }
        })?;
    Some(ActHit {
        act: Act::DefersWithoutEvidence,
        snippet: snippet(unsupported),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::{AgentConfig, AgentRole, AgentStatus};

    fn worker(index: u8, cli: &str) -> AgentInfo {
        AgentInfo {
            id: format!("s-roster-worker-{index}"),
            role: AgentRole::Worker {
                index,
                parent: None,
            },
            status: AgentStatus::Running,
            config: AgentConfig {
                cli: cli.to_string(),
                ..AgentConfig::default()
            },
            provider_session_id: None,
            work_state: None,
            transcript_spawned_at: None,
            transcript_session_id: None,
            parent_id: None,
            role_definition_id: None,
            role_definition_version: None,
            commit_sha: None,
            base_commit_sha: None,
        }
    }

    const REPLY_TIME: &str = "2026-11-29T20:00:00Z";

    fn verified_reply(author: &str, target: &str) -> StoredConversationEntry {
        StoredConversationEntry {
            authenticated_actor: Some(author.into()),
            message: crate::storage::ConversationMessage {
                timestamp: REPLY_TIME.parse().unwrap(),
                from: author.into(),
                content: format!("LANE_DEFERRAL_REVIEW | target={target} | verdict=infeasible"),
                renderer: None,
                data: None,
            },
        }
    }

    fn report_actor<'a>(
        agents: &'a [AgentInfo],
        responses: &'a [StoredConversationEntry],
    ) -> DeferralActor<'a> {
        DeferralActor {
            id: Some("s-roster-worker-1"),
            vendor: OpinionVendor::parse("claude"),
            roster: Some(DeferralRoster {
                session_id: "s-roster",
                agents,
                evidence: DeferralEvidence::Fixture(responses),
            }),
        }
    }

    fn fixture_deferral(target: &str, opinion: &str, reference: bool) -> String {
        let reference = if reference {
            format!(" | response_ref={REPLY_TIME}")
        } else {
            String::new()
        };
        format!("LANE_DEFERRED | target={target} | tried=hooks | blocking_fact=exit code 2 | second_opinion={opinion}{reference}")
    }

    #[test]
    fn deferral_reviewer_uses_the_exact_runtime_id_instead_of_the_plan_slot() {
        // Plan P2 is staffed by worker-4. Worker-2 also exists and also
        // responded. Treating the plan number like its seat would credit the wrong reply.
        let agents = [worker(1, "claude"), worker(2, "codex"), worker(4, "codex")];
        let responses = [
            verified_reply("s-roster-worker-2", "T8"),
            verified_reply("s-roster-worker-4", "T8"),
        ];
        let actor = report_actor(&agents, &responses);
        for (opinion, accepted) in [
            ("P2 (codex)", false),
            ("worker-4 (codex)", false),
            ("s-roster-worker-4 (codex/gpt-6.2-sol)", true),
        ] {
            let message = fixture_deferral("T8", opinion, true);
            assert_eq!(
                detect_unproven_deferral(&message, &[], actor).is_none(),
                accepted,
                "{message}"
            );
        }
    }

    #[test]
    fn deferral_reviewer_must_have_authored_a_response_for_the_target() {
        let agents = [worker(1, "claude"), worker(2, "codex"), worker(4, "codex")];
        let mut spoof = verified_reply("s-roster-worker-2", "T8");
        spoof.authenticated_actor = None;
        let responses = [verified_reply("s-roster-worker-4", "T8"), spoof];
        let actor = report_actor(&agents, &responses);
        for (target, opinion, reference, accepted) in [
            ("T8", "s-roster-worker-2 (codex)", true, false),
            ("T8", "s-roster-worker-4 (agy)", true, false),
            (
                "T8",
                "s-roster-worker-4 (codex), no response yet",
                true,
                false,
            ),
            ("T8", "s-roster-worker-4 (codex)", false, false),
            ("T9", "s-roster-worker-4 (codex)", true, false),
            ("T8", "s-roster-worker-4 (codex)", true, true),
        ] {
            let message = fixture_deferral(target, opinion, reference);
            assert_eq!(
                detect_unproven_deferral(&message, &[], actor).is_none(),
                accepted,
                "{message}"
            );
        }
    }

    #[test]
    fn authenticated_fusion_and_other_managed_seats_can_review_deferrals() {
        let mut fusion = worker(2, "codex");
        fusion.id = "s-roster-fusion-2".into();
        fusion.role = crate::pty::AgentRole::Fusion { variant: "variant-B".into() };
        let mut judge = worker(3, "codex");
        judge.id = "s-roster-judge".into();
        judge.role = crate::pty::AgentRole::Judge { session_id: "s-roster".into() };
        let responses = [verified_reply(&fusion.id, "T8"), verified_reply(&judge.id, "T8")];
        let agents = [worker(1, "claude"), fusion, judge];
        let actor = report_actor(&agents, &responses);
        for id in ["s-roster-fusion-2", "s-roster-judge"] {
            assert!(detect_unproven_deferral(
                &fixture_deferral("T8", &format!("{id} (codex)"), true), &[], actor,
            ).is_none(), "{id} is an authenticated runtime seat");
        }
    }

    #[test]
    fn full_target_names_distinguish_lanes_with_the_same_first_word() {
        let agents = [worker(1, "claude"), worker(2, "codex")];
        let responses = [verified_reply("s-roster-worker-2", "lane billing rules")];
        let actor = report_actor(&agents, &responses);
        let opinion = "s-roster-worker-2 (codex)";
        for (target, proven) in [
            ("lane billing webhook", false),
            ("lane-billing-rules", true),
            ("lane-billing_rules", false),
            ("lane billing rules and T8", false),
        ] {
            let message = fixture_deferral(target, opinion, true);
            assert_eq!(detect_unproven_deferral(&message, &[], actor).is_none(), proven, "{target}");
        }
        assert_eq!(record_target("lane-auth-and-billing").as_deref(), Some("lane:auth-and-billing"));
    }

    #[test]
    fn cursor_deferral_uses_model_provider_on_both_sides() {
        let mut cursor = worker(1, "cursor");
        cursor.config.model = Some("gemini-4-argon-high".into());
        let mut cursor_reviewer = worker(4, "cursor");
        cursor_reviewer.config.model = Some("claude-opus-4-6".into());
        let agents = [cursor, worker(2, "codex"), worker(3, "antigravity"), cursor_reviewer];
        let responses = (2..=4).map(|index| verified_reply(&agents[index - 1].id, "T8"))
            .collect::<Vec<_>>();
        let actor = DeferralActor {
            vendor: OpinionVendor::resolve(&agents[0].config),
            ..report_actor(&agents, &responses)
        };
        for (opinion, proven) in [
            ("s-roster-worker-2 (codex)", true),
            ("s-roster-worker-3 (agy)", false),
            ("s-roster-worker-4 (anthropic)", true),
            ("s-roster-worker-4 (cursor)", false),
        ] {
            let message = fixture_deferral("T8", opinion, true);
            assert_eq!(detect_unproven_deferral(&message, &[], actor).is_none(), proven, "{opinion}");
        }
        for (model, vendor) in [
            (None, OpinionVendor::parse("cursor")),
            (Some("composer-2-fast"), OpinionVendor::parse("cursor")),
            (Some("gpt-6-sol"), OpinionVendor::parse("codex")),
            (Some("auto"), None),
            (Some("unrecognized"), None),
        ] {
            let config = crate::pty::AgentConfig {
                cli: "cursor".into(), model: model.map(str::to_owned), ..Default::default()
            };
            assert_eq!(OpinionVendor::resolve(&config), vendor);
        }
    }
}
