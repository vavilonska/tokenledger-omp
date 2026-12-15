<script lang="ts">
  import { costReading, costTooltip, subscriptionSourceNote } from './costDisplay';
  import { formatMetricValue } from './metricFormat';
  import { isKnownCost } from './metrics';
  import type { ModelUsageBreakdown } from './types';

  interface Props {
    title: string;
    credits?: boolean;
    breakdown: ModelUsageBreakdown;
    estimateComplete?: boolean;
    top?: number;
    native?: boolean;
    onEnter?: () => void;
    onLeave?: () => void;
  }

  let {
    title,
    breakdown,
    top = 0,
    native = false,
    onEnter,
    onLeave,
    credits = false,
    estimateComplete = true,
  }: Props = $props();
  let pointerInside = false;
  const cacheRateTitle =
    'Cache read tokens / all prompt tokens; output excluded. Unknown if prompt usage is incomplete.';

  function cacheRate(read: number | null | undefined, prompt: number | null | undefined) {
    if (read == null || prompt == null || prompt <= 0) return 'Unknown';
    return `${((read / prompt) * 100).toFixed(1).replace(/\.0$/, '')}%`;
  }

  const cacheTotal = $derived.by(() => {
    let read = 0;
    let prompt = 0;
    for (const model of breakdown.models) {
      if (model.cacheReadTokens == null || model.promptTokens == null) return 'Unknown';
      read += model.cacheReadTokens;
      prompt += model.promptTokens;
    }
    return cacheRate(read, prompt);
  });
  const shares = $derived.by(() => {
    const allPriced =
      estimateComplete && breakdown.models.every((model) => isKnownCost(model.costUsd));
    const costTotal = allPriced
      ? breakdown.models.reduce((sum, model) => sum + model.costUsd!, 0)
      : 0;
    if (costTotal > 0) {
      return breakdown.models.map((model) => model.costUsd! / costTotal);
    }
    const tokenTotal = breakdown.models.reduce((sum, model) => sum + model.totalTokens, 0);
    return breakdown.models.map((model) =>
      tokenTotal > 0 ? Math.max(0, model.totalTokens / tokenTotal) : 0,
    );
  });

  const percents = $derived.by(() => {
    if (!shares.some((share) => share > 0)) return shares.map(() => 0);
    const raw = shares.map((share) => share * 100);
    const result = raw.map(Math.floor);
    let remaining = 100 - result.reduce((sum, value) => sum + value, 0);
    const order = raw
      .map((value, index) => ({ index, remainder: value - Math.floor(value) }))
      .sort((left, right) => right.remainder - left.remainder || left.index - right.index);
    for (const item of order) {
      if (remaining <= 0) break;
      result[item.index] += 1;
      remaining -= 1;
    }
    return result;
  });
</script>

<div
  class="model-usage-detail"
  class:detail-card--native={native}
  style={native ? undefined : `top:${top}px;max-height:max(0px,calc(100vh - ${top}px - 8px))`}
  role="tooltip"
  tabindex="-1"
  aria-label={`${title} model usage`}
  onmouseenter={() => {
    pointerInside = true;
    onEnter?.();
  }}
  onmouseleave={(event) => {
    pointerInside = false;
    if (!event.currentTarget.contains(document.activeElement)) onLeave?.();
  }}
  onfocusin={onEnter}
  onfocusout={(event) => {
    if (!pointerInside && !event.currentTarget.contains(event.relatedTarget as Node | null))
      onLeave?.();
  }}
>
  <h3>{title}</h3>
  <div class="model-usage-cache model-usage-cache-total" title={cacheRateTitle}>
    <span>Cache rate</span><span>{cacheTotal}</span>
  </div>
  <div class="model-usage-list">
    {#each breakdown.models as model, index (model.model)}
      <div class="model-usage-row">
        <div class="model-usage-primary">
          <strong title={model.model}>{model.model}</strong>
          <span title={costTooltip(model.costUsd, credits)}>
            {costReading(model.costUsd, credits)}{isKnownCost(model.costUsd) && !estimateComplete
              ? ' partial'
              : ''}
          </span>
        </div>
        <div class="model-usage-secondary">
          <span>{percents[index]}%</span><span>
            {formatMetricValue(model.totalTokens, 'count', 'row', 'tokens')}
          </span>
        </div>
        <div class="model-usage-cache" title={cacheRateTitle}>
          <span>Cache rate</span><span>{cacheRate(model.cacheReadTokens, model.promptTokens)}</span>
        </div>
        <div class="model-usage-meter" aria-hidden="true">
          <i style={`width:${Math.min(shares[index] * 100, 100)}%`}></i>
        </div>
        {#if model.variants?.length}
          <div class="model-usage-variants">
            {#each model.variants as variant (variant.model)}
              <div>
                <span title={variant.model}>{variant.model}</span>
                <span>{formatMetricValue(variant.totalTokens, 'count', 'row', 'tokens')}</span>
                <span title={costTooltip(variant.costUsd, credits)}>
                  {costReading(variant.costUsd, credits)}{isKnownCost(variant.costUsd) &&
                  !estimateComplete
                    ? ' partial'
                    : ''}
                </span>
                <div class="model-usage-variant-cache" title={cacheRateTitle}>
                  <span>Cache rate</span><span>
                    {cacheRate(variant.cacheReadTokens, variant.promptTokens)}
                  </span>
                </div>
              </div>
            {/each}
          </div>
        {/if}
      </div>
    {/each}
  </div>
  {#if !estimateComplete}
    <p>
      Partial estimate: some usage has unknown model pricing or request speed. Shares use tokens.
    </p>
  {/if}
  <p>{credits ? subscriptionSourceNote(breakdown.sourceNote) : breakdown.sourceNote}</p>
</div>

<style>
  :global {
    .model-usage-detail {
      box-sizing: border-box;
      padding: 14px;
      border: 1px solid var(--separator);
      border-radius: 12px;
      color: var(--text);
      background: color-mix(in srgb, var(--tray) 97%, transparent);
      box-shadow: 0 12px 36px rgba(0, 0, 0, 0.28);
      animation: model-detail-in 120ms ease-out both;
    }

    .model-usage-detail:not(.detail-card--native) {
      position: fixed;
      right: 8px;
      z-index: 100;
      width: min(280px, calc(100vw - 16px));
      overflow-y: auto;
    }

    .model-usage-detail h3 {
      margin: 0 0 8px;
      font-size: 13px;
      font-weight: 650;
      line-height: 17px;
    }

    .model-usage-list {
      display: grid;
    }

    .model-usage-row {
      display: grid;
      gap: 2px;
      padding: 6px 0;
    }

    .model-usage-primary,
    .model-usage-secondary {
      display: flex;
      align-items: baseline;
      justify-content: space-between;
      gap: 8px;
      font-size: 11px;
      line-height: 14px;
    }

    .model-usage-primary strong {
      overflow: hidden;
      font-weight: 650;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    .model-usage-primary span,
    .model-usage-secondary span {
      font-variant-numeric: tabular-nums;
      white-space: nowrap;
    }

    .model-usage-secondary {
      color: var(--secondary);
    }

    .model-usage-cache {
      display: flex;
      justify-content: space-between;
      gap: 8px;
      color: var(--secondary);
      font-size: 11px;
      line-height: 14px;
      font-variant-numeric: tabular-nums;
    }

    .model-usage-cache-total {
      padding-bottom: 6px;
      border-bottom: 1px solid var(--separator);
      font-size: 11px;
    }

    .model-usage-meter {
      height: 5px;
      margin-top: 2px;
      overflow: hidden;
      border-radius: 999px;
      background: var(--meter-track);
    }

    .model-usage-meter i {
      display: block;
      height: 100%;
      border-radius: inherit;
      background: var(--meter-fill);
    }

    .model-usage-variants {
      display: grid;
      gap: 2px;
      margin-top: 3px;
      padding-left: 8px;
      border-left: 2px solid var(--separator);
      color: var(--secondary);
      font-size: 10px;
      line-height: 13px;
    }

    .model-usage-variants > div {
      display: grid;
      grid-template-columns: minmax(0, 1fr) auto auto;
      column-gap: 7px;
      row-gap: 2px;
      align-items: baseline;
    }

    .model-usage-variant-cache {
      grid-column: 1 / -1;
      display: flex;
      justify-content: space-between;
      gap: 8px;
      color: var(--secondary);
      font-size: 10px;
      line-height: 13px;
    }

    .model-usage-variants span:first-child {
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    .model-usage-variants span:not(:first-child) {
      font-variant-numeric: tabular-nums;
      white-space: nowrap;
    }

    .model-usage-detail > p {
      margin: 8px 0 0;
      color: var(--secondary);
      font-size: 10px;
      line-height: 13px;
      text-align: center;
    }

    @keyframes model-detail-in {
      from {
        opacity: 0;
        transform: translateY(-2px) scale(0.98);
      }
      to {
        opacity: 1;
        transform: translateY(0) scale(1);
      }
    }

    :root[data-density='compact'] .model-usage-detail h3 {
      font-size: 12px;
    }

    :root[data-density='compact'] .model-usage-primary,
    :root[data-density='compact'] .model-usage-secondary,
    :root[data-density='compact'] .model-usage-cache {
      font-size: 10px;
    }

    :root[data-density='compact'] .model-usage-row {
      padding: 4px 0;
    }
  }
</style>
