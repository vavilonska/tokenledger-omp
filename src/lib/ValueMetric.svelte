<script lang="ts">
  import { claimCodexResetCredit } from './backend';
  import { createDetailPopover } from './detailPopover.svelte';
  import type { DetailContent } from './detailPopoverProtocol';
  import { formatMetricValue } from './metricFormat';
  import { formatReset } from './pacing';
  import Icon from './Icon.svelte';
  import ResetCreditsDetail from './ResetCreditsDetail.svelte';
  import type { ValueMetric } from './types';

  interface Props {
    label: string;
    metric: ValueMetric | null;
    now: number;
    resetDisplay: 'countdown' | 'exact';
    timeFormat: 'system' | 'twelveHour' | 'twentyFourHour';
    resetCreditGeneration?: number;
  }

  let { label, metric, now, resetDisplay, timeFormat, resetCreditGeneration }: Props = $props();
  const showsResetDetail = $derived(metric?.id === 'rateLimitResets');
  const hasEstimatedValue = $derived(metric?.values.some((value) => value.estimated) ?? false);
  const detailContent = $derived.by((): DetailContent | null =>
    metric?.id === 'rateLimitResets'
      ? {
          kind: 'reset',
          title: label,
          count: Math.max(0, Math.floor(metric.values[0]?.number ?? 0)),
          expiries: metric.expiriesAt,
          now,
          timeFormat,
        }
      : null,
  );
  const detail = createDetailPopover({
    content: () => detailContent,
    resetCreditGeneration: () => resetCreditGeneration,
    estimatedHeight: () => Math.min(72 + (metric?.expiriesAt.length ?? 0) * 34, 340),
    hoverDelay: 350,
  });

  const reading = $derived(
    metric?.values
      .map((value) => formatMetricValue(value.number, value.kind, 'row', value.label ?? undefined))
      .join(' · ') ?? 'No data',
  );
  const tooltip = $derived.by(() => {
    if (!metric) return undefined;
    if (metric.expiriesAt.length && !showsResetDetail) {
      const sorted = [...metric.expiriesAt].sort();
      const lines = sorted.map((expiry, index) => {
        const formatted = formatReset(expiry, now, resetDisplay, timeFormat).replace(
          /^Resets(?: in)?\s*/,
          '',
        );
        return `${index + 1}. ${formatted}`;
      });
      return [resetDisplay === 'countdown' ? 'Resets expire in:' : 'Resets expire:', ...lines].join(
        '\n',
      );
    }
    const count = metric.values[0]?.number ?? 0;
    if (metric.id === 'rateLimitResets' && count > 0) return 'Expiry times unavailable';
    if (metric.values.some((value) => Math.abs(value.number) >= 1000)) {
      return metric.values
        .map((value) =>
          formatMetricValue(value.number, value.kind, 'full', value.label ?? undefined),
        )
        .join(' · ');
    }
    return undefined;
  });
  const expirySeverity = $derived.by(() => {
    if (!metric?.expiriesAt.length) return null;
    const remaining =
      Math.min(...metric.expiriesAt.map((value) => new Date(value).getTime())) - now;
    if (remaining <= 48 * 60 * 60 * 1000) return 'critical';
    if (remaining <= 7 * 24 * 60 * 60 * 1000) return 'warning';
    return 'normal';
  });
</script>

<div class="value-row">
  <span>{label}</span>
  {#if showsResetDetail}
    <button
      type="button"
      class="value-reading value-reading--interactive"
      aria-expanded={detail.expanded}
      aria-label={`${label}: ${reading}`}
      onmouseenter={detail.preview}
      onmouseleave={detail.triggerLeave}
      onfocus={detail.preview}
      onblur={detail.triggerBlur}
      onclick={detail.press}
    >
      {#if expirySeverity}<i class="expiry-dot expiry-dot--{expirySeverity}" aria-hidden="true"
        ></i>{/if}
      {reading}
      {#if hasEstimatedValue}
        <span
          class="value-estimate"
          data-tooltip="Estimated locally, so it may differ from billed usage."
          aria-label="Estimated value"
          role="img"
        >
          <Icon name="about" size={11} strokeWidth={1.9} />
        </span>
      {/if}
    </button>
  {:else}
    <span class="value-reading" data-tooltip={tooltip}>
      {reading}
      {#if hasEstimatedValue}
        <span
          class="value-estimate"
          data-tooltip="Estimated locally, so it may differ from billed usage."
          aria-label="Estimated value"
          role="img"
        >
          <Icon name="about" size={11} strokeWidth={1.9} />
        </span>
      {/if}
    </span>
  {/if}
</div>

{#if detail.inline && metric}
  <ResetCreditsDetail
    title={label}
    count={Math.max(0, Math.floor(metric.values[0]?.number ?? 0))}
    expiries={metric.expiriesAt}
    {now}
    {timeFormat}
    top={detail.top}
    onEnter={detail.panelEnter}
    onLeave={detail.panelLeave}
    onClaim={claimCodexResetCredit}
    onDismiss={detail.dismiss}
  />
{/if}

<style>
  :global {
    .value-row {
      display: flex;
      align-items: baseline;
      justify-content: space-between;
      gap: 8px;
      padding: 6px 14px;
      font-size: 12px;
      line-height: 15px;
    }

    .value-row > span:first-child {
      color: color-mix(in srgb, var(--text) 88%, var(--card));
      font-weight: 600;
    }

    .value-reading {
      display: inline-flex;
      align-items: center;
      gap: 5px;
      text-align: right;
    }

    .value-estimate {
      display: inline-flex;
      color: var(--secondary);
    }

    .value-reading--interactive {
      padding: 0;
      border: 0;
      border-radius: 6px;
      color: inherit;
      background: none;
      font: inherit;
      cursor: default;
      outline: none;
      transition:
        background-color 120ms ease,
        box-shadow 120ms ease;
    }

    .value-reading--interactive:hover,
    .value-reading--interactive:focus-visible,
    .value-reading--interactive[aria-expanded='true'] {
      background: var(--button-hover);
      box-shadow: 0 0 0 4px var(--button-hover);
    }

    .expiry-dot {
      width: 6px;
      height: 6px;
      border-radius: 50%;
      background: var(--meter-fill);
    }

    .expiry-dot--warning {
      background: var(--meter-warning);
    }

    .expiry-dot--critical {
      background: var(--meter-critical);
    }

    :root[data-density='compact'] .value-row {
      padding: 3px 14px;
      font-size: 11px;
    }
  }
</style>
