/**
 * Shared CLI options configuration
 * Single source of truth for frontend CLI lists
 * Model defaults must match backend cli/registry.rs and storage/mod.rs
 */

export interface CliOption {
  value: string;
  label: string;
  description: string;
  /**
   * Default model for this CLI (from backend registry.rs::default_model).
   * Empty string means the CLI has no model flag and the UI should hide the
   * model field.
   */
  defaultModel: string;
}

/**
 * All available CLI options for agent configuration
 */
export const cliOptions: CliOption[] = [
  { value: 'claude', label: 'Claude Code', description: 'Anthropic Claude', defaultModel: 'opus' },
  { value: 'codex', label: 'Codex', description: 'OpenAI GPT-6.3 Astra, GPT-6.2 (Sol / Astra), GPT-6.1 Sol, GPT-6 (Astra / Sol / Luna)', defaultModel: 'gpt-6.2-sol' },
  { value: 'cursor', label: 'Cursor', description: 'Cursor CLI via WSL (Composer 2.5, Gemini 4 Argon)', defaultModel: 'composer-2.5' },
  { value: 'antigravity', label: 'Antigravity', description: 'Google Antigravity CLI (agy): Gemini 4 Neon / Hydrogen / Carbon / Argon, Gemini Helium, Gemini Pro Orchestrator, Gemini 3.8 Flash', defaultModel: 'gemini-pro-orchestrator-neon' },
];

/**
 * Offline / non-Hive fallback CLI and model assignments per role type.
 *
 * Live Hive launches resolve per-role preferences and the default principal
 * lineup from `GET /api/model-preferences` (`~/.claude/model-preferences.json`).
 * Keep these entries in lockstep with backend `default_roles` in `storage/mod.rs`
 * as the offline fallback only.
 */
export interface RoleDefaults {
  cli: string;
  model: string;
}

export const defaultRoles: Record<string, RoleDefaults> = {
  queen: { cli: 'claude', model: 'opus' },
  principal: { cli: 'codex', model: 'gpt-6.2-sol' },
  backend: { cli: 'codex', model: 'gpt-6.2-sol' },
  // Offline fallback only: live Hive roles resolve from /api/model-preferences.
  frontend: { cli: 'codex', model: 'gpt-6.2-sol' },
  coherence: { cli: 'codex', model: 'gpt-6.2-sol' },
  simplify: { cli: 'codex', model: 'gpt-6.2-sol' },
  // Review & QA roles (offline fallback)
  reviewer: { cli: 'codex', model: 'gpt-6.2-sol' },
  'reviewer-quick': { cli: 'codex', model: 'gpt-6.2-sol' },
  resolver: { cli: 'codex', model: 'gpt-6.2-sol' },
  tester: { cli: 'codex', model: 'gpt-6.2-sol' },
  'code-quality': { cli: 'codex', model: 'gpt-6.2-sol' },
  // Evaluator & QA roles - match backend storage/mod.rs default_roles
  evaluator: { cli: 'claude', model: 'opus' },
  'qa-worker': { cli: 'codex', model: 'gpt-6.2-sol' },
  // General purpose (offline fallback)
  general: { cli: 'codex', model: 'gpt-6.2-sol' },
};

/** Explicit alias marking `defaultRoles` as offline fallback only. */
export const OFFLINE_FALLBACK_ROLES: Readonly<Record<string, RoleDefaults>> = defaultRoles;

/** Normalize model aliases that are not accepted by a CLI authentication path. */
export function normalizeModelId(cli: string, model: string): string {
  if (cli === 'codex' && model === 'gpt-6') return 'gpt-6-sol';
  return cli === 'codex' && model === 'gpt-5.6' ? 'gpt-5.6-sol' : model;
}

/**
 * Get the default model for a CLI
 */
export function getDefaultModel(cli: string): string {
  return cliOptions.find(c => c.value === cli)?.defaultModel ?? 'opus';
}

/**
 * Identify Antigravity orchestrator presets (`gemini-pro-orchestrator*`), which
 * plan with a frontier planner model and execute with an executor model.
 */
export function isOrchestratorPresetModel(cli: string, model: string | undefined): boolean {
  return cli === 'antigravity' && typeof model === 'string' && model.startsWith('gemini-pro-orchestrator');
}
