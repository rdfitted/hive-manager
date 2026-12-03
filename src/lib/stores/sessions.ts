import { writable, derived } from 'svelte/store';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { CellStatus, WorkspaceStrategy } from '$lib/types/domain';
import type { TaskTier } from '$lib/workgraph/types';
import { applicationState } from './applicationState';
import { ui } from './ui';

/** One title for live and persisted sessions, including unnamed Windows projects. */
export function sessionDisplayName(session: { name?: string | null; project_path: string; id: string }): string {
  const name = session.name?.trim();
  const folder = session.project_path.replace(/[\\/]+$/, '').split(/[\\/]/).pop();
  return name || folder || session.id.slice(0, 8);
}

export type AgentRole =
  | 'MasterPlanner'
  | 'Queen'
  | 'Evaluator'
  | { Judge: { session_id: string } }
  | { Planner: { index: number } }
  | { Worker: { index: number; parent: string | null } }
  | { QaWorker: { index: number; parent: string | null } }
  | { Fusion: { variant: string } };

export type AgentStatus = 
  | 'Starting' 
  | 'Running' 
  | { WaitingForInput: string } 
  | 'Completed' 
  | { Error: string };

export interface WorkerRole {
  role_type: string;
  label: string;
  default_cli: string;
  prompt_template: string | null;
}

export interface AgentConfig {
  cli: string;
  model?: string;
  flags: string[];
  label?: string;
  name?: string;
  description?: string;
  role?: WorkerRole;
  initial_prompt?: string;
}

export interface AgentInfo {
  provider_session_id?: string | null;
  transcript_session_id?: string | null;
  id: string;
  work_state?: string;
  latest_input_at?: string;
  role: AgentRole;
  status: AgentStatus;
  config: AgentConfig;
  parent_id: string | null;
}

export type DelegationMode = 'disabled' | 'auto' | 'encouraged';

export interface DelegationPolicy {
  mode: DelegationMode;
  max_children?: number;
  max_depth?: number;
}

export interface ProviderTierLadder {
  low: string;
  medium: string;
  high: string;
  critical: string;
}

export interface TierLadder {
  claude: ProviderTierLadder;
  codex: ProviderTierLadder;
}

export type TierLadderSource = 'institutional' | 'embedded_default';

export type TierLadderResolutionIssueKind =
  | 'institutional_unavailable'
  | 'project_knowledge_unavailable'
  | 'source_unreadable'
  | 'unknown_preset'
  | 'non_monotone';

export interface TierLadderResolutionIssue {
  kind: TierLadderResolutionIssueKind;
  source_ref: string;
  detail: string;
}

export interface ResolvedTierLadder {
  ladder: TierLadder | null;
  base_source: TierLadderSource | null;
  applied_override?: string;
  issues?: TierLadderResolutionIssue[];
}

export interface TierPolicy {
  enabled: boolean;
  ceiling_percent: number;
  review_floor: TaskTier;
  ladder: Record<string, ResolvedTierLadder>;
}

export interface HiveExecutionPolicy {
  launch_kind: 'auto' | 'hive' | 'solo';
  workspace_strategy: WorkspaceStrategy;
  queen_delegation: DelegationPolicy;
  principal_delegation: DelegationPolicy;
  tier_policy: TierPolicy;
}

export interface HiveLaunchPolicy extends Omit<HiveExecutionPolicy, 'workspace_strategy'> {
  workspace_strategy: Extract<WorkspaceStrategy, 'shared_cell' | 'isolated_cell'>;
}

export type AgentTransportOption = 'codex_app_server' | 'claude_stream_json';

export interface HiveLaunchConfig {
  retirement_settings?: { enabled: boolean; on_call_agent_id: string | null };
  agent_transports?: AgentTransportOption[];
  name?: string;
  color?: string;
  project_path: string;
  queen_config: AgentConfig;
  planner_config?: AgentConfig;
  workers: AgentConfig[];
  execution_policy: HiveLaunchPolicy;
  work_graph_archetype?: string | null;
  work_graph_parameters?: Record<string, string>;
  prompt?: string;
  with_planning?: boolean;
  with_evaluator?: boolean;
  evaluator_config?: AgentConfig;
  qa_workers?: QaWorkerConfig[];
  smoke_test?: boolean;
}

export interface ResearchLaunchConfig {
  name?: string;
  color?: string;
  project_path: string;
  queen_config: AgentConfig;
  workers: AgentConfig[];
  prompt?: string;
  with_planning?: boolean;
  with_evaluator?: boolean;
  evaluator_config?: AgentConfig;
  qa_workers?: QaWorkerConfig[];
  smoke_test?: boolean;
}

export interface QaWorkerConfig {
  specialization: 'ui' | 'api' | 'a11y' | 'adversarial';
  cli: string;
  model?: string;
  flags: string[];
  label?: string;
}

export interface FusionVariantConfig {
  name: string;
  cli: string;
  model?: string;
  flags?: string[];
}

export interface FusionLaunchConfig {
  name?: string;
  color?: string;
  project_path: string;
  variants: FusionVariantConfig[];
  task_description: string;
  judge_config: { cli: string; model?: string; flags?: string[]; label?: string };
  queen_config?: { cli: string; model?: string; flags?: string[]; label?: string };
  with_planning: boolean;
}

export interface DebateDebaterConfig {
  name: string;
  stance?: string;
  cli: string;
  model?: string;
  flags: string[];
}

export interface DebateLaunchConfig {
  project_path: string;
  name?: string;
  color?: string;
  debaters: DebateDebaterConfig[];
  topic: string;
  rounds: number;
  judge_config: AgentConfig;
  queen_config?: AgentConfig;
  with_planning: boolean;
  default_cli: string;
  default_model?: string;
}

export interface PlannerConfig {
  config: AgentConfig;
  domain: string;
  workers: AgentConfig[];
}

export interface SwarmLaunchConfig {
  name?: string;
  color?: string;
  project_path: string;
  queen_config: AgentConfig;
  planner_count: number;                  // How many planners
  planner_config: AgentConfig;            // Config shared by all planners
  workers_per_planner: AgentConfig[];     // Workers config (applied to each planner)
  prompt?: string;
  with_planning?: boolean;
  with_evaluator?: boolean;
  evaluator_config?: AgentConfig;
  qa_workers?: QaWorkerConfig[];
  smoke_test?: boolean;
}

export interface SoloLaunchConfig {
  agent_transports?: AgentTransportOption[];
  name?: string;
  color?: string;
  projectPath: string;
  taskDescription?: string;
  cli: string;
  model?: string;
  flags?: string[];
  with_evaluator?: boolean;
  evaluator_config?: AgentConfig;
  qa_workers?: QaWorkerConfig[];
}

export type SessionState =
  | 'Planning'
  | 'PlanReady'
  | 'Starting'
  | 'Running'
  | 'SpawningEvaluator'
  | 'QaInProgress'
  | 'QaPassed'
  | { QaFailed: { iteration: number } }
  | 'QaMaxRetriesExceeded'
  | 'PrinceRemediation'
  | 'QaInconclusive'
  | 'Paused'
  | 'Completed'
  | 'Interrupted'
  | 'Closed'
  | { Failed: string };

/** Serde externally-tagged enums from Tauri: unit variants are often `{ Queen: null }`, not `"Queen"`. */
export function serdeEnumVariantName(value: unknown): string | undefined {
  if (typeof value === 'string') return value;
  if (value !== null && typeof value === 'object' && !Array.isArray(value)) {
    const keys = Object.keys(value as Record<string, unknown>);
    if (keys.length === 1) return keys[0];
  }
  return undefined;
}

export function sessionStateToCellStatus(state: SessionState | unknown): CellStatus {
  const key = serdeEnumVariantName(state) ?? 'Unknown';

  switch (key) {
    case 'Planning':
    case 'PlanReady':
      return 'preparing';
    case 'Starting':
    case 'SpawningWorker':
    case 'SpawningPlanner':
    case 'SpawningFusionVariant':
    case 'SpawningJudge':
    case 'SpawningEvaluator':
      return 'launching';
    case 'WaitingForWorker':
    case 'WaitingForPlanner':
    case 'WaitingForFusionVariants':
    case 'Judging':
    case 'MergingWinner':
    case 'QaInProgress':
    case 'PrinceRemediation':
    case 'Running':
      return 'running';
    case 'AwaitingVerdictSelection':
    case 'Paused':
    case 'QaPassed':
    case 'QaInconclusive':
      return 'waiting_input';
    case 'Completed':
    case 'Closed':
      return 'completed';
    case 'QaFailed':
    case 'QaMaxRetriesExceeded':
    case 'Interrupted':
    case 'Failed':
      return 'failed';
    case 'Closing':
      return 'summarizing';
    default:
      return 'queued';
  }
}

/** Mirrors the structured load-time notice; legacy text has no agent identity. */
export interface AgentResumeNotice {
  agent_id: string | null;
  reason: string;
  message: string;
}

export interface Session {
  id: string;
  name?: string;
  color?: string;
  session_type: 
    | { Hive: { worker_count: number } } 
    | { Swarm: { planner_count: number } } 
    | { Fusion: { variants: string[] } }
    | { Debate: { variants: string[] } }
    | { Solo: { cli: string } };
  project_path: string;
  state: SessionState;
  created_at: string;
  /** RFC3339; omitted on older persisted sessions — UI falls back to `created_at`. */
  last_activity_at?: string;
  agents: AgentInfo[];
  default_cli?: string;
  default_model?: string | null;
  default_principal_cli?: string | null;
  default_principal_model?: string | null;
  default_principal_flags?: string[];
  execution_policy?: HiveExecutionPolicy;
  no_git?: boolean;
  /** Git worktree path for the session primary workspace (Tauri Session), when set. */
  worktree_path?: string | null;
  worktree_branch?: string | null;
  /** Present on a resumed session (#125): per-step classification for the resume modal. */
  resume_report?: ResumeReport | null;
  agent_resume_report?: (AgentResumeNotice | string)[];
}

/**
 * I3: return a matching agent's Resume blocker message, otherwise null.
 * Only known backend prerequisite refusals hide Resume. Legacy, informational,
 * transient and unknown notices leave explicit per-agent retry available.
 */
export function resumeBlockedReason(session: Session | null | undefined, agentId: string): string | null {
  const blockingReasons = ['missing_conversation_id', 'missing_working_directory', 'invalid_working_directory'];
  for (const notice of session?.agent_resume_report ?? []) {
    if (typeof notice !== 'string' && notice.agent_id === agentId && blockingReasons.includes(notice.reason)) {
      return notice.message;
    }
  }
  return null;
}

function normalizeAgentResumeNotice(notice: AgentResumeNotice | string): AgentResumeNotice {
  return typeof notice === 'string'
    ? { agent_id: null, reason: 'legacy', message: notice }
    : { ...notice };
}

// ---- #125 run journal + side-effect ledger ----

/** The kind of orchestrator step journaled (mirrors Rust `StepKind`, snake_case). */
export type StepKind =
  | 'worker_spawn'
  | 'evaluator_spawn'
  | 'git_commit'
  | 'git_branch'
  | 'file_write'
  | 'task_injection'
  | 'other';

/** Lifecycle status of a journaled step (mirrors Rust `StepStatus`, snake_case). */
export type StepStatus =
  | 'started'
  | 'completed'
  | 'failed'
  | 'interrupted'
  | 'unknown'
  | 'skipped';

/** Confidence that a recovered side-effect actually landed. */
export type Confidence = 'high' | 'likely' | 'uncertain';

export interface RunJournalEntry {
  run_id: string;
  step_id: string;
  kind: StepKind;
  status: StepStatus;
  /** RFC3339 timestamp. */
  started_at: string;
  finished_at?: string | null;
  detail?: string | null;
}

export interface LedgerEntry {
  run_id: string;
  step_id: string;
  effect_kind: string;
  /** e.g. a commit SHA or branch name. */
  effect_ref?: string | null;
  confirmed: boolean;
  confidence: Confidence;
  recorded_at: string;
}

export interface ResumeReport {
  /** Completed write-steps that will be skipped (not re-run) on resume. */
  skipped: RunJournalEntry[];
  /** Steps started but never finished (app killed mid-step). */
  interrupted: RunJournalEntry[];
  /** Ledger effects that could not be confirmed and need human attention. */
  uncertain: LedgerEntry[];
}

export interface RunJournalResponse {
  journal: RunJournalEntry[];
  ledger: LedgerEntry[];
}

export interface ResumeOptions {
  skipCompletedWriteSteps: boolean;
}

/** Fetch the run journal + ledger for a session (#125). */
export async function getRunJournal(sessionId: string): Promise<RunJournalResponse> {
  return invoke<RunJournalResponse>('get_run_journal', { sessionId });
}

const WRITE_STEP_KINDS = new Set<StepKind>([
  'worker_spawn',
  'evaluator_spawn',
  'git_commit',
  'git_branch',
  'file_write',
]);

export function isResumeReportEmpty(report: ResumeReport): boolean {
  return (
    report.skipped.length === 0 &&
    report.interrupted.length === 0 &&
    report.uncertain.length === 0
  );
}

/**
 * Frontend preview of the backend resume classifier. The backend still performs
 * authoritative verification during `resume_session`; this read-only pass gives
 * the confirmation modal enough per-step context before the operator resumes.
 */
export function buildResumeReportFromJournal(response: RunJournalResponse): ResumeReport {
  const ledgerByStep = new Map(response.ledger.map((entry) => [entry.step_id, entry]));
  const report: ResumeReport = { skipped: [], interrupted: [], uncertain: [] };

  for (const entry of response.journal) {
    const ledger = ledgerByStep.get(entry.step_id);
    const hasUnconfirmedLedger = !!ledger && !ledger.confirmed;

    if (entry.status === 'completed' && WRITE_STEP_KINDS.has(entry.kind)) {
      report.skipped.push({ ...entry, status: 'skipped' });
      continue;
    }

    if (entry.status === 'started' || entry.status === 'unknown' || entry.status === 'interrupted') {
      report.interrupted.push({
        ...entry,
        status: hasUnconfirmedLedger ? 'unknown' : 'interrupted',
      });
      if (hasUnconfirmedLedger && ledger) {
        report.uncertain.push(ledger);
      }
    }
  }

  return report;
}

interface SessionsState {
  sessions: Session[];
  activeSessionId: string | null;
  loading: boolean;
  error: string | null;
  resumeNotice?: { sessionName: string; notices: AgentResumeNotice[] } | null;
}

function createSessionsStore() {
  const { subscribe, set, update } = writable<SessionsState>({
    sessions: [],
    activeSessionId: null,
    loading: false,
    error: null,
  });

  // Listen for session updates from backend
  listen<{ session: Session }>('session-update', (event) => {
    update((state) => {
      const idx = state.sessions.findIndex((s) => s.id === event.payload.session.id);
      if (idx >= 0) {
        state.sessions[idx] = event.payload.session;
      } else {
        state.sessions.push(event.payload.session);
      }
      return { ...state };
    });
  });

  function getState(): SessionsState {
    let current: SessionsState = {
      sessions: [],
      activeSessionId: null,
      loading: false,
      error: null,
    };
    subscribe((state) => (current = state))();
    return current;
  }

  return {
    subscribe,

    async loadSessions() {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        const sessions = await invoke<Session[]>('list_sessions');
        update((state) => ({ ...state, sessions, loading: false }));
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
      }
    },

    async launchHive(projectPath: string, workerCount: number, command: string, prompt?: string) {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        const session = await invoke<Session>('launch_hive', {
          projectPath,
          workerCount,
          command,
          prompt,
        });
        update((state) => {
          // Only add if not already present (event listener may have added it)
          const exists = state.sessions.some((s) => s.id === session.id);
          return {
            ...state,
            sessions: exists ? state.sessions : [...state.sessions, session],
            activeSessionId: session.id,
            loading: false,
          };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    async launchSolo(config: SoloLaunchConfig) {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        // Solo mode is implemented as a Hive session with 0 extra workers (just the Queen acting as the solo agent)
        const hiveConfig: HiveLaunchConfig = {
          ...(config.agent_transports?.length ? { agent_transports: config.agent_transports } : {}),
          name: config.name,
          color: config.color,
          project_path: config.projectPath,
          queen_config: {
            cli: config.cli,
            model: config.model,
            flags: config.flags ?? [],
          },
          // Keep the empty legacy roster for older backends, but launch_kind is
          // now the authoritative Solo discriminator.
          workers: [],
          execution_policy: {
            launch_kind: 'solo',
            workspace_strategy: 'shared_cell',
            queen_delegation: { mode: 'disabled' },
            principal_delegation: { mode: 'disabled' },
            tier_policy: {
              enabled: false,
              ceiling_percent: 34,
              review_floor: 'high',
              ladder: {},
            },
          },
          prompt: config.taskDescription,
          with_planning: false,
          with_evaluator: config.with_evaluator,
          evaluator_config: config.evaluator_config,
          qa_workers: config.qa_workers,
        };
        
        const session = await invoke<Session>('launch_hive_v2', { config: hiveConfig });
        update((state) => {
          const exists = state.sessions.some((s) => s.id === session.id);
          return {
            ...state,
            sessions: exists ? state.sessions : [...state.sessions, session],
            activeSessionId: session.id,
            loading: false,
          };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    async stopSession(sessionId: string) {
      try {
        await invoke('stop_session', { id: sessionId });
        update((state) => {
          const session = state.sessions.find((s) => s.id === sessionId);
          if (session) {
            session.state = 'Completed';
          }
          return { ...state };
        });
      } catch (err) {
        update((state) => ({ ...state, error: String(err) }));
        throw err;
      }
    },

    async closeSession(sessionId: string) {
      try {
        await invoke('close_session', { id: sessionId });
        update((state) => {
          const session = state.sessions.find((s) => s.id === sessionId);
          if (session) {
            session.state = 'Closed';
          }
          return { ...state };
        });
      } catch (err) {
        update((state) => ({ ...state, error: String(err) }));
        throw err;
      }
    },

    async launchHiveV2(config: HiveLaunchConfig) {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        const session = await invoke<Session>('launch_hive_v2', { config });
        update((state) => {
          const exists = state.sessions.some((s) => s.id === session.id);
          return {
            ...state,
            sessions: exists ? state.sessions : [...state.sessions, session],
            activeSessionId: session.id,
            loading: false,
          };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    async launchResearch(config: ResearchLaunchConfig) {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        const session = await invoke<Session>('launch_research', { config });
        update((state) => {
          const exists = state.sessions.some((s) => s.id === session.id);
          return {
            ...state,
            sessions: exists ? state.sessions : [...state.sessions, session],
            activeSessionId: session.id,
            loading: false,
          };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    async launchSwarm(config: SwarmLaunchConfig) {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        const session = await invoke<Session>('launch_swarm', { config });
        update((state) => {
          const exists = state.sessions.some((s) => s.id === session.id);
          return {
            ...state,
            sessions: exists ? state.sessions : [...state.sessions, session],
            activeSessionId: session.id,
            loading: false,
          };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    async launchFusion(config: FusionLaunchConfig) {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        const session = await invoke<Session>('launch_fusion', { config });
        update((state) => {
          const exists = state.sessions.some((s) => s.id === session.id);
          return {
            ...state,
            sessions: exists ? state.sessions : [...state.sessions, session],
            activeSessionId: session.id,
            loading: false,
          };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    async launchDebate(config: DebateLaunchConfig) {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        const session = await invoke<Session>('launch_debate', { config });
        update((state) => {
          const exists = state.sessions.some((s) => s.id === session.id);
          return {
            ...state,
            sessions: exists ? state.sessions : [...state.sessions, session],
            activeSessionId: session.id,
            loading: false,
          };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    setActiveSession(sessionId: string | null) {
      update((state) => ({ ...state, activeSessionId: sessionId }));
      // Route navigation-state persistence at this session and (re)start the
      // snapshot-hydrate + watermark poll loop. On switch the store resets to 0.
      ui.setPersistSession(sessionId);
      if (sessionId) {
        applicationState.start(sessionId);
      } else {
        applicationState.stop();
      }
    },

    removeSession(sessionId: string) {
      update((state) => ({
        ...state,
        sessions: state.sessions.filter((s) => s.id !== sessionId),
        activeSessionId: state.activeSessionId === sessionId ? null : state.activeSessionId,
      }));
    },

    async continueAfterPlanning(sessionId: string) {
      update((state) => ({ ...state, loading: true, error: null }));
      try {
        const session = await invoke<Session>('continue_after_planning', { sessionId });
        update((state) => {
          const idx = state.sessions.findIndex((s) => s.id === session.id);
          if (idx >= 0) {
            state.sessions[idx] = session;
          }
          return { ...state, loading: false };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    async markPlanReady(sessionId: string) {
      try {
        await invoke('mark_plan_ready', { sessionId });
        update((state) => {
          const session = state.sessions.find((s) => s.id === sessionId);
          if (session) {
            session.state = 'PlanReady';
          }
          return { ...state };
        });
      } catch (err) {
        update((state) => ({ ...state, error: String(err) }));
        throw err;
      }
    },

    async getResumeReport(sessionId: string): Promise<ResumeReport | null> {
      const loadedSession = getState().sessions.find((session) => session.id === sessionId);
      if (loadedSession?.resume_report) {
        return loadedSession.resume_report;
      }

      const response = await getRunJournal(sessionId);
      const report = buildResumeReportFromJournal(response);
      return isResumeReportEmpty(report) ? null : report;
    },

    async resumeSession(sessionId: string, _options?: ResumeOptions) {
      update((state) => ({ ...state, loading: true, error: null, resumeNotice: null }));
      try {
        const session = await invoke<Session>('resume_session', { sessionId });
        update((state) => {
          const exists = state.sessions.some((s) => s.id === session.id);
          return {
            ...state,
            sessions: exists ? state.sessions : [...state.sessions, session],
            activeSessionId: session.id,
            loading: false,
            resumeNotice: session.agent_resume_report?.length ? {
              sessionName: sessionDisplayName(session),
              notices: session.agent_resume_report.map(normalizeAgentResumeNotice),
            } : null,
          };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, loading: false, error: String(err) }));
        throw err;
      }
    },

    dismissResumeNotice() {
      update((state) => ({ ...state, resumeNotice: null }));
    },

    async resumeAgent(sessionId: string, agentId: string) {
      try {
        const session = await invoke<Session>('resume_agent', { sessionId, agentId });
        update((state) => ({
          ...state,
          sessions: state.sessions.map((current) => current.id === session.id ? session : current),
          error: null,
        }));
        return session;
      } catch (err) {
        update((state) => ({ ...state, error: String(err) }));
        throw err;
      }
    },

    async applyFusionWinner(sessionId: string, variantName: string) {
      try {
        await invoke('apply_fusion_winner', { sessionId, variantName });
      } catch (err) {
        update((state) => ({ ...state, error: String(err) }));
        throw err;
      }
    },

    async updateSessionMetadata(id: string, name?: string | null, color?: string | null) {
      try {
        const session = await invoke<Session>('update_session_metadata', { id, name, color });
        update((state) => {
          const idx = state.sessions.findIndex((s) => s.id === session.id);
          if (idx >= 0) {
            state.sessions[idx] = session;
          }
          return { ...state };
        });
        return session;
      } catch (err) {
        update((state) => ({ ...state, error: String(err) }));
        throw err;
      }
    },
  };
}

export const sessions = createSessionsStore();

export const activeSession = derived(sessions, ($sessions) =>
  $sessions.sessions.find((s) => s.id === $sessions.activeSessionId) ?? null
);

export const activeAgents = derived(activeSession, ($activeSession) =>
  $activeSession?.agents ?? []
);

export interface BranchInfo {
  name: string;
  short_hash: string;
  is_current: boolean;
}

export const currentBranch = writable<string>('');
export const availableBranches = writable<BranchInfo[]>([]);
