<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { listen, type UnlistenFn } from '@tauri-apps/api/event';

  type Incident = {
    id: string;
    ts: string;
    seat: string;
    vendor: string;
    tool: string;
    rule_id: string;
    input_summary: string;
  };
  type Alert = Incident & {
    count: number;
    threshold: number;
    window_secs: number;
  };
  type Approval = {
    invocation_id: string;
    review_binding: string;
    seat: string;
    command_label: string;
    expires_at: string;
  };
  type TripwireStatus = {
    frozen: boolean;
    incident: Incident | null;
    alert?: Alert | null;
    stopped: boolean;
    approvals: Approval[];
    approval_error: string | null;
  };
  type Decision = 'resume' | 'abort' | 'clear' | 'dismiss_alert';

  let { sessionId }: { sessionId: string } = $props();
  const headingId = $props.id();
  let status = $state<TripwireStatus>();
  let readError = $state('');
  let decisionError = $state('');
  let pending = $state(false);
  let refresh: (() => Promise<void>) | undefined;
  let generation = 0;

  $effect(() => {
    const id = sessionId;
    const selection = ++generation;
    let revision = 0;
    let unlisten: UnlistenFn | undefined;
    status = undefined;
    readError = '';
    decisionError = '';
    pending = false;

    async function load() {
      const request = ++revision;
      try {
        const next = await invoke<TripwireStatus>('get_tripwire_status', { sessionId: id });
        if (selection === generation && request === revision) {
          status = next;
          readError = '';
        }
      } catch (reason) {
        if (selection === generation && request === revision) readError = String(reason);
      }
    }

    async function connect() {
      try {
        const stop = await listen<string>('tripwire-updated', ({ payload }) => {
          if (selection === generation && payload === id) void load();
        });
        if (selection !== generation) stop?.();
        else unlisten = stop;
      } catch {
        // The periodic read still catches persisted changes if events are unavailable.
      }
      if (selection === generation) void load();
    }

    refresh = load;
    void connect();
    // Approval requests are written by broker subprocesses. Read the active
    // hive periodically for new requests and to remove expired ones.
    const poll = window.setInterval(() => void load(), 2000);

    return () => {
      generation += 1;
      refresh = undefined;
      window.clearInterval(poll);
      unlisten?.();
    };
  });

  function resolve(decision: Decision) {
    if (pending || readError) return;
    if (decision === 'dismiss_alert') {
      if (!status?.alert) return;
      void submitDecision('resolve_tripwire', { incidentId: status.alert.id, decision });
      return;
    }
    if (!status?.frozen || (decision === 'resume' && !status.incident)) return;
    void submitDecision('resolve_tripwire', { incidentId: status.incident?.id ?? null, decision });
  }

  function decideApproval(approval: Approval, approved: boolean) {
    if (pending || readError || (approved && status?.frozen)) return;
    void submitDecision('resolve_credential_approval', {
      invocationId: approval.invocation_id, reviewBinding: approval.review_binding, approved,
    });
  }

  async function submitDecision(command: string, args: Record<string, unknown>) {
    const selection = generation;
    pending = true;
    decisionError = '';
    try {
      await invoke(command, { sessionId, ...args });
    } catch (reason) {
      if (selection === generation) decisionError = String(reason);
    } finally {
      if (selection === generation) {
        await refresh?.();
        if (selection === generation) pending = false;
      }
    }
  }
</script>

{#if status?.frozen || status?.alert || status?.approvals?.length || status?.approval_error || readError || decisionError}
  <section class="tripwire-card lattice-panel" aria-labelledby={headingId} aria-busy={pending}>
    <h2 id={headingId}>
      {status?.frozen
        ? 'Hive frozen'
        : status?.alert
          ? 'Tripwire alert'
          : status?.approvals?.length
            ? 'Production approval needed'
            : 'Operator review unavailable'}
    </h2>
    {#if status?.frozen}
      {#if status.stopped}
        <p>This hive has stopped.</p>
      {:else}
        <p>Tool calls and new principals are paused for this hive. Messages and injects sent during the freeze are queued and delivered in order on resume.</p>
      {/if}
      {#if status.incident}
        <dl>
          <div><dt>Seat</dt><dd>{status.incident.seat}</dd></div>
          <div><dt>Vendor</dt><dd>{status.incident.vendor}</dd></div>
          <div><dt>Denied call</dt><dd><code>{status.incident.tool} {status.incident.input_summary}</code></dd></div>
          <div><dt>Rule</dt><dd>{status.incident.rule_id}</dd></div>
          <div><dt>Time</dt><dd><time datetime={status.incident.ts}>{status.incident.ts}</time></dd></div>
        </dl>
      {:else if status.stopped}
        <p>The incident details are unreadable.</p>
      {:else}
        <p>The incident details are unreadable. You can abort this hive.</p>
      {/if}
      <div class="actions">
        {#if status.stopped}
          <button type="button" class="lattice-btn lattice-btn--primary" disabled={pending || !!readError} onclick={() => resolve('clear')}>Clear freeze</button>
        {:else}
          <button type="button" class="lattice-btn lattice-btn--primary" disabled={pending || !status.incident || !!readError} onclick={() => resolve('resume')}>Resume</button>
          <button type="button" class="lattice-btn lattice-btn--danger" disabled={pending || !!readError} onclick={() => resolve('abort')}>Abort hive</button>
        {/if}
      </div>
    {:else if status?.alert}
      <p>
        A tool call was denied ({status.alert.count} of {status.alert.threshold} within {Math.max(1, Math.round(status.alert.window_secs / 60))}m). The hive is still running; repeated tripwires from the same seat will freeze it.
      </p>
      <dl>
        <div><dt>Seat</dt><dd>{status.alert.seat}</dd></div>
        <div><dt>Vendor</dt><dd>{status.alert.vendor}</dd></div>
        <div><dt>Denied call</dt><dd><code>{status.alert.tool} {status.alert.input_summary}</code></dd></div>
        <div><dt>Rule</dt><dd>{status.alert.rule_id}</dd></div>
        <div><dt>Time</dt><dd><time datetime={status.alert.ts}>{status.alert.ts}</time></dd></div>
      </dl>
      <div class="actions">
        <button type="button" class="lattice-btn lattice-btn--primary" disabled={pending || !!readError} onclick={() => resolve('dismiss_alert')}>Dismiss alert</button>
      </div>
    {/if}
    {#if status?.approvals?.length}
      {#if status.frozen || status.alert}<h3>Production approvals</h3>{/if}
      <ul aria-label="Pending production approvals">
        {#each status.approvals as approval (approval.invocation_id)}
          <li>
            <p>{approval.command_label}</p>
            <dl>
              <div><dt>Seat</dt><dd>{approval.seat}</dd></div>
              <div><dt>Invocation</dt><dd><code>{approval.invocation_id}</code></dd></div>
              <div><dt>Expires</dt><dd><time datetime={approval.expires_at}>{approval.expires_at}</time></dd></div>
            </dl>
            <div class="actions">
              <button type="button" class="lattice-btn lattice-btn--primary" disabled={pending || status.frozen || !!readError} onclick={() => decideApproval(approval, true)}>Approve</button>
              <button type="button" class="lattice-btn lattice-btn--danger" disabled={pending || !!readError} onclick={() => decideApproval(approval, false)}>Reject</button>
            </div>
          </li>
        {/each}
      </ul>
    {/if}
    {#if status?.approval_error}<p role="alert">{status.approval_error}</p>{/if}
    {#if readError}<p role="alert">{readError}</p>{/if}
    {#if decisionError}<p role="alert">{decisionError}</p>{/if}
  </section>
{/if}

<style>
  .tripwire-card {
    padding: var(--space-4);
    display: grid;
    gap: var(--space-2);
    overflow-wrap: anywhere;
  }

  h2, h3, p, dl, dd { margin: 0; }
  h2, h3 { font-size: inherit; }

  dl { display: grid; gap: var(--space-2); }
  dl div { display: grid; grid-template-columns: minmax(5rem, 8rem) minmax(0, 1fr); }
  dt { font-weight: 600; }
  code { white-space: pre-wrap; }

  ul { display: grid; gap: var(--space-4); list-style: none; margin: 0; padding: 0; }
  li { display: grid; gap: var(--space-2); }
  .actions { display: flex; flex-wrap: wrap; gap: var(--space-2); }
</style>
