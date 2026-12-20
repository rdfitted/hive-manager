import { describe, expect, it } from 'vitest';
import { defaultRoles, OFFLINE_FALLBACK_ROLES } from '$lib/config/clis';
import {
  automaticAdversarialLaneCount,
  buildHiveLaunchConfig,
  createDefaultCodingPrincipal,
  createDefaultHiveFormState,
  createSessionPrincipalConfig,
  hydrateGeneratedCodingPrincipals,
  nextCodingPrincipalIndex,
  normalizeModelPreferences,
  OFFLINE_FALLBACK_PRINCIPAL_LINEUP,
} from './hiveLaunch';
import {
  modelPreferencesBuiltinMissingFixture,
  modelPreferencesContractFixture,
} from './launch/launchFixtures';

describe('default Hive launch contract', () => {
  it('omits planner_config for callers without one and falls back to Sol past the lineup', () => {
    const defaults = createDefaultHiveFormState();
    const config = buildHiveLaunchConfig({
      projectPath: 'C:/code/project',
      queenConfig: defaults.queenConfig,
      principals: [createDefaultCodingPrincipal(4)],
      workspaceStrategy: defaults.workspaceStrategy,
      queenDelegationMode: defaults.queenDelegationMode,
      principalDelegationMode: defaults.principalDelegationMode,
      queenMaxChildren: defaults.queenMaxChildren,
      queenMaxDepth: defaults.queenMaxDepth,
      principalMaxChildren: defaults.principalMaxChildren,
      principalMaxDepth: defaults.principalMaxDepth,
      workGraphArchetype: defaults.workGraphArchetype,
      workGraphParameters: defaults.workGraphParameters,
      withPlanning: false,
      smokeTest: false,
      withEvaluator: false,
    });
    expect('planner_config' in config).toBe(false);
    expect(config.workers[0]).toMatchObject({ cli: 'codex', model: 'gpt-6.2-sol' });
  });

  it('uses the default lineup, shared workspace, and split delegation defaults', () => {
    const defaults = createDefaultHiveFormState();
    const config = buildHiveLaunchConfig({
      projectPath: 'C:/code/project',
      queenConfig: defaults.queenConfig,
      plannerConfig: defaults.plannerConfig,
      principals: defaults.codingPrincipals,
      workspaceStrategy: defaults.workspaceStrategy,
      queenDelegationMode: defaults.queenDelegationMode,
      principalDelegationMode: defaults.principalDelegationMode,
      queenMaxChildren: defaults.queenMaxChildren,
      queenMaxDepth: defaults.queenMaxDepth,
      principalMaxChildren: defaults.principalMaxChildren,
      principalMaxDepth: defaults.principalMaxDepth,
      workGraphArchetype: defaults.workGraphArchetype,
      workGraphParameters: defaults.workGraphParameters,
      withPlanning: true,
      smokeTest: false,
      withEvaluator: true,
    });

    expect(config.queen_config).toEqual({
      cli: 'claude', model: 'opus', flags: ['--settings', '{"effortLevel":"medium"}'], label: 'Queen',
    });
    expect(config.planner_config).toEqual({
      cli: 'claude', model: 'fable', flags: ['--settings', '{"effortLevel":"low"}'], label: 'Master Planner',
    });
    expect(config.workers.map((worker) => [worker.label, worker.cli, worker.model])).toEqual([
      ['Coding Principal 1', 'antigravity', 'gemini-pro-orchestrator-neon'],
      ['Coding Principal 2', 'codex', 'gpt-6.2-sol'],
      ['Coding Principal 3', 'antigravity', 'gemini-4-neon-high'],
      ['Coding Principal 4', 'codex', 'gpt-6.2-sol'],
    ]);
    expect(config.execution_policy).toEqual({
      launch_kind: 'hive',
      workspace_strategy: 'shared_cell',
      queen_delegation: { mode: 'auto', max_children: 3, max_depth: 1 },
      principal_delegation: { mode: 'encouraged', max_children: 2, max_depth: 1 },
      tier_policy: {
        enabled: false,
        ceiling_percent: 34,
        review_floor: 'high',
        ladder: {},
      },
    });
    expect(config.work_graph_archetype).toBeNull();
    expect(config.work_graph_parameters).toEqual({});
  });

  it('transports an enabled tier-routing policy without a client-owned ladder snapshot', () => {
    const defaults = createDefaultHiveFormState();
    const config = buildHiveLaunchConfig({
      projectPath: 'C:/code/project',
      queenConfig: defaults.queenConfig,
      principals: defaults.codingPrincipals,
      workspaceStrategy: defaults.workspaceStrategy,
      queenDelegationMode: defaults.queenDelegationMode,
      principalDelegationMode: defaults.principalDelegationMode,
      queenMaxChildren: defaults.queenMaxChildren,
      queenMaxDepth: defaults.queenMaxDepth,
      principalMaxChildren: defaults.principalMaxChildren,
      principalMaxDepth: defaults.principalMaxDepth,
      tierPolicy: {
        enabled: true,
        ceiling_percent: 72,
        review_floor: 'critical',
        ladder: { stale: 'preview-only' },
      },
      workGraphArchetype: null,
      workGraphParameters: {},
      withPlanning: true,
      smokeTest: false,
      withEvaluator: false,
    });

    expect(config.execution_policy.tier_policy).toEqual({
      enabled: true,
      ceiling_percent: 72,
      review_floor: 'critical',
      ladder: {},
    });
  });

  it('transports a selected work-graph archetype and normalized overrides', () => {
    const defaults = createDefaultHiveFormState();
    const config = buildHiveLaunchConfig({
      projectPath: 'C:/code/project',
      queenConfig: defaults.queenConfig,
      principals: defaults.codingPrincipals,
      workspaceStrategy: defaults.workspaceStrategy,
      queenDelegationMode: defaults.queenDelegationMode,
      principalDelegationMode: defaults.principalDelegationMode,
      queenMaxChildren: defaults.queenMaxChildren,
      queenMaxDepth: defaults.queenMaxDepth,
      principalMaxChildren: defaults.principalMaxChildren,
      principalMaxDepth: defaults.principalMaxDepth,
      workGraphArchetype: ' feature-build ',
      workGraphParameters: {
        ' component ': ' launch surface ',
        empty: ' ',
        ' ': 'ignored',
      },
      withPlanning: false,
      smokeTest: false,
      withEvaluator: false,
    });

    expect(config.work_graph_archetype).toBe('feature-build');
    expect(config.work_graph_parameters).toEqual({ component: 'launch surface' });
    expect(config.with_planning).toBe(true);
  });

  it('drops stale overrides when no archetype is selected', () => {
    const defaults = createDefaultHiveFormState();
    const config = buildHiveLaunchConfig({
      projectPath: 'C:/code/project',
      queenConfig: defaults.queenConfig,
      principals: defaults.codingPrincipals,
      workspaceStrategy: defaults.workspaceStrategy,
      queenDelegationMode: defaults.queenDelegationMode,
      principalDelegationMode: defaults.principalDelegationMode,
      queenMaxChildren: defaults.queenMaxChildren,
      queenMaxDepth: defaults.queenMaxDepth,
      principalMaxChildren: defaults.principalMaxChildren,
      principalMaxDepth: defaults.principalMaxDepth,
      workGraphArchetype: null,
      workGraphParameters: { component: 'must-not-leak' },
      withPlanning: false,
      smokeTest: false,
      withEvaluator: false,
    });

    expect(config.work_graph_archetype).toBeNull();
    expect(config.work_graph_parameters).toEqual({});
    expect(config.with_planning).toBe(false);
  });

  it('normalizes legacy Sol defaults for workers added after launch', () => {
    expect(createSessionPrincipalConfig({
      default_cli: 'claude',
      default_model: 'opus',
      default_principal_cli: 'codex',
      default_principal_model: 'gpt-5.6',
      default_principal_flags: ['-c', 'model_reasoning_effort="xhigh"'],
    })).toEqual({
      cli: 'codex',
      model: 'gpt-5.6-sol',
      flags: ['-c', 'model_reasoning_effort="xhigh"'],
    });
  });

  it('uses GPT-6.2 Sol for a principal when there is no session default', () => {
    expect(createSessionPrincipalConfig(null)).toEqual({
      cli: 'codex',
      model: 'gpt-6.2-sol',
      flags: [],
    });
  });

  it('preserves the legacy session defaults when principal fields are absent', () => {
    expect(createSessionPrincipalConfig({
      default_cli: 'claude',
      default_model: 'fable',
    })).toEqual({
      cli: 'claude',
      model: 'fable',
      flags: [],
    });
  });

  it('chooses an unused principal label after a middle principal is removed', () => {
    expect(nextCodingPrincipalIndex([
      { label: 'Coding Principal 1' },
      { label: 'Coding Principal 3' },
    ])).toBe(1);
  });

  it('fills only the missing adversarial lanes to the one-per-two target', () => {
    expect(automaticAdversarialLaneCount(3, [
      { specialization: 'ui' },
      { specialization: 'adversarial' },
    ])).toBe(1);
    expect(automaticAdversarialLaneCount(3, [
      { specialization: 'adversarial' },
      { specialization: 'adversarial' },
    ])).toBe(0);
  });

  it('marks clis.ts defaultRoles as the explicit offline fallback role map', () => {
    expect(OFFLINE_FALLBACK_ROLES).toBe(defaultRoles);
    expect(OFFLINE_FALLBACK_PRINCIPAL_LINEUP).toEqual([
      { cli: 'antigravity', model: 'gemini-pro-orchestrator-neon' },
      { cli: 'codex', model: 'gpt-6.2-sol' },
      { cli: 'antigravity', model: 'gemini-4-neon-high' },
      { cli: 'codex', model: 'gpt-6.2-sol' },
    ]);
  });

  it('normalizes Lane B model-preferences payloads and rejects non-contract stubs', () => {
    expect(normalizeModelPreferences(structuredClone(modelPreferencesContractFixture)))
      .toEqual(modelPreferencesContractFixture);
    expect(normalizeModelPreferences(structuredClone(modelPreferencesBuiltinMissingFixture)))
      .toEqual(modelPreferencesBuiltinMissingFixture);

    expect(() => normalizeModelPreferences({ clis: [] })).toThrow('Model preferences response was invalid');
    expect(() => normalizeModelPreferences({
      ...modelPreferencesContractFixture,
      defaultLineup: [],
    })).toThrow('Model preferences defaultLineup was empty');
    expect(() => normalizeModelPreferences({
      ...modelPreferencesContractFixture,
      warnings: [{ code: 'invented_warning_code', role: null, message: 'invalid' }],
    })).toThrow('Model preferences response was invalid');
  });

  it('populates coding principals from endpoint defaultLineup without re-deriving in TypeScript', () => {
    const state = createDefaultHiveFormState(modelPreferencesContractFixture);
    expect(state.codingPrincipals).toEqual([
      {
        cli: 'antigravity',
        model: 'gemini-4-neon-high',
        flags: [],
        label: 'Coding Principal 1',
        selectedRole: 'principal',
        promptTemplateOverride: null,
        generatedSlot: 0,
      },
      {
        cli: 'antigravity',
        model: 'gemini-pro-orchestrator',
        flags: [],
        label: 'Coding Principal 2',
        selectedRole: 'principal',
        promptTemplateOverride: null,
        generatedSlot: 1,
      },
      {
        cli: 'antigravity',
        model: 'gemini-4-carbon-high',
        flags: [],
        label: 'Coding Principal 3',
        selectedRole: 'principal',
        promptTemplateOverride: null,
        generatedSlot: 2,
      },
      {
        cli: 'codex',
        model: 'gpt-6.2-sol',
        flags: ['-c', 'model_reasoning_effort="high"'],
        label: 'Coding Principal 4',
        selectedRole: 'principal',
        promptTemplateOverride: null,
        generatedSlot: 3,
      },
    ]);

    // Slots beyond defaultLineup fall back to sessionPrincipal when source === 'file'.
    expect(createDefaultCodingPrincipal(4, modelPreferencesContractFixture)).toMatchObject({
      cli: 'antigravity',
      model: 'gemini-4-neon-high',
      flags: [],
      label: 'Coding Principal 5',
    });
  });

  it('hydrates each generated principal by its original slot and preserves explicit rows', () => {
    const offline = createDefaultHiveFormState().codingPrincipals;
    const edited = { ...offline[1], cli: 'claude', model: 'opus', flags: [], generatedSlot: undefined };
    const metadata = { label: 'My principal', selectedRole: 'backend', promptTemplateOverride: 'Custom prompt' };
    const rows = [offline[2], edited, { ...offline[0], ...metadata }];
    const hydrated = hydrateGeneratedCodingPrincipals(rows, modelPreferencesContractFixture);

    expect(hydrated.map((p) => [p.cli, p.model, p.flags, p.generatedSlot])).toEqual([
      ['antigravity', 'gemini-4-carbon-high', [], 2],
      ['claude', 'opus', [], undefined],
      ['antigravity', 'gemini-4-neon-high', [], 0],
    ]);
    expect(hydrated[1]).toBe(edited);
    expect(hydrated[2]).toMatchObject(metadata);
    expect(hydrateGeneratedCodingPrincipals(hydrated, null)).toEqual(rows);
  });
});
