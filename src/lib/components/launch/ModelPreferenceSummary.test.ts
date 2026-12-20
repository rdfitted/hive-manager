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
    expect(slots[1].textContent).not.toContain('gemini-4-carbon-high → gemini-4-hydrogen-high');
    expect(slots[2].textContent).toContain('P3');
    expect(slots[2].textContent).toContain('gemini-4-carbon-high');
    expect(slots[3].textContent).toContain('P4');
    expect(slots[3].textContent).toContain('codex');
    expect(slots[3].textContent).toContain('gpt-6.2-sol');
    expect(slots[3].textContent).toContain('high');

    // Informational notes are not shown on the launch screen.
    expect(view.queryByRole('list', { name: 'Model preference notes' })).toBeNull();
    expect(view.container.textContent).not.toContain("using the first valid entry of 'principal_design'");
    expect(view.queryByRole('list', { name: 'Model preference warnings' })).toBeNull();
    expect(view.queryByRole('alert')).toBeNull();
  });

  it('shows the orchestrator hint only for recognized presets and hides saved pairs', () => {
    const preferences = structuredClone(modelPreferencesContractFixture);
    const pair = { planner: 'fixture-planner', executor: 'fixture-executor' };
    preferences.defaultLineup[0].orchestrator = pair;
    preferences.defaultLineup[1].orchestrator = pair;
    const view = render(ModelPreferenceSummary, { props: { preferences } });
    const slots = within(view.getByRole('list', { name: 'Resolved default principal lineup' }))
      .getAllByRole('listitem');

    expect(slots[0].textContent).not.toContain('plans, then executes');
    expect(slots[1].textContent).toContain('plans, then executes');
    for (const slot of slots) {
      expect(slot.textContent).not.toContain(pair.planner);
      expect(slot.textContent).not.toContain(pair.executor);
    }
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
      expect.stringContaining('gemini-pro-orchestrator-neon'),
      expect.stringContaining('gpt-6.2-sol'),
      expect.stringContaining('gemini-4-neon-high'),
      expect.stringContaining('gpt-6.2-sol'),
    ]);
    expect(slots[0].textContent).toContain('plans, then executes');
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

function deferredResponse() {
  let resolve!: (value: Response) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<Response>((accept, refuse) => {
    resolve = accept;
    reject = refuse;
  });
  return { promise, resolve, reject };
}

const queenOnlyTemplate = {
  ...builtinFixtures[0],
  id: 'queen-only',
  name: 'Queen only',
  cells: [builtinFixtures[0].cells[0]],
};
const explicitTemplate = {
  ...queenOnlyTemplate,
  id: 'authored-principal',
  name: 'Authored principal',
  cells: [
    ...queenOnlyTemplate.cells,
    { role: 'principal', cli: 'antigravity', model: 'gemini-pro-orchestrator-neon', prompt_template: '' },
  ],
};
const orchestratorNeonPreset = {
  provider: 'antigravity',
  id: 'agy-gemini-pro-orchestrator-neon',
  label: 'Gemini Pro Orchestrator (Neon)',
  model: 'gemini-pro-orchestrator-neon',
  flags: [],
};

function renderDeferredLaunch(...requests: Promise<Response>[]) {
  const fetchMock = vi.fn(async (url: string) => {
    if (url.includes('/api/model-preferences')) {
      const request = requests.shift();
      if (!request) throw new Error('Unexpected model preference request');
      return request;
    }
    if (url.includes('/api/templates')) {
      return jsonResponse({ templates: [queenOnlyTemplate, explicitTemplate], role_packs: [] });
    }
    if (url.includes('/api/preset-catalogue')) {
      return jsonResponse({ presets: [orchestratorNeonPreset] });
    }
    return jsonResponse({ clis: [], presets: [] });
  });
  vi.stubGlobal('fetch', fetchMock);
  const launchHive = vi.fn();
  const launchSolo = vi.fn();
  const view = render(LaunchDialog, {
    props: { show: true, defaultProjectPath: 'D:/code/hive-project' },
    events: { launchHive, launchSolo },
  });
  const preferenceState = () => view.container.querySelector('.launch-content')?.getAttribute('data-model-preferences');
  const choosePreset = async (id: string) => {
    const preset = view.getByLabelText('Preset');
    await waitFor(() => expect(preset.querySelector(`option[value="${id}"]`)).toBeTruthy());
    await fireEvent.change(preset, { target: { value: id } });
  };
  const launchedTuples = () => launchHive.mock.lastCall?.[0].detail.workers.map(
    ({ cli, model, flags }: { cli: string; model: string; flags: string[] }) => ({ cli, model, flags }),
  );
  return { ...view, fetchMock, launchHive, launchSolo, preferenceState, choosePreset, launchedTuples };
}

function fixtureTuples(fixture = modelPreferencesContractFixture) {
  return fixture.defaultLineup.map(({ cli, model, flags }) => ({ cli, model, flags }));
}

describe('LaunchDialog preference request and generated rows', () => {
  it('blocks every generated Hive submit entry point until preferences resolve', async () => {
    const request = deferredResponse();
    const view = renderDeferredLaunch(request.promise);
    const launch = view.getByRole('button', { name: 'Launch' }) as HTMLButtonElement;
    const smoke = view.getByRole('button', { name: 'Smoke Test' }) as HTMLButtonElement;
    const editor = view.getByLabelText('What would you like to work on?');
    const disabledWhilePending = [launch.disabled, smoke.disabled];

    await fireEvent.click(launch);
    await fireEvent.click(smoke);
    await fireEvent.submit(launch.form!);
    await fireEvent.keyDown(editor, { key: 'Enter', ctrlKey: true });
    await fireEvent.keyDown(editor, { key: 'Enter', metaKey: true });
    expect(view.launchHive).not.toHaveBeenCalled();
    expect(disabledWhilePending).toEqual([true, true]);

    request.resolve(jsonResponse(modelPreferencesContractFixture));
    await waitFor(() => expect(launch.disabled).toBe(false));
    await fireEvent.click(launch);
    expect(view.launchHive).toHaveBeenCalledOnce();
    expect(view.launchedTuples()).toEqual(fixtureTuples());
    expect(view.fetchMock.mock.calls.filter(([url]) => url.includes('/api/model-preferences'))).toHaveLength(1);
  });

  it('allows generated Hive launches with offline defaults after request rejection', async () => {
    const request = deferredResponse();
    const view = renderDeferredLaunch(request.promise);
    request.reject(new Error('fixture offline'));
    await waitFor(() => expect(view.preferenceState()).toBe('offline'));
    // The summary lives in Settings; the launch screen only points there.
    expect(view.queryByRole('region', { name: 'Model preferences' })).toBeNull();
    expect(view.getByText(/Model preferences are unavailable/).textContent).toContain('Open Settings');
    await fireEvent.click(view.getByRole('button', { name: 'Launch' }));
    expect(view.launchHive).toHaveBeenCalledOnce();
    expect(view.launchedTuples()?.[0]).toEqual({ cli: 'antigravity', model: 'gemini-pro-orchestrator-neon', flags: [] });
  });

  it.each(['before', 'after'])('hydrates a queen-only preset chosen %s the response', async (timing) => {
    const request = deferredResponse();
    const view = renderDeferredLaunch(request.promise);
    if (timing === 'before') await view.choosePreset(queenOnlyTemplate.id);
    request.resolve(jsonResponse(modelPreferencesContractFixture));
    await waitFor(() => expect(view.preferenceState()).not.toMatch(/^(loading|idle)$/));
    if (timing === 'after') await view.choosePreset(queenOnlyTemplate.id);

    await fireEvent.click(view.getByRole('button', { name: 'Launch' }));
    expect(view.launchedTuples()).toEqual(fixtureTuples().slice(0, 1));
  });

  it('keeps an authored cell equal to the offline default launchable during and after fetch', async () => {
    const request = deferredResponse();
    const view = renderDeferredLaunch(request.promise);
    await view.choosePreset(explicitTemplate.id);
    const launch = view.getByRole('button', { name: 'Launch' }) as HTMLButtonElement;
    expect(launch.disabled).toBe(false);
    await fireEvent.click(launch);
    const authored = [{ cli: 'antigravity', model: 'gemini-pro-orchestrator-neon', flags: [] }];
    expect(view.launchedTuples()).toEqual(authored);

    request.resolve(jsonResponse(modelPreferencesContractFixture));
    await waitFor(() => expect(view.preferenceState()).not.toMatch(/^(loading|idle)$/));
    await fireEvent.click(launch);
    expect(view.launchHive).toHaveBeenCalledTimes(2);
    expect(view.launchedTuples()).toEqual(authored);
  });

  it('allows Solo to launch while Hive preferences are pending', async () => {
    const request = deferredResponse();
    const view = renderDeferredLaunch(request.promise);
    await fireEvent.change(view.getByLabelText('Mode'), { target: { value: 'solo' } });
    await fireEvent.input(view.getByLabelText('What would you like to work on?'), {
      target: { value: 'Solo task' },
    });
    await fireEvent.click(view.getByRole('button', { name: 'Launch' }));
    expect(view.launchSolo).toHaveBeenCalledOnce();
    expect(view.launchHive).not.toHaveBeenCalled();
  });

  it.each([
    { field: 'label', selector: '#launch-principal-0-label', value: 'My principal', worker: { label: 'My principal' } },
    { field: 'specialization', selector: '#launch-principal-0-role', value: 'backend', worker: { role: { role_type: 'backend' } } },
  ])('keeps the only generated principal pending after a $field edit', async ({ field, selector, value, worker }) => {
    const request = deferredResponse();
    const view = renderDeferredLaunch(request.promise);
    await view.choosePreset(queenOnlyTemplate.id);
    await fireEvent.click(view.getByRole('button', { name: 'Advanced' }));
    const launch = view.getByRole('button', { name: 'Launch' }) as HTMLButtonElement;
    const smoke = view.getByRole('button', { name: 'Smoke Test' }) as HTMLButtonElement;
    const input = view.container.querySelector(selector)!;
    const edit = field === 'label' ? fireEvent.input : fireEvent.change;
    await edit(input, { target: { value } });

    await fireEvent.submit(launch.form!);
    await fireEvent.click(smoke);
    expect(view.launchHive).not.toHaveBeenCalled();
    expect([launch.disabled, smoke.disabled]).toEqual([true, true]);

    request.resolve(jsonResponse(modelPreferencesContractFixture));
    await waitFor(() => expect(launch.disabled).toBe(false));
    await fireEvent.click(launch);
    expect(view.launchHive).toHaveBeenCalledOnce();
    expect(view.launchedTuples()).toEqual(fixtureTuples().slice(0, 1));
    expect(view.launchHive.mock.lastCall?.[0].detail.workers[0]).toMatchObject(worker);
  });

  it.each([
    { choice: 'CLI', tuple: { cli: 'codex', model: 'gpt-6.2-sol', flags: ['-c', 'model_reasoning_effort="medium"'] } },
    { choice: 'matching model preset', tuple: { cli: 'antigravity', model: orchestratorNeonPreset.model, flags: orchestratorNeonPreset.flags } },
  ])('allows pending launch after an explicit $choice selection', async ({ choice, tuple }) => {
    const request = deferredResponse();
    const view = renderDeferredLaunch(request.promise);
    await view.choosePreset(queenOnlyTemplate.id);
    await fireEvent.click(view.getByRole('button', { name: 'Advanced' }));
    const launch = view.getByRole('button', { name: 'Launch' }) as HTMLButtonElement;
    const smoke = view.getByRole('button', { name: 'Smoke Test' }) as HTMLButtonElement;
    if (choice === 'CLI') {
      const cli = view.getByLabelText('CLI', { selector: '#launch-principal-0-cli' });
      await fireEvent.change(cli, { target: { value: tuple.cli } });
    } else {
      const preset = view.getByLabelText('Model & Effort', { selector: '#launch-principal-0-preset' }) as HTMLSelectElement;
      await waitFor(() => expect(preset.value).toBe(orchestratorNeonPreset.id));
      await fireEvent.change(preset, { target: { value: 'custom' } });
      expect([launch.disabled, smoke.disabled]).toEqual([true, true]);
      await fireEvent.change(preset, { target: { value: orchestratorNeonPreset.id } });
    }
    expect([launch.disabled, smoke.disabled]).toEqual([false, false]);
    await fireEvent.click(launch);
    expect(view.launchHive).toHaveBeenCalledOnce();
    expect(view.launchedTuples()).toEqual([tuple]);

    request.resolve(jsonResponse(modelPreferencesContractFixture));
    await waitFor(() => expect(view.preferenceState()).not.toMatch(/^(loading|idle)$/));
    await fireEvent.click(smoke);
    expect(view.launchHive).toHaveBeenCalledTimes(2);
    expect(view.launchedTuples()).toEqual([tuple]);
  });

  it('refreshes generated slots on reopen and preserves an edited sibling', async () => {
    const next = deferredResponse();
    const view = renderDeferredLaunch(Promise.resolve(jsonResponse(modelPreferencesContractFixture)), next.promise);
    await waitFor(() => expect(view.preferenceState()).not.toMatch(/^(loading|idle)$/));
    await fireEvent.change(view.getByLabelText('Workers'), { target: { value: '2' } });
    await fireEvent.click(view.getByRole('button', { name: 'Advanced' }));
    const rowLabel = view.container.querySelector<HTMLInputElement>('#launch-principal-1-label')!;
    await fireEvent.input(rowLabel, { target: { value: 'My edited principal' } });
    await view.rerender({ show: false });
    await view.rerender({ show: true });

    const fixtureB = structuredClone(modelPreferencesContractFixture);
    fixtureB.defaultLineup[0] = { ...fixtureB.defaultLineup[0], cli: 'codex', model: 'gpt-6.2-sol', flags: ['-c', 'model_reasoning_effort="high"'] };
    fixtureB.defaultLineup[1] = { ...fixtureB.defaultLineup[1], model: 'gemini-4-carbon-high' };
    next.resolve(jsonResponse(fixtureB));
    await waitFor(() => expect(view.preferenceState()).not.toMatch(/^(loading|idle)$/));
    await fireEvent.click(view.getByRole('button', { name: 'Launch' }));
    expect(view.launchedTuples()).toEqual(fixtureTuples(fixtureB).slice(0, 2));
    expect(view.launchHive.mock.lastCall?.[0].detail.workers[1].label).toBe('My edited principal');
  });

  it('ignores a late preference response from the previous open', async () => {
    const previous = deferredResponse();
    const current = deferredResponse();
    const view = renderDeferredLaunch(previous.promise, current.promise);
    await view.rerender({ show: false });
    await view.rerender({ show: true });

    current.resolve(jsonResponse(modelPreferencesContractFixture));
    await waitFor(() => expect(view.preferenceState()).not.toMatch(/^(loading|idle)$/));
    previous.resolve(jsonResponse(modelPreferencesBuiltinMissingFixture));
    await previous.promise;
    await fireEvent.click(view.getByRole('button', { name: 'Launch' }));
    expect(view.launchedTuples()).toEqual(fixtureTuples());
    expect(view.preferenceState()).toBe('file');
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

    await waitFor(() => expect(view.container.querySelector('.launch-content')?.getAttribute('data-model-preferences')).toBe('file'));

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

    await waitFor(() => expect(view.container.querySelector('.launch-content')?.getAttribute('data-model-preferences')).toBe('offline'));

    await fireEvent.click(view.getByRole('button', { name: 'Launch' }));
    expect(launchHive).toHaveBeenCalledTimes(1);
    const workers = launchHive.mock.calls[0][0].detail.workers;
    expect(workers.map((w: { label: string; cli: string; model: string; flags: string[] }) => [
      w.label,
      w.cli,
      w.model,
      w.flags,
    ])).toEqual([
      ['Coding Principal 1', 'antigravity', 'gemini-pro-orchestrator-neon', []],
      ['Coding Principal 2', 'codex', 'gpt-6.2-sol', []],
      ['Coding Principal 3', 'antigravity', 'gemini-4-neon-high', []],
      ['Coding Principal 4', 'codex', 'gpt-6.2-sol', []],
    ]);
  });
});
