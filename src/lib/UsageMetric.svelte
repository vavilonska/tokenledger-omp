<script lang="ts">
  import { costReading, costTooltip, localQuotaReference, usageReading } from './costDisplay';
  import Icon from './Icon.svelte';
  import CycleUsageDetail from './CycleUsageDetail.svelte';
  import { createDetailPopover } from './detailPopover.svelte';
  import type { DetailContent } from './detailPopoverProtocol';
  import { formatMetricNumber, formatMetricValue, formatObservedPercent } from './metricFormat';
  import ModelUsageDetail from './ModelUsageDetail.svelte';
  import type { ResetCycleUsage, UsagePeriod } from './types';

  interface Props {
    label: string;
    period: UsagePeriod | null;
    cycles?: ResetCycleUsage[];
    credits?: boolean;
    allowLegacyQuota?: boolean;
    localOnly?: boolean;
    emptyCycleReading?: string;
    historyOnly?: boolean;
  }
  let {
    label,
    period,
    cycles = [],
    credits = false,
    allowLegacyQuota = false,
    localOnly = false,
    emptyCycleReading,
    historyOnly = false,
  }: Props = $props();
  const showLimit = $derived(!credits && (allowLegacyQuota || localOnly));
  const reference = $derived(localOnly && !credits && period ? localQuotaReference(period) : null);
  const detailContent = $derived.by((): DetailContent | null => {
    if (cycles.length) return { kind: 'cycle', title: label, cycles, credits, localOnly };
    if (period?.modelBreakdown?.models.length) {
      return {
        kind: 'model',
        title: label,
        breakdown: period.modelBreakdown,
        estimateComplete: period.estimateComplete,
        credits,
      };
    }
    return null;
  });
  const detail = createDetailPopover({
    content: () => detailContent,
    estimatedHeight: () =>
      cycles.length
        ? Math.min(74 + cycles.length * 102, 430)
        : Math.min(104 + (period?.modelBreakdown?.models.length ?? 0) * 70, 430),
    hoverDelay: 400,
  });

  const limitUsd = $derived(
    showLimit && !period?.subscriptionEstimate ? period?.estimatedLimitUsd : null,
  );
  function valueTooltip(value: UsagePeriod | null) {
    if (!value || value.subscriptionEstimate) return undefined;
    if (localOnly && !credits) {
      const limit = value.estimateComplete ? value.estimatedLimitUsd : null;
      return [
        costTooltip(value.estimatedCostUsd),
        formatMetricValue(value.tokens, 'count', 'full', 'tokens'),
        value.quotaUsedPercent == null
          ? 'Quota observation unavailable'
          : `Server quota used: ${formatObservedPercent(value.quotaUsedPercent)}`,
        limit != null
          ? `Estimated quota: ${costReading(limit, false, true)}`
          : reference != null
            ? `Quota reference: ${costReading(reference, false, true)}`
            : value.estimateComplete
              ? 'Quota estimate unavailable'
              : 'Incomplete pricing; no quota estimate.',
        reference != null
          ? 'Only priced requests are included. This is not an official quota.'
          : undefined,
        limit != null
          ? 'Based on local requests. Other devices or account switches can skew the estimate.'
          : undefined,
      ]
        .filter(Boolean)
        .join('\n');
    }
    if (!value.estimateComplete)
      return [
        costTooltip(value.estimatedCostUsd, credits),
        formatMetricValue(value.tokens, 'count', 'full', 'tokens'),
        'Partial estimate: some usage has unknown model pricing or request speed',
      ]
        .filter(Boolean)
        .join('\n');
    if (value.modelBreakdown?.models.length || cycles.length) return undefined;
    if (credits)
      return [
        costTooltip(value.estimatedCostUsd, true),
        formatMetricValue(value.tokens, 'count', 'full', 'tokens'),
      ].join('\n');
    const note =
      limitUsd != null
        ? `Inferred from ${value.quotaUsedPercent?.toFixed(1) ?? 'the reported'}% used; model mix affects this estimate`
        : value.estimatedCostUsd !== null && value.costEstimated
          ? 'Estimated locally, so it may be off'
          : undefined;
    const abbreviated =
      Math.abs(value.tokens) >= 1000 || Math.abs(value.estimatedCostUsd ?? 0) >= 1000;
    if (!abbreviated && !note) return undefined;
    const figures = [
      value.estimatedCostUsd === null
        ? undefined
        : formatMetricNumber(value.estimatedCostUsd, 'dollars', 'full'),
      limitUsd == null
        ? undefined
        : `Estimated quota: ${formatMetricNumber(limitUsd, 'dollars', 'full')}`,
      formatMetricValue(value.tokens, 'count', 'full', 'tokens'),
    ].filter(Boolean);
    return [...figures, note].filter(Boolean).join('\n');
  }
  function unknownModelTooltip(models: string[]) {
    const heading = models.length === 1 ? 'Unknown model found' : 'Unknown models found';
    return [heading, ...models.map((model) => `- ${model}`)].join('\n');
  }
</script>

<div
  class="usage-row"
  class:usage-row--cycle={localOnly || limitUsd != null || period?.subscriptionEstimate != null}
  class:usage-row--subscription={credits || period?.subscriptionEstimate != null}
>
  <span>
    {label}{#if !period?.subscriptionEstimate && period?.unknownModels?.length}<i
        class="usage-label-warning"
        data-tooltip={unknownModelTooltip(period.unknownModels)}
        aria-label="This period used a model with unknown pricing"
      >
        <Icon name="warning" size={10} strokeWidth={2.2} />
      </i>{/if}
  </span>
  <button
    type="button"
    class:usage-reading-interactive={detailContent !== null}
    data-tooltip={detail.expanded ? undefined : valueTooltip(period)}
    disabled={!detailContent}
    aria-expanded={detailContent ? detail.expanded : undefined}
    aria-label={historyOnly ? `${label} reset cycle history` : undefined}
    onmouseenter={detail.preview}
    onmouseleave={detail.triggerLeave}
    onfocus={detail.preview}
    onblur={detail.triggerBlur}
    onclick={detail.press}
  >
    {#if historyOnly}
      History
    {:else if reference != null && period}
      {`≈${costReading(reference)} reference · ${costReading(period.estimatedCostUsd)} partial`}
    {:else}
      {emptyCycleReading ?? usageReading(period, credits, showLimit)}
    {/if}
  </button>
</div>

{#if detail.inline && cycles.length}
  <CycleUsageDetail
    title={label}
    {cycles}
    {credits}
    {localOnly}
    top={detail.top}
    onEnter={detail.panelEnter}
    onLeave={detail.panelLeave}
  />
{:else if detail.inline && period?.modelBreakdown}
  <ModelUsageDetail
    title={label}
    breakdown={period.modelBreakdown}
    estimateComplete={period.estimateComplete}
    {credits}
    top={detail.top}
    onEnter={detail.panelEnter}
    onLeave={detail.panelLeave}
  />
{/if}

<style>
  :global {
    .usage-row {
      padding: 6px 14px;
      font-size: 12px;
      line-height: 15px;
    }

    .usage-row--condensed {
      padding-top: 2px;
    }

    .usage-row span {
      color: color-mix(in srgb, var(--text) 88%, var(--card));
      font-weight: 600;
    }

    .usage-row strong,
    .usage-row > button {
      font-weight: 450;
      text-align: right;
    }

    .usage-row > button {
      padding: 0;
      border: 0;
      color: inherit;
      background: none;
      font: inherit;
    }

    .usage-row > button:disabled {
      opacity: 1;
    }

    .usage-row--cycle {
      flex-wrap: wrap;
      gap: 2px 4px;
    }

    .usage-row--cycle > span {
      white-space: nowrap;
    }

    .usage-row--cycle > button {
      font-size: 11px;
      flex: none;
      max-width: 100%;
      margin-inline-start: auto;
      word-break: keep-all;
    }

    .usage-row--cycle > button,
    .usage-row--subscription > button {
      min-width: 0;
      white-space: normal;
      text-wrap: balance;
      overflow-wrap: anywhere;
    }

    .usage-reading-interactive {
      padding: 0 1px;
      border-radius: 6px;
      outline: none;
      cursor: default;
      transition:
        background-color 120ms ease,
        box-shadow 120ms ease;
    }

    .usage-reading-interactive:hover,
    .usage-reading-interactive:focus-visible {
      background: var(--button-hover);
      box-shadow: 0 0 0 4px var(--button-hover);
    }

    .usage-label-warning {
      display: inline-block;
      margin-left: 4px;
      color: var(--meter-warning);
      font-style: normal;
      font-size: 9px;
      transform: translateY(-1px);
    }

    .usage-divider {
      height: 1px;
      margin: 3px 0 5px;
      background: var(--separator);
    }

    :root[data-density='compact'] .usage-row {
      padding: 3px 14px;
      font-size: 11px;
    }
  }
</style>
