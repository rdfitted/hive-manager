<script lang="ts">
  import { Brain, CaretDown, CaretRight, Check, House, Kanban, PencilSimple, SidebarSimple } from 'phosphor-svelte';
  import { page } from '$app/stores';
  import { goto } from '$app/navigation';
  import { launch, type LaunchMode } from '$lib/stores/launch';
  import { sessions, activeSession, activeAgents, serdeEnumVariantName, sessionDisplayName, type Session, type ResumeReport, type HiveLaunchConfig, type ResearchLaunchConfig, type FusionLaunchConfig, type SoloLaunchConfig, type DebateLaunchConfig } from '$lib/stores/sessions';
  import { layout, SESSION_RAIL_WIDTH } from '$lib/stores/layout';
  import { ui } from '$lib/stores/ui';
  import { heartbeatStore } from '$lib/stores/conversations';
  import { agentActivity, needsAttention, workStateFor } from '$lib/stores/agentActivity';
  import { agentDependencies } from '$lib/stores/agentDependencies';
  import { Dialog } from '$lib/components/ui';
  import { shortcutLabel } from '$lib/platform';
  import { invoke } from '@tauri-apps/api/core';
  import { listen } from '@tauri-apps/api/event';
  import { onMount, tick } from 'svelte';
  import { COLORS } from './launch/launchForm';
  import AgentTree from './AgentTree.svelte';
  import QueenControls from './QueenControls.svelte';
  import SessionRail from './rail/SessionRail.svelte';
  import ResizeHandle from './ResizeHandle.svelte';
  import ResumeConfirmModal from './ResumeConfirmModal.svelte';
  import Skeleton from './Skeleton.svelte';
  import SkelBar from './SkelBar.svelte';

  let closingSessionId = $state<string | null>(null);
  let showCloseConfirm = $state<string | null>(null);
  let closing = $state(false);
  let resizing = $state(false);

  function handleCloseSession(e: Event, sessionId: string) {
    e.stopPropagation();
    showCloseConfirm = sessionId;
  }

  function dismissCloseConfirm() {
    if (!closing) {
      showCloseConfirm = null;
    }
  }

  async function confirmCloseSession() {
    const sessionId = showCloseConfirm;
    if (!sessionId) return;

    closing = true;
    closingSessionId = sessionId;

    try {
      await sessions.closeSession(sessionId);
      showCloseConfirm = null;
    } catch (err) {
      console.error('Failed to close session:', err);
    } finally {
      closing = false;
      closingSessionId = null;
    }
  }

  interface Props {
    onLaunchHiveV2: (config: HiveLaunchConfig) => Promise<void>;
    onLaunchResearch?: (config: ResearchLaunchConfig) => Promise<void>;
    onLaunchFusion?: (config: FusionLaunchConfig) => Promise<void>;
    onLaunchSolo?: (config: SoloLaunchConfig) => Promise<void>;
    onLaunchDebate?: (config: DebateLaunchConfig) => Promise<void>;
    onOpenAddWorker?: () => void;
    startAction?: { id: number; action: 'hive' | 'fusion' | 'debate' | 'recent' } | null;
  }

  interface SessionSummary {
    id: string;
    session_type: string;
    project_path: string;
    created_at: string;
    last_activity_at?: string;
    agent_count: number;
    state: string;
  }

  let { onOpenAddWorker, startAction = null }: Props = $props();
  let persistedSessions = $state<SessionSummary[]>([]);
  let loadingPersisted = $state(false);
  let persistedLoaded = $state(false);
  let persistedRequestId = 0;
  let activeProjectOnly = $state(false);
  let recentSessions = $derived([...persistedSessions]
    .filter(session => !activeProjectOnly || !$activeSession || session.project_path === $activeSession.project_path)
    .sort((a, b) => Date.parse(b.last_activity_at || b.created_at) - Date.parse(a.last_activity_at || a.created_at)));
  let resumeModalOpen = $state(false);
  let resumeTargetSessionId = $state<string | null>(null);
  let resumeTargetName = $state<string | null>(null);
  let resumeReport = $state<ResumeReport | null>(null);
  let resumeLoading = $state(false);
  let resuming = $state(false);
  let resumeError = $state<string | null>(null);
  let resumeReportRequestId = 0;
  let handledStartActionId = 0;
  let recentDisclosure: HTMLButtonElement;

  let collapsed = $derived($layout.leftCollapsed);
  const toggleShortcut = shortcutLabel('B');
  async function collapseSidebar() {
    layout.toggleLeft();
    await tick();
    document.getElementById('title-bar-sidebar-toggle')?.focus({ preventScroll: true });
  }
  let toggleLabel = $derived(`${collapsed ? 'Expand' : 'Collapse'} sidebar (${toggleShortcut})`);
  let sidebarWidth = $derived(collapsed ? SESSION_RAIL_WIDTH : $layout.leftWidth);
  let visibleSessions = $derived($sessions.sessions.filter(s => isActiveState(s.state) || s.id === $activeSession?.id));
  let projectGroups = $derived.by(() => {
    const groups = new Map<string, Session[]>();
    for (const session of visibleSessions) {
      const group = groups.get(session.project_path) ?? [];
      group.push(session);
      groups.set(session.project_path, group);
    }
    return [...groups].map(([path, items]) => ({ path, items }));
  });
  let knowledgeHref = $derived(
    $activeSession
      ? `/knowledge?session_id=${encodeURIComponent($activeSession.id)}`
      : '/knowledge',
  );

  $effect(() => {
    const request = startAction;
    if (!request || request.id === handledStartActionId) return;

    handledStartActionId = request.id;
    if (request.action === 'recent') {
      if ($layout.leftCollapsed) layout.toggleLeft();
      if ($layout.recentCollapsed) layout.toggleSection('recentCollapsed');
      void tick().then(() => recentDisclosure?.focus());
      return;
    }

    void openLaunch(request.action);
  });

  async function openLaunch(mode?: LaunchMode) {
    if ($page.url.pathname !== '/') await goto('/');
    // Show the landing without clearing the active session or its live terminals.
    launch.open(mode);
  }

  $effect(() => {
    if (!persistedLoaded) return;
    const latest = [...persistedSessions].sort((a, b) =>
      Date.parse(b.last_activity_at || b.created_at) - Date.parse(a.last_activity_at || a.created_at),
    )[0];
    launch.setDefaultProjectPath(latest?.project_path || '');
  });

  onMount(() => {
    void loadPersistedSessions();
    const unlisten = listen<{ session: Session }>('session-update', ({ payload }) => {
      if (!isActiveState(payload.session.state)) void loadPersistedSessions();
    })?.catch(() => undefined);
    return () => { void unlisten?.then(stop => stop?.()); };
  });

  // Keep the shared heartbeat refresh alive even while the agent tree is collapsed.
  onMount(() => agentActivity.subscribe(() => {}));
  onMount(() => agentDependencies.subscribe(() => {}));

  async function loadPersistedSessions() {
    const requestId = ++persistedRequestId;
    loadingPersisted = true;
    try {
      const stored = await invoke<SessionSummary[]>('list_stored_sessions', {
        projectPath: null
      });
      if (requestId === persistedRequestId) persistedSessions = stored;
    } catch (err) {
      console.error('Failed to load persisted sessions:', err);
    } finally {
      if (requestId === persistedRequestId) {
        loadingPersisted = false;
        persistedLoaded = true;
      }
    }
  }

  function formatTimestamp(dateStr: string): string {
    const date = new Date(dateStr);
    const now = new Date();
    const diffMs = now.getTime() - date.getTime();
    const diffMins = Math.floor(diffMs / 60000);
    const diffHours = Math.floor(diffMs / 3600000);
    const diffDays = Math.floor(diffMs / 86400000);

    if (diffMins < 1) return 'Just now';
    if (diffMins < 60) return `${diffMins}m ago`;
    if (diffHours < 24) return `${diffHours}h ago`;
    if (diffDays < 7) return `${diffDays}d ago`;
    return date.toLocaleDateString();
  }

  function isActiveState(state: Session['state'] | string): boolean {
    if (typeof state === 'object' && state !== null && 'Failed' in state) return false;
    const v = serdeEnumVariantName(state);
    if (v === 'Completed' || v === 'Interrupted' || v === 'Closed' || v === 'Closing' || v === 'Failed') return false;
    return true;
  }

  function projectFolder(path: string): string {
    return path.replace(/[\\/]+$/, '').split(/[\\/]/).pop() || path;
  }

  function selectSession(sessionId: string) {
    launch.close();
    sessions.setActiveSession(sessionId);
  }

  async function selectRailSession(sessionId: string) {
    if ($page.url.pathname !== '/') await goto('/');
    selectSession(sessionId);
  }

  function handleSessionButtonKeydown(event: KeyboardEvent, sessionId: string) {
    const target = event.target;
    if (target instanceof HTMLElement) {
      if (target.tagName === 'INPUT' || target.tagName === 'BUTTON' || target.isContentEditable || target.closest('[contenteditable]')) {
        return;
      }
    }

    if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault();
      selectSession(sessionId);
    }
  }

  function handleAgentSelect(e: CustomEvent<string>) {
    ui.setFocusedAgent(e.detail);
    ui.setSelectedAgent(e.detail);
  }

  async function handleResumeSession(session: SessionSummary) {
    const targetSessionId = session.id;
    const requestId = ++resumeReportRequestId;
    resumeTargetSessionId = targetSessionId;
    resumeTargetName = sessionDisplayName(session);
    resumeReport = null;
    resumeError = null;
    resumeModalOpen = true;
    resumeLoading = true;

    try {
      const report = await sessions.getResumeReport(targetSessionId);
      if (resumeReportRequestId === requestId && resumeTargetSessionId === targetSessionId) {
        resumeReport = report;
      }
    } catch (err) {
      if (resumeReportRequestId === requestId && resumeTargetSessionId === targetSessionId) {
        resumeError = String(err);
        console.error('Failed to prepare resume:', err);
      }
    } finally {
      if (resumeReportRequestId === requestId && resumeTargetSessionId === targetSessionId) {
        resumeLoading = false;
      }
    }
  }

  function resetResumeModal() {
    resumeReportRequestId += 1;
    resumeModalOpen = false;
    resumeTargetSessionId = null;
    resumeTargetName = null;
    resumeReport = null;
    resumeError = null;
  }

  function dismissResumeModal() {
    if (resuming) return;
    resetResumeModal();
  }

  async function confirmResumeSession(e: CustomEvent<{ skipCompletedWriteSteps: boolean }>) {
    const targetSessionId = resumeTargetSessionId;
    if (!targetSessionId) return;

    resuming = true;
    resumeError = null;
    try {
      await sessions.resumeSession(targetSessionId, e.detail);
      launch.close();
      // Remove from persisted list after successful resume
      persistedSessions = persistedSessions.filter(s => s.id !== targetSessionId);
      resetResumeModal();
    } catch (err) {
      resumeError = String(err);
      console.error('Failed to resume session:', err);
    } finally {
      resuming = false;
    }
  }

  let editingSessionId = $state<string | null>(null);
  let editName = $state('');
  let editColor = $state<string | null | undefined>(undefined);
  let showColorPicker = $state(false);

  function startEdit(session: Session) {
    editingSessionId = session.id;
    editName = sessionDisplayName(session);
    editColor = session.color;
    showColorPicker = false;
  }

  async function saveMetadata() {
    if (!editingSessionId) return;
    try {
      await sessions.updateSessionMetadata(editingSessionId, editName, editColor);
      editingSessionId = null;
    } catch (err) {
      console.error('Failed to update metadata:', err);
    }
  }

  function cancelEdit() {
    editingSessionId = null;
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.isComposing) return;

    if (e.key === 'Enter') {
      saveMetadata();
    } else if (e.key === 'Escape') {
      cancelEdit();
    }
  }

  /** Focus the rename input when it appears, without the a11y-flagged autofocus attribute. */
  function focusOnMount(node: HTMLInputElement) {
    node.focus();
    node.select();
  }

  function handleViewClick(event: MouseEvent, path: string) {
    if (event.button !== 0 || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) {
      return;
    }

    if ($page.url.pathname === path) {
      event.preventDefault();
    } else if (path === '/') {
      layout.setLeftCollapsed(false);
    }
  }
</script>

<aside
  class="sidebar"
  class:resizing
  style:width={`${sidebarWidth}px`}
  style:min-width={`${sidebarWidth}px`}
  style:flex-basis={`${sidebarWidth}px`}
>
  {#if collapsed}
    <SessionRail sessions={visibleSessions} activeId={$activeSession?.id}
      onselect={selectRailSession} oncreate={() => openLaunch()} />
  {/if}
  <div
    class="sidebar-drawer lattice-forced-colors-boundary"
    class:collapsed
    inert={collapsed}
    aria-hidden={collapsed}
  >
  <header class="sidebar-header">
    <nav class="view-toggle" aria-label="View switcher">
      {#each [
        { path: '/', href: '/', icon: House, label: 'Sessions' },
        { path: '/dashboard', href: '/dashboard', icon: Kanban, label: 'Dashboard' },
        { path: '/knowledge', href: knowledgeHref, icon: Brain, label: 'Knowledge' }
      ] as { path, href, icon: Icon, label } (path)}
        <a
          {href}
          class="destination lattice-btn lattice-btn--ghost"
          aria-label={label}
          aria-current={$page.url.pathname === path ? 'page' : undefined}
          title={label}
          onclick={(event) => handleViewClick(event, path)}
        >
          <Icon size={18} weight="light" />
          <span>{label}</span>
        </a>
      {/each}
    </nav>
    <button
      type="button"
      class="sidebar-toggle lattice-btn lattice-btn--ghost lattice-btn--icon"
      onclick={collapseSidebar}
      title={toggleLabel}
      aria-label={toggleLabel}
      aria-expanded={!collapsed}
    >
      <SidebarSimple size={18} weight="light" aria-hidden="true" />
    </button>
  </header>
    <div class="sidebar-content lattice-scroll-chrome">
    <section class="section">
      <button type="button" class="lattice-btn lattice-btn--link lattice-btn--row" aria-expanded={!$layout.sessionsCollapsed} onclick={() => layout.toggleSection('sessionsCollapsed')}>
        <span class="chevron" class:collapsed={$layout.sessionsCollapsed}>
          {#if $layout.sessionsCollapsed}
            <CaretRight size={12} weight="light" />
          {:else}
            <CaretDown size={12} weight="light" />
          {/if}
        </span>
        <h3 class="section-title">Active</h3>
      </button>
      {#if !$layout.sessionsCollapsed}
        {#if visibleSessions.length === 0}
          <p class="empty-state">No active sessions</p>
        {:else}
          {#each projectGroups as group (group.path)}
          <div class="project-group">
          {#if projectGroups.length > 1}
            <h4 class="project-heading" title={group.path}>{projectFolder(group.path)}</h4>
          {/if}
          <ul class="session-list" aria-label={projectGroups.length > 1 ? `Sessions in ${group.path}` : 'Active sessions'}>
            {#each group.items as session (session.id)}
              {@const attentionAgents = session.agents.filter(agent => needsAttention(agent, $heartbeatStore.staleAgentsBySession?.[session.id] ?? new Set(), workStateFor(agent, $heartbeatStore.agentsBySession?.[session.id]?.[agent.id])))}
              <li class="session-item">
                <div class="session-row">
                  <div
                    class="session-button lattice-btn lattice-btn--row"
                    role="button"
                    tabindex="0"
                    aria-current={$activeSession?.id === session.id ? 'true' : undefined}
                    onclick={() => selectSession(session.id)}
                    onkeydown={(event) => handleSessionButtonKeydown(event, session.id)}
                  >
                    <div class="session-copy">
                    {#if editingSessionId === session.id}
                      <div
                        class="edit-container"
                        role="presentation"
                        onclick={e => e.stopPropagation()}
                        onkeydown={e => e.stopPropagation()}
                      >
                        <input
                          class="session-name-input lattice-input"
                          type="text"
                          bind:value={editName}
                          onkeydown={handleKeydown}
                          placeholder="Session Name"
                          aria-label="Session Name"
                          use:focusOnMount
                        />
                        <div class="edit-actions">
                          <button
                            class="color-toggle lattice-btn lattice-btn--ghost lattice-btn--icon"
                            onclick={() => showColorPicker = !showColorPicker}
                            aria-label="Choose Color"
                            title="Choose Color"
                            style="width: 18px; height: 18px; flex-basis: 18px; border-radius: 50%; background: {editColor || 'var(--canvas)'};"
                            type="button"
                          >
                          </button>
                          {#if showColorPicker}
                            <div class="color-picker lattice-panel">
                              {#each COLORS as color}
                                <button
                                  class="color-option lattice-btn lattice-btn--ghost lattice-btn--icon"
                                  style="width: 16px; height: 16px; flex-basis: 16px; border-radius: 50%; padding: 0; border: 1px solid color-mix(in srgb, var(--canvas) 20%, transparent); background: {color.value};"
                                  aria-pressed={editColor === color.value}
                                  aria-label={color.name}
                                  onclick={() => { editColor = color.value; showColorPicker = false; }}
                                  title={color.name}
                                  type="button"
                                >
                                </button>
                              {/each}
                              <button
                                class="color-option clear lattice-btn lattice-btn--ghost lattice-btn--icon"
                                aria-pressed={editColor === null}
                                style="width: 16px; height: 16px; flex-basis: 16px; border-radius: 50%; padding: 0; font-size: 12px; color: var(--text-muted); background: var(--canvas);"
                                onclick={() => { editColor = null; showColorPicker = false; }}
                                title="Clear Color"
                                aria-label="Clear Color"
                                type="button"
                              >×</button>
                            </div>
                          {/if}
                          <button class="lattice-btn lattice-btn--primary lattice-btn--icon" onclick={saveMetadata} title="Save" aria-label="Save session metadata" type="button">
                            <Check size={14} weight="light" />
                          </button>
                          <button class="lattice-btn lattice-btn--ghost lattice-btn--icon" onclick={cancelEdit} title="Cancel" aria-label="Cancel edit" type="button">×</button>
                        </div>
                      </div>
                    {:else}
                      <span class="session-path">
                        {#if session.color}<span class="session-color" style:background={session.color} aria-hidden="true"></span>{/if}
                        <span class="session-name" title={sessionDisplayName(session)}>{sessionDisplayName(session)}</span>
                        <button
                          class="lattice-btn lattice-btn--ghost lattice-btn--icon"
                          onclick={(e) => { e.stopPropagation(); startEdit(session); }}
                          title="Rename Session"
                          aria-label="Rename session"
                          type="button"
                        >
                          <PencilSimple size={12} weight="light" />
                        </button>
                      </span>
                      <span class="session-meta">
                        {#if 'Solo' in session.session_type || ('Hive' in session.session_type && session.session_type.Hive.worker_count === 1 && session.agents.length === 1)}
                          <span class="type-tag solo">Solo</span>
                        {/if}
                        {formatTimestamp(session.last_activity_at ?? session.created_at)}
                        {#if attentionAgents.length > 0}
                          <button type="button" class="session-attention lattice-btn lattice-btn--secondary lattice-btn--compact lattice-btn--chip"
                            aria-label={`${attentionAgents.length} need attention in ${session.name || session.id}`}
                            onclick={(event) => { event.stopPropagation(); selectSession(session.id); handleAgentSelect(new CustomEvent('select', { detail: attentionAgents[0].id })); }}
                          >{attentionAgents.length} need you</button>
                        {/if}
                      </span>
                    {/if}
                    </div>
                  </div>
                  <button
                    class="close-session-button lattice-btn lattice-btn--ghost lattice-btn--danger lattice-btn--icon"
                    class:lattice-btn--waiting={closingSessionId === session.id}
                    onclick={(e) => handleCloseSession(e, session.id)}
                    title="Close Session"
                    aria-label="Close Session"
                    disabled={closingSessionId === session.id}
                    type="button"
                  >
                    {closingSessionId === session.id ? '…' : '×'}
                  </button>
                </div>
                {#if $activeSession?.id === session.id}
                  <section class="section session-agents" aria-label="Session agents">
                    <button type="button" class="lattice-btn lattice-btn--link lattice-btn--row" aria-expanded={!$layout.agentsCollapsed} onclick={() => layout.toggleSection('agentsCollapsed')}>
                      <span class="chevron" class:collapsed={$layout.agentsCollapsed}>
                        {#if $layout.agentsCollapsed}
                          <CaretRight size={12} weight="light" />
                        {:else}
                          <CaretDown size={12} weight="light" />
                        {/if}
                      </span>
                      <h3 class="section-title">Agents ({$activeAgents.length})</h3>
                    </button>
                    {#if !$layout.agentsCollapsed}
                      <AgentTree
                        agents={$activeAgents}
                        selectedId={$ui.focusedAgentId}
                        on:select={handleAgentSelect}
                      />
                      <div class="queen-controls-section lattice-forced-colors-boundary">
                        <QueenControls on:openAddWorker={() => onOpenAddWorker?.()} />
                      </div>
                    {/if}
                  </section>
                {/if}
              </li>
            {/each}
          </ul>
          </div>
          {/each}
        {/if}
      {/if}
    </section>

    <section class="section">
      <button bind:this={recentDisclosure} type="button" class="lattice-btn lattice-btn--link lattice-btn--row" aria-expanded={!$layout.recentCollapsed} onclick={() => layout.toggleSection('recentCollapsed')}>
        <span class="chevron" class:collapsed={$layout.recentCollapsed}>
          {#if $layout.recentCollapsed}
            <CaretRight size={12} weight="light" />
          {:else}
            <CaretDown size={12} weight="light" />
          {/if}
        </span>
        <h3 class="section-title">Recent</h3>
      </button>
      {#if !$layout.recentCollapsed}
        <label class="recent-project-filter">
          <input type="checkbox" bind:checked={activeProjectOnly} disabled={!$activeSession} />
          Active project only
        </label>
        <Skeleton loading={loadingPersisted}>
          {#snippet skeleton()}
            <div class="recent-session-skeleton">
              {#each [0, 1, 2] as row (row)}
                <div class="recent-session-skeleton-row">
                  <div class="recent-session-skeleton-copy">
                    <SkelBar width={row === 1 ? '68%' : '82%'} height="var(--space-3)" />
                    <SkelBar width={row === 2 ? '42%' : '54%'} height="var(--space-2)" />
                  </div>
                  <SkelBar width="var(--space-6)" height="var(--space-6)" radius="md" />
                </div>
              {/each}
            </div>
          {/snippet}
          {#snippet children()}
            {#if recentSessions.length === 0}
              <p class="empty-state">No recent sessions</p>
            {:else}
              <ul class="session-list" aria-label="Recent sessions">
                {#each recentSessions as session (session.id)}
                  <li class="session-item recent">
                    <div class="session-info">
                      <span class="session-path">{sessionDisplayName(session)}</span>
                      <span class="session-meta">
                        {#if session.state === 'Interrupted' || (isActiveState(session.state) && !$sessions.sessions.some(live => live.id === session.id))}
                          <span>Interrupted</span>
                        {/if}
                        {#if session.session_type.startsWith('Solo') || (session.session_type === 'Hive (1)' && session.agent_count === 1)}
                          <span class="type-tag solo">Solo</span>
                        {/if}
                        {formatTimestamp(session.last_activity_at ?? session.created_at)}
                      </span>
                    </div>
                    <button class="lattice-btn lattice-btn--secondary lattice-btn--icon" onclick={() => handleResumeSession(session)} title="Load Session" aria-label="Load session" type="button">
                      <CaretRight size={14} weight="light" />
                    </button>
                  </li>
                {/each}
              </ul>
            {/if}
          {/snippet}
        </Skeleton>
      {/if}
    </section>

    </div>

    <div class="sidebar-footer lattice-forced-colors-boundary">
      <button type="button" class="lattice-btn lattice-btn--primary lattice-btn--filled lattice-btn--row" onclick={() => openLaunch()} title="New Session">
        <span class="icon" aria-hidden="true">+</span>
        New Session
      </button>
    </div>

    <ResizeHandle
      label="Resize sidebar"
      onResize={(clientX) => layout.setLeftWidth(clientX)}
      onDragChange={(d) => resizing = d}
    />
  </div>
</aside>

<ResumeConfirmModal
  open={resumeModalOpen}
  sessionName={resumeTargetName}
  report={resumeReport}
  loading={resumeLoading}
  confirming={resuming}
  error={resumeError}
  on:confirm={confirmResumeSession}
  on:cancel={dismissResumeModal}
/>

<Dialog open={showCloseConfirm !== null} onOpenChange={(open) => { if (!open) dismissCloseConfirm(); }}
  label="Close Session?" dismissible={!closing}>
    <div
      class="confirm-dialog"
    >
      <h3>Close Session?</h3>
      <p>This will terminate all agents and mark the session as closed. This action cannot be undone.</p>
      <div class="confirm-actions">
        <button type="button" class="lattice-btn lattice-btn--secondary" onclick={dismissCloseConfirm} disabled={closing}>Cancel</button>
        <button type="button" class="lattice-btn lattice-btn--danger lattice-btn--filled" onclick={confirmCloseSession} disabled={closing}>
          {closing ? 'Closing...' : 'Close Session'}
        </button>
      </div>
    </div>
</Dialog>

<style>
  .recent-project-filter {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-2);
    color: var(--text-muted);
    font-size: var(--text-small);
  }
  .sidebar {
    position: relative;
    height: 100%;
    display: flex;
    flex-direction: column;
    flex-shrink: 0;
    min-width: 0;
    z-index: 20;
  }

  .sidebar.resizing .sidebar-drawer {
    transition: none;
  }

  .sidebar-drawer :global(.resize-handle) {
    right: -3px;
  }

  .sidebar-drawer {
    position: relative;
    display: flex;
    min-width: 0;
    flex-direction: column;
    overflow: hidden;
    flex: 1;
    margin: var(--space-1) 0 var(--space-5) var(--space-3);
    background: var(--sheen), var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius-glass);
    box-shadow: 0 10px 30px rgb(0 0 0 / .35);
  }

  @supports ((backdrop-filter: blur(1px)) or (-webkit-backdrop-filter: blur(1px))) {
    .sidebar-drawer {
      background: var(--sheen), var(--glass);
      -webkit-backdrop-filter: var(--glass-blur);
      backdrop-filter: var(--glass-blur);
    }
  }

  .sidebar-drawer.collapsed {
    pointer-events: none;
    visibility: hidden;
  }

  .view-toggle {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    flex: 1;
    min-width: 0;
  }

  .sidebar-header { display: flex; align-items: flex-start; gap: 4px; padding: var(--sidebar-inset); }
  .destination { display: flex; gap: 4px; padding-inline: 5px; font-size: 11px; }
  .destination[aria-current="page"] { background: var(--accent-tint); color: var(--accent); }
  .sidebar-toggle { margin-left: auto; flex-shrink: 0; }
  .project-heading { margin: 12px 8px 4px; font-size: 12px; font-weight: 600; color: var(--text-muted); overflow-wrap: anywhere; }
  .session-color { display: inline-block; width: 7px; height: 7px; border: 1px solid var(--line); border-radius: 50%; flex-shrink: 0; }

  .sidebar-content {
    flex: 1;
    overflow-y: auto;
    padding: 8px 0;
  }

  .section {
    padding: 0 12px;
    margin-bottom: 16px;
  }

  .section-title {
    margin: 0;
    font-size: 11px;
    font-weight: 600;
    color: inherit;
  }

  /* The agent tree is already inside a section; do not inset it twice. */
  .session-agents {
    margin: var(--space-1) 0 var(--space-2);
    padding: 0;
  }

  .chevron {
    font-size: 8px;
    color: var(--text-muted);
    transition: transform var(--motion-ui);
  }

  .empty-state {
    font-size: 12px;
    color: var(--text-muted);
    padding: 8px 4px;
    margin: 0;
  }

  .recent-session-skeleton {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }

  .recent-session-skeleton-row {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-height: 40px;
    padding: var(--space-2);
  }

  .recent-session-skeleton-copy {
    display: flex;
    flex: 1;
    flex-direction: column;
    gap: var(--space-1);
  }

  .session-list {
    list-style: none;
    margin: 0;
    padding: 0;
  }

  .session-item {
    margin-bottom: 4px;
    border-radius: var(--radius-md);
  }

  .session-copy {
    display: flex;
    width: 100%;
    min-width: 0;
    flex-direction: column;
    align-items: flex-start;
  }

  .edit-container {
    width: 100%;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .session-name-input {
    width: 100%;
  }

  .edit-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    position: relative;
  }

  .color-picker {
    position: absolute;
    top: 24px;
    left: 0;
    padding: 6px;
    display: grid;
    grid-template-columns: repeat(4, 1fr);
    gap: 4px;
    z-index: 20;
    box-shadow: var(--depth-2);
  }

  .session-row {
    display: flex;
    align-items: stretch;
    gap: 6px;
  }

  .session-button {
    flex: 1 1 0;
    min-width: 0;
  }

  .session-attention {
    align-self: center;
    flex: 0 0 auto;
    white-space: nowrap;
  }

  .session-row .session-path {
    display: flex;
    align-items: center;
    gap: var(--space-1);
    width: 100%;
    min-width: 0;
  }

  .session-name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .session-row .session-path > button {
    flex-shrink: 0;
  }

  .session-path {
    font-size: 13px;
    color: var(--text-primary);
  }

  .session-meta {
    font-size: 11px;
    color: var(--text-muted);
    margin-top: 2px;
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .type-tag {
    padding: 1px 4px;
    border-radius: var(--radius-full);
    font-size: var(--text-micro);
    font-weight: 600;
    background: var(--canvas);
    color: var(--text-muted);
  }

  .type-tag.solo {
    background: var(--accent-tint);
    color: var(--accent);
  }

  .queen-controls-section {
    margin-top: 8px;
    padding-top: 8px;
    background: var(--surface);
    border-radius: var(--radius-lg);
  }

  .sidebar-footer {
    padding: 12px;
    background: var(--surface);
    border-radius: var(--radius-lg);
  }

  .sidebar-footer .icon {
    font-size: 16px;
    font-weight: 400;
    flex-shrink: 0;
  }

  .session-item.recent {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 10px;
    border-radius: var(--radius-md);
    transition: background-color var(--motion-ui);
  }

  .session-item.recent:hover {
    /* Recent-session hover is a row state, not a structural panel. */
    background: var(--surface-overlay);
  }

  .session-info {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: flex-start;
  }

  .confirm-dialog {
    padding: 20px;
    width: 220px;
  }

  .confirm-dialog h3 {
    margin: 0 0 8px 0;
    font-size: 14px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .confirm-dialog p {
    margin: 0 0 16px 0;
    font-size: 12px;
    color: var(--text-muted);
    line-height: 1.5;
  }

  .confirm-actions {
    display: flex;
    gap: 8px;
    justify-content: flex-end;
  }

  @media (forced-colors: active) {
    .sidebar-drawer { border-color: CanvasText; background: Canvas; box-shadow: none; -webkit-backdrop-filter: none; backdrop-filter: none; }
    .session-color { background: CanvasText !important; border-color: CanvasText; }
    .destination[aria-current="page"] { outline: 1px solid Highlight; }
  }

</style>
