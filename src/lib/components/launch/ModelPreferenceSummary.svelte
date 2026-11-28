<script lang="ts">
  import { onMount } from 'svelte';
  import { isOrchestratorPresetModel } from '$lib/config/clis';
  import {
    fetchModelPreferences,
    OFFLINE_FALLBACK_LINEUP_SLOTS,
    type ModelPreferenceLineupSlot,
    type ModelPreferencesResponse,
  } from '../hiveLaunch';

  export let preferences: ModelPreferencesResponse | null | undefined = undefined;
  export let loading: boolean | undefined = undefined;
  export let error: string | null | undefined = undefined;
  export let onresolve: ((resolved: ModelPreferencesResponse) => void) | undefined = undefined;

  let fetchedPreferences: ModelPreferencesResponse | null = null;
  let fetchedLoading = false;
  let fetchedError: string | null = null;

  onMount(() => {
    if (preferences !== undefined || error !== undefined || loading !== undefined) {
      return;
    }
    let mounted = true;
    fetchedLoading = true;
    fetchModelPreferences()
      .then((resolved) => {
        if (!mounted) return;
        fetchedPreferences = resolved;
        onresolve?.(resolved);
      })
      .catch((err: unknown) => {
        if (!mounted) return;
        fetchedError = err instanceof Error ? err.message : 'Model preferences endpoint unavailable';
      })
      .finally(() => {
        if (mounted) fetchedLoading = false;
      });

    return () => {
      mounted = false;
    };
  });

  $: effectivePreferences = preferences !== undefined ? preferences : fetchedPreferences;
  $: effectiveLoading = loading !== undefined ? loading : fetchedLoading;
  $: effectiveError = error !== undefined ? error : fetchedError;
  $: lineup = effectivePreferences ? effectivePreferences.defaultLineup : OFFLINE_FALLBACK_LINEUP_SLOTS;
  $: isFileSource = effectivePreferences?.source.kind === 'file';
  $: sourceTitle = buildSourceTitle(effectivePreferences);

  function buildSourceTitle(value: ModelPreferencesResponse | null): string | undefined {
    if (!value) return undefined;
    const parts: string[] = [];
    if (value.source.path) parts.push(value.source.path);
    if (value.source.mtime) parts.push(`mtime: ${value.source.mtime}`);
    if (value.source.schemaVersion !== null) parts.push(`schema v${value.source.schemaVersion}`);
    return parts.length > 0 ? parts.join(' · ') : undefined;
  }

  function formatOrchestratorDetail(slot: ModelPreferenceLineupSlot): string | null {
    const planner = slot.orchestrator?.planner;
    const executor = slot.orchestrator?.executor;
    if (planner && executor) return `${planner} → ${executor}`;
    return planner || executor || null;
  }

  function showSlotEffort(slot: ModelPreferenceLineupSlot): boolean {
    if (!slot.effort) return false;
    return !slot.model.toLowerCase().endsWith(`-${slot.effort.toLowerCase()}`);
  }
</script>

<section
  class="model-preference-summary lattice-forced-colors-boundary"
  aria-label="Model preferences"
  aria-busy={effectiveLoading}
>
  <div class="summary-header">
    <span class="summary-title">Model preferences</span>
    {#if effectiveLoading}
      <span class="summary-source muted" role="status">Resolving preferences…</span>
    {:else if isFileSource && effectivePreferences}
      <span class="summary-source" title={sourceTitle}>
        <code class="source-path">{effectivePreferences.source.path ?? '~/.claude/model-preferences.json'}</code>
        {#if effectivePreferences.source.updated}
          <span class="source-meta">updated {effectivePreferences.source.updated}</span>
        {/if}
        {#if effectivePreferences.snapshotAt}
          <span class="source-meta">snapshot {effectivePreferences.snapshotAt}</span>
        {/if}
      </span>
    {:else}
      <span class="summary-source builtin" title={sourceTitle} role="status">
        Source: built-in defaults
        {#if effectiveError}
          <span class="source-meta">(offline fallback)</span>
        {:else if effectivePreferences?.source.path}
          <span class="source-meta">({effectivePreferences.source.path})</span>
        {/if}
      </span>
    {/if}
  </div>

  <ol class="lineup-grid" aria-label="Resolved default principal lineup">
    {#each lineup as slot (slot.slot)}
      {@const orchestratorDetail = formatOrchestratorDetail(slot)}
      {@const isOrchestrator = Boolean(slot.orchestrator) || isOrchestratorPresetModel(slot.cli, slot.model)}
      <li class="lineup-slot lattice-forced-colors-boundary">
        <div class="slot-top">
          <span class="slot-badge">{slot.slot}</span>
          <span class="slot-cli">{slot.cli}</span>
          {#if slot.role && slot.role !== 'builtin'}
            <span class="slot-role">{slot.role}</span>
          {/if}
        </div>
        <div class="slot-model-row">
          <code class="slot-model">{slot.model}</code>
          {#if showSlotEffort(slot)}
            <span class="slot-effort">{slot.effort}</span>
          {/if}
        </div>
        {#if isOrchestrator}
          <div class="slot-orchestrator">
            <span class="orchestrator-hint">plans, then executes</span>
            {#if orchestratorDetail}
              <span class="orchestrator-pair">{orchestratorDetail}</span>
            {/if}
          </div>
        {/if}
      </li>
    {/each}
  </ol>

  {#if effectivePreferences && effectivePreferences.notes.length > 0}
    <ul class="preference-notes" aria-label="Model preference notes">
      {#each effectivePreferences.notes as note}
        <li>
          {#if note.role}<span class="msg-role">{note.role}</span>{/if}
          <span>{note.message}</span>
        </li>
      {/each}
    </ul>
  {/if}

  {#if effectivePreferences && effectivePreferences.warnings.length > 0}
    <ul class="preference-warnings lattice-forced-colors-boundary" aria-label="Model preference warnings">
      {#each effectivePreferences.warnings as warning}
        <li class="warning-item">
          {#if warning.role}<span class="msg-role warning-role">{warning.role}</span>{/if}
          <code class="warning-code">{warning.code}</code>
          <span class="warning-text">{warning.message}</span>
        </li>
      {/each}
    </ul>
  {/if}
</section>

<style>
  .model-preference-summary {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin-top: 12px;
    padding: 10px 12px;
    border: 1px solid var(--line);
    border-radius: var(--control-radius);
    background: var(--canvas);
    color: var(--text-primary);
    font-size: 11.5px;
    line-height: 1.4;
  }

  .summary-header {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    justify-content: space-between;
    gap: 4px 10px;
  }

  .summary-title {
    font-weight: 600;
    color: var(--text-primary);
  }

  .summary-source {
    display: inline-flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 6px;
    min-width: 0;
    color: var(--text-muted);
    font-size: 11px;
  }

  .source-path {
    font-family: var(--font-mono);
    font-size: 10.5px;
    color: var(--text-primary);
    overflow-wrap: anywhere;
  }

  .source-meta,
  .muted {
    color: var(--text-muted);
  }

  .lineup-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 6px;
    margin: 0;
    padding: 0;
    list-style: none;
  }

  @media (max-width: 520px) {
    .lineup-grid {
      grid-template-columns: 1fr;
    }
  }

  .lineup-slot {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
    padding: 6px 8px;
    border: 1px solid var(--line);
    border-radius: var(--radius-sm);
    background: var(--surface, transparent);
  }

  .slot-top {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 5px;
    font-size: 10.5px;
  }

  .slot-badge {
    font-family: var(--font-mono);
    font-weight: 700;
    color: var(--accent);
  }

  .slot-cli {
    font-weight: 600;
    color: var(--text-primary);
  }

  .slot-role {
    color: var(--text-muted);
    font-size: 10px;
    overflow-wrap: anywhere;
  }

  .slot-model-row {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 5px;
    min-width: 0;
  }

  .slot-model {
    font-family: var(--font-mono);
    font-size: 10.5px;
    color: var(--text-primary);
    overflow-wrap: anywhere;
  }

  .slot-effort {
    font-size: 10px;
    color: var(--text-muted);
  }

  .slot-orchestrator {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 6px;
    font-size: 10px;
    color: var(--text-muted);
  }

  .orchestrator-hint {
    font-weight: 600;
    color: var(--accent);
  }

  .orchestrator-pair {
    font-family: var(--font-mono);
    overflow-wrap: anywhere;
  }

  .preference-notes,
  .preference-warnings {
    display: flex;
    flex-direction: column;
    gap: 4px;
    margin: 0;
    padding: 0;
    list-style: none;
    font-size: 10.5px;
  }

  .preference-notes {
    color: var(--text-muted);
  }

  .preference-warnings {
    padding: 6px 8px;
    border: 1px solid color-mix(in srgb, var(--status-warning) 38%, var(--line));
    border-radius: var(--radius-sm);
    background: color-mix(in srgb, var(--status-warning) 10%, transparent);
    color: var(--status-warning);
  }

  .warning-item {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 5px;
  }

  .msg-role {
    font-family: var(--font-mono);
    font-weight: 600;
  }

  .warning-code {
    font-family: var(--font-mono);
    font-size: 10px;
  }

  .warning-text {
    color: var(--text-primary);
  }

  @media (forced-colors: active) {
    .model-preference-summary,
    .lineup-slot,
    .preference-warnings {
      border-color: CanvasText;
      background: Canvas;
      color: CanvasText;
    }
  }
</style>
