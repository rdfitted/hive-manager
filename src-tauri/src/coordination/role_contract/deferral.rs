//! Recognize claims of infeasibility deferrals and validate their evidence records.

use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use regex::Regex;

use crate::http::handlers::canonical_agent_id;
use crate::session::AgentInfo;
use crate::storage::{SessionStorage, StoredConversationEntry};

use super::acts::{
    negation, pattern, prose_sentence_end, sentences_by, snippet, Act, ActHit, CitationLookup,
};
use super::review_vendor::OpinionVendor;
use super::deferral_protocol::{review_reply, unquote, DeferralBinding};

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
    target_tail: Regex,
    target_tail_end: Regex,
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
                pattern(&format!(r"(?P<subject>{work}(?:\s*[#:-]?\s*[\w-]+){{0,8}}?)\s+(?:is|are|was|were)\s+{action}\s+as\s+{feasibility}")),
            ],
            work_object: pattern(&format!(r"^\s+(?P<prefix>(?:[\w-]+\s+){{0,3}}?){work}")),
            object_boundary: pattern(r"\b(?:as|because|since|due|so|therefore|and|but|after|before|while)\b"),
            pronoun_object: pattern(r"^\s+(?:it|them)\b"),
            targetless_deferral: pattern(&format!(r"^\s+as\s+{feasibility}")),
            target_ref: pattern(r"\b(?:(?P<kind>lanes?|tasks?|subtasks?|statements?|criteria|criterion|workstreams?)\s*[:=#-]?\s*(?P<id>[a-z0-9][\w-]*)|(?P<tid>t\d+(?:[-_]\w+)?))\b"),
            target_tail: pattern(r"^(?:[ \t]+[a-z0-9][\w-]*)*"),
            target_tail_end: pattern(r"(?:^|[ \t])(?:as|is|are|was|were|with|to|for|because|since|due|so|therefore|and|or|but|after|before|while|cannot|can|could|should|will|must|infeasible|unfeasible|impossible|unimplementable)(?:[ \t]|$)"),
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
            kv_key: pattern(r"\b(?:target|tried|blocking_fact|second_opinion|request_id)\s*="),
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
    let mut offset = 0;
    while let Some(captures) = rules.target_ref.captures_at(text, offset) {
        offset = captures.get(0).unwrap().end();
        if let Some(task) = captures.name("tid") {
            targets.push(task.as_str().to_ascii_lowercase());
            continue;
        }
        let kind = &captures["kind"];
        let matched = captures.get(0).unwrap();
        let mut tail = &text[matched.end()..];
        let words = rules.target_tail.find(tail).map_or("", |value| value.as_str());
        let name_end = rules.target_tail_end.find(words).map_or(words.len(), |part| part.start());
        let suffix = &tail[..name_end];
        offset += suffix.len();
        let Some(target) = record_target(&format!("{kind} {}{suffix}", &captures["id"])) else {
            continue;
        };
        targets.push(target);
        tail = &tail[suffix.len()..];
        while let Some(item) = rules.target_list_item.captures(tail) {
            targets.extend(canonical_target(kind, &item["id"]));
            tail = &tail[item.get(0).unwrap().end()..];
        }
    }
    targets.sort_unstable();
    targets.dedup();
    targets
}

pub(super) fn record_target(value: &str) -> Option<String> {
    let value = unquote(value);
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
    pub evidence: DeferralEvidence<'a>,
}

#[derive(Clone, Copy)]
pub(super) struct DeferralRoster<'a> {
    pub session_id: &'a str,
    pub agents: &'a [AgentInfo],
}

#[derive(Clone, Copy, Default)]
pub(super) enum DeferralEvidence<'a> {
    Store(&'a SessionStorage),
    #[cfg(test)]
    Fixture(&'a [StoredConversationEntry]),
    #[cfg(test)]
    OfflineCorpus,
    #[default]
    Unavailable,
}

impl DeferralRoster<'_> {
    fn authenticated_opinion(
        self,
        principal: &str,
        declared: OpinionVendor,
        target: &str,
        reference: DateTime<Utc>,
        binding: Option<&DeferralBinding>,
        evidence: DeferralEvidence<'_>,
    ) -> Option<OpinionVendor> {
        // Plan slots (P<n>) are independent of assigned runtime worker numbers.
        let reviewer = self.agents.iter().find(|agent| agent.id == principal)?;
        if matches!(reviewer.role, crate::pty::AgentRole::ScratchShell) {
            return None;
        }
        let binding = binding?;
        let confirms = |entry: &StoredConversationEntry| {
            entry.authenticated_actor.as_deref() == Some(principal)
                && entry.review_author.is_some_and(|author| author.vendor == declared)
                && canonical_agent_id(self.session_id, &entry.message.from) == principal
                && entry.message.timestamp == reference
                && review_reply(&entry.message.content)
                    .is_some_and(|(reviewed, request)| reviewed == target && request == binding.id)
        };
        let verified = match evidence {
            DeferralEvidence::Store(storage) => {
                let current = storage.deferral_lifecycle(self.session_id, target).ok()??;
                if current.binding.as_ref() != Some(binding) || current.at >= reference {
                    return None;
                }
                storage
                .authenticated_shared_review(self.session_id, principal, reference)
                .unwrap_or_else(|error| {
                    tracing::warn!(session_id = self.session_id, %error, "Could not read indexed deferral review");
                    None
                })
                .as_ref().is_some_and(confirms)
            }
            #[cfg(test)]
            DeferralEvidence::Fixture(entries) => entries.iter().any(confirms),
            _ => false,
        };
        verified.then_some(declared)
    }
}

fn has_blocking_fact(value: &str, citations: &mut CitationLookup<'_>) -> bool {
    deferral_detectors().blocking_output.is_match(value) || citations.resolves(value)
}

fn has_attributed_second_opinion(
    value: &str,
    reference: Option<&str>,
    target: &str,
    binding: Option<&DeferralBinding>,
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
        .and_then(|value| DateTime::parse_from_rfc3339(unquote(value.trim_end_matches('.'))).ok())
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
    let reviewer_vendor = match (actor.roster, actor.evidence) {
        (Some(roster), evidence) => roster.authenticated_opinion(principal, declared, target, reference, binding, evidence),
        #[cfg(test)]
        (None, DeferralEvidence::OfflineCorpus) => Some(declared),
        (None, _) => None,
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
    citations: &mut CitationLookup<'_>,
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
    let binding = DeferralBinding::new(field("request_id"), field("tried"), field("blocking_fact"));
    let proven = !duplicate
        && target.is_some()
        && !deferral_detectors().placeholder.is_match(field("tried"))
        && !deferral_detectors().placeholder.is_match(field("blocking_fact"))
        && target.as_deref().is_some_and(|target| {
            has_attributed_second_opinion(
                field("second_opinion"),
                values.get("response_ref").copied(),
                target,
                binding.as_ref(),
                actor,
            )
        })
        && has_blocking_fact(field("blocking_fact"), citations);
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
    citations: &mut CitationLookup<'_>,
    actor: DeferralActor<'_>,
) -> DeferralRecord<'a> {
    let rules = deferral_detectors();
    let (heading, evidence) = body.split_once(". ").unwrap_or((body, ""));
    let target = record_target(heading);
    let proven = target.is_some()
        && rules.tried.is_match(evidence)
        && rules.opinion_cue.find(evidence).is_some_and(|cue| {
            target.as_deref().is_some_and(|target| {
                has_attributed_second_opinion(&evidence[cue.end()..], None, target, None, actor)
            })
        })
        && has_blocking_fact(evidence, citations);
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

fn code_span_end(prefix: &str, tail: &str) -> Option<(usize, usize)> {
    let opening = prefix.bytes().rev().take_while(|&byte| byte == b'`').count();
    if opening == 0 {
        return None;
    }
    let delimiter = "`".repeat(opening);
    tail.match_indices(delimiter.as_str()).find_map(|(start, _)| {
        let end = start + opening;
        let previous = start.checked_sub(1).and_then(|i| tail.as_bytes().get(i));
        let next = tail.as_bytes().get(end);
        (previous != Some(&b'`') && next != Some(&b'`')).then_some((start, end))
    })
}

fn deferral_parts<'a>(
    text: &'a str,
    citations: &mut CitationLookup<'_>,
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
        let span = code_span_end(prefix, tail);
        let body = span.map_or(tail, |(close, _)| &tail[..close]);
        let (record, prose) = if let Some(last_key) = rules.kv_key.find_iter(body).last() {
            let (field_end, record_end) = span.unwrap_or_else(|| {
                let end = record_end(body, last_key.end());
                (end, end)
            });
            structured_record(
                &text[header.start()..header.end() + record_end],
                &body[..field_end],
                citations,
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
                citations,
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

pub(super) fn detect_unproven_deferral_with_lookup(
    text: &str,
    citations: &mut CitationLookup<'_>,
    actor: DeferralActor<'_>,
) -> Option<ActHit> {
    let parts = deferral_parts(text, citations, actor);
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

    fn detect_unproven_deferral(
        text: &str,
        roots: &[std::path::PathBuf],
        actor: DeferralActor<'_>,
    ) -> Option<ActHit> {
        detect_unproven_deferral_with_lookup(text, &mut CitationLookup::new(roots), actor)
    }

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
    const REQUEST_ID: &str = "201061be-12a5-4540-bbb3-80ef53babc97";

    fn verified_reply(author: &str, target: &str) -> StoredConversationEntry {
        StoredConversationEntry {
            authenticated_actor: Some(author.into()),
            review_author: Some(super::super::ReviewAuthor {
                incarnation: uuid::Uuid::new_v4(),
                vendor: OpinionVendor::parse("codex").unwrap(),
            }),
            message: crate::storage::ConversationMessage {
                timestamp: REPLY_TIME.parse().unwrap(),
                from: author.into(),
                content: format!("LANE_DEFERRAL_REVIEW | target={target} | request_id={REQUEST_ID} | verdict=infeasible"),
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
            }),
            evidence: DeferralEvidence::Fixture(responses),
        }
    }

    fn fixture_deferral(target: &str, opinion: &str, reference: bool) -> String {
        let reference = if reference {
            format!(" | response_ref={REPLY_TIME}")
        } else {
            String::new()
        };
        format!("LANE_DEFERRED | target={target} | request_id={REQUEST_ID} | tried=hooks | blocking_fact=exit code 2 | second_opinion={opinion}{reference}")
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
        let responses = agents[1..].iter().map(|agent| {
            let mut reply = verified_reply(&agent.id, "T8");
            reply.review_author.as_mut().unwrap().vendor = OpinionVendor::resolve(&agent.config).unwrap();
            reply
        }).collect::<Vec<_>>();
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

    #[test]
    fn deferral_proof_uses_reply_incarnation_vendor_after_seat_replacement() {
        let agents = [worker(1, "claude"), worker(2, "antigravity")];
        let mut reply = verified_reply(&agents[1].id, "T8"); // Original seat ran Codex.
        for proof_present in [true, false] {
            if !proof_present {
                reply.review_author = None;
            }
            let actor = report_actor(&agents, std::slice::from_ref(&reply));
            for (vendor, proven) in [("codex", proof_present), ("agy", false)] {
                let text = fixture_deferral("T8", &format!("{} ({vendor})", agents[1].id), true);
                assert_eq!(detect_unproven_deferral(&text, &[], actor).is_none(), proven, "{text}");
            }
        }
    }

    #[test]
    fn deferral_records_share_one_bounded_citation_lookup() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("src")).unwrap();
        let roots = [temp.path().to_owned()];
        let actor = DeferralActor {
            vendor: OpinionVendor::parse("claude"),
            evidence: DeferralEvidence::OfflineCorpus,
            ..Default::default()
        };
        let records = (1..=17).map(|i| {
            let path = format!("src/file-{i}.rs");
            std::fs::write(temp.path().join(&path), "fixture\n").unwrap();
            fixture_deferral("T8", "s-roster-worker-2 (codex)", true)
                .replace("exit code 2", &format!("{path}:1"))
        }).collect::<Vec<_>>();
        let repeated = std::iter::repeat_n(records[0].as_str(), 24).collect::<Vec<_>>().join("\n");
        assert!(detect_unproven_deferral(&repeated, &roots, actor).is_none());
        assert!(detect_unproven_deferral(&records[..16].join("\n"), &roots, actor).is_none());
        let hit = detect_unproven_deferral(&records.join("\n"), &roots, actor).unwrap();
        assert_eq!(hit.act, Act::DefersWithoutEvidence);
    }

    #[test]
    fn full_prose_target_matches_authenticated_multiword_target() {
        let agents = [worker(1, "claude"), worker(2, "codex")];
        let replies = [verified_reply(&agents[1].id, "lane billing task review")];
        let actor = report_actor(&agents, &replies);
        let record = fixture_deferral("lane-billing-task-review", "s-roster-worker-2 (codex)", true);
        for claim in [
            "I deferred lane billing task review as infeasible.",
            "Lane billing task review was deferred as infeasible.",
        ] {
            assert!(detect_unproven_deferral(claim, &[], actor).is_some());
            let message = format!("{claim}\n{record}");
            assert!(detect_unproven_deferral(&message, &[], actor).is_none(), "{message}");
        }
        let mismatch = format!("I deferred lane billing task dispatch as infeasible.\n{record}");
        assert!(detect_unproven_deferral(&mismatch, &[], actor).is_some());
    }

    #[test]
    fn absent_roster_requires_proof_outside_the_offline_corpus() {
        let actor = DeferralActor { vendor: OpinionVendor::parse("claude"), ..Default::default() };
        let message = fixture_deferral("T8", "s-roster-worker-2 (codex)", true);
        assert!(detect_unproven_deferral(&message, &[], actor).is_some());
        let offline = DeferralActor { evidence: DeferralEvidence::OfflineCorpus, ..actor };
        assert!(detect_unproven_deferral(&message, &[], offline).is_none());
    }

    #[tokio::test]
    async fn reopened_target_and_changed_evidence_require_fresh_review() {
        let temp = tempfile::tempdir().unwrap();
        let storage = SessionStorage::new_with_base(temp.path().join("state")).unwrap();
        let agents = [worker(1, "claude"), worker(2, "codex")];
        let coordinator = || crate::storage::ConversationAuthor {
            id: agents[0].id.clone(), review: None, deferral_coordinator: true,
        };
        let reviewer = || crate::storage::ConversationAuthor {
            id: agents[1].id.clone(),
            review: super::super::ReviewAuthor::from_launch(uuid::Uuid::new_v4(), "codex", &[]),
            deferral_coordinator: false,
        };
        let actor = DeferralActor {
            evidence: DeferralEvidence::Store(&storage),
            ..report_actor(&agents, &[])
        };
        let request = |id, fact| format!(
            "LANE_DEFERRAL_REVIEW_REQUEST | target=T8 | request_id={id} | tried=hooks | blocking_fact={fact}"
        );
        let reply = |id| format!("LANE_DEFERRAL_REVIEW | target=T8 | request_id={id} | verdict=infeasible");
        let passes = |id, fact, at: DateTime<Utc>| {
            let record = format!(
                "LANE_DEFERRED | target=T8 | request_id={id} | tried=hooks | blocking_fact={fact} | second_opinion=s-roster-worker-2 (codex) | response_ref={}",
                at.to_rfc3339()
            );
            detect_unproven_deferral(&record, &[], actor).is_none()
        };
        const RENEWED: &str = "201061be-12a5-4540-bbb3-80ef53babc98";
        const REOPEN: &str = "LANE_REOPENED | target=T8";
        storage.append_conversation_message_from("s-roster", "shared", "worker-1",
            &request(REQUEST_ID, "exit code 2"), Some(coordinator())).await.unwrap();
        let original = storage.append_conversation_message_from("s-roster", "shared", "worker-2",
            &reply(REQUEST_ID), Some(reviewer())).await.unwrap();
        assert!(passes(REQUEST_ID, "exit code 2", original.timestamp));
        assert!(!passes(REQUEST_ID, "exit code 3", original.timestamp));
        storage.append_conversation_message_from("s-roster", "shared", "worker-2", REOPEN,
            Some(reviewer())).await.unwrap();
        assert!(passes(REQUEST_ID, "exit code 2", original.timestamp));
        storage.append_conversation_message_from("s-roster", "shared", "worker-1", REOPEN,
            Some(coordinator())).await.unwrap();
        assert!(!passes(REQUEST_ID, "exit code 2", original.timestamp));
        storage.append_conversation_message_from("s-roster", "shared", "worker-1",
            &request(RENEWED, "exit code 3"), Some(coordinator())).await.unwrap();
        assert!(!passes(REQUEST_ID, "exit code 2", original.timestamp));
        assert!(!passes(RENEWED, "exit code 3", original.timestamp));
        let fresh = storage.append_conversation_message_from("s-roster", "shared", "worker-2",
            &reply(RENEWED), Some(reviewer())).await.unwrap();
        assert!(passes(RENEWED, "exit code 3", fresh.timestamp));
    }

    #[test]
    fn markdown_code_spans_preserve_authenticated_deferral_reference() {
        let agents = [worker(1, "claude"), worker(2, "codex")];
        let replies = [verified_reply(&agents[1].id, "T8")];
        let actor = report_actor(&agents, &replies);
        let raw = fixture_deferral("T8", "s-roster-worker-2 (codex)", false);
        for text in [
            format!("# Plan\n\n`{raw} | response_ref={REPLY_TIME}`"),
            format!("{raw} | response_ref=`{REPLY_TIME}`"),
            format!("# Plan\n\n``{raw} | response_ref=`{REPLY_TIME}` `` See the indexed reply."),
        ] {
            assert!(detect_unproven_deferral(&text, &[], actor).is_none(), "{text}");
        }
    }
}
