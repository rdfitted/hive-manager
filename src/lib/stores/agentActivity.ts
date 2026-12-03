import { derived, readable, type Readable } from 'svelte/store';
import { activeAgents, activeSession, sessions, serdeEnumVariantName, type AgentInfo } from './sessions';
import { heartbeatStore, type HeartbeatInfo } from './conversations';
import { events } from './events';

export type Attention = 'none' | 'delivery_failed' | 'stale' | 'error';

export interface AgentActivity {
  agentId: string;
  summary: string;
  lastActivityAt: number | null;
  latestEventLabel: string | null;
  attention: Attention;
}

/** Reserved adapter input for the structured protocol feed in #362. */
export interface ProtocolActivityInput {
  agentId: string;
  summary?: string;
  lastActivityAt?: number;
  latestEventLabel?: string;
}

export function isFinished(agent: AgentInfo, workState = agent.work_state): boolean {
  return workState === 'finished' || workState === 'retired';
}

export function workStateFor(agent: AgentInfo, heartbeat?: Pick<HeartbeatInfo, 'work_state'>): string | undefined {
  return heartbeat ? heartbeat.work_state ?? 'working' : agent.work_state;
}

export function attentionReason(agent: AgentInfo, stale: Set<string>, workState = agent.work_state): Attention {
  const status = agent.status;
  if (typeof status === 'object' && status !== null) {
    if ('WaitingForInput' in status && status.WaitingForInput === 'stopped_by_operator') return 'none';
    if ('WaitingForInput' in status && status.WaitingForInput.startsWith('injected_delivery_failed:')) {
      return 'delivery_failed';
    }
    if ('Error' in status) return 'error';
  }
  if (isFinished(agent, workState)) return 'none';
  return stale.has(agent.id) ? 'stale' : 'none';
}

/** Exit code of a seat the backend flagged as dead during startup, else null. */
export function startupExitCode(agent: AgentInfo): string | null {
  const status = agent.status;
  if (typeof status !== 'object' || status === null || !('Error' in status)) return null;
  return /^exited_during_startup:(\d+)$/.exec(status.Error)?.[1] ?? null;
}

export function needsAttention(agent: AgentInfo, stale: Set<string>, workState = agent.work_state): boolean {
  return attentionReason(agent, stale, workState) !== 'none';
}

/** Ops Wall stale means a running seat without activity for three whole minutes. */
export function staleRunningAgents(agents: AgentInfo[], lastActivity: Record<string, number | null>, at: number, fallback: number): Set<string> {
  return new Set(agents.filter(agent => agent.status === 'Running' && !isFinished(agent)
    && at - (lastActivity[agent.id] ?? fallback) >= 180_000).map(agent => agent.id));
}

/** Svelte starts this once for all subscribers and stops it after the last leaves. */
export const now: Readable<number> = readable(Date.now(), (set) => {
  set(Date.now());
  const timer = setInterval(() => set(Date.now()), 30_000);
  return () => clearInterval(timer);
});

function timestamp(value: string | undefined): number | null {
  const parsed = value ? Date.parse(value) : NaN;
  return Number.isFinite(parsed) ? parsed : null;
}

// The sidebar must receive heartbeats even when Chat/AgentStatusBar is closed.
// This shared subscription owns one refresh loop, regardless of the row count.
const heartbeatRefresh = readable(null, () => {
  let sessionId: string | null = null;
  let enabled = false;
  let timer: ReturnType<typeof setInterval> | undefined;
  let stopped = false;
  let loading = false;
  let pending = false;

  async function refresh() {
    if (!enabled || stopped) return;
    if (loading) { pending = true; return; }
    loading = true;
    try {
      await heartbeatStore.loadHeartbeats(sessionId);
    } catch {
      // Heartbeat refresh is best-effort, as in the existing status bar.
    } finally {
      loading = false;
      if (pending && !stopped) { pending = false; void refresh(); }
    }
  }

  const unsubscribe = derived([activeSession, sessions], ([$active, $sessions]) => ({
    nextId: $active?.id ?? null,
    nextEnabled: $sessions.sessions.some((session) =>
      !['Completed', 'Interrupted', 'Closed', 'Closing', 'Failed'].includes(serdeEnumVariantName(session.state) ?? '')),
  })).subscribe(({ nextId, nextEnabled }) => {
    if (nextId === sessionId && nextEnabled === enabled) return;
    sessionId = nextId;
    enabled = nextEnabled;
    clearInterval(timer);
    if (enabled) {
      void refresh();
      timer = setInterval(() => void refresh(), 10_000);
    }
  });
  return () => {
    stopped = true;
    clearInterval(timer);
    unsubscribe();
  };
});

export const agentActivity: Readable<Record<string, AgentActivity>> = derived(
  [activeAgents, heartbeatStore, events, heartbeatRefresh],
  ([$agents, $heartbeats, $events]) => {
    const latest = new Map<string, { at: number; label: string }>();
    for (const event of $events.events) {
      const at = timestamp(event.timestamp);
      if (!event.agent_id || at === null) continue;
      const previous = latest.get(event.agent_id);
      if (!previous || at > previous.at) {
        latest.set(event.agent_id, { at, label: event.event_type.replaceAll('_', ' ') });
      }
    }
    return Object.fromEntries($agents.map((agent) => {
      const heartbeat = $heartbeats.agents[agent.id];
      const heartbeatAt = timestamp(heartbeat?.timestamp);
      const inputAt = timestamp(heartbeat?.latest_input_at ?? agent.latest_input_at);
      const event = latest.get(agent.id);
      const activity = [heartbeatAt, inputAt, event?.at ?? null].filter((at): at is number => at !== null);
      return [agent.id, {
        agentId: agent.id,
        summary: (heartbeat?.summary ?? '').replace(/\s+/g, ' ').trim(),
        lastActivityAt: activity.length ? Math.max(...activity) : null,
        latestEventLabel: event?.label ?? null,
        attention: attentionReason(agent, $heartbeats.staleAgents, workStateFor(agent, heartbeat)),
      }];
    }));
  },
);
