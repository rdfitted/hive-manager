<script lang="ts">
  import type { AgentConfig, DebateDebaterConfig, DelegationMode, FusionVariantConfig, QaWorkerConfig } from '$lib/stores/sessions';
  import type { CodingPrincipalFormConfig, TierRoutingPolicy } from '../hiveLaunch';
  import type { CliHealthMap } from '../AgentConfigEditor.svelte';
  import { COLORS, type SessionMode, type WorkGraphParameterRow, type TierLadderPreviewCell, type TierLadderOmission } from './launchForm';
  import AgentConfigEditor from '../AgentConfigEditor.svelte';
  import TemplatePicker from '../templates/TemplatePicker.svelte';
  import Composer from '../composer/Composer.svelte';
  import LaunchHiveSettings from './LaunchHiveSettings.svelte';
  import LaunchOrchestration from './LaunchOrchestration.svelte';
  import LaunchResearchSettings from './LaunchResearchSettings.svelte';
  import LaunchFusionSettings from './LaunchFusionSettings.svelte';
  import LaunchDebateSettings from './LaunchDebateSettings.svelte';
  import LaunchSoloSettings from './LaunchSoloSettings.svelte';
  import LaunchPreview from './LaunchPreview.svelte';
  // Values are bound to LaunchDialog; mounting this section never creates defaults.
  export let mode: SessionMode;
  export let codexAppServer = false;
  export let claudeStreamJson = false;
  export let autoRetireFinished = true;
  export let onCallPrincipal = '';
  export let projectPath: string;
  export let sessionName: string;
  export let sessionColor: string;
  export let prompt: string;
  export let soloTask: string;
  export let error: string;
  export let launchError: string;
  export let showPreview: boolean;
  export let showAdvanced: boolean;
  export let showHiveAdvanced: boolean;
  export let launching: boolean;
  export let preferencesPending = false;
  export let withPlanning: boolean;
  export let withEvaluator: boolean;
  export let withSoloEvaluator: boolean;
  export let tierLadderLoading: boolean;
  export let presentation: 'modal' | 'inline';
  export let queenConfig: AgentConfig;
  export let plannerConfig: AgentConfig;
  export let soloConfig: AgentConfig;
  export let evaluatorConfig: AgentConfig;
  export let judgeAgentConfig: AgentConfig;
  export let debateJudgeAgentConfig: AgentConfig;
  export let codingPrincipals: CodingPrincipalFormConfig[];
  export let researchWorkers: CodingPrincipalFormConfig[];
  export let qaWorkers: QaWorkerConfig[];
  export let workspaceStrategy: 'shared_cell' | 'isolated_cell';
  export let queenDelegationMode: DelegationMode;
  export let principalDelegationMode: DelegationMode;
  export let queenMaxChildren: number;
  export let queenMaxDepth: number;
  export let principalMaxChildren: number;
  export let principalMaxDepth: number;
  export let variantCount: number;
  export let debaterCount: number;
  export let debateRounds: number;
  export let automaticAdversarialLanes: number;
  export let adversarialLaneTarget: number;
  export let workGraphArchetype: string;
  export let workGraphParameterRows: WorkGraphParameterRow[];
  export let tierPolicy: TierRoutingPolicy;
  export let tierLadderCells: TierLadderPreviewCell[];
  export let tierLadderOmissions: TierLadderOmission[];
  export let tierLadderError: string | null;
  export let cliHealthError: string | null;
  export let tierProviders: string[];
  export let cliHealth: CliHealthMap;
  export let cliHealthLoading: boolean;
  export let fusionVariants: FusionVariantConfig[];
  export let activeFusionVariants: FusionVariantConfig[];
  export let debateDebaters: DebateDebaterConfig[];
  export let activeDebaters: DebateDebaterConfig[];
  export let variantAgentConfigs: AgentConfig[];
  export let debaterAgentConfigs: AgentConfig[];
  export let setComposerMode: (next: string) => void;
  export let browseForFolder: () => void;
  export let addCodingPrincipal: () => void;
  export let addResearchWorker: () => void;
  export let addQaWorker: () => void;
  export let addWorkGraphParameter: () => void;
  export let retryTierLadder: () => void;
  export let handleSmokeTest: () => void;
  export let handleClose: () => void;
  export let removeCodingPrincipal: (index: number) => void;
  export let removeResearchWorker: (index: number) => void;
  export let removeQaWorker: (index: number) => void;
  export let removeWorkGraphParameter: (index: number) => void;
  export let handleSubmit: (smokeTest?: boolean) => void;
  export let handleTierRoutingToggle: (event: Event) => void;
  export let handleVariantConfigChange: (index: number, detail: AgentConfig) => void;
  export let handleDebaterConfigChange: (index: number, detail: AgentConfig) => void;
  export let handleJudgeConfigChange: (detail: AgentConfig) => void;
  export let handleDebateJudgeConfigChange: (detail: AgentConfig) => void;</script>

<button data-launch-owned type="button" class="lattice-btn lattice-btn--ghost" on:click={() => showAdvanced = false} disabled={launching}>Back to composer</button>
      <div data-launch-owned class="mode-tabs">
        <button data-launch-owned
          class="lattice-tab launch-mode-tab"
          class:lattice-tab--active={mode === 'templates'}
          aria-pressed={mode === 'templates'}
          on:click={() => setComposerMode('templates')}
          type="button"
        >
          Templates
        </button>
        <button data-launch-owned
          class="lattice-tab launch-mode-tab"
          class:lattice-tab--active={mode === 'hive'}
          aria-pressed={mode === 'hive'}
          on:click={() => setComposerMode('hive')}
          type="button"
        >
          Hive
        </button>
        <button data-launch-owned
          class="lattice-tab launch-mode-tab"
          class:lattice-tab--active={mode === 'fusion'}
          aria-pressed={mode === 'fusion'}
          on:click={() => setComposerMode('fusion')}
          type="button"
        >
          Fusion
        </button>
        <button data-launch-owned
          class="lattice-tab launch-mode-tab"
          class:lattice-tab--active={mode === 'debate'}
          aria-pressed={mode === 'debate'}
          on:click={() => setComposerMode('debate')}
          type="button"
        >
          Debate
        </button>
        <button data-launch-owned
          class="lattice-tab launch-mode-tab"
          class:lattice-tab--active={mode === 'research'}
          aria-pressed={mode === 'research'}
          on:click={() => setComposerMode('research')}
          type="button"
        >
          Research
        </button>
        <button data-launch-owned
          class="lattice-tab launch-mode-tab"
          class:lattice-tab--active={mode === 'solo'}
          aria-pressed={mode === 'solo'}
          on:click={() => setComposerMode('solo')}
          type="button"
        >
          Solo
        </button>
      </div>

      <form data-launch-owned novalidate on:submit={(e) => { e.preventDefault(); handleSubmit(false); }}>
        {#if mode === 'templates'}
          <div data-launch-owned class="form-section">
            <TemplatePicker />
          </div>
        {/if}

        {#if mode === 'hive'}
          <div data-launch-owned class="form-section">
            <label data-launch-owned class="checkbox-label">
              <input data-launch-owned type="checkbox" bind:checked={autoRetireFinished} disabled={launching} />
              Retire finished agents automatically
            </label>
            <p data-launch-owned class="hint">Accepted workers retire when their work is committed and their screen is idle. QA workers stay until a final passing verdict. History remains available.</p>
            <label data-launch-owned for="onCallPrincipal">Keep a principal on call</label>
            <select data-launch-owned id="onCallPrincipal" class="lattice-input" bind:value={onCallPrincipal} disabled={launching || !autoRetireFinished}>
              <option data-launch-owned value="">No on-call principal</option>
              {#each codingPrincipals as principal, index}
                <option data-launch-owned value={`worker-${index + 1}`}>{principal.label || `Coding Principal ${index + 1}`}</option>
              {/each}
            </select>
          </div>
        {/if}

        <div data-launch-owned class="form-row">
          <div data-launch-owned class="form-group flex-2">
            <label data-launch-owned for="sessionName">Session Name (optional)</label>
            <input data-launch-owned
              id="sessionName"
              type="text"
              class="lattice-input"
              bind:value={sessionName}
              placeholder="e.g. Refactor API"
            />
          </div>
          <div data-launch-owned class="form-group flex-1">
            <span data-launch-owned class="group-label">Session Color</span>
            <div data-launch-owned class="color-picker-inline lattice-forced-colors-boundary">
              {#each COLORS as color}
                <button data-launch-owned
                  type="button"
                  class="lattice-btn lattice-btn--icon color-circle"
                  style:background={color.value}
                  aria-pressed={sessionColor === color.value}
                  on:click={() => sessionColor = color.value}
                  aria-label={color.name}
                  title={color.name}
                >
                </button>
              {/each}
              <button data-launch-owned
                type="button"
                class="lattice-btn lattice-btn--icon lattice-btn--secondary color-circle clear"
                on:click={() => sessionColor = ''}
                title="Clear color"
                aria-label="Clear color"
              >×</button>
            </div>
          </div>
        </div>

        <div data-launch-owned class="form-group">
          <label data-launch-owned for="projectPath">Project Path</label>
          <div data-launch-owned class="path-picker">
            <input data-launch-owned
              id="projectPath"
              type="text"
              class="lattice-input"
              bind:value={projectPath}
              placeholder="Select a project folder..."
              readonly
              required
            />
            <button data-launch-owned type="button" class="lattice-btn lattice-btn--secondary" on:click={browseForFolder}>
              Browse
            </button>
          </div>
        </div>

        {#if mode === 'hive' || mode === 'research' || mode === 'fusion' || mode === 'debate'}
          <div data-launch-owned class="form-section queen-section lattice-forced-colors-boundary">
            <div data-launch-owned class="section-heading-copy">
              <h3 data-launch-owned>Queen</h3>
              <p data-launch-owned>Sets direction, coordinates the visible principals, and owns the final integration.</p>
            </div>
            <AgentConfigEditor
              bind:config={queenConfig}
              showLabel={true}
              idPrefix="launch-queen"
              {cliHealth}
              {cliHealthLoading}
              {cliHealthError}
            />
          </div>
        {/if}

        {#if mode === 'hive' && withPlanning}
          <div data-launch-owned class="form-section queen-section lattice-forced-colors-boundary">
            <div data-launch-owned class="section-heading-copy">
              <h3 data-launch-owned>Master Planner</h3>
              <p data-launch-owned>Writes the plan the Queen executes, then retires.</p>
            </div>
            <AgentConfigEditor
              bind:config={plannerConfig}
              showLabel={false}
              idPrefix="launch-planner"
              {cliHealth}
              {cliHealthLoading}
              {cliHealthError}
            />
          </div>
        {/if}

{#if mode === 'hive' || mode === 'solo'}
  <fieldset data-launch-owned>
    <legend data-launch-owned>Agent transport</legend>
    {#if presentation === 'inline'}
      <div data-launch-owned class="form-group">
        <label data-launch-owned for="launch-codex-transport">Codex transport</label>
        <select data-launch-owned id="launch-codex-transport" class="lattice-input" value={codexAppServer ? 'protocol' : 'pty'} on:change={(event) => codexAppServer = event.currentTarget.value === 'protocol'} disabled={launching}>
          <option data-launch-owned value="pty">PTY</option>
          <option data-launch-owned value="protocol">App server (experimental)</option>
        </select>
      </div>
      <div data-launch-owned class="form-group">
        <label data-launch-owned for="launch-claude-transport">Claude transport</label>
        <select data-launch-owned id="launch-claude-transport" class="lattice-input" value={claudeStreamJson ? 'protocol' : 'pty'} on:change={(event) => claudeStreamJson = event.currentTarget.value === 'protocol'} disabled={launching}>
          <option data-launch-owned value="pty">PTY</option>
          <option data-launch-owned value="protocol">Stream JSON (experimental)</option>
        </select>
      </div>
    {:else}
      <label data-launch-owned><input data-launch-owned type="checkbox" bind:checked={codexAppServer} disabled={launching} /> Codex app server (experimental)</label>
      <label data-launch-owned><input data-launch-owned type="checkbox" bind:checked={claudeStreamJson} disabled={launching} /> Claude stream JSON (experimental)</label>
    {/if}
    <p data-launch-owned>Applies to matching workers and solo agents. PTY is the default; Queen and Master Planner use PTY.</p>
    <p data-launch-owned>Sub-agents aren't confined to the assignment, the same as PTY Codex.</p>
  </fieldset>
{/if}

<LaunchHiveSettings
  {mode} {projectPath}
  bind:showHiveAdvanced {tierLadderLoading} bind:codingPrincipals
  bind:workspaceStrategy bind:queenDelegationMode bind:principalDelegationMode
  bind:queenMaxChildren bind:queenMaxDepth bind:principalMaxChildren
  bind:principalMaxDepth bind:workGraphArchetype bind:workGraphParameterRows
  bind:tierPolicy {tierLadderCells} {tierLadderOmissions}
  {tierLadderError} {cliHealthError} {tierProviders}
  {cliHealth} {cliHealthLoading} {addCodingPrincipal}
  {addWorkGraphParameter} {retryTierLadder} {removeCodingPrincipal}
  {removeWorkGraphParameter} {handleTierRoutingToggle}
/>

<LaunchOrchestration
  {mode} bind:withPlanning bind:withEvaluator
  bind:withSoloEvaluator bind:evaluatorConfig bind:qaWorkers
  bind:workGraphArchetype {cliHealthError} {cliHealth}
  {cliHealthLoading} {addQaWorker} {removeQaWorker}
/>

{#if mode === 'research'}
<LaunchResearchSettings
  bind:researchWorkers {cliHealthError} {cliHealth}
  {cliHealthLoading} {addResearchWorker} {removeResearchWorker}
/>
{:else if mode === 'fusion'}
<LaunchFusionSettings
  {judgeAgentConfig} bind:variantCount {cliHealthError}
  {cliHealth} {cliHealthLoading} bind:fusionVariants
  {activeFusionVariants} {variantAgentConfigs} {handleVariantConfigChange}
  {handleJudgeConfigChange}
/>
{:else if mode === 'debate'}
<LaunchDebateSettings
  {debateJudgeAgentConfig} bind:debaterCount bind:debateRounds
  {cliHealthError} {cliHealth} {cliHealthLoading}
  bind:debateDebaters {activeDebaters} {debaterAgentConfigs}
  {handleDebaterConfigChange} {handleDebateJudgeConfigChange}
/>
{:else if mode === 'solo'}
<LaunchSoloSettings
  bind:soloTask bind:soloConfig
  {cliHealthError} {cliHealth} {cliHealthLoading}
/>
{/if}

        {#if mode === 'hive' || mode === 'research' || mode === 'fusion' || mode === 'debate'}
          <div data-launch-owned class="form-group">
            <span data-launch-owned class="composer-label" id="prompt-label">Initial Prompt (optional)</span>
            <div data-launch-owned class="composer-host" aria-labelledby="prompt-label">
              <Composer
                sessionId={null}
                placeholder="Enter a task for the session… (@ to mention, / for commands)"
                persistDraft={false}
                bind:value={prompt}
              />
            </div>
          </div>
        {/if}

        {#if error || launchError}
          <div data-launch-owned class="error-message lattice-forced-colors-boundary" role="alert">{error || launchError}</div>
        {/if}

<LaunchPreview
  {mode} bind:showPreview bind:withEvaluator
  bind:withSoloEvaluator bind:queenConfig bind:soloConfig
  bind:codingPrincipals bind:qaWorkers bind:workspaceStrategy
  bind:queenDelegationMode bind:principalDelegationMode {automaticAdversarialLanes}
  {adversarialLaneTarget} {activeFusionVariants} {activeDebaters}
/>

        <div data-launch-owned class="dialog-actions">
          {#if presentation === 'modal'}
          <button data-launch-owned type="button" class="lattice-btn lattice-btn--secondary" on:click={handleClose} disabled={launching}>
            Cancel
          </button>
          {/if}
          {#if mode === 'hive' || mode === 'research'}
          <button data-launch-owned
            type="button"
            class="lattice-btn lattice-btn--warning lattice-btn--dashed"
            on:click={handleSmokeTest}
            disabled={launching || preferencesPending || !projectPath.trim()}
            title={mode === 'research'
              ? 'Quick smoke test: the Queen spawns one researcher with a trivial task and reports back — no wiki load or capture'
              : 'Quick test to validate the entire flow: planning phase, task check-off, and agent spawning'}
          >
            Smoke Test
          </button>
          {/if}
          <button data-launch-owned type="submit" class="lattice-btn lattice-btn--primary lattice-btn--filled" disabled={launching || preferencesPending || !projectPath.trim() || mode === 'templates'} aria-busy={launching}>
            {launching ? 'Launching...' : 'Launch'}
          </button>
        </div>
      </form>
