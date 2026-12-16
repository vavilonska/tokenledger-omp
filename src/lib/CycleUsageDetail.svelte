<script lang="ts">
  import CycleUsageChart from './CycleUsageChart.svelte';
  import {
    CREDIT_ANCHOR,
    costReading,
    costTooltip,
    localCycleLimit,
    observedUsage,
    subscriptionDetail,
  } from './costDisplay';
  import { formatMetricNumber, formatMetricValue, formatObservedPercent } from './metricFormat';
  import { resolvedLanguage } from './localization';
  import { isKnownCost } from './metrics';
  import type { CycleModelUsage, ResetCycleUsage } from './types';

  interface Props {
    title: string;
    credits?: boolean;
    localOnly?: boolean;
    cycles: ResetCycleUsage[];
    top?: number;
    native?: boolean;
    onEnter?: () => void;
    onLeave?: () => void;
  }

  let {
    title,
    cycles,
    top = 0,
    native = false,
    onEnter,
    onLeave,
    credits = false,
    localOnly = false,
  }: Props = $props();
  const detailId = $props.id();
  let selectedCycle = $state<string | null>(null);
  let modelsPanel = $state<HTMLDivElement>();
  let evidence = $state<string | null>(null);
  let pointerInside = false;
  const shares = new Intl.NumberFormat(resolvedLanguage(), {
    style: 'percent',
    maximumFractionDigits: 2,
  });

  function costShareReason(cycle: ResetCycleUsage, model: CycleModelUsage) {
    if (!isKnownCost(model.costUsd)) return 'Model cost is unknown.';
    if (model.costComplete !== true) return 'Model cost is partial or unknown.';
    if (!cycle.usage.estimateComplete) return 'Cycle cost is partial or unknown.';
    if (!isKnownCost(cycle.usage.estimatedCostUsd)) return 'Cycle cost is unknown.';
    if (cycle.usage.estimatedCostUsd <= 0) return 'Cycle cost must be greater than zero.';
    return undefined;
  }

  // The card scrolls itself inline; in the native window its parent viewport scrolls.
  // Keep the basis out of flow so opening it never resizes the window or moves a row.
  function positionEvidence(node: HTMLElement, key: string) {
    const trigger = node.previousElementSibling as HTMLButtonElement;
    const card = node.closest<HTMLElement>('.cycle-usage-detail')!;
    const viewport = card.closest<HTMLElement>('.detail-viewport') ?? card;
    function place() {
      const bounds = viewport.getBoundingClientRect();
      const anchor = trigger.getBoundingClientRect();
      const above = anchor.top - bounds.top;
      const below = bounds.bottom - anchor.bottom;
      const origin = card.getBoundingClientRect().top + card.clientTop - card.scrollTop;
      node.style.top = below >= above ? `${anchor.bottom - origin}px` : '';
      node.style.bottom = below < above ? `${card.clientHeight - (anchor.top - origin)}px` : '';
      node.style.maxHeight = `${Math.max(0, Math.max(above, below) - 4)}px`;
    }
    function onScroll() {
      const bounds = viewport.getBoundingClientRect();
      const anchor = trigger.getBoundingClientRect();
      if (
        document.activeElement === trigger &&
        anchor.bottom > bounds.top &&
        anchor.top < bounds.bottom
      )
        place();
      else evidence = null;
    }
    place();
    const resize = new ResizeObserver(place);
    resize.observe(viewport);
    resize.observe(trigger);
    viewport.addEventListener('scroll', onScroll);
    return {
      destroy() {
        if (evidence === key) evidence = null;
        resize.disconnect();
        viewport.removeEventListener('scroll', onScroll);
      },
    };
  }

  function showModels(start: string) {
    evidence = null;
    selectedCycle = start;
  }

  function dismissDisclosure(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || event.isComposing) return;
    if (evidence) {
      evidence = null;
      event.preventDefault();
      event.stopPropagation();
      return;
    }
    if (selectedCycle === null || !modelsPanel) return;
    if (modelsPanel.contains(document.activeElement)) {
      modelsPanel
        .closest('section')
        ?.querySelector<HTMLButtonElement>('.cycle-token-trigger')
        ?.focus();
    }
    selectedCycle = null;
    event.preventDefault();
    event.stopPropagation();
  }

  const dateTime = new Intl.DateTimeFormat(resolvedLanguage(), {
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  });

  function range(cycle: ResetCycleUsage) {
    const start = dateTime.format(Date.parse(cycle.startedAt));
    if (!cycle.endedAt) return `${start} – now`;
    return `${start} – ${dateTime.format(Date.parse(cycle.endedAt))}`;
  }

  function sourceTotals(cycle: ResetCycleUsage) {
    const clients = localOnly
      ? ['Antigravity App', 'Antigravity IDE', 'Antigravity CLI', 'pi']
      : ['Codex', 'Oh My Pi', 'pi'];
    const totals: Record<string, number | null> = {};
    for (const model of cycle.usage.modelBreakdown?.models ?? []) {
      for (const variant of model.variants ?? []) {
        const source = clients.find(
          (client) =>
            variant.model === client ||
            (model.model === 'Other' && variant.model.endsWith(` · ${client}`)),
        );
        if (!source) continue;
        if (!(source in totals)) totals[source] = null;
        if (isKnownCost(variant.costUsd)) totals[source] = (totals[source] ?? 0) + variant.costUsd;
      }
    }
    return Object.entries(totals).sort((left, right) => (right[1] ?? -1) - (left[1] ?? -1));
  }
</script>

<!-- A hover disclosure can be open while focus remains on the outer scroll region. -->
<svelte:window
  onkeydowncapture={dismissDisclosure}
  onpointerdowncapture={(event) => {
    if (
      evidence &&
      !(event.target instanceof Element && event.target.closest('.cycle-evidence-anchor'))
    )
      evidence = null;
  }}
/>

<div
  class="cycle-usage-detail"
  class:detail-card--native={native}
  style={native ? undefined : `top:${top}px;max-height:calc(100dvh - ${top + 8}px)`}
  role={credits && cycles.some((cycle) => cycle.usage.subscriptionEstimate) ? 'region' : 'tooltip'}
  tabindex="-1"
  aria-label={`${title} reset cycle history`}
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
  <h3>Actual reset cycles</h3>
  <CycleUsageChart {cycles} {localOnly} />
  <div class="cycle-usage-list">
    {#each cycles as cycle, index (cycle.startedAt)}
      {@const sources = sourceTotals(cycle)}
      {@const estimate = credits ? subscriptionDetail(cycle) : null}
      {@const localLimit = localOnly && !credits ? localCycleLimit(cycle.usage) : null}
      {@const observed = observedUsage(cycle.usage)}
      {#snippet amount(kind: 'used' | 'quota', text: string)}
        {@const key = `${cycle.startedAt}-${kind}`}
        {@const basisId = `${detailId}-basis-${key}`}
        {@const active = evidence === key}
        <div
          class="cycle-evidence-anchor"
          role="group"
          onmouseleave={(event) => {
            if (active && !event.currentTarget.contains(document.activeElement)) evidence = null;
          }}
        >
          <button
            type="button"
            class="cycle-amount"
            aria-controls={basisId}
            aria-expanded={active}
            aria-describedby={active ? basisId : undefined}
            onmouseenter={() => (evidence = key)}
            onmouseleave={(event) => {
              if (
                active &&
                event.currentTarget !== document.activeElement &&
                !(
                  event.relatedTarget instanceof Node &&
                  event.currentTarget.parentElement?.contains(event.relatedTarget)
                )
              )
                evidence = null;
            }}
            onfocus={() => (evidence = key)}
            onclick={() => (evidence = key)}
            onblur={() => {
              if (active) evidence = null;
            }}
          >
            {text}
          </button>
          {#if active}
            <div
              use:positionEvidence={key}
              class="cycle-evidence"
              id={basisId}
              role="tooltip"
              aria-label="Calculation basis"
            >
              <strong>Calculation basis</strong>
              {#if estimate}
                {#if estimate.cutoff != null}
                  <div class="subscription-row">
                    <span>Cutoff</span><span>{dateTime.format(estimate.cutoff)}</span>
                  </div>
                {/if}
                <div class="subscription-row">
                  <span>Local credits</span><span>{estimate.localCredits}</span>
                </div>
                {#if estimate.interval}
                  <div class="subscription-row">
                    <span>Interval start</span><span>
                      {dateTime.format(estimate.interval.startMs)}
                    </span>
                  </div>
                  <div class="subscription-row">
                    <span>Shared progress</span>
                    <span>
                      {formatObservedPercent(estimate.interval.startPercent)} → {estimate.shared}
                    </span>
                  </div>
                {/if}
                {#if estimate.external != null}
                  <div class="subscription-row">
                    <span>Suspected non-local usage</span><span>{estimate.external}</span>
                  </div>
                {/if}
                {#if estimate.formula}
                  <div class="subscription-row">
                    <span>
                      {estimate.historical || (estimate.reference && !estimate.interval)
                        ? 'Local credits ÷ shared usage'
                        : estimate.interval
                          ? 'Interval credits ÷ change'
                          : 'Local credits ÷ share'}
                    </span>
                    <span>{estimate.formula}</span>
                  </div>
                {/if}
                <span>{CREDIT_ANCHOR}</span>
                {#if estimate.historical}
                  {#if cycle.usage.subscriptionEstimate?.hiddenReason === 'conflict'}
                    <span>Quota readings conflict.</span>
                  {/if}
                  <span>
                    Usage on other devices has not been subtracted. Local records or credit prices
                    may be missing. This is not an official quota.
                  </span>
                {:else if estimate.reference}
                  <span>
                    {#if estimate.interval}
                      Based on local records since OMP observed 0%. Shared progress may include
                      other devices. Local records may be incomplete.
                    {:else}
                      Based on local records in this cycle. Shared progress may include other
                      devices. Local records may be incomplete. This is not an official quota.
                    {/if}
                  </span>
                {/if}
              {:else if localLimit != null && observed != null}
                <div class="subscription-row">
                  <span>Local API value ÷ cycle usage</span>
                  <span>
                    {costReading(cycle.usage.estimatedCostUsd, false, true)} ÷ {formatObservedPercent(
                      observed,
                    )}
                  </span>
                </div>
                {#if !cycle.usage.estimateComplete}
                  <span>Only priced requests are included. This is not an official quota.</span>
                {/if}
                <span>
                  Based on local requests. Other devices or account switches can skew the estimate.
                </span>
              {/if}
            </div>
          {/if}
        </div>
      {/snippet}
      <section
        class:cycle-current={!cycle.endedAt}
        class:cycle-subscription={estimate != null || localLimit != null}
      >
        <div class="cycle-heading">
          <strong>{range(cycle)}</strong>
          {#if !cycle.endedAt}<i>Current</i>{/if}
        </div>
        {#if estimate}
          {#if estimate.local != null}
            <div class="subscription-row">
              <span>Local plan equiv.</span>
              {@render amount('used', estimate.local)}
            </div>
          {/if}
          {#if estimate.shared != null}
            <div class="subscription-row">
              <span>Shared usage</span><strong>{estimate.shared}</strong>
            </div>
          {/if}
          {#if estimate.weekly != null}
            <div class="subscription-row">
              <span>
                {estimate.historical
                  ? cycle.usage.subscriptionEstimate?.pricingComplete
                    ? 'Weekly estimate (historical reference)'
                    : 'Weekly estimate (partial pricing)'
                  : estimate.reference
                    ? 'Weekly estimate (local records)'
                    : estimate.interval
                      ? 'Weekly estimate (interval)'
                      : 'Weekly estimate (0% start)'}
              </span>
              {@render amount('quota', `≈${estimate.weekly}`)}
            </div>
          {:else}
            <span class="subscription-reason">{estimate.reason}</span>
          {/if}
        {:else}
          {@const used = isKnownCost(cycle.usage.estimatedCostUsd)
            ? `${costReading(cycle.usage.estimatedCostUsd, credits, localOnly)}${cycle.usage.estimateComplete ? '' : ' partial'} used`
            : '— used'}
          <div class="cycle-values">
            {#if localLimit != null}
              {@render amount('used', used)}
              {#if cycle.usage.estimateComplete}
                {@render amount('quota', `~${costReading(localLimit, false, true)} quota`)}
              {/if}
            {:else}
              <span title={costTooltip(cycle.usage.estimatedCostUsd, credits)}>{used}</span>
              {#if !credits}
                <span>{localOnly ? 'Quota estimate unavailable' : 'quota unavailable'}</span>
              {/if}
            {/if}
          </div>
          {#if localLimit != null && !cycle.usage.estimateComplete}
            <div class="subscription-row">
              <span>Quota reference (partial pricing)</span>
              {@render amount('quota', `≈${costReading(localLimit, false, true)}`)}
            </div>
          {/if}
        {/if}
        <div class="cycle-meta">
          {#if estimate}
            <span>Token usage</span>
          {:else}
            <span>
              {observed == null
                ? localOnly
                  ? 'No quota reading this cycle.'
                  : 'Quota observation unavailable'
                : `${formatObservedPercent(observed)} observed`}
            </span>
          {/if}
          <button
            type="button"
            class="cycle-token-trigger"
            aria-label="Show cycle model usage"
            aria-expanded={selectedCycle === cycle.startedAt}
            aria-haspopup="dialog"
            aria-controls={`${detailId}-${index}`}
            title={estimate
              ? undefined
              : formatMetricValue(cycle.usage.tokens, 'count', 'full', 'tokens')}
            onmouseenter={() => showModels(cycle.startedAt)}
            onfocus={() => showModels(cycle.startedAt)}
            onclick={() => showModels(cycle.startedAt)}
          >
            {formatMetricValue(cycle.usage.tokens, 'count', estimate ? 'full' : 'row', 'tokens')}
          </button>
        </div>
        {#if selectedCycle === cycle.startedAt}
          <div
            bind:this={modelsPanel}
            id={`${detailId}-${index}`}
            class="cycle-model-detail"
            role="dialog"
            aria-modal="false"
            aria-label="Cycle model usage"
            tabindex="0"
          >
            {#if cycle.modelUsage == null}
              <p>Model usage is unknown for this cycle.</p>
            {:else if !cycle.modelUsage.length}
              <p>No model usage in this cycle.</p>
            {:else}
              <table>
                <thead>
                  <tr>
                    <th scope="col">Model</th>
                    <th scope="col">Token usage<span>Cycle token share</span></th>
                    <th scope="col">Consumption<span>Cycle cost share</span></th>
                    <th scope="col">Requests</th>
                  </tr>
                </thead>
                <tbody>
                  {#each [...cycle.modelUsage].sort((a, b) => b.totalTokens - a.totalTokens || a.model.localeCompare(b.model)) as model (model.model)}
                    {@const unavailableCostShare = costShareReason(cycle, model)}
                    <tr>
                      <th scope="row">{model.model}</th>
                      <td>
                        {formatMetricNumber(model.totalTokens, 'count', 'full')}
                        <span>
                          {cycle.usage.tokens > 0
                            ? shares.format(model.totalTokens / cycle.usage.tokens)
                            : '—'}
                        </span>
                      </td>
                      <td>
                        <span class="cycle-model-cost" title={costTooltip(model.costUsd, credits)}>
                          {costReading(model.costUsd, credits, true)}
                          {#if model.costUsd != null && model.costComplete !== true}
                            <small>partial</small>
                          {/if}
                        </span>
                        <span title={unavailableCostShare}>
                          {unavailableCostShare === undefined
                            ? shares.format(model.costUsd! / cycle.usage.estimatedCostUsd!)
                            : '—'}
                        </span>
                      </td>
                      <td class:cycle-model-unknown={model.requestCount == null}>
                        {model.requestCount == null
                          ? 'Unknown'
                          : formatMetricNumber(model.requestCount, 'count', 'full')}
                      </td>
                    </tr>
                  {/each}
                </tbody>
              </table>
            {/if}
            <p>Token shares use cycle tokens. Cost shares require complete cycle costs.</p>
          </div>
        {/if}
        {#if sources.length}
          <div class="cycle-sources">
            {#if estimate}<span>Clients</span>{/if}
            {#each sources as source (source[0])}
              <span title={costTooltip(source[1], credits)}>
                {source[0]}
                {source[1] === null ? '—' : costReading(source[1], credits)}{source[1] !== null &&
                !cycle.usage.estimateComplete
                  ? ' partial'
                  : ''}
              </span>
            {/each}
          </div>
        {/if}
      </section>
    {/each}
  </div>
  {#if !localOnly || credits}
    <p>Server-observed windows; reset cause is not inferred.</p>
  {/if}
</div>

<style>
  :global {
    .cycle-usage-detail {
      position: relative;
      box-sizing: border-box;
      padding: 14px;
      border: 1px solid var(--separator);
      border-radius: 12px;
      color: var(--text);
      background: color-mix(in srgb, var(--tray) 97%, transparent);
      box-shadow: 0 12px 36px rgba(0, 0, 0, 0.28);
      animation: cycle-detail-in 120ms ease-out both;
    }

    .cycle-usage-detail:not(.detail-card--native) {
      position: fixed;
      right: 8px;
      z-index: 100;
      width: min(360px, calc(100vw - 16px));
      max-height: calc(100vh - 16px);
      overflow-y: auto;
    }

    .cycle-usage-detail h3 {
      margin: 0 0 7px;
      font-size: 13px;
      font-weight: 650;
      line-height: 17px;
    }

    .cycle-usage-list {
      display: grid;
    }

    .cycle-usage-list section {
      display: grid;
      gap: 3px;
      padding: 8px 0;
      border-top: 1px solid var(--separator);
    }

    .cycle-usage-list section:first-child {
      border-top: 0;
    }

    .cycle-heading,
    .cycle-values,
    .cycle-meta {
      display: flex;
      align-items: baseline;
      justify-content: space-between;
      gap: 8px;
      font-size: 10px;
      line-height: 14px;
    }

    .cycle-heading strong {
      font-size: 11px;
      font-weight: 650;
      font-variant-numeric: tabular-nums;
    }

    .cycle-heading i {
      padding: 1px 5px;
      border-radius: 999px;
      color: var(--meter-fill);
      background: color-mix(in srgb, var(--meter-fill) 13%, transparent);
      font-style: normal;
      font-size: 9px;
      line-height: 12px;
    }

    .cycle-values {
      flex-wrap: wrap;
    }

    .cycle-values > span:first-child {
      font-weight: 650;
    }

    .cycle-values > span,
    .cycle-meta span {
      font-variant-numeric: tabular-nums;
      white-space: nowrap;
    }

    .cycle-usage-list .cycle-subscription {
      min-width: 0;
      gap: 4px;
      font-size: 11px;
      font-variant-numeric: tabular-nums;
      line-height: 15px;
      overflow-wrap: anywhere;
    }

    .subscription-row,
    .cycle-subscription .cycle-meta {
      display: flex;
      flex-wrap: wrap;
      align-items: baseline;
      justify-content: space-between;
      gap: 1px 8px;
    }

    .subscription-row > :last-child,
    .cycle-subscription .cycle-token-trigger {
      margin-left: auto;
      text-align: right;
    }

    .cycle-subscription .cycle-values,
    .cycle-subscription .cycle-meta,
    .cycle-subscription .cycle-sources {
      font: inherit;
    }

    .cycle-subscription .cycle-meta span {
      white-space: normal;
    }

    .subscription-reason,
    .cycle-evidence {
      color: var(--secondary);
    }

    .cycle-amount {
      padding: 0;
      border: none;
      border-radius: 3px;
      color: var(--text);
      background: none;
      font: inherit;
      font-weight: 650;
      font-variant-numeric: tabular-nums;
      cursor: help;
    }

    .cycle-amount:hover {
      background: var(--button-hover);
    }

    .cycle-amount:focus-visible {
      outline: 2px solid var(--meter-fill);
      outline-offset: 1px;
    }

    .cycle-evidence {
      position: absolute;
      inset-inline: 8px;
      z-index: 2;
      box-sizing: border-box;
      display: grid;
      gap: 3px;
      padding: 9px 11px;
      overflow-y: auto;
      border: 1px solid var(--separator);
      border-radius: 8px;
      background: var(--tray);
      box-shadow: 0 4px 16px rgba(0, 0, 0, 0.2);
      text-align: left;
    }

    .cycle-evidence > strong {
      color: var(--text);
    }

    .cycle-meta {
      color: var(--secondary);
    }

    .cycle-token-trigger {
      padding: 0;
      border: 0;
      border-radius: 3px;
      color: inherit;
      background: none;
      font: inherit;
      font-variant-numeric: tabular-nums;
      cursor: default;
      white-space: nowrap;
    }

    .cycle-token-trigger:hover,
    .cycle-token-trigger:focus-visible {
      outline: 2px solid var(--button-hover);
      background: var(--button-hover);
    }

    .cycle-model-detail {
      max-height: min(260px, 50dvh);
      margin-top: 5px;
      overflow: auto;
      overscroll-behavior: contain;
      border-top: 1px solid var(--separator);
      font-size: 10px;
      line-height: 14px;
    }

    .cycle-usage-detail.detail-card--native .cycle-model-detail {
      max-height: 260px;
    }

    .cycle-model-detail:focus-visible {
      outline: 2px solid var(--meter-fill);
      outline-offset: 1px;
    }

    .cycle-model-detail table {
      width: 100%;
      table-layout: fixed;
      border-collapse: collapse;
      font-variant-numeric: tabular-nums;
    }

    .cycle-model-detail th,
    .cycle-model-detail td {
      box-sizing: border-box;
      padding: 5px 3px;
      border-bottom: 1px solid var(--separator);
      text-align: right;
      vertical-align: top;
    }

    .cycle-model-detail thead {
      position: sticky;
      top: 0;
      background: var(--tray);
    }

    .cycle-model-detail th:first-child {
      width: 24%;
      overflow-wrap: anywhere;
      text-align: left;
      font-weight: 550;
    }

    .cycle-model-detail th:nth-child(2) {
      width: 30%;
    }

    .cycle-model-detail th:nth-child(3) {
      width: 31%;
    }

    .cycle-model-detail th:last-child {
      width: 15%;
      overflow-wrap: anywhere;
    }

    .cycle-model-detail td {
      white-space: nowrap;
    }

    .cycle-model-detail td.cycle-model-unknown {
      white-space: normal;
      overflow-wrap: anywhere;
    }

    .cycle-model-detail th > span,
    .cycle-model-detail td > span:not(.cycle-model-cost) {
      display: block;
      color: var(--secondary);
      font-size: 9px;
      font-weight: 400;
    }

    .cycle-model-detail small {
      display: block;
      color: var(--secondary);
      font-size: 9px;
    }

    .cycle-model-detail p {
      margin: 6px;
      color: var(--secondary);
      font-size: 9px;
      line-height: 13px;
    }

    .cycle-sources {
      display: flex;
      flex-wrap: wrap;
      gap: 4px 8px;
      color: var(--secondary);
      font-size: 9px;
      line-height: 12px;
    }

    .cycle-usage-detail > p {
      margin: 7px 0 0;
      color: var(--secondary);
      font-size: 9px;
      line-height: 12px;
      text-align: center;
    }

    @keyframes cycle-detail-in {
      from {
        opacity: 0;
        transform: translateY(-2px) scale(0.98);
      }
      to {
        opacity: 1;
        transform: translateY(0) scale(1);
      }
    }
  }
</style>
