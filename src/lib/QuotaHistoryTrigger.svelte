<script lang="ts">
  import { createDetailPopover } from './detailPopover.svelte';
  import QuotaHistoryDetail from './QuotaHistoryDetail.svelte';
  import type { AppSettings, WeeklyQuotaCycle } from './types';

  interface Props {
    label: string;
    entries: WeeklyQuotaCycle[];
    timeFormat: AppSettings['timeFormat'];
    standalone?: boolean;
  }

  let { label, entries, timeFormat, standalone = false }: Props = $props();
  const title = $derived(`${label} quota history`);
  const detail = createDetailPopover({
    content: () => ({ kind: 'quotaHistory', title, entries, timeFormat }),
    estimatedHeight: () => Math.min(94 + entries.length * 75, 430),
    hoverDelay: 400,
  });
</script>

<div class:quota-history-trigger={!standalone} class:usage-row={standalone}>
  {#if standalone}<span>{label} quota</span>{/if}
  <button
    type="button"
    aria-label={title}
    aria-expanded={detail.expanded}
    onmouseenter={detail.preview}
    onmouseleave={detail.triggerLeave}
    onfocus={detail.preview}
    onblur={detail.triggerBlur}
    onclick={detail.press}
  >
    History
  </button>
</div>
{#if detail.inline}
  <QuotaHistoryDetail
    {title}
    {entries}
    {timeFormat}
    top={detail.top}
    onEnter={detail.panelEnter}
    onLeave={detail.panelLeave}
  />
{/if}

<style>
  .quota-history-trigger {
    display: flex;
    justify-content: flex-end;
    padding: 0 14px 2px;
  }

  button {
    padding: 2px 4px;
    border: 0;
    border-radius: 3px;
    color: var(--secondary);
    background: transparent;
    font: inherit;
    font-size: 11px;
  }

  button:hover,
  button:focus-visible {
    color: var(--text);
    background: var(--button-hover);
  }
</style>
