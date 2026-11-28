// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, waitFor, within } from '@testing-library/svelte';
import LaunchDialog from '../LaunchDialog.svelte';
import type { ModelPreferencesResponse } from '../hiveLaunch';
import ModelPreferenceSummary from './ModelPreferenceSummary.svelte';
import {
  builtinFixtures,
  modelPreferencesBuiltinMissingFixture,
  modelPreferencesContractFixture,
} from './launchFixtures';

const dialogMocks = vi.hoisted(() => ({ open: vi.fn() }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: dialogMocks.open }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn().mockResolvedValue(() => {}) }));

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

beforeEach(() => {
  dialogMocks.open.mockReset().mockResolvedValue('D:/code/hive-project');
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe('ModelPreferenceSummary', () => {
  it('renders resolved lineup, source file, orchestrator hint, and notes when endpoint succeeds', async () => {
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse(modelPreferencesContractFixture));
    vi.stubGlobal('fetch', fetchMock);
    const onresolve = vi.fn();

    const view = render(ModelPreferenceSummary, { props: { onresolve } });

    await waitFor(() => expect(onresolve).toHaveBeenCalledWith(modelPreferencesContractFixture));
    expect(fetchMock).toHaveBeenCalledWith(expect.stringMatching(/\/api\/model-preferences$/));

    const summary = view.getByRole('region', { name: 'Model preferences' });
    expect(summary.textContent).toContain('C:\\Users\\RDuff\\.claude\\model-preferences.json');
    expect(summary.textContent).toContain('updated 2026-11-28');
    expect(summary.textContent).not.toContain('built-in defaults');

    const lineup = view.getByRole('list', { name: 'Resolved default principal lineup' });
    const slots = within(lineup).getAllByRole('listitem');
    expect(slots).toHaveLength(4);
    expect(slots[0].textContent).toContain('P1');
    expect(slots[0].textContent).toContain('antigravity');
    expect(slots[0].textContent).toContain('gemini-4-neon-high');
    expect(slots[1].textContent).toContain('P2');
    expect(slots[1].textContent).toContain('gemini-pro-orchestrator');
    expect(slots[1].textContent).toContain('plans, then executes');
    expect(slots[1].textContent).toContain('gemini-4-carbon-high → gemini-4-hydrogen-high');
    expect(slots[2].textContent).toContain('P3');
    expect(slots[2].textContent).toContain('gemini-4-carbon-high');
    expect(slots[3].textContent).toContain('P4');
    expect(slots[3].textContent).toContain('codex');
    expect(slots[3].textContent).toContain('gpt-6.2-sol');
    expect(slots[3].textContent).toContain('high');

    expect(view.getByRole('list', { name: 'Model preference notes' }).textContent)
      .toContain("using the first valid entry of 'principal_design'");
    expect(view.queryByRole('list', { name: 'Model preference warnings' })).toBeNull();
    expect(view.queryByRole('alert')).toBeNull();
  });

  it('falls back to "built-in defaults" and the offline lineup when the endpoint fails', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse({ error: 'unavailable' }, 503)));
    const onresolve = vi.fn();

    const view = render(ModelPreferenceSummary, { props: { onresolve } });

    await waitFor(() => {
      expect(view.getByRole('region', { name: 'Model preferences' }).textContent)
        .toContain('built-in defaults');
    });
    expect(onresolve).not.toHaveBeenCalled();
    expect(view.getByRole('region', { name: 'Model preferences' }).textContent)
      .toContain('(offline fallback)');

    const slots = within(view.getByRole('list', { name: 'Resolved default principal lineup' }))
      .getAllByRole('listitem');
    expect(slots.map((item) => item.textContent)).toEqual([
      expect.stringContaining('gemini-4-carbon-high'),
      expect.stringContaining('gpt-6.2-sol'),
      expect.stringContaining('gemini-4-neon-high'),
      expect.stringContaining('gpt-6.2-sol'),
    ]);
    expect(view.queryByRole('alert')).toBeNull();
  });

  it('renders warnings for a preference file with skipped candidates and "built-in defaults" when missing', async () => {
    const fileWithWarnings: ModelPreferencesResponse = {
      ...structuredClone(modelPreferencesContractFixture),
      warnings: [
        {
          code: 'effort_unavailable',
          role: 'master_planner',
          message: 'Candidate claude/opus with effort "max" has no matching catalogue preset; skipped.',
        },
        {
          code: 'never_listed',
          role: 'principal_design',
          message: 'Candidate codex/gpt-6.2-astra appears in top-level never[] and was skipped.',
        },
      ],
    };
    const fetchMock = vi.fn()
      .mockResolvedValueOnce(jsonResponse(fileWithWarnings))
      .mockResolvedValueOnce(jsonResponse(modelPreferencesBuiltinMissingFixture));
    vi.stubGlobal('fetch', fetchMock);

    const first = render(ModelPreferenceSummary);
    await waitFor(() => {
      expect(first.getByRole('list', { name: 'Model preference warnings' })).toBeTruthy();
    });
    const warningList = first.getByRole('list', { name: 'Model preference warnings' });
    expect(warningList.textContent).toContain('master_planner');
    expect(warningList.textContent).toContain('effort_unavailable');
    expect(warningList.textContent).toContain('Candidate claude/opus with effort "max"');
    expect(warningList.textContent).toContain('principal_design');
    expect(warningList.textContent).toContain('never_listed');
    first.unmount();

    const missing = render(ModelPreferenceSummary);
    await waitFor(() => {
      expect(missing.getByRole('region', { name: 'Model preferences' }).textContent)
        .toContain('built-in defaults');
    });
    expect(missing.getByRole('list', { name: 'Model preference warnings' }).textContent)
      .toContain('file_missing');
  });
});

describe('LaunchDialog model preferences integration', () => {
  it('hydrates the launched Hive worker lineup from GET /api/model-preferences when present', async () => {
    vi.stubGlobal('fetch', vi.fn(async (url: string) => {
      if (url.includes('/api/model-preferences')) return jsonResponse(modelPreferencesContractFixture);
      if (url.includes('/api/templates')) return jsonResponse({ templates: builtinFixtures, role_packs: [] });
      if (url.includes('/api/preset-catalogue')) {
        return jsonResponse({
          presets: [
            { provider: 'antigravity', id: 'agy-gemini-4-neon-high', label: 'Gemini 4 Neon (High)', model: 'gemini-4-neon-high', flags: [] },
            { provider: 'antigravity', id: 'agy-gemini-pro-orchestrator', label: 'Gemini Pro Orchestrator (Carbon → Hydrogen)', model: 'gemini-pro-orchestrator', flags: [] },
            { provider: 'antigravity', id: 'agy-gemini-4-carbon-high', label: 'Gemini 4 Carbon (High)', model: 'gemini-4-carbon-high', flags: [] },
            { provider: 'codex', id: 'codex-gpt-6-2-sol-high', label: 'GPT-6.2 Sol (High)', model: 'gpt-6.2-sol', flags: ['-c', 'model_reasoning_effort="high"'] },
          ],
        });
      }
      return jsonResponse({ clis: [] });
    }));

    const launchHive = vi.fn();
    const view = render(LaunchDialog, {
      props: { show: true, defaultProjectPath: 'D:/code/hive-project' },
      events: { launchHive },
    });

    await waitFor(() => {
      expect(view.getByRole('region', { name: 'Model preferences' }).textContent)
        .toContain('C:\\Users\\RDuff\\.claude\\model-preferences.json');
    });

    await fireEvent.click(view.getByRole('button', { name: 'Launch' }));
    expect(launchHive).toHaveBeenCalledTimes(1);
    const workers = launchHive.mock.calls[0][0].detail.workers;
    expect(workers.map((w: { label: string; cli: string; model: string; flags: string[] }) => [
      w.label,
      w.cli,
      w.model,
      w.flags,
    ])).toEqual([
      ['Coding Principal 1', 'antigravity', 'gemini-4-neon-high', []],
      ['Coding Principal 2', 'antigravity', 'gemini-pro-orchestrator', []],
      ['Coding Principal 3', 'antigravity', 'gemini-4-carbon-high', []],
      ['Coding Principal 4', 'codex', 'gpt-6.2-sol', ['-c', 'model_reasoning_effort="high"']],
    ]);
  });

  it('uses the hardcoded offline fallback lineup when GET /api/model-preferences fails', async () => {
    vi.stubGlobal('fetch', vi.fn(async (url: string) => {
      if (url.includes('/api/model-preferences')) return jsonResponse({ error: 'offline' }, 503);
      if (url.includes('/api/templates')) return jsonResponse({ templates: builtinFixtures, role_packs: [] });
      return jsonResponse({ clis: [] });
    }));

    const launchHive = vi.fn();
    const view = render(LaunchDialog, {
      props: { show: true, defaultProjectPath: 'D:/code/hive-project' },
      events: { launchHive },
    });

    await waitFor(() => {
      expect(view.getByRole('region', { name: 'Model preferences' }).textContent)
        .toContain('built-in defaults');
    });

    await fireEvent.click(view.getByRole('button', { name: 'Launch' }));
    expect(launchHive).toHaveBeenCalledTimes(1);
    const workers = launchHive.mock.calls[0][0].detail.workers;
    expect(workers.map((w: { label: string; cli: string; model: string; flags: string[] }) => [
      w.label,
      w.cli,
      w.model,
      w.flags,
    ])).toEqual([
      ['Coding Principal 1', 'antigravity', 'gemini-4-carbon-high', []],
      ['Coding Principal 2', 'codex', 'gpt-6.2-sol', []],
      ['Coding Principal 3', 'antigravity', 'gemini-4-neon-high', []],
      ['Coding Principal 4', 'codex', 'gpt-6.2-sol', []],
    ]);
  });
});
