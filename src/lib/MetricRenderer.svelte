<script lang="ts">
  import { usageSourceNote, type ProviderCatalogIndex } from './metrics';
  import { creditHistory, usagePeriod, usagePeriodLabel } from './costDisplay';
  import { supportsCodexCredits } from './providerIconPaths';
  import QuotaHistoryTrigger from './QuotaHistoryTrigger.svelte';
  import QuotaMetric from './QuotaMetric.svelte';
  import StatusMetric from './StatusMetric.svelte';
  import UsageMetric from './UsageMetric.svelte';
  import UsageTrend from './UsageTrend.svelte';
  import ValueMetric from './ValueMetric.svelte';
  import type { AppSettings, MetricLayout, ProviderSnapshot, WeeklyQuotaCycle } from './types';

  interface Props {
    layout: MetricLayout;
    snapshot: ProviderSnapshot;
    weeklyQuotaHistory?: WeeklyQuotaCycle[];
    resetCreditGeneration?: number;
    settings: AppSettings;
    now: number;
    catalog: ProviderCatalogIndex;
    onSettingsChange: (settings: AppSettings) => void;
  }
  let {
    layout,
    snapshot,
    weeklyQuotaHistory,
    resetCreditGeneration,
    settings,
    now,
    catalog,
    onSettingsChange,
  }: Props = $props();
  const codex = $derived(supportsCodexCredits(snapshot.providerId));
  const credits = $derived(codex && settings.costDisplay === 'codexCredits');
  const usage = $derived(credits ? creditHistory(snapshot.usage) : snapshot.usage);
  const definition = $derived(catalog.metric(layout.id));
  const quota = $derived(catalog.currentQuota(snapshot, definition, now));
  const quotaHistory = $derived.by(() => {
    const source = definition?.source;
    if (source?.kind !== 'quota' && source?.kind !== 'quotaOrValue') return undefined;
    return weeklyQuotaHistory?.filter((entry) => entry.quotaId === source.sourceId);
  });
  const isSessionWindow = $derived(
    (definition?.source.kind === 'quota' || definition?.source.kind === 'quotaOrValue') &&
      definition.source.sessionWindow,
  );
  const windowExpired = $derived(
    definition?.source.kind === 'usage' &&
      catalog.usageWindowExpired(snapshot, definition.source.period, now),
  );
  const period = $derived.by(() => {
    if (definition?.source.kind !== 'usage' || windowExpired) return null;
    return usagePeriod(usage, definition.source.period);
  });
  const usageLabel = $derived(
    definition?.source.kind === 'usage'
      ? usagePeriodLabel(definition.label, definition.source.period, credits, period)
      : (definition?.label ?? ''),
  );
  const cycles = $derived.by(() => {
    if (definition?.source.kind !== 'usage' || definition.source.period !== 'weeklyCycle')
      return [];
    const windows = usage.weeklyCycles ?? [];
    return windowExpired ? windows.filter((cycle) => cycle.endedAt != null) : windows;
  });
  const localOnly = $derived(
    usage.observedResetWindows != null &&
      definition?.source.kind === 'usage' &&
      (definition.source.period === 'sessionCycle' || definition.source.period === 'weeklyCycle'),
  );
  const emptyCycleNote = $derived.by(() => {
    if (!localOnly || period || definition?.source.kind !== 'usage') return undefined;
    const anchors = usage.observedResetWindows;
    const observed =
      definition.source.period === 'sessionCycle' ? anchors?.session : anchors?.weekly;
    return observed && !windowExpired
      ? 'No local usage was observed in this window.'
      : 'An observed reset time is required for this window.';
  });
  const valueMetric = $derived.by(() => {
    const source = definition?.source;
    if (source?.kind !== 'value' && source?.kind !== 'quotaOrValue') return null;
    return snapshot.valueMetrics.find((item) => item.id === source.sourceId) ?? null;
  });
  const statusMetric = $derived.by(() => {
    const source = definition?.source;
    if (source?.kind !== 'status') return null;
    return snapshot.statusMetrics.find((item) => item.id === source.sourceId) ?? null;
  });
  const resolvedUsageSourceNote = $derived(usageSourceNote(catalog, snapshot, usage));
</script>

{#if (definition?.source.kind === 'quota' || definition?.source.kind === 'quotaOrValue') && quota}
  <QuotaMetric
    {quota}
    {now}
    usageDisplay={settings.usageDisplay}
    resetDisplay={settings.resetDisplay}
    timeFormat={settings.timeFormat}
    alwaysShowPacing={settings.alwaysShowPacing}
    {isSessionWindow}
    onToggleUsage={() =>
      onSettingsChange({
        ...settings,
        usageDisplay: settings.usageDisplay === 'used' ? 'left' : 'used',
      })}
    onToggleReset={() =>
      onSettingsChange({
        ...settings,
        resetDisplay: settings.resetDisplay === 'countdown' ? 'exact' : 'countdown',
      })}
  />
{:else if definition?.source.kind === 'value' || (definition?.source.kind === 'quotaOrValue' && valueMetric)}
  <ValueMetric
    label={definition.label}
    metric={valueMetric}
    resetCreditGeneration={valueMetric?.id === 'rateLimitResets'
      ? resetCreditGeneration
      : undefined}
    {now}
    resetDisplay={settings.resetDisplay}
    timeFormat={settings.timeFormat}
  />
{:else if definition?.source.kind === 'quota' || definition?.source.kind === 'quotaOrValue'}
  <section class="metric metric--no-data" aria-label={`${definition.label} quota`}>
    <div class="metric__heading"><h2>{definition.label}</h2></div>
    <div class="meter-shell">
      <div
        class="meter"
        role="progressbar"
        aria-label={`${definition.label} used`}
        aria-valuemin="0"
        aria-valuemax="100"
      ></div>
    </div>
    <div class="metric__reading"><span>No data</span><span>Reset unavailable</span></div>
  </section>
{:else if definition?.source.kind === 'trend'}
  <UsageTrend daily={usage.daily} sourceNote={resolvedUsageSourceNote} />
{:else if definition?.source.kind === 'status'}
  <StatusMetric label={definition.label} metric={statusMetric} />
{:else if definition?.source.kind === 'usage'}
  <UsageMetric
    label={usageLabel}
    {period}
    {cycles}
    {credits}
    allowLegacyQuota={!codex || definition.source.period === 'sessionCycle'}
    {localOnly}
    {emptyCycleNote}
  />
{/if}

{#if definition && quotaHistory?.length}
  <QuotaHistoryTrigger
    label={definition.label}
    entries={quotaHistory}
    timeFormat={settings.timeFormat}
  />
{/if}
