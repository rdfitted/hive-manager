<script lang="ts">
  import { X } from 'phosphor-svelte';
  import { Dialog, IconButton } from '../ui';
  import ModelPreferenceSummary from '../launch/ModelPreferenceSummary.svelte';

  type Props = { open: boolean; onclose: () => void };
  let { open, onclose }: Props = $props();
</script>

<Dialog {open} labelledby="settings-dialog-title" onOpenChange={(value) => { if (!value) onclose(); }}>
  <div class="settings">
    <header class="settings-header">
      <h2 id="settings-dialog-title">Settings</h2>
      <IconButton icon={X} size="sm" label="Close settings" tooltip="Close" onclick={onclose} />
    </header>
    <div class="settings-body lattice-scroll-chrome">
      <!-- Mounted only while open, so the summary fetches fresh preferences each time. -->
      <ModelPreferenceSummary />
    </div>
  </div>
</Dialog>

<style>
  .settings {
    display: flex;
    flex-direction: column;
    width: min(620px, 92vw);
    max-height: 86vh;
    overflow: hidden;
    border-radius: var(--radius-lg);
    color: var(--text-primary);
  }

  .settings-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-3);
    padding: 1rem 1.25rem 0.5rem;
  }

  .settings-header h2 {
    margin: 0;
    font-size: 1.05rem;
  }

  .settings-body {
    padding: 0 1.25rem 1.25rem;
    overflow-y: auto;
  }
</style>
