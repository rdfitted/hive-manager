import { cleanup, fireEvent, render, waitFor, within } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import TripwireReviewCard from './TripwireReviewCard.svelte';

const tauri = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn((_name: string, _callback: (event: { payload: string }) => void) =>
    Promise.resolve(() => {})),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: tauri.invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: tauri.listen }));

const incident = {
  id: 'fixture-incident',
  ts: '2026-11-29T19:46:37Z',
  seat: 'worker-1',
  vendor: 'codex',
  tool: 'Bash',
  input_summary: 'Protected settings write',
  rule_id: 'protected_hook_settings',
};
const clear = { frozen: false, incident: null, stopped: false, approvals: [], approval_error: null };
const frozen = { ...clear, frozen: true, incident };
const approvals = [
  {
    invocation_id: 'invocation-one',
    review_binding: 'review-one',
    seat: 'worker-1',
    command_label: 'Command 1 of production profile fixture',
    expires_at: '2026-11-29T19:49:37Z',
  },
  {
    invocation_id: 'invocation-two',
    review_binding: 'review-two',
    seat: 'worker-2',
    command_label: 'Command 2 of production profile fixture',
    expires_at: '2026-11-29T19:55:37Z',
  },
];

beforeEach(() => {
  tauri.invoke.mockReset();
  tauri.listen.mockClear();
});

afterEach(cleanup);

describe('TripwireReviewCard', () => {
  it('reads the persisted incident on mount and after remount', async () => {
    tauri.invoke.mockResolvedValue(frozen);
    const first = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    await first.findByRole('heading', { name: 'Hive frozen' });
    expect(first.getByText('worker-1')).toBeTruthy();
    expect(first.getByText('codex')).toBeTruthy();
    expect(first.getByText('Bash Protected settings write')).toBeTruthy();
    expect(first.getByText('protected_hook_settings')).toBeTruthy();
    expect(first.getByText(incident.ts).getAttribute('datetime')).toBe(incident.ts);
    first.unmount();

    const reopened = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    await reopened.findByRole('heading', { name: 'Hive frozen' });
    expect(tauri.invoke.mock.calls).toEqual([
      ['get_tripwire_status', { sessionId: 'fixture-hive' }],
      ['get_tripwire_status', { sessionId: 'fixture-hive' }],
    ]);
  });

  it('refreshes the active hive when a persisted marker changes', async () => {
    tauri.invoke.mockResolvedValueOnce(clear).mockResolvedValue(frozen);
    const screen = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    await waitFor(() => expect(tauri.invoke).toHaveBeenCalledOnce());
    expect(screen.queryByRole('heading')).toBeNull();
    expect(tauri.listen.mock.calls[0][0]).toBe('tripwire-updated');
    const deliver = tauri.listen.mock.calls[0][1];
    deliver({ payload: 'another-hive' });
    expect(tauri.invoke).toHaveBeenCalledOnce();
    deliver({ payload: 'fixture-hive' });
    await screen.findByRole('heading', { name: 'Hive frozen' });
  });

  it('binds Resume to the displayed incident and then refreshes', async () => {
    tauri.invoke.mockResolvedValueOnce(frozen).mockResolvedValueOnce(undefined).mockResolvedValueOnce(clear);
    const screen = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    await fireEvent.click(await screen.findByRole('button', { name: 'Resume' }));
    expect(tauri.invoke).toHaveBeenCalledWith('resolve_tripwire', {
      sessionId: 'fixture-hive', incidentId: incident.id, decision: 'resume',
    });
    await waitFor(() => expect(screen.queryByRole('heading')).toBeNull());
  });

  it('keeps the incident visible after Abort and clears it only on operator request', async () => {
    tauri.invoke.mockResolvedValueOnce(frozen).mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce({ ...frozen, stopped: true }).mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce({ ...clear, stopped: true });
    const screen = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    await fireEvent.click(await screen.findByRole('button', { name: 'Abort hive' }));
    expect(tauri.invoke).toHaveBeenCalledWith('resolve_tripwire', {
      sessionId: 'fixture-hive', incidentId: incident.id, decision: 'abort',
    });

    const clearFreeze = await screen.findByRole('button', { name: 'Clear freeze' });
    expect(screen.getByRole('heading', { name: 'Hive frozen' })).toBeTruthy();
    expect(screen.getByText(incident.rule_id)).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Resume' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Abort hive' })).toBeNull();
    await waitFor(() => expect(clearFreeze.hasAttribute('disabled')).toBe(false));
    await fireEvent.click(clearFreeze);
    expect(tauri.invoke).toHaveBeenCalledWith('resolve_tripwire', {
      sessionId: 'fixture-hive', incidentId: incident.id, decision: 'clear',
    });
    await waitFor(() => expect(screen.queryByRole('heading')).toBeNull());
  });

  it('offers Abort for an unreadable incident and keeps Resume disabled', async () => {
    tauri.invoke.mockResolvedValue({ ...clear, frozen: true });
    const screen = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    const resume = await screen.findByRole('button', { name: 'Resume' });
    expect(resume.hasAttribute('disabled')).toBe(true);
    await fireEvent.click(resume);
    expect(tauri.invoke).toHaveBeenCalledOnce();
    expect(screen.getByRole('button', { name: 'Abort hive' })).toBeTruthy();
  });

  it.each([
    ['Approve', true],
    ['Reject', false],
  ])('binds %s to the selected production invocation', async (label, approved) => {
    tauri.invoke.mockResolvedValueOnce({ ...clear, approvals }).mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce({ ...clear, approvals: [approvals[0]] });
    const screen = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    await screen.findByRole('heading', { name: 'Production approval needed' });
    const second = screen.getAllByRole('listitem')[1];
    expect(within(second).getByText(approvals[1].command_label)).toBeTruthy();
    await fireEvent.click(within(second).getByRole('button', { name: label }));
    expect(tauri.invoke).toHaveBeenCalledWith('resolve_credential_approval', {
      sessionId: 'fixture-hive', invocationId: 'invocation-two', reviewBinding: 'review-two', approved,
    });
    await waitFor(() => expect(screen.getAllByRole('listitem')).toHaveLength(1));
    expect(screen.getByText(approvals[0].command_label)).toBeTruthy();
  });

  it('disables approval for every pending invocation while the hive is frozen', async () => {
    tauri.invoke.mockResolvedValue({ ...frozen, approvals });
    const screen = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    const buttons = await screen.findAllByRole('button', { name: 'Approve' });
    for (const button of buttons) {
      expect(button.hasAttribute('disabled')).toBe(true);
      await fireEvent.click(button);
    }
    expect(tauri.invoke).toHaveBeenCalledOnce();
  });

  it('shows a non-freezing tripwire alert and lets the operator dismiss it', async () => {
    const alert = { ...incident, id: 'fixture-alert', count: 1, threshold: 3, window_secs: 600 };
    tauri.invoke
      .mockResolvedValueOnce({ ...clear, alert })
      .mockResolvedValueOnce(undefined)
      .mockResolvedValueOnce(clear);
    const screen = render(TripwireReviewCard, { sessionId: 'fixture-hive' });
    await screen.findByRole('heading', { name: 'Tripwire alert' });
    expect(screen.getByText(/1 of 3 within 10m/)).toBeTruthy();
    expect(screen.getByText(/hive is still running/i)).toBeTruthy();
    await fireEvent.click(screen.getByRole('button', { name: 'Dismiss alert' }));
    expect(tauri.invoke).toHaveBeenCalledWith('resolve_tripwire', {
      sessionId: 'fixture-hive',
      incidentId: 'fixture-alert',
      decision: 'dismiss_alert',
    });
    await waitFor(() => expect(screen.queryByRole('heading')).toBeNull());
  });
});
