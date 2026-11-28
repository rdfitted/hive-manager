import { apiUrl } from '$lib/config';
import { defaultRoles, getDefaultModel, normalizeModelId } from '$lib/config/clis';
import type {
  AgentConfig,
  AgentTransportOption,
  DelegationMode,
  HiveLaunchConfig,
  QaWorkerConfig,
  Session,
  TierPolicy,
} from '$lib/stores/sessions';

export type TierRoutingPolicy = TierPolicy;
type LaunchTierPolicyFields = Pick<
  TierPolicy,
  'enabled' | 'ceiling_percent' | 'review_floor'
>;

export type CodingPrincipalFormConfig = AgentConfig & {
  selectedRole: string;
  promptTemplateOverride?: string | null;
};

export type ModelPreferencesSourceKind = 'file' | 'builtin';

export interface ModelPreferencesSource {
  kind: ModelPreferencesSourceKind;
  path: string | null;
  mtime: string | null;
  schemaVersion: number | null;
  updated: string | null;
  contentSha256: string | null;
}

export interface ModelPreferenceOrchestrator {
  planner: string | null;
  executor: string | null;
}

export type PreferenceCandidateReason =
  | 'unknown_cli'
  | 'never_listed'
  | 'unknown_model'
  | 'effort_unavailable';

export type PreferenceWarningCode =
  | 'file_missing'
  | 'file_unreadable'
  | 'invalid_json'
  | 'unsupported_schema_version'
  | 'role_missing'
  | 'unknown_cli'
  | 'never_listed'
  | 'unknown_model'
  | 'effort_unavailable';

export interface ResolvedModelPreference {
  cli: string;
  model: string;
  effort: string | null;
  flags: string[];
  presetId: string | null;
  orchestrator: ModelPreferenceOrchestrator | null;
  when: string | null;
}

export interface PreferenceCandidateReport extends ResolvedModelPreference {
  status: 'ok' | 'skipped';
  reason: PreferenceCandidateReason | null;
}

export interface ResolvedRolePreferences {
  resolved: ResolvedModelPreference | null;
  candidates: PreferenceCandidateReport[];
}

export interface ModelPreferenceLineupSlot {
  slot: string;
  role: string;
  cli: string;
  model: string;
  effort: string | null;
  flags: string[];
  presetId: string | null;
  orchestrator: ModelPreferenceOrchestrator | null;
}

export interface SessionPrincipalPreference {
  role: string;
  source: ModelPreferencesSourceKind;
  cli: string;
  model: string;
  effort: string | null;
  flags: string[];
  presetId: string | null;
}

export interface PreferenceNote {
  code: string;
  role: string | null;
  message: string;
}

export interface PreferenceWarning {
  code: PreferenceWarningCode;
  role: string | null;
  message: string;
}

export interface ModelPreferencesResponse {
  source: ModelPreferencesSource;
  snapshotAt: string | null;
  roles: Record<string, ResolvedRolePreferences>;
  defaultLineup: ModelPreferenceLineupSlot[];
  sessionPrincipal: SessionPrincipalPreference;
  notes: PreferenceNote[];
  warnings: PreferenceWarning[];
}

const VALID_CANDIDATE_REASONS: ReadonlySet<string> = new Set<PreferenceCandidateReason>([
  'unknown_cli',
  'never_listed',
  'unknown_model',
  'effort_unavailable',
]);

const VALID_WARNING_CODES: ReadonlySet<string> = new Set<PreferenceWarningCode>([
  'file_missing',
  'file_unreadable',
  'invalid_json',
  'unsupported_schema_version',
  'role_missing',
  'unknown_cli',
  'never_listed',
  'unknown_model',
  'effort_unavailable',
]);

/** Most coding principals the launch form offers. */
export const MAX_CODING_PRINCIPALS = 4;

function claudeEffortFlags(effort: 'low' | 'medium' | 'high' | 'max'): string[] {
  return ['--settings', JSON.stringify({ effortLevel: effort })];
}

/**
 * Offline fallback worker lineup by slot. Live Hive launches consume
 * `defaultLineup` from `GET /api/model-preferences`; this array is used only
 * before that endpoint responds or when it is unreachable.
 */
export const OFFLINE_FALLBACK_PRINCIPAL_LINEUP: ReadonlyArray<Pick<AgentConfig, 'cli' | 'model'>> = [
  { cli: 'antigravity', model: 'gemini-4-carbon-high' },
  { cli: defaultRoles.principal.cli, model: defaultRoles.principal.model },
  { cli: 'antigravity', model: 'gemini-4-neon-high' },
  { cli: defaultRoles.principal.cli, model: defaultRoles.principal.model },
];

export const OFFLINE_FALLBACK_LINEUP_SLOTS: ReadonlyArray<ModelPreferenceLineupSlot> =
  OFFLINE_FALLBACK_PRINCIPAL_LINEUP.map((entry, index) => ({
    slot: `P${index + 1}`,
    role: 'builtin',
    cli: entry.cli,
    model: entry.model ?? getDefaultModel(entry.cli),
    effort: null,
    flags: [],
    presetId: null,
    orchestrator: null,
  }));

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function nullableString(value: unknown): string | null {
  return typeof value === 'string' ? value : null;
}

function stringArray(value: unknown): string[] | null {
  if (!Array.isArray(value)) return null;
  return value.every((item) => typeof item === 'string') ? [...(value as string[])] : null;
}

function normalizeOrchestrator(value: unknown): ModelPreferenceOrchestrator | null {
  if (!isRecord(value)) return null;
  return {
    planner: nullableString(value.planner),
    executor: nullableString(value.executor),
  };
}

function normalizeSource(value: unknown): ModelPreferencesSource | null {
  if (!isRecord(value)) return null;
  if (value.kind !== 'file' && value.kind !== 'builtin') return null;
  return {
    kind: value.kind,
    path: nullableString(value.path),
    mtime: nullableString(value.mtime),
    schemaVersion: typeof value.schemaVersion === 'number' ? value.schemaVersion : null,
    updated: nullableString(value.updated),
    contentSha256: nullableString(value.contentSha256),
  };
}

function normalizeResolvedEntry(value: unknown): ResolvedModelPreference | null {
  if (!isRecord(value)) return null;
  const flags = stringArray(value.flags);
  if (typeof value.cli !== 'string' || typeof value.model !== 'string' || !flags) return null;
  return {
    cli: value.cli,
    model: value.model,
    effort: nullableString(value.effort),
    flags,
    presetId: nullableString(value.presetId),
    orchestrator: normalizeOrchestrator(value.orchestrator),
    when: nullableString(value.when),
  };
}

function normalizeCandidateEntry(value: unknown): PreferenceCandidateReport | null {
  const base = normalizeResolvedEntry(value);
  if (!base || !isRecord(value)) return null;
  if (value.status !== 'ok' && value.status !== 'skipped') return null;
  const rawReason = value.reason;
  const reason = typeof rawReason === 'string' && VALID_CANDIDATE_REASONS.has(rawReason)
    ? (rawReason as PreferenceCandidateReason)
    : null;
  if (rawReason !== null && rawReason !== undefined && reason === null) return null;
  return { ...base, status: value.status, reason };
}

function normalizeRolesMap(value: unknown): Record<string, ResolvedRolePreferences> | null {
  if (!isRecord(value)) return null;
  const normalized: Record<string, ResolvedRolePreferences> = {};
  for (const [role, entry] of Object.entries(value)) {
    if (!isRecord(entry) || !Array.isArray(entry.candidates)) return null;
    const resolved = entry.resolved === null || entry.resolved === undefined
      ? null
      : normalizeResolvedEntry(entry.resolved);
    if (entry.resolved !== null && entry.resolved !== undefined && !resolved) return null;
    const candidates: PreferenceCandidateReport[] = [];
    for (const rawCandidate of entry.candidates) {
      const candidate = normalizeCandidateEntry(rawCandidate);
      if (!candidate) return null;
      candidates.push(candidate);
    }
    normalized[role] = { resolved, candidates };
  }
  return normalized;
}

function normalizeLineupSlot(value: unknown): ModelPreferenceLineupSlot | null {
  if (!isRecord(value)) return null;
  const flags = stringArray(value.flags);
  if (
    typeof value.slot !== 'string' ||
    typeof value.role !== 'string' ||
    typeof value.cli !== 'string' ||
    typeof value.model !== 'string' ||
    !flags
  ) {
    return null;
  }
  return {
    slot: value.slot,
    role: value.role,
    cli: value.cli,
    model: value.model,
    effort: nullableString(value.effort),
    flags,
    presetId: nullableString(value.presetId),
    orchestrator: normalizeOrchestrator(value.orchestrator),
  };
}

function normalizeSessionPrincipal(value: unknown): SessionPrincipalPreference | null {
  if (!isRecord(value)) return null;
  const flags = stringArray(value.flags);
  const source: ModelPreferencesSourceKind = value.source === 'file' ? 'file' : 'builtin';
  if (typeof value.role !== 'string' || typeof value.cli !== 'string' || typeof value.model !== 'string' || !flags) {
    return null;
  }
  return {
    role: value.role,
    source,
    cli: value.cli,
    model: value.model,
    effort: nullableString(value.effort),
    flags,
    presetId: nullableString(value.presetId),
  };
}

function normalizeNotes(value: unknown): PreferenceNote[] | null {
  if (value === undefined) return [];
  if (!Array.isArray(value)) return null;
  const notes: PreferenceNote[] = [];
  for (const item of value) {
    if (!isRecord(item) || typeof item.code !== 'string' || typeof item.message !== 'string') return null;
    notes.push({ code: item.code, role: nullableString(item.role), message: item.message });
  }
  return notes;
}

function normalizeWarnings(value: unknown): PreferenceWarning[] | null {
  if (!Array.isArray(value)) return null;
  const warnings: PreferenceWarning[] = [];
  for (const item of value) {
    if (!isRecord(item) || typeof item.code !== 'string' || typeof item.message !== 'string') return null;
    if (!VALID_WARNING_CODES.has(item.code)) return null;
    warnings.push({
      code: item.code as PreferenceWarningCode,
      role: nullableString(item.role),
      message: item.message,
    });
  }
  return warnings;
}

export function normalizeModelPreferences(payload: unknown): ModelPreferencesResponse {
  if (!isRecord(payload)) throw new Error('Model preferences response was invalid');
  const source = normalizeSource(payload.source);
  const roles = normalizeRolesMap(payload.roles);
  const sessionPrincipal = normalizeSessionPrincipal(payload.sessionPrincipal);
  const notes = normalizeNotes(payload.notes);
  const warnings = normalizeWarnings(payload.warnings);
  if (!source || !roles || !sessionPrincipal || !notes || !warnings || !Array.isArray(payload.defaultLineup)) {
    throw new Error('Model preferences response was invalid');
  }
  const defaultLineup: ModelPreferenceLineupSlot[] = [];
  for (const item of payload.defaultLineup) {
    const slot = normalizeLineupSlot(item);
    if (!slot) throw new Error('Model preferences defaultLineup was invalid');
    defaultLineup.push(slot);
  }
  if (defaultLineup.length === 0) throw new Error('Model preferences defaultLineup was empty');
  return {
    source,
    snapshotAt: nullableString(payload.snapshotAt),
    roles,
    defaultLineup,
    sessionPrincipal,
    notes,
    warnings,
  };
}

export async function fetchModelPreferences(sessionId?: string): Promise<ModelPreferencesResponse> {
  const path = sessionId
    ? `/api/model-preferences?session_id=${encodeURIComponent(sessionId)}`
    : '/api/model-preferences';
  const response = await fetch(apiUrl(path));
  if (!response.ok) {
    throw new Error(`Model preferences request failed (${response.status})`);
  }
  return normalizeModelPreferences(await response.json());
}

export interface DefaultHiveFormState {
  queenConfig: AgentConfig;
  plannerConfig: AgentConfig;
  codingPrincipals: CodingPrincipalFormConfig[];
  workspaceStrategy: HiveLaunchConfig['execution_policy']['workspace_strategy'];
  queenDelegationMode: DelegationMode;
  principalDelegationMode: DelegationMode;
  queenMaxChildren: number;
  queenMaxDepth: number;
  principalMaxChildren: number;
  principalMaxDepth: number;
  tierPolicy: TierRoutingPolicy;
  workGraphArchetype: string | null;
  workGraphParameters: Record<string, string>;
}

export function createDefaultCodingPrincipal(
  index: number,
  preferences?: ModelPreferencesResponse | null,
): CodingPrincipalFormConfig {
  if (preferences) {
    const lineupSlot = preferences.defaultLineup[index];
    if (lineupSlot) {
      return {
        cli: lineupSlot.cli,
        model: lineupSlot.model,
        flags: [...lineupSlot.flags],
        label: `Coding Principal ${index + 1}`,
        selectedRole: 'principal',
        promptTemplateOverride: null,
      };
    }
    if (preferences.sessionPrincipal.source === 'file') {
      return {
        cli: preferences.sessionPrincipal.cli,
        model: preferences.sessionPrincipal.model,
        flags: [...preferences.sessionPrincipal.flags],
        label: `Coding Principal ${index + 1}`,
        selectedRole: 'principal',
        promptTemplateOverride: null,
      };
    }
  }
  const slot = OFFLINE_FALLBACK_PRINCIPAL_LINEUP[index] ?? defaultRoles.principal;
  return {
    cli: slot.cli,
    model: slot.model,
    flags: [],
    label: `Coding Principal ${index + 1}`,
    selectedRole: 'principal',
    promptTemplateOverride: null,
  };
}

function sameStringArray(left: readonly string[], right: readonly string[]): boolean {
  return left.length === right.length && left.every((entry, idx) => entry === right[idx]);
}

export function isUntouchedDefaultCodingPrincipals(
  principals: ReadonlyArray<CodingPrincipalFormConfig>,
): boolean {
  return principals.length > 0 && principals.every((principal, index) => {
    const fallback = createDefaultCodingPrincipal(index);
    return principal.cli === fallback.cli
      && principal.model === fallback.model
      && principal.label === fallback.label
      && principal.selectedRole === fallback.selectedRole
      && (principal.promptTemplateOverride ?? null) === fallback.promptTemplateOverride
      && sameStringArray(principal.flags ?? [], fallback.flags ?? []);
  });
}

export function hydrateUntouchedCodingPrincipals(
  principals: CodingPrincipalFormConfig[],
  preferences: ModelPreferencesResponse,
): CodingPrincipalFormConfig[] {
  if (!isUntouchedDefaultCodingPrincipals(principals)) return principals;
  return principals.map((_, index) => createDefaultCodingPrincipal(index, preferences));
}

export function nextCodingPrincipalIndex(
  principals: Array<Pick<AgentConfig, 'label'>>,
): number {
  const usedLabels = new Set(principals.map((principal) => principal.label));
  let index = 0;
  while (usedLabels.has(`Coding Principal ${index + 1}`)) index += 1;
  return index;
}

export function automaticAdversarialLaneCount(
  principalCount: number,
  qaWorkers: Array<Pick<QaWorkerConfig, 'specialization'>>,
): number {
  const target = Math.ceil(Math.max(0, principalCount) / 2);
  const configured = qaWorkers.filter(
    (worker) => worker.specialization.toLowerCase() === 'adversarial',
  ).length;
  return Math.max(0, target - configured);
}

/**
 * Resolve the config for a principal added to an existing session.
 *
 * This mirrors the backend's legacy fallback contract: modern sessions use
 * their durable principal defaults, while sessions created before those fields
 * existed inherit the historical session/Queen CLI and model.
 */
export function createSessionPrincipalConfig(
  session: Pick<
    Session,
    | 'default_cli'
    | 'default_model'
    | 'default_principal_cli'
    | 'default_principal_model'
    | 'default_principal_flags'
  > | null,
): AgentConfig {
  const explicitPrincipalCli = session?.default_principal_cli?.trim() || undefined;
  const cli = explicitPrincipalCli
    ?? session?.default_cli?.trim()
    ?? defaultRoles.principal.cli;
  const configuredModel = explicitPrincipalCli
    ? session?.default_principal_model
    : session?.default_model;
  const configuredModelId = configuredModel?.trim() || getDefaultModel(cli) || undefined;
  const model = configuredModelId
    ? normalizeModelId(cli, configuredModelId)
    : undefined;

  return {
    cli,
    model,
    flags: explicitPrincipalCli
      ? [...(session?.default_principal_flags ?? [])]
      : [],
  };
}

export function createDefaultHiveFormState(
  preferences?: ModelPreferencesResponse | null,
): DefaultHiveFormState {
  const slotCount = preferences?.defaultLineup.length ?? OFFLINE_FALLBACK_PRINCIPAL_LINEUP.length;
  return {
    queenConfig: {
      cli: defaultRoles.queen.cli,
      model: defaultRoles.queen.model,
      flags: claudeEffortFlags('medium'),
      label: 'Queen',
    },
    plannerConfig: {
      cli: 'claude',
      model: 'fable',
      flags: claudeEffortFlags('low'),
      label: 'Master Planner',
    },
    codingPrincipals: Array.from({ length: slotCount }, (_, index) =>
      createDefaultCodingPrincipal(index, preferences),
    ),
    workspaceStrategy: 'shared_cell',
    queenDelegationMode: 'auto',
    principalDelegationMode: 'encouraged',
    queenMaxChildren: 3,
    queenMaxDepth: 1,
    principalMaxChildren: 2,
    principalMaxDepth: 1,
    tierPolicy: {
      enabled: false,
      ceiling_percent: 34,
      review_floor: 'high',
      ladder: {},
    },
    workGraphArchetype: null,
    workGraphParameters: {},
  };
}

function buildDelegationPolicy(
  mode: DelegationMode,
  maxChildren: number,
  maxDepth: number,
): HiveLaunchConfig['execution_policy']['queen_delegation'] {
  if (mode === 'disabled') return { mode };
  return {
    mode,
    max_children: Math.max(1, maxChildren),
    max_depth: Math.max(1, maxDepth),
  };
}

export interface BuildHiveLaunchConfigInput<
  TTierPolicy extends LaunchTierPolicyFields = TierPolicy,
> {
  agentTransports?: AgentTransportOption[];
  retirementSettings?: HiveLaunchConfig['retirement_settings'];
  name?: string;
  color?: string;
  projectPath: string;
  queenConfig: AgentConfig;
  /** Master Planner config; omitted, the planner launches from the Queen's. */
  plannerConfig?: AgentConfig;
  principals: AgentConfig[];
  workspaceStrategy: HiveLaunchConfig['execution_policy']['workspace_strategy'];
  queenDelegationMode: DelegationMode;
  principalDelegationMode: DelegationMode;
  queenMaxChildren: number;
  queenMaxDepth: number;
  principalMaxChildren: number;
  principalMaxDepth: number;
  // The server resolves its own ladder snapshot; this builder only consumes
  // the scalar policy fields and deliberately accepts callers carrying a
  // preview-only ladder representation.
  tierPolicy?: TTierPolicy;
  workGraphArchetype: string | null;
  workGraphParameters: Record<string, string>;
  prompt?: string;
  withPlanning: boolean;
  smokeTest: boolean;
  withEvaluator: boolean;
  evaluatorConfig?: AgentConfig;
  qaWorkers?: QaWorkerConfig[];
}

export function buildHiveLaunchConfig<
  TTierPolicy extends LaunchTierPolicyFields = TierPolicy,
>(input: BuildHiveLaunchConfigInput<TTierPolicy>): HiveLaunchConfig {
  const workGraphArchetype = input.workGraphArchetype?.trim() || null;
  const workGraphParameters = workGraphArchetype
    ? Object.fromEntries(
        Object.entries(input.workGraphParameters)
          .map(([key, value]) => [key.trim(), value.trim()] as const)
          .filter(([key, value]) => key.length > 0 && value.length > 0),
      )
    : {};

  return {
    name: input.name,
    ...(input.retirementSettings ? { retirement_settings: { ...input.retirementSettings } } : {}),
    color: input.color,
    ...(input.agentTransports?.length ? { agent_transports: [...input.agentTransports] } : {}),
    project_path: input.projectPath,
    queen_config: input.queenConfig,
    ...(input.plannerConfig ? { planner_config: input.plannerConfig } : {}),
    workers: input.principals,
    execution_policy: {
      launch_kind: 'hive',
      workspace_strategy: input.workspaceStrategy,
      queen_delegation: buildDelegationPolicy(
        input.queenDelegationMode,
        input.queenMaxChildren,
        input.queenMaxDepth,
      ),
      principal_delegation: buildDelegationPolicy(
        input.principalDelegationMode,
        input.principalMaxChildren,
        input.principalMaxDepth,
      ),
      tier_policy: input.tierPolicy
        ? {
            enabled: input.tierPolicy.enabled,
            ceiling_percent: input.tierPolicy.ceiling_percent,
            review_floor: input.tierPolicy.review_floor,
            ladder: {},
          }
        : {
            enabled: false,
            ceiling_percent: 34,
            review_floor: 'high',
            ladder: {},
          },
    },
    work_graph_archetype: workGraphArchetype,
    work_graph_parameters: workGraphParameters,
    prompt: input.prompt,
    with_planning: workGraphArchetype ? true : input.withPlanning,
    smoke_test: input.smokeTest,
    with_evaluator: input.withEvaluator,
    evaluator_config: input.withEvaluator ? input.evaluatorConfig : undefined,
    qa_workers: input.withEvaluator ? input.qaWorkers : undefined,
  };
}
