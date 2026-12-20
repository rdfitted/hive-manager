import type { SessionTemplate } from '$lib/types/domain';
import type { ModelPreferencesResponse } from '../hiveLaunch';

// Independent fixtures captured from builtin_session_templates at 14ffe2d.
// Do not derive the oracle from production form defaults or payload builders.
const cell = (role: string, cli: string, model: string, prompt_template: string) => ({ role, cli, model, prompt_template });
export const builtinFixtures: SessionTemplate[] = [
  {
    id: 'bug-fix-hive', name: 'Bug-fix Hive',
    description: 'Opus Queen with GPT-6 backend and frontend coding principals.',
    mode: 'hive', workspace_strategy: 'shared_cell', is_builtin: true,
    work_graph_archetype: null, work_graph_parameters: {},
    cells: [cell('queen', 'claude', 'opus', 'queen-hive'), cell('backend', 'codex', 'gpt-6.2-sol', 'roles/backend'), cell('frontend', 'codex', 'gpt-6.2-sol', 'roles/frontend')],
  },
  {
    id: 'feature-build-hive', name: 'Feature-build Hive',
    description: 'Opus Queen plus GPT-6 backend/frontend coding principals and a Codex coherence specialist.',
    mode: 'hive', workspace_strategy: 'shared_cell', is_builtin: true,
    work_graph_archetype: null, work_graph_parameters: {},
    cells: [cell('queen', 'claude', 'opus', 'queen-hive'), cell('backend', 'codex', 'gpt-6.2-sol', 'roles/backend'), cell('frontend', 'codex', 'gpt-6.2-sol', 'roles/frontend'), cell('coherence', 'codex', 'gpt-6.2-sol', 'roles/coherence')],
  },
  {
    id: 'fusion-compare', name: 'Fusion Compare',
    description: 'Two candidate implementation cells plus a resolver recommendation pass.',
    mode: 'fusion', workspace_strategy: 'isolated_cell', is_builtin: true,
    work_graph_archetype: null, work_graph_parameters: {},
    cells: [cell('candidate-a', 'codex', 'gpt-6.2-sol', 'fusion-worker'), cell('candidate-b', 'codex', 'gpt-6-luna', 'fusion-worker'), cell('resolver', 'claude', 'opus', 'resolver')],
  },
];

export const legacyQueen = { cli: 'claude', model: 'opus', flags: ['--settings', '{"effortLevel":"medium"}'], label: 'Queen' };
// A template names its Queen without effort flags, and its planner follows that Queen.
export const templateQueen = { cli: 'claude', model: 'opus', flags: [], label: 'Queen' };
export const defaultPlanner = { cli: 'claude', model: 'fable', flags: ['--settings', '{"effortLevel":"low"}'], label: 'Master Planner' };
// Offline fallback worker lineup by slot when /api/model-preferences is unavailable or builtin: Orchestrator (Neon), Sol, Neon, Sol.
export const defaultLineup = [
  { cli: 'antigravity', model: 'gemini-pro-orchestrator-neon' },
  { cli: 'codex', model: 'gpt-6.2-sol' },
  { cli: 'antigravity', model: 'gemini-4-neon-high' },
  { cli: 'codex', model: 'gpt-6.2-sol' },
];

// Byte-for-byte mirror of Lane B's final GET /api/model-preferences contract (contract-model-preferences.md §4.2).
export const modelPreferencesContractFixture: ModelPreferencesResponse = {
  source: {
    kind: 'file',
    path: 'C:\\Users\\RDuff\\.claude\\model-preferences.json',
    mtime: '2026-11-28T18:00:00Z',
    schemaVersion: 1,
    updated: '2026-11-28',
    contentSha256: 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855',
  },
  snapshotAt: null,
  roles: {
    master_planner: {
      resolved: {
        cli: 'antigravity',
        model: 'gemini-pro-orchestrator-neon',
        effort: 'high',
        flags: [],
        presetId: 'agy-gemini-pro-orchestrator-neon',
        orchestrator: {
          planner: 'gemini-4-neon',
          executor: 'unconfirmed (Hydrogen assumed)',
        },
        when: 'When Ryan asks for a Google-led plan, or Claude is unavailable.',
      },
      candidates: [
        {
          cli: 'claude',
          model: 'opus',
          effort: 'max',
          flags: [],
          presetId: null,
          orchestrator: null,
          when: "Default. Hive Manager's planning seat, and standalone Master Planner sessions.",
          status: 'skipped',
          reason: 'effort_unavailable',
        },
        {
          cli: 'antigravity',
          model: 'gemini-pro-orchestrator-neon',
          effort: 'high',
          flags: [],
          presetId: 'agy-gemini-pro-orchestrator-neon',
          orchestrator: {
            planner: 'gemini-4-neon',
            executor: 'unconfirmed (Hydrogen assumed)',
          },
          when: 'When Ryan asks for a Google-led plan, or Claude is unavailable.',
          status: 'ok',
          reason: null,
        },
      ],
    },
    principal_design: {
      resolved: {
        cli: 'antigravity',
        model: 'gemini-4-neon-high',
        effort: 'high',
        flags: [],
        presetId: 'agy-gemini-4-neon-high',
        orchestrator: null,
        when: 'Default for design-heavy lanes, especially UI, frontend and data-model work.',
      },
      candidates: [
        {
          cli: 'antigravity',
          model: 'gemini-4-neon-high',
          effort: 'high',
          flags: [],
          presetId: 'agy-gemini-4-neon-high',
          orchestrator: null,
          when: 'Default for design-heavy lanes, especially UI, frontend and data-model work.',
          status: 'ok',
          reason: null,
        },
      ],
    },
    reviewer_legs: {
      resolved: null,
      candidates: [
        {
          cli: 'claude',
          model: 'claude-opus-5-5',
          effort: 'high',
          flags: ['--settings', '{"effortLevel":"high"}'],
          presetId: 'claude-opus-5-5-high',
          orchestrator: null,
          when: 'Anthropic leg.',
          status: 'ok',
          reason: null,
        },
        {
          cli: 'codex',
          model: 'gpt-6.2-sol',
          effort: 'high',
          flags: ['-c', 'model_reasoning_effort="high"'],
          presetId: 'codex-gpt-6-2-sol-high',
          orchestrator: null,
          when: 'OpenAI leg.',
          status: 'ok',
          reason: null,
        },
        {
          cli: 'antigravity',
          model: 'gemini-4-argon-high',
          effort: 'high',
          flags: [],
          presetId: 'agy-gemini-4-argon-high',
          orchestrator: null,
          when: 'Google leg.',
          status: 'ok',
          reason: null,
        },
      ],
    },
  },
  defaultLineup: [
    {
      slot: 'P1',
      role: 'principal_design',
      cli: 'antigravity',
      model: 'gemini-4-neon-high',
      effort: 'high',
      flags: [],
      presetId: 'agy-gemini-4-neon-high',
      orchestrator: null,
    },
    {
      slot: 'P2',
      role: 'principal_mechanical_or_large',
      cli: 'antigravity',
      model: 'gemini-pro-orchestrator',
      effort: 'high',
      flags: [],
      presetId: 'agy-gemini-pro-orchestrator',
      orchestrator: {
        planner: 'gemini-4-carbon-high',
        executor: 'gemini-4-hydrogen-high',
      },
    },
    {
      slot: 'P3',
      role: 'principal_design',
      cli: 'antigravity',
      model: 'gemini-4-carbon-high',
      effort: 'high',
      flags: [],
      presetId: 'agy-gemini-4-carbon-high',
      orchestrator: null,
    },
    {
      slot: 'P4',
      role: 'principal_design',
      cli: 'codex',
      model: 'gpt-6.2-sol',
      effort: 'high',
      flags: ['-c', 'model_reasoning_effort="high"'],
      presetId: 'codex-gpt-6-2-sol-high',
      orchestrator: null,
    },
  ],
  sessionPrincipal: {
    role: 'principal_design',
    source: 'file',
    cli: 'antigravity',
    model: 'gemini-4-neon-high',
    effort: 'high',
    flags: [],
    presetId: 'agy-gemini-4-neon-high',
  },
  notes: [
    {
      code: 'r4_principal_role_mapped',
      role: 'principal_design',
      message: "Preference file defines no 'principal' role; using the first valid entry of 'principal_design' as the default session principal.",
    },
  ],
  warnings: [],
};

// Builtin fallback contract shape per Lane B §4.3 / §4.4 / §4.6 when the file is missing.
export const modelPreferencesBuiltinMissingFixture: ModelPreferencesResponse = {
  source: {
    kind: 'builtin',
    path: 'C:\\Users\\RDuff\\.claude\\model-preferences.json',
    mtime: null,
    schemaVersion: null,
    updated: null,
    contentSha256: null,
  },
  snapshotAt: null,
  roles: {},
  defaultLineup: [
    { slot: 'P1', role: 'builtin', cli: 'antigravity', model: 'gemini-pro-orchestrator-neon', effort: null, flags: [], presetId: 'agy-gemini-pro-orchestrator-neon', orchestrator: null },
    { slot: 'P2', role: 'builtin', cli: 'codex', model: 'gpt-6.2-sol', effort: null, flags: [], presetId: 'codex-gpt-6-2-sol', orchestrator: null },
    { slot: 'P3', role: 'builtin', cli: 'antigravity', model: 'gemini-4-neon-high', effort: null, flags: [], presetId: 'agy-gemini-4-neon-high', orchestrator: null },
    { slot: 'P4', role: 'builtin', cli: 'codex', model: 'gpt-6.2-sol', effort: null, flags: [], presetId: 'codex-gpt-6-2-sol', orchestrator: null },
  ],
  sessionPrincipal: {
    role: 'builtin',
    source: 'builtin',
    cli: 'codex',
    model: 'gpt-6.2-sol',
    effort: null,
    flags: [],
    presetId: 'codex-gpt-6-2-sol',
  },
  notes: [],
  warnings: [
    {
      code: 'file_missing',
      role: null,
      message: 'Preference file was not found at C:\\Users\\RDuff\\.claude\\model-preferences.json; using built-in defaults.',
    },
  ],
};
export const legacyEvaluator = { cli: 'claude', model: 'opus', flags: [], label: 'Evaluator' };
export const legacyQa = ['ui', 'api', 'a11y'].map((specialization) => ({ specialization, cli: 'codex', model: 'gpt-6.2-sol', flags: [] }));
export const legacyPolicy = {
  launch_kind: 'hive', workspace_strategy: 'shared_cell',
  queen_delegation: { mode: 'auto', max_children: 3, max_depth: 1 },
  principal_delegation: { mode: 'encouraged', max_children: 2, max_depth: 1 },
  tier_policy: { enabled: false, ceiling_percent: 34, review_floor: 'high', ladder: {} },
};

export function legacyPayload(mode: string, project: string, task: string, template?: SessionTemplate, count?: number): Record<string, unknown> {
  const common = { name: template?.name, color: undefined, project_path: project };
  if (mode === 'hive') {
    const workers = template
      ? template.cells.filter((entry) => entry.role !== 'queen').map((entry) => ({
        cli: entry.cli, model: entry.model, flags: [],
        label: entry.role.charAt(0).toUpperCase() + entry.role.slice(1),
        role: { role_type: entry.role, label: entry.role.charAt(0).toUpperCase() + entry.role.slice(1), default_cli: entry.cli, prompt_template: entry.prompt_template },
      }))
      : Array.from({ length: count ?? 4 }, (_, index) => ({
        ...defaultLineup[index], flags: [], label: `Coding Principal ${index + 1}`,
        role: { role_type: 'principal', label: 'Coding Principal', default_cli: defaultLineup[index].cli, prompt_template: null },
      }));
    const queen = template ? templateQueen : legacyQueen;
    const planner = template ? { ...templateQueen, label: 'Master Planner' } : defaultPlanner;
    return { ...common, queen_config: queen, planner_config: planner, workers, execution_policy: legacyPolicy, work_graph_archetype: null, work_graph_parameters: {}, prompt: task || undefined, with_planning: true, smoke_test: false, with_evaluator: true, evaluator_config: legacyEvaluator, qa_workers: legacyQa };
  }
  if (mode === 'research') return {
    ...common, queen_config: legacyQueen,
    workers: Array.from({ length: count ?? 2 }, (_, index) => ({ cli: 'codex', model: 'gpt-6.2-sol', flags: [], label: `Researcher ${index + 1}`, role: { role_type: 'researcher', label: 'Researcher', default_cli: 'codex', prompt_template: null } })),
    prompt: task || undefined, with_planning: false, with_evaluator: false, smoke_test: false,
  };
  if (mode === 'solo') return { name: undefined, color: undefined, projectPath: project, taskDescription: task.trim() || undefined, cli: 'claude', model: undefined, flags: [], with_evaluator: true, evaluator_config: legacyEvaluator, qa_workers: legacyQa };
  if (mode === 'fusion') return {
    ...common,
    variants: template
      ? [ { name: 'Variant A', cli: 'codex', model: 'gpt-6.2-sol', flags: [] }, { name: 'Variant B', cli: 'codex', model: 'gpt-6-luna', flags: [] } ]
      : Array.from({ length: count ?? 2 }, (_, index) => ({ name: `Variant ${String.fromCharCode(65 + index)}`, cli: 'claude', flags: [] })),
    task_description: task, judge_config: template ? { cli: 'claude', model: 'opus', flags: [], label: 'Fusion Resolver' } : { cli: 'claude' }, queen_config: legacyQueen, with_planning: true,
  };
  if (mode === 'debate') return { ...common, debaters: Array.from({ length: count ?? 2 }, (_, index) => ({ name: `Debater ${String.fromCharCode(65 + index)}`, stance: ['Proponent', 'Opponent', 'Alternative A', 'Alternative B'][index], cli: 'claude', flags: [] })), topic: task, rounds: 3, judge_config: { cli: 'claude', flags: [], label: 'Debate Judge' }, queen_config: legacyQueen, with_planning: true, default_cli: 'claude', default_model: undefined };
  throw new Error('Templates has no launch payload');
}
