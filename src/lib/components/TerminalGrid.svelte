<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { onDestroy, tick, untrack } from 'svelte';
  import { Play, Plus, X } from 'phosphor-svelte';

  import { layout } from '$lib/stores/layout';
  import { agentEvents } from '$lib/stores/agentEvents';
  import {
    scratchTerminals,
    shellCommand,
    type ScratchShell,
    type ScratchTerminalPane,
  } from '$lib/stores/scratchTerminals';
  import { sessions, serdeEnumVariantName, resumeBlockedReason, type AgentInfo, type Session } from '$lib/stores/sessions';
  import { TERMINAL_SESSION_STATES } from '$lib/stores/terminalPool';
  import IconButton from './ui/IconButton.svelte';
  import AgentActivityLine from './agent/AgentActivityLine.svelte';
  import AttentionCard from './attention/AttentionCard.svelte';
  import { createFlushState, flushKey } from './attention/flushState';
  import { attentionVisible } from './attention/visibility';
  import { startupExitCode, workStateFor, agentActivity, now, staleRunningAgents } from '$lib/stores/agentActivity';
  import { heartbeatStore } from '$lib/stores/conversations';
  import Terminal from './Terminal.svelte';
  import AgentPaneBody from './chat/AgentPaneBody.svelte';
  import ChatPane from './chat/ChatPane.svelte';
  import PaneToggle from './chat/PaneToggle.svelte';
  import TerminalStatusLine from './chat/TerminalStatusLine.svelte';
  import type { PaneMode } from './chat/paneMode';
  import { protocolAttention } from './chat/transcript';
  import { toolbarFacts } from './composer/toolbarFacts';
  import CommandBar, { type GridComposerRoute } from './opswall/CommandBar.svelte';

  interface Props {
    session: Session;
    /** False while this grid is pooled behind another session or a non-terminal tab (#286). */
    visible?: boolean;
    focusedAgentId: string | null;
    onSelect: (id: string) => void;
    resourceFilter?: 'attention' | 'waiting' | 'stale' | null;
    revealRequest?: { agentId: string; nonce: number } | null;
    onSeats?: (s: { attention: ReadonlySet<string>; stale: ReadonlySet<string> }) => void;
  }

  interface AgentTerminalPane {
    kind: 'agent';
    id: string;
    title: string;
    agent: AgentInfo;
  }

  type TerminalPane = AgentTerminalPane | ScratchTerminalPane;

  interface TerminalReadyWaiter {
    resolve: () => void;
    reject: (error: Error) => void;
    timeout: ReturnType<typeof setTimeout>;
  }

  const TERMINAL_READY_TIMEOUT_MS = 10_000;
  const isWindows = typeof navigator !== 'undefined' && navigator.platform.toLowerCase().startsWith('win');
  const readyTerminalIds = new Set<string>();
  const terminalReadyWaiters = new Map<string, TerminalReadyWaiter>();
  const flushState = createFlushState();

  let { session, visible = true, focusedAgentId, onSelect, resourceFilter = null, revealRequest, onSeats }: Props = $props();

  let agents = $derived(session.agents);

  let selectedShell = $state<ScratchShell>(isWindows ? 'powershell' : 'login');
  let openingScratch = $state(false);
  let openingScratchId = $state<string | null>(null);
  let scratchError = $state<string | null>(null);
  let previousFocusedAgentId = $state<string | null>(null);
  let paneModes = $state<Record<string, PaneMode>>({});
  let lastLines = $state<Partial<Record<string, string>>>({});
  let terminalFocusId = $state<string | null>(null);
  let resumingAgents = $state<Record<string, boolean>>({});
  let resumeErrors = $state<Record<string, string>>({});
  let commandTargetId = $state<string | null>(null);
  let drafts = $state<Record<string, string>>({});
  let delivery = $state<Record<string, string>>({});
  let handledRevealNonce: number | undefined;
  let workspace: HTMLDivElement;
  let workerViewport: HTMLDivElement;
  let collapseOverrides = $state<Partial<Record<string, boolean>>>({});
  let savedWorkerScrollTop: number | undefined;
  const staleSeats = $derived.by(() => {
    const last = Object.fromEntries(session.agents.map(agent => {
      const history = $agentEvents.sessionId === session.id ? $agentEvents.histories[agent.id]?.events ?? [] : [];
      const times = [Date.parse($heartbeatStore.agents[agent.id]?.timestamp ?? ''), Date.parse(agent.latest_input_at ?? ''), $agentActivity[agent.id]?.lastActivityAt ?? NaN, ...history.map(event => Date.parse(event.ts))].filter(Number.isFinite);
      return [agent.id, times.length ? Math.max(...times) : null];
    }));
    return staleRunningAgents(session.agents.map(agent => ({ ...agent, work_state: workStateFor(agent, $heartbeatStore.agents[agent.id]) })), last, $now, Date.parse(session.created_at));
  });
  function hasAgentAttention(agent: AgentInfo) {
    const scoped = $agentEvents.sessionId === session.id;
    const feed = scoped ? $agentEvents.feeds[agent.id] : undefined;
    const chatAvailable = !!feed && feed.capabilities.event_source !== 'none';
    const history = scoped ? $agentEvents.histories[agent.id]?.events ?? [] : [];
    return attentionVisible(agent, $heartbeatStore.staleAgents, workStateFor(agent, $heartbeatStore.agents[agent.id]), {
      chatAvailable, eventAttention: protocolAttention(history),
      feedError: chatAvailable ? $agentEvents.error ?? $agentEvents.histories[agent.id]?.error : null,
    }) || !!$flushState[flushKey(session.id, agent.id)];
  }
  const attentionSeats = $derived(new Set(session.agents.filter(hasAgentAttention).map(agent => agent.id)));

  $effect(() => {
    const report = onSeats;
    if (!report) return;
    const seats = { attention: attentionSeats, stale: staleSeats };
    untrack(() => report(seats));
  });

  $effect(() => {
    const request = revealRequest;
    if (!request || request.nonce === handledRevealNonce) return;
    handledRevealNonce = request.nonce;
    untrack(() => revealAgent(request.agentId));
  });

  function revealAgent(id: string) {
    const pane = panes.find(candidate => candidate.id === id);
    if (!pane) return;
    if (!focusMode && gridMaximizedId && gridMaximizedId !== id) {
      savedWorkerScrollTop = undefined;
      layout.setMaximizedTerminalId(null);
    }
    if (pane.kind === 'agent' && !isQueen(pane)) collapseOverrides[id] = false;
    focusPane(pane);
    void tick().then(() => {
      workerViewport?.querySelector<HTMLElement>(`[data-agent-id=${JSON.stringify(id)}] .terminal-pane-focus`)
        ?.scrollIntoView?.({ block: 'nearest', inline: 'nearest', behavior: 'smooth' });
    });
  }

  function deliveryLabel(agent: AgentInfo): string | null {
    if (typeof agent.status === 'object' && 'WaitingForInput' in agent.status) {
      if (agent.status.WaitingForInput.startsWith('injected_delivery_failed:')) return 'Delivery failed';
      if (agent.status.WaitingForInput.startsWith('awaiting_injected_turn')) return 'Awaiting turn';
    }
    return delivery[`${session.id}:${agent.id}`] ?? null;
  }

  async function resumeAgent(event: MouseEvent, agentId: string) {
    event.stopPropagation();
    if (resumingAgents[agentId]) return;
    resumingAgents[agentId] = true;
    delete resumeErrors[agentId];
    try {
      await sessions.resumeAgent(session.id, agentId);
    } catch (error) {
      resumeErrors[agentId] = String(error);
    } finally {
      resumingAgents[agentId] = false;
    }
  }

  let sessionId = $derived(session.id);
  let sessionState = $derived(serdeEnumVariantName(session.state));
  let scratchSessionAvailable = $derived(!TERMINAL_SESSION_STATES.has(sessionState ?? ''));
  let scratchPanes = $derived(sessionId ? ($scratchTerminals.panesBySession[sessionId] ?? []) : []);
  let focusedScratchId = $derived(sessionId ? ($scratchTerminals.focusedBySession[sessionId] ?? null) : null);
  const agentPanes = $derived(agents.map((agent): AgentTerminalPane => ({
      kind: 'agent',
      id: agent.id,
      title: getRoleLabel(agent),
      agent,
  })));
  // Each id stays in its role's keyed block for its entire lifetime.
  const queenPanes = $derived(agentPanes.filter(isQueen));
  const gridComposerId = $derived(queenPanes[0]?.id ?? agentPanes[0]?.id);
  const workerPanes = $derived([...agentPanes.filter(pane => !isQueen(pane)), ...scratchPanes]);
  const panes = $derived([...queenPanes, ...workerPanes]);
  let maximizedTerminalId = $derived($layout.maximizedTerminalId);
  let focusMode = $derived($layout.sessionViewMode === 'focus');
  // The maximize id is global; only honour it when it names one of this grid's panes,
  // so a pooled grid never collapses because another session maximized something.
  let gridMaximizedId = $derived(
    maximizedTerminalId !== null && panes.some((pane) => pane.id === maximizedTerminalId)
      ? maximizedTerminalId
      : null
  );
  // Focus reuses the maximize geometry, never the global maximize state or a filtered
  // pane list. Hidden panes retain their Terminal instances and live scrollback.
  function displayedPaneId() {
    if (!focusMode) return gridMaximizedId;
    const scratchId = focusedScratchId;
    if (scratchPanes.some(pane => pane.id === scratchId)) return scratchId;
    const agentId = focusedAgentId;
    if (agents.some(agent => agent.id === agentId)) return agentId;
    return agentPanes[0]?.id ?? scratchPanes[0]?.id ?? null;
  }
  const fullStage = $derived(displayedPaneId() !== null);
  const queenFullStage = $derived(queenPanes.some(pane => pane.id === displayedPaneId()));

  $effect.pre(() => {
    if (fullStage) {
      savedWorkerScrollTop ??= workerViewport?.scrollTop ?? 0;
    } else if (savedWorkerScrollTop !== undefined) {
      const top = savedWorkerScrollTop;
      savedWorkerScrollTop = undefined;
      void tick().then(() => {
        if (workerViewport && !fullStage) workerViewport.scrollTop = top;
      });
    }
  });

  $effect(() => {
    if (!visible) return;
    const maximizedId = maximizedTerminalId;
    if (maximizedId && !panes.some((pane) => pane.id === maximizedId)) {
      layout.setMaximizedTerminalId(null);
    }
  });

  $effect(() => {
    const currentSessionId = sessionId;
    const currentSessionState = sessionState;
    if (!currentSessionId || !TERMINAL_SESSION_STATES.has(currentSessionState ?? '')) return;

    const ownedPanes = $scratchTerminals.panesBySession[currentSessionId] ?? [];
    if (ownedPanes.length > 0) {
      for (const pane of ownedPanes) {
        forgetTerminalReady(pane.id, new Error(`Session ${currentSessionId} is no longer running`));
        void invoke('kill_pty', { id: pane.id }).catch((error) => {
          scratchError = error instanceof Error ? error.message : String(error);
        });
      }
      scratchTerminals.clearSession(currentSessionId);
    }
    if (maximizedTerminalId?.startsWith(`scratch:${currentSessionId}:`)) {
      layout.setMaximizedTerminalId(null);
    }
  });

  $effect(() => {
    const nextFocusedAgentId = focusedAgentId;
    if (nextFocusedAgentId !== previousFocusedAgentId) {
      previousFocusedAgentId = nextFocusedAgentId;
      if (sessionId) scratchTerminals.focus(sessionId, null);
      if (agents.some(agent => agent.id === nextFocusedAgentId)) commandTargetId = nextFocusedAgentId;
    }
  });

  function getRoleLabel(agent: AgentInfo) {
    if (agent.config?.label) return agent.config.label;
    if (agent.config?.name && agent.config?.description) return `${agent.config.name} — ${agent.config.description}`;
    if (agent.config?.name) return agent.config.name;
    if (serdeEnumVariantName(agent.role) === 'Queen') return 'Queen';
    if (typeof agent.role === 'object' && agent.role !== null) {
      if ('Judge' in agent.role) return 'Judge';
      if ('Planner' in agent.role) return `Planner ${agent.role.Planner.index}`;
      if ('Worker' in agent.role) return `Worker ${agent.role.Worker.index}`;
      if ('QaWorker' in agent.role) return `QA Worker ${agent.role.QaWorker.index}`;
    }
    if (serdeEnumVariantName(agent.role) === 'Evaluator') return 'Evaluator';
    return 'Agent';
  }

  function isQueen(pane: TerminalPane) {
    return pane.kind === 'agent' && serdeEnumVariantName(pane.agent.role) === 'Queen';
  }

  function isQuiet(agent: AgentInfo) {
    const status = serdeEnumVariantName(agent.status);
    const heartbeat = $heartbeatStore.agents[agent.id];
    // A working projection alone is also the legacy fallback. Require newer input to supersede an idle heartbeat.
    const reactivated = heartbeat?.work_state === 'working'
      && Date.parse(heartbeat.latest_input_at ?? '') > Date.parse(heartbeat.timestamp);
    return status === 'Idle' || status === 'Completed' || (heartbeat?.status === 'idle' && !reactivated)
      || ['finished', 'retired', 'idle'].includes(workStateFor(agent, heartbeat) ?? '');
  }

  function changePaneMode(id: string, mode: PaneMode) {
    paneModes[id] = mode;
    if (terminalFocusId === id) terminalFocusId = null;
  }

  function openSplit(id: string) {
    changePaneMode(id, 'split');
    // The composer shortcut is hidden in Split, so retain focus on its header control.
    workspace?.querySelector<HTMLButtonElement>(`[data-agent-id=${JSON.stringify(id)}] .pane-toggle [aria-label="Split"]`)?.focus();
  }

  function focusPane(pane: TerminalPane) {
    if (pane.kind === 'scratch') {
      scratchTerminals.focus(pane.sessionId, pane.id);
      return;
    }

    if (sessionId) scratchTerminals.focus(sessionId, null);
    commandTargetId = pane.id;
    onSelect(pane.id);
  }

  function messageWorker(event: MouseEvent, pane: TerminalPane) {
    event.stopPropagation();
    const id = gridComposerId;
    if (!id) return;
    focusPane(pane);
    if (gridMaximizedId && gridMaximizedId !== id) layout.setMaximizedTerminalId(null);
    if (paneModes[id] !== 'split') changePaneMode(id, 'chat');
    void tick().then(() => workspace
      ?.querySelector<HTMLElement>(`[data-agent-id=${JSON.stringify(id)}] .chat-composer [data-composer]`)?.focus());
  }

  function isPaneFocused(pane: TerminalPane) {
    if (focusMode) return pane.id === displayedPaneId();
    return pane.kind === 'scratch'
      ? pane.id === focusedScratchId
      : focusedScratchId === null && pane.id === focusedAgentId;
  }

  function toggleMaximized(event: MouseEvent, pane: TerminalPane) {
    event.stopPropagation();
    focusPane(pane);
    layout.toggleMaximizedTerminal(pane.id);
  }

  function restoreMaximizedOnEscape(event: KeyboardEvent) {
    if (
      focusMode ||
      !visible ||
      event.key !== 'Escape' ||
      !displayedPaneId() ||
      event.defaultPrevented ||
      document.querySelector('[aria-modal="true"]') !== null
    ) return;

    event.preventDefault();
    layout.setMaximizedTerminalId(null);
  }

  function markTerminalReady(id: string) {
    readyTerminalIds.add(id);
    const waiter = terminalReadyWaiters.get(id);
    if (!waiter) return;

    clearTimeout(waiter.timeout);
    terminalReadyWaiters.delete(id);
    waiter.resolve();
  }

  function waitForTerminalReady(id: string): Promise<void> {
    if (readyTerminalIds.has(id)) return Promise.resolve();

    return new Promise((resolve, reject) => {
      const timeout = setTimeout(() => {
        terminalReadyWaiters.delete(id);
        reject(new Error('Terminal listeners did not become ready in time'));
      }, TERMINAL_READY_TIMEOUT_MS);
      terminalReadyWaiters.set(id, { resolve, reject, timeout });
    });
  }

  function forgetTerminalReady(id: string, error?: Error) {
    readyTerminalIds.delete(id);
    const waiter = terminalReadyWaiters.get(id);
    if (!waiter) return;

    clearTimeout(waiter.timeout);
    terminalReadyWaiters.delete(id);
    waiter.reject(error ?? new Error(`Terminal ${id} was removed before it became ready`));
  }

  function removeScratchPane(pane: ScratchTerminalPane) {
    forgetTerminalReady(pane.id);
    scratchTerminals.remove(pane.sessionId, pane.id);
    if (maximizedTerminalId === pane.id) layout.setMaximizedTerminalId(null);
  }

  function handlePaneStatus(pane: TerminalPane, status: string) {
    if (pane.kind === 'scratch' && status === 'Completed') {
      void finalizeCompletedScratchPane(pane);
    }
  }

  async function finalizeCompletedScratchPane(pane: ScratchTerminalPane) {
    try {
      // The PTY reader reports Completed after a shell exits naturally. Route that
      // through kill as well so the manager drops its dead handle and ownership record.
      await invoke('kill_pty', { id: pane.id });
    } catch (error) {
      scratchError = error instanceof Error ? error.message : String(error);
    } finally {
      removeScratchPane(pane);
    }
  }

  async function openScratchTerminal() {
    if (!scratchSessionAvailable || openingScratch) return;

    const cwd = session.worktree_path?.trim() || session.project_path;
    const pane = scratchTerminals.add(session.id, cwd, selectedShell);
    const { command, args } = shellCommand(selectedShell);

    openingScratch = true;
    openingScratchId = pane.id;
    scratchError = null;

    try {
      // Mount Terminal and its event listeners before the shell starts emitting output.
      await tick();
      await waitForTerminalReady(pane.id);
      await invoke<string>('create_pty', {
        id: pane.id,
        command,
        args,
        cwd,
        cols: 120,
        rows: 30,
        role: 'scratch_shell',
        shell: selectedShell,
        sessionId: session.id,
      });
    } catch (error) {
      removeScratchPane(pane);
      scratchError = error instanceof Error ? error.message : String(error);
    } finally {
      openingScratch = false;
      if (openingScratchId === pane.id) openingScratchId = null;
    }
  }

  async function closeScratchTerminal(event: MouseEvent, pane: ScratchTerminalPane) {
    event.stopPropagation();
    if (openingScratchId === pane.id) return;
    scratchError = null;

    try {
      await invoke('kill_pty', { id: pane.id });
      removeScratchPane(pane);
    } catch (error) {
      scratchError = error instanceof Error ? error.message : String(error);
    }
  }

  onDestroy(() => {
    for (const [id, waiter] of terminalReadyWaiters) {
      clearTimeout(waiter.timeout);
      waiter.reject(new Error(`Terminal ${id} was destroyed before it became ready`));
    }
    terminalReadyWaiters.clear();
    readyTerminalIds.clear();
  });
</script>

<svelte:window onkeydown={restoreMaximizedOnEscape} />

<div class="terminal-workspace" bind:this={workspace}>
  {#if scratchError}
    <div class="scratch-error status-badge status-error" role="alert">Could not update scratch terminal: {scratchError}</div>
  {/if}

  <div
    class="terminal-grid"
    class:queen-only={fullStage ? queenFullStage : workerPanes.length === 0}
    class:workers-only={fullStage ? !queenFullStage : queenPanes.length === 0}
    class:has-maximized={fullStage}
    class:empty={panes.length === 0}
  >
    <div class="queen-area" hidden={queenPanes.length === 0 || (fullStage && !queenFullStage)}>
      {#each queenPanes as pane (pane.id)}
        {@render paneCard(pane)}
      {/each}
    </div>
    <!-- The stack head sits above the workers, so the Queen keeps the full stage height. -->
    <div class="terminal-toolbar">
      {#if focusMode && panes.length > 0}
        <label class="pane-picker">
          <span class="sr-only">Focused terminal</span>
          <select
            class="lattice-input"
            value={displayedPaneId() ?? ''}
            onchange={(event) => {
              const pane = panes.find((candidate) => candidate.id === event.currentTarget.value);
              if (pane) focusPane(pane);
            }}
          >
            {#each panes as pane (pane.id)}
              <option value={pane.id}>{pane.title}{pane.kind === 'scratch' ? ' (scratch)' : ''}</option>
            {/each}
          </select>
        </label>
      {:else if workerPanes.length > 0}
        <span class="toolbar-label">Workers <small>{workerPanes.length}</small></span>
      {:else}
        <span class="toolbar-label">Terminals</span>
      {/if}
      <div class="scratch-controls">
        <label class="shell-picker">
          <span class="sr-only">Scratch terminal shell</span>
          <select class="lattice-input" bind:value={selectedShell} disabled={!scratchSessionAvailable || openingScratch}>
            {#if isWindows}
              <option value="powershell">PowerShell</option>
              <option value="cmd">Command Prompt</option>
            {:else}
              <option value="login">Login Shell</option>
            {/if}
          </select>
        </label>
        <IconButton
          type="button"
          class="open-terminal-button"
          label={openingScratch ? 'Opening…' : 'Open Terminal'}
          tooltip={openingScratch ? 'Opening…' : 'Open Terminal'}
          icon={Plus}
          size="sm"
          aria-busy={openingScratch}
          disabled={!scratchSessionAvailable || openingScratch}
          onclick={openScratchTerminal}
        />
      </div>
    </div>
    <div class="worker-viewport lattice-scroll-content" bind:this={workerViewport} hidden={workerPanes.length === 0 || queenFullStage}>
      {#each workerPanes as pane (pane.id)}
        {@render paneCard(pane)}
      {/each}
    </div>
    {#if panes.length === 0}
      <div class="empty-state">
        <span>No terminals are running.</span>
        <span>Open a scratch terminal to work in this session.</span>
      </div>
    {/if}
  </div>
</div>

{#snippet paneCard(pane: TerminalPane)}
      {@const focused = isPaneFocused(pane)}
      {@const feed = pane.kind === 'agent' && $agentEvents.sessionId === session.id ? $agentEvents.feeds[pane.id] : undefined}
      {@const chatEligible = !!feed && feed.capabilities.event_source !== 'none'}
      {@const ownsGridComposer = pane.id === gridComposerId}
      {@const gridComposer = !focusMode && ownsGridComposer}
      {@const chatAvailable = chatEligible || gridComposer}
      {@const hasTerminal = feed?.capabilities.has_terminal !== false}
      {@const history = $agentEvents.sessionId === session.id ? $agentEvents.histories[pane.id]?.events ?? [] : []}
      {@const defaultMode = hasTerminal && feed?.capabilities.event_source === 'transcript' && history.length === 0 ? 'terminal' : 'chat'}
      {@const requestedMode = paneModes[pane.id] ?? defaultMode}
      {@const mode = !chatAvailable ? 'terminal' : !hasTerminal && (requestedMode === 'terminal' || requestedMode === 'split') ? 'chat' : requestedMode}
      {@const chatShowing = chatAvailable && mode !== 'terminal'}
      {@const terminalInputEnabled = hasTerminal && (mode === 'split' || mode === 'terminal')}
      {@const eventAttention = protocolAttention(history)}
      {@const feedError = chatEligible ? $agentEvents.error ?? $agentEvents.histories[pane.id]?.error : null}
      {@const queen = isQueen(pane)}
      {@const showAttention = pane.kind === 'agent' && attentionSeats.has(pane.id)}
      {@const quiet = pane.kind === 'agent' && !showAttention && isQuiet(pane.agent)}
      {@const collapsible = pane.kind === 'agent' && !queen && !gridComposer && !fullStage && !showAttention}
      {@const collapsed = collapsible && (collapseOverrides[pane.id] ?? quiet)}
      {@const eclipsed = fullStage && pane.id !== displayedPaneId()}
      {@const footTools = !focusMode && pane.kind === 'agent' && !queen && !collapsed}
      {@const paneVisible = visible && !eclipsed && !collapsed}
      {@const gridAttention = !focusMode && visible && showAttention && pane.kind === 'agent'
        && (!queen || chatEligible || startupExitCode(pane.agent) !== null || !!$flushState[flushKey(session.id, pane.id)])}
      <!-- Container click is a convenience; the dedicated header button carries
           accessible focus semantics without wrapping the terminal or other controls. -->
      <!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events -->
      <div
        class={`terminal-item lattice-panel${focused ? ' lattice-panel--active' : ''}`}
        class:maximized={pane.id === displayedPaneId()}
        class:hidden-by-maximize={eclipsed}
        class:queen-column={queen}
        class:attention-column={!focusMode && showAttention}
        class:quiet-column={!focusMode && quiet}
        class:collapsed
        class:tall-card={pane.kind === 'scratch' || (footTools && (mode !== 'chat' || showAttention))}
        class:resource-match={!focusMode && resourceFilter !== null && pane.kind === 'agent' && (resourceFilter === 'attention' ? attentionSeats.has(pane.id) : resourceFilter === 'stale' ? staleSeats.has(pane.id) : serdeEnumVariantName(pane.agent.status) === 'WaitingForInput')}
        data-agent-id={pane.kind === 'agent' ? pane.id : undefined}
        inert={eclipsed}
        onclick={(event) => {
          if (gridComposer && event.target instanceof Element && event.target.closest('.chat-composer')) return;
          focusPane(pane);
        }}
      >
        <div
          class="terminal-header"
          style:--session-color={session.color || 'transparent'}
        >
          {#if pane.kind === 'agent'}
            {@const dotStatus = serdeEnumVariantName(pane.agent.status)}
            <span class="pane-dot" aria-hidden="true"
              data-tone={showAttention ? 'wait' : dotStatus === 'Error' ? 'err' : dotStatus === 'Running' ? 'run' : dotStatus === 'Completed' ? 'ok' : 'idle'}></span>
          {/if}
          <button
            type="button"
            class="terminal-pane-focus lattice-btn lattice-btn--ghost"
            aria-label={`Focus ${pane.title}`}
            onclick={(event) => {
              event.stopPropagation();
              focusPane(pane);
            }}
          >
            <span class="role-label" title={pane.title}>{pane.title}</span>
          </button>
          {#if pane.kind === 'agent'}
            {@const facts = toolbarFacts(pane.agent, feed?.capabilities.event_source)}
            <span class="cli-badge">{pane.agent.config?.cli || 'unknown'}{#if facts.model}{' · '}{facts.model}{/if}{#if facts.effort}{' · '}{facts.effort}{/if}</span>
          {:else}
            <span class="cli-badge">{pane.shell}</span>
            <span class="cwd-label" title={`${pane.cwd} · opened ${pane.createdAt}`}>{pane.cwd}</span>
          {/if}
          {#if !focusMode && visible && pane.kind === 'agent'}
            {#if !footTools}
              <span class="pane-activity">
                {#if queen}
                  <AgentActivityLine agentId={pane.id} compact />
                {:else}
                  <TerminalStatusLine sessionId={session.id} agentId={pane.id} line={lastLines[pane.id]} compact />
                {/if}
              </span>
            {/if}
            {#if deliveryLabel(pane.agent)}<span class="delivery-chip" role="status">{deliveryLabel(pane.agent)}</span>{/if}
          {/if}
          <div class="terminal-meta">
            {#if pane.kind === 'agent'}
              {@const status = serdeEnumVariantName(pane.agent.status)}
              {@const failed = status === 'Error'}
              {@const stopped = typeof pane.agent.status === 'object' && 'WaitingForInput' in pane.agent.status && pane.agent.status.WaitingForInput === 'stopped_by_operator'}
              {@const blockedResume = resumeBlockedReason(session, pane.id)}
              {@const resumableStatus = status === 'Completed' || failed || stopped}
              {#if resumableStatus && blockedResume}
                <span class="resume-blocked" title={blockedResume}>{blockedResume}</span>
              {:else if resumableStatus && pane.agent.provider_session_id}
                <IconButton type="button" label={`Resume ${pane.title}`}
                  tooltip={resumingAgents[pane.id] ? 'Resuming…' : 'Resume'}
                  icon={Play} size="xs" disabled={resumingAgents[pane.id]} aria-busy={resumingAgents[pane.id] ?? false}
                  onmousedown={(event) => event.preventDefault()}
                  onclick={(event) => resumeAgent(event, pane.id)} />
              {/if}
              {#if resumeErrors[pane.id]}<span role="alert">{resumeErrors[pane.id]}</span>{/if}
              {#if !focusMode && visible && showAttention}<span class="attention-chip">Needs attention</span>{/if}
              <span class="pane-status-text">{status ?? 'Unknown'}</span>
              {#if chatAvailable && !collapsed && !footTools}<PaneToggle {hasTerminal} {mode} onchange={(next) => changePaneMode(pane.id, next)} />{/if}
            {:else}
              <button
                type="button"
                class="pane-control lattice-btn lattice-btn--ghost lattice-btn--danger lattice-btn--icon"
                aria-label={`Close ${pane.title}`}
                title="Close scratch terminal"
                disabled={openingScratchId === pane.id}
                onclick={(event) => closeScratchTerminal(event, pane)}
              >
                <X size={13} weight="light" />
              </button>
            {/if}
            {#if !focusMode}
              {#if !footTools}{@render paneTools(pane)}{/if}
              {#if collapsible}
                <IconButton class="pane-chevron" label={`${collapsed ? 'Expand' : 'Collapse'} ${pane.title}`}
                  tooltip={collapsed ? 'Expand worker' : 'Collapse worker'} icon="chevron"
                  size="xs" aria-expanded={!collapsed} aria-controls={`pane-body-${pane.id}`}
                  onclick={(event) => { event.stopPropagation(); collapseOverrides[pane.id] = !collapsed; }} />
              {/if}
            {/if}
          </div>
        </div>
        {#if focusMode && visible && pane.kind === 'agent' && (pane.id === displayedPaneId() || chatEligible || startupExitCode(pane.agent) !== null)}
          <div class="focused-agent-info">
            <AgentActivityLine agentId={pane.id} />
            <AttentionCard sessionId={session.id} agent={pane.agent} {hasTerminal} {flushState} chatAvailable={chatEligible}
              {eventAttention} {feedError}
              onOpen={chatEligible ? () => changePaneMode(pane.id, hasTerminal ? 'terminal' : 'raw') : undefined} />
          </div>
        {/if}
        <div class="terminal-container" id={`pane-body-${pane.id}`} hidden={collapsed} inert={collapsed}
          class:non-chat-attention={gridAttention && !chatEligible && hasTerminal}
          class:worker-chat-attention={gridAttention && !queen && chatEligible}>
          {#if gridAttention && pane.kind === 'agent'}
            <div class="agent-info">
              <AttentionCard sessionId={session.id} agent={pane.agent} {hasTerminal} {flushState} chatAvailable={chatEligible}
                {eventAttention} {feedError}
                onOpen={chatEligible ? () => changePaneMode(pane.id, hasTerminal ? 'terminal' : 'raw') : undefined} />
            </div>
          {/if}
          <AgentPaneBody {mode}>
            {#snippet terminal()}
              {#if hasTerminal}
                <div class="terminal-input"
                  onkeydowncapture={(event) => {
                    if (event.target instanceof HTMLTextAreaElement && event.target.classList.contains('xterm-helper-textarea')) {
                      restoreMaximizedOnEscape(event);
                    }
                  }}
                  onfocusin={() => { terminalFocusId = pane.id; }}
                  onfocusout={(event) => {
                    if (terminalFocusId === pane.id && (!(event.relatedTarget instanceof Node) || !event.currentTarget.contains(event.relatedTarget))) terminalFocusId = null;
                  }}>
                  <Terminal
                    agentId={pane.id}
                    isAgent={pane.kind === 'agent'}
                    isFocused={paneVisible && focused && terminalInputEnabled && (!chatAvailable || terminalFocusId === pane.id)}
                    isVisible={paneVisible}
                    layoutRevision={displayedPaneId()}
                    onLastLine={pane.kind === 'agent' ? (line) => { lastLines[pane.id] = line; } : undefined}
                    onReady={pane.kind === 'scratch' ? () => markTerminalReady(pane.id) : undefined}
                    onStatusChange={pane.kind === 'scratch' ? (status) => handlePaneStatus(pane, status) : undefined}
                  />
                </div>
              {/if}
            {/snippet}
            {#snippet chat()}
              {#snippet agentChat(route: GridComposerRoute | undefined)}
                {@const draftKey = `${session.id}:${route?.agentId ?? pane.id}`}
                <ChatPane sessionId={session.id} agentId={pane.id} events={history}
                  composer={focusMode || gridComposer} composerRoute={route} variant={focusMode ? 'focus' : 'column'}
                  bind:draft={() => drafts[draftKey] ?? '', (value) => { drafts = { ...drafts, [draftKey]: value }; }}
                  raw={mode === 'raw'} visible={paneVisible && chatShowing} />
              {/snippet}
              {#if chatAvailable}
                {#if ownsGridComposer}
                  <CommandBar sessionId={session.id} {agents} defaultTargetId={pane.id}
                    enabled={gridComposer && paneVisible && chatShowing} bind:targetId={commandTargetId} bind:drafts
                    ondelivery={(sid, id, state) => { delivery[`${sid}:${id}`] = state; }}>
                    {#snippet children(route)}
                      {@render agentChat(gridComposer ? route : undefined)}
                    {/snippet}
                  </CommandBar>
                {:else}
                  {@render agentChat(undefined)}
                {/if}
              {/if}
            {/snippet}
            {#snippet statusLine()}
              <TerminalStatusLine sessionId={session.id} agentId={pane.id} line={lastLines[pane.id]} onOpenSplit={hasTerminal ? () => openSplit(pane.id) : undefined} />
            {/snippet}
          </AgentPaneBody>
        </div>
        {#if footTools && pane.kind === 'agent'}
          <div class="worker-foot">
            <span class="pane-activity tty">
              {#if visible}
                <TerminalStatusLine sessionId={session.id} agentId={pane.id} line={lastLines[pane.id]} compact />
              {/if}
            </span>
            {#if chatAvailable}<PaneToggle {hasTerminal} {mode} onchange={(next) => changePaneMode(pane.id, next)} />{/if}
            {@render paneTools(pane)}
          </div>
        {/if}
      </div>
{/snippet}

{#snippet paneTools(pane: TerminalPane)}
  {@const shown = pane.id === displayedPaneId()}
  {#if pane.kind === 'agent' && !isQueen(pane)}
    <IconButton label={`Message ${pane.title}`} tooltip="Message this worker" icon="chat" size="xs"
      onclick={(event) => messageWorker(event, pane)} />
  {/if}
  <IconButton class="pane-control" label={shown ? `Restore ${pane.title}` : `Maximize ${pane.title}`}
    tooltip={shown ? 'Restore pane' : 'Open full pane'} shortcut={shown ? 'Esc' : undefined}
    icon={shown ? 'restore' : 'open'} size="xs" onclick={(event) => toggleMaximized(event, pane)} />
{/snippet}

<style>
  .terminal-workspace {
    display: flex;
    flex-direction: column;
    width: 100%;
    height: 100%;
    min-height: 0;
    min-width: 0;
  }

  /* Stage: the Queen holds the left column for the full height; the stack head
     and the y-scrolling worker stack share the right column. */
  .terminal-grid {
    display: grid;
    flex: 1;
    grid-template-columns: minmax(0, 1.42fr) minmax(0, 1fr);
    grid-template-rows: auto minmax(0, 1fr);
    grid-template-areas: "queen head" "queen workers";
    gap: 8px 12px;
    width: 100%;
    min-width: 0;
    min-height: 0;
    overflow: clip;
  }

  .terminal-grid.queen-only {
    grid-template-columns: minmax(0, 1fr);
    grid-template-areas: "head" "queen";
  }
  .terminal-grid.workers-only {
    grid-template-columns: minmax(0, 1fr);
    grid-template-areas: "head" "workers";
  }
  .terminal-grid.empty {
    grid-template-columns: minmax(0, 1fr);
    grid-template-areas: "head" "empty";
  }

  .terminal-toolbar {
    grid-area: head;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    min-width: 0;
    min-height: 32px;
    padding-left: 4px;
  }

  .toolbar-label {
    display: inline-flex;
    align-items: baseline;
    flex: none;
    gap: 10px;
    color: var(--ink);
    font: 500 18px/1 var(--font-display);
  }
  .toolbar-label small {
    color: var(--ink-dim);
    font: 11.5px/1 var(--font-body);
    font-variant-numeric: tabular-nums;
  }

  /* In a narrow column the shell picker gives way before the stage can overflow. */
  .scratch-controls {
    display: flex;
    align-items: center;
    flex: 0 1 auto;
    gap: 4px;
    min-width: 0;
    margin-left: auto;
  }
  .shell-picker { flex: 0 1 auto; min-width: 0; }
  .shell-picker select { width: 100%; min-width: 0; text-overflow: ellipsis; }

  .shell-picker :global(.lattice-input), .pane-picker :global(.lattice-input) {
    height: 26px;
    min-height: 26px;
    padding: 0 22px 0 10px;
    border-color: var(--line);
    border-radius: 13px;
    background-color: transparent;
    color: var(--ink-muted);
    font-size: 11.5px;
  }
  .shell-picker :global(.lattice-input:hover:enabled), .pane-picker :global(.lattice-input:hover:enabled) { border-color: var(--line-strong); color: var(--ink); }
  .pane-picker :global(.lattice-input) { color: var(--ink); }

  .pane-picker { min-width: 0; }
  .pane-picker select { max-width: 100%; text-overflow: ellipsis; }
  .shell-picker select:disabled { opacity: 0.5; }

  .scratch-error { margin: 0 0 8px; font-size: var(--text-small); }

  .queen-area,
  .worker-viewport {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
  }
  .queen-area { grid-area: queen; }
  .worker-viewport {
    grid-area: workers;
    gap: var(--space-2);
    overflow: hidden auto;
    overscroll-behavior-y: contain;
  }
  .queen-area[hidden], .worker-viewport[hidden] { display: none; }
  .queen-area > .terminal-item { flex: 1; }
  /* A worker card is a summary: a few lines of chat, one terminal line, a foot. */
  .worker-viewport > .terminal-item { flex: 0 0 clamp(11rem, 30%, 14.5rem); }
  .worker-viewport > .tall-card { flex-basis: clamp(15rem, 48%, 22rem); }
  .worker-viewport > .collapsed { flex-basis: auto; }
  .worker-viewport > .attention-column { order: -1; }
  .has-maximized > .worker-viewport { overflow: clip; }
  .has-maximized .terminal-item.maximized { flex: 1; }
  .terminal-item.hidden-by-maximize { display: none; }
  .terminal-item.resource-match { outline: 2px solid var(--accent); outline-offset: -2px; }

  /* Panes are wells on the canvas with a hairline, not raised cards. */
  .terminal-item {
    display: flex;
    flex-direction: column;
    padding: 0;
    overflow: hidden;
    background: var(--well);
    border: 1px solid var(--line);
    border-radius: var(--radius-lg);
    box-shadow: none;
    transition: border-color var(--motion-ui), box-shadow var(--motion-ui);
    min-width: 0;
    min-height: 0;
  }
  .terminal-item:global(.lattice-panel--active) {
    background: color-mix(in srgb, var(--accent) 6%, var(--well));
    border-color: var(--line-strong);
  }
  .terminal-item.attention-column {
    border-color: color-mix(in srgb, var(--accent) 50%, transparent);
    box-shadow: inset 0 0 0 1px var(--accent-bg);
  }

  .terminal-header {
    display: flex;
    align-items: center;
    flex: none;
    flex-wrap: wrap;
    min-width: 0;
    min-height: 36px;
    gap: 0 9px;
    padding: 0 8px 0 13px;
    user-select: none;
  }
  .queen-column > .terminal-header {
    min-height: 44px;
    column-gap: 10px;
    padding: 0 10px 0 16px;
  }

  .pane-dot {
    flex: none;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--ink-dim);
  }
  .pane-dot[data-tone='run'] { background: var(--tone-info); box-shadow: 0 0 0 3px color-mix(in srgb, var(--tone-info) 18%, transparent); }
  .pane-dot[data-tone='ok'] { background: var(--tone-ok); }
  .pane-dot[data-tone='wait'] { background: var(--accent); box-shadow: 0 0 0 3px var(--accent-bg); }
  .pane-dot[data-tone='err'] { background: var(--tone-err); box-shadow: 0 0 0 3px color-mix(in srgb, var(--tone-err) 18%, transparent); }

  .terminal-pane-focus {
    display: flex;
    flex: 0 1 auto;
    min-width: 0;
    min-height: 28px;
    padding: 0;
    background: transparent;
    color: inherit;
    text-align: left;
  }
  .terminal-pane-focus:hover { background: transparent; }

  .role-label {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--ink);
    font: 500 15px/1.25 var(--font-display);
  }
  .queen-column .role-label { font-size: 20px; }

  .cli-badge {
    flex: 0 1000 auto;
    min-width: 0;
    overflow: hidden;
    padding-top: 2px;
    color: var(--ink-dim);
    font-size: 11px;
    text-overflow: ellipsis;
    text-transform: lowercase;
    white-space: nowrap;
  }
  .queen-column .cli-badge { font-size: 11.5px; }

  .pane-activity {
    flex: 1 1000 0;
    min-width: 0;
    overflow: hidden;
  }

  .terminal-meta {
    display: flex;
    align-items: center;
    flex: 0 1 auto;
    min-width: 0;
    min-height: 28px;
    gap: 4px;
    margin-left: auto;
  }
  .terminal-meta :global(.pane-toggle) { margin-inline: 4px 2px; }

  .pane-status-text {
    padding-inline: 2px 4px;
    color: var(--ink-muted);
    font-size: 11.5px;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }
  .attention-chip {
    padding-inline: 2px 4px;
    color: var(--accent);
    font-size: 11.5px;
    font-weight: 600;
    white-space: nowrap;
  }
  /* The attention card states the reason; the head keeps one state word. */
  .attention-chip + .pane-status-text { display: none; }
  .delivery-chip { color: var(--ink-muted); font-size: 11px; white-space: nowrap; }
  /* One line in the head; the tooltip carries the whole reason. */
  .resume-blocked { flex: 0 1 12rem; min-width: 3rem; overflow: hidden; color: var(--status-warning); font-size: var(--text-micro); text-overflow: ellipsis; white-space: nowrap; }

  .terminal-header :global(.pane-chevron .glyph) { transition: transform var(--motion-ui); }
  .terminal-header :global(.pane-chevron[aria-expanded='true'] .glyph) { transform: rotate(90deg); }

  .pane-control {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 24px;
    height: 24px;
    min-height: 24px;
    padding: 0;
    flex-basis: 24px;
  }

  .cwd-label {
    flex: 0 1000 auto;
    max-width: 180px;
    overflow: hidden;
    color: var(--ink-dim);
    font-family: var(--font-mono);
    font-size: var(--text-micro);
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .focused-agent-info {
    flex: 0 0 auto;
    min-width: 0;
    padding: 0 var(--space-4) var(--space-2);
  }

  /* Share the content's grid cell so this bounded overlay never shrinks the composer. */
  .agent-info {
    grid-area: 1 / 1;
    align-self: start;
    z-index: 1;
    min-width: 0;
    min-height: 0;
    max-height: min(7rem, 35%);
    overflow: hidden auto;
    overflow-wrap: anywhere;
    padding: 0 0 var(--space-1);
    background: var(--well);
  }

  .terminal-container {
    flex: 1;
    min-height: 0;
    min-width: 0;
    display: grid;
    grid-template: minmax(0, 1fr) / minmax(0, 1fr);
    overflow: hidden;
  }
  .terminal-container[hidden] { display: none; }

  .terminal-container > :global(.agent-pane-body) { grid-area: 1 / 1; }
  .terminal-input { height: 100%; min-height: 0; }
  /* Non-chat PTYs have no composer: reserve notice height above their live output. */
  .terminal-container.non-chat-attention {
    grid-template-rows: minmax(0, min(7rem, 35%)) minmax(0, 1fr);
  }
  .non-chat-attention > .agent-info {
    grid-area: 1 / 1;
    align-self: stretch;
    max-height: none;
  }
  .non-chat-attention > :global(.agent-pane-body) { grid-area: 2 / 1; }
  .terminal-container.worker-chat-attention {
    grid-template-rows: minmax(0, min(7rem, 35%)) minmax(0, 1fr);
  }
  .worker-chat-attention > .agent-info { align-self: stretch; max-height: none; }
  .worker-chat-attention > :global(.agent-pane-body) { grid-area: 2 / 1; }

  /* One live terminal line and the card's controls. */
  .worker-foot {
    display: flex;
    align-items: center;
    flex: none;
    min-width: 0;
    gap: 4px;
    padding: 0 8px 9px 13px;
  }
  .worker-foot .tty {
    display: flex;
    align-items: center;
    flex: 1 1 0;
    height: 28px;
    margin-right: 4px;
    padding: 0 10px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: rgb(0 0 0 / .55);
  }
  .worker-foot .tty :global(.terminal-status-line) { flex: 1; }

  .empty-state {
    grid-area: empty;
    place-self: center;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 4px;
    color: var(--ink-muted);
    font-size: var(--text-small);
    text-align: center;
  }

  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    padding: 0;
    margin: -1px;
    overflow: hidden;
    clip: rect(0, 0, 0, 0);
    white-space: nowrap;
  }

  @media (forced-colors: active) {
    .terminal-item.resource-match { outline-color: Highlight; }
    .terminal-item.attention-column { border-color: Highlight !important; box-shadow: none; }
    .pane-dot { background: CanvasText; box-shadow: none; forced-color-adjust: none; }
    .pane-dot[data-tone='wait'], .pane-dot[data-tone='err'] { background: Highlight; }
    .worker-foot .tty { border-color: CanvasText; background: Canvas; }
  }
</style>
