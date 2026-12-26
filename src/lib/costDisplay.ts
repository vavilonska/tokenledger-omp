import { formatMetricNumber, formatMetricValue, formatObservedPercent } from './metricFormat';
import { isKnownCost } from './metrics';
import type { ResetCycleUsage, SubscriptionEstimate, UsageHistory, UsagePeriod } from './types';

export const CREDITS_PER_USD = 25;
export const CREDIT_ANCHOR = '2,500 credits = $100';

export function costReading(usd: number | null | undefined, credits = false, full = false) {
  if (usd == null || (credits && !isKnownCost(usd))) return '—';
  return formatMetricNumber(usd, 'dollars', full ? 'full' : 'row');
}

function creditReading(value: number) {
  return `${value.toLocaleString('en-US', { maximumFractionDigits: 2 })} cr`;
}

export function costTooltip(usd: number | null | undefined, credits = false, perMillion = false) {
  const amount = costReading(usd, credits, true);
  if (amount === '—') return credits ? 'Subscription estimate unavailable' : undefined;
  const source = credits ? `Subscription equivalent · ${CREDIT_ANCHOR}` : 'API list price estimate';
  return `${amount}${perMillion ? '/MTok' : ''} · ${source}`;
}

// Older snapshots include a PAYG or API label after the client list.
export function subscriptionSourceNote(note: string) {
  if (note.endsWith(' · Subscription usage equivalent')) return note;
  const logs = note.split(' · ', 1)[0];
  return logs.endsWith(' logs') ? `${logs} · Subscription equivalent` : 'Subscription equivalent';
}

// Legacy histories can attest to activity, not to subscription prices. Strip
// prices at every level so drilling down cannot reintroduce an API subtotal.
function unpricedPeriod(period?: UsagePeriod | null): UsagePeriod | null {
  if (!period) return null;
  return {
    tokens: period.tokens,
    quotaUsedPercent: observedUsage(period),
    estimatedCostUsd: null,
    costEstimated: true,
    estimateComplete: false,
    modelBreakdown: period.modelBreakdown && {
      sourceNote: subscriptionSourceNote(period.modelBreakdown.sourceNote),
      models: period.modelBreakdown.models.map((model) => ({
        ...model,
        costUsd: null,
        variants: model.variants?.map((variant) => ({ ...variant, costUsd: null })),
      })),
    },
  };
}

function fillMissing<T>(
  priced: T[],
  raw: T[] | undefined,
  key: keyof T,
  unpriced: (entry: T) => T,
) {
  if (!raw?.length) return priced;
  if (raw.length === priced.length && raw.every((entry, i) => entry[key] === priced[i][key]))
    return priced;
  const existing = new Set(priced.map((entry) => entry[key]));
  const missing = raw.filter((entry) => !existing.has(entry[key]));
  return missing.length ? priced.concat(missing.map(unpriced)) : priced;
}

export function creditHistory(history: UsageHistory): UsageHistory {
  const priced = history.creditUsage;
  const daily = fillMissing(priced?.daily ?? [], history.daily, 'date', (day) => ({
    ...day,
    estimatedCostUsd: null,
    estimateComplete: false,
  }));
  const weeklyCycles = fillMissing(
    priced?.weeklyCycles ?? [],
    history.weeklyCycles,
    'startedAt',
    (cycle) => ({
      ...cycle,
      usage: unpricedPeriod(cycle.usage)!,
      modelUsage: cycle.modelUsage?.map((model) => ({
        ...model,
        costUsd: null,
        costComplete: false,
      })),
    }),
  );
  if (
    priced &&
    daily === priced.daily &&
    (!weeklyCycles.length || weeklyCycles === priced.weeklyCycles) &&
    (priced.today || !history.today) &&
    (priced.yesterday || !history.yesterday) &&
    (priced.last30Days || !history.last30Days) &&
    (priced.sessionCycle || !history.sessionCycle) &&
    (priced.weeklyCycle || !history.weeklyCycle)
  )
    return priced;
  return {
    today: priced?.today ?? unpricedPeriod(history.today),
    yesterday: priced?.yesterday ?? unpricedPeriod(history.yesterday),
    last30Days: priced?.last30Days ?? unpricedPeriod(history.last30Days),
    sessionCycle: priced?.sessionCycle ?? unpricedPeriod(history.sessionCycle),
    weeklyCycle: priced?.weeklyCycle ?? unpricedPeriod(history.weeklyCycle),
    daily,
    weeklyCycles,
    unknownModels: priced?.unknownModels ?? [],
  };
}

export function usagePeriod(history: UsageHistory, periodId: string): UsagePeriod | null {
  switch (periodId) {
    case 'today':
      return history.today;
    case 'yesterday':
      return history.yesterday;
    case 'last30Days':
      return history.last30Days;
    case 'sessionCycle':
      return history.sessionCycle ?? null;
    case 'weeklyCycle':
      return history.weeklyCycle ?? null;
    default:
      return null;
  }
}

export function usagePeriodLabel(
  label: string,
  periodId: string,
  credits = false,
  period?: UsagePeriod | null,
) {
  if (credits && periodId === 'sessionCycle') return '5h plan equiv.';
  if (periodId === 'weeklyCycle' && (credits || period?.subscriptionEstimate))
    return 'Weekly plan equiv.';
  return label;
}

function validPercent(value: number | null | undefined): value is number {
  return value != null && Number.isFinite(value) && value >= 0 && value <= 100;
}

export function observedUsage(period: UsagePeriod) {
  const value = period.subscriptionEstimate
    ? period.subscriptionEstimate.sharedUsedPercent
    : period.quotaUsedPercent;
  return validPercent(value) ? value : null;
}

// Validate a supplied limit; a subtotal and progress alone do not authorize one.
function verifiedLimit(
  limit: number | null | undefined,
  subtotal: number | null,
  percent: number | null | undefined,
): number | null {
  if (
    !isKnownCost(limit) ||
    limit <= 0 ||
    !isKnownCost(subtotal) ||
    subtotal <= 0 ||
    !validPercent(percent) ||
    percent <= 0
  )
    return null;
  return Math.abs(limit * (percent / 100) - subtotal) <= subtotal * 1e-9 ? limit : null;
}

export function localQuotaReference(period: UsagePeriod): number | null {
  if (period.estimateComplete !== false || period.subscriptionEstimate) return null;
  return verifiedLimit(period.referenceLimitUsd, period.estimatedCostUsd, period.quotaUsedPercent);
}

export function localCycleLimit(period: UsagePeriod): number | null {
  if (!period.estimateComplete) return localQuotaReference(period);
  if (period.subscriptionEstimate) return null;
  return verifiedLimit(period.estimatedLimitUsd, period.estimatedCostUsd, period.quotaUsedPercent);
}

function subscriptionAmount(value: number, full: boolean) {
  return costReading(value / CREDITS_PER_USD, true, full);
}

function localSubtotal(estimate: SubscriptionEstimate, detail = false) {
  const local = estimate.localCredits;
  if (!isKnownCost(local)) return null;
  const amount = subscriptionAmount(local, detail);
  return estimate.pricingComplete === true ? amount : `${amount} partial`;
}

function validCutoff(cutoffMs: number, cycle: ResetCycleUsage) {
  return (
    Number.isSafeInteger(cutoffMs) &&
    cutoffMs > Date.parse(cycle.startedAt) &&
    cutoffMs <= Date.parse(cycle.scheduledResetAt) &&
    (cycle.endedAt == null || cutoffMs <= Date.parse(cycle.endedAt))
  );
}

// Verify the supplied projection against its own basis. Never infer a withheld quota
// from the subtotal, the shared progress or a legacy API-derived limit.
function weeklyQuota(estimate: SubscriptionEstimate, cycle: ResetCycleUsage) {
  const { localCredits, sharedUsedPercent: shared, weeklyCredits, interval, cutoffMs } = estimate;
  const reference = estimate.reference === true;
  if (
    estimate.hiddenReason !== null ||
    (estimate.reference !== undefined && typeof estimate.reference !== 'boolean') ||
    ((reference || interval == null) && estimate.pricingComplete !== true) ||
    (reference ? estimate.coverageComplete !== false : estimate.coverageComplete !== true) ||
    !validCutoff(cutoffMs, cycle) ||
    !isKnownCost(localCredits) ||
    localCredits <= 0 ||
    !validPercent(shared) ||
    !isKnownCost(weeklyCredits) ||
    weeklyCredits <= 0
  )
    return null;

  let usage = localCredits;
  let share: number;
  const { suspectedExternalPp: external, denominatorPercent: denominator } = estimate;
  if (interval != null) {
    const { startMs, startPercent } = interval;
    if (
      external !== null ||
      denominator !== null ||
      !Number.isSafeInteger(startMs) ||
      !(startMs >= Date.parse(cycle.startedAt) && startMs < cutoffMs) ||
      !validPercent(startPercent) ||
      (reference ? startPercent !== 0 : startPercent === 0) ||
      !Number.isFinite(interval.localCredits) ||
      interval.localCredits <= 0 ||
      interval.localCredits > localCredits * (1 + 1e-9)
    )
      return null;
    usage = interval.localCredits;
    share = shared - startPercent;
  } else if (reference) {
    if (external !== null || denominator !== null) return null;
    share = shared;
  } else {
    if (
      !validPercent(external) ||
      !validPercent(denominator) ||
      denominator > shared ||
      Math.abs(shared - external - denominator) > 1e-9
    )
      return null;
    share = denominator;
  }
  if (share < 5 || Math.abs((weeklyCredits * share) / 100 - usage) > usage * 1e-9) return null;
  return {
    weeklyUsd: weeklyCredits / CREDITS_PER_USD,
    usage,
    share,
    interval,
    external,
    reference,
    historical: false,
  };
}

function historicalQuota(estimate: SubscriptionEstimate, cycle: ResetCycleUsage) {
  const { localCredits, sharedUsedPercent, cutoffMs } = estimate;
  if (
    (cycle.endedAt == null && estimate.pricingComplete !== false) ||
    cycle.usage.referenceLimitUsd == null ||
    estimate.weeklyCredits != null ||
    estimate.interval != null ||
    estimate.reference ||
    !validCutoff(cutoffMs, cycle) ||
    !isKnownCost(localCredits) ||
    sharedUsedPercent == null
  )
    return null;
  const weeklyUsd = verifiedLimit(
    cycle.usage.referenceLimitUsd,
    localCredits / CREDITS_PER_USD,
    sharedUsedPercent,
  );
  if (weeklyUsd == null) return null;
  return {
    weeklyUsd,
    usage: localCredits,
    share: sharedUsedPercent,
    interval: null,
    external: null,
    reference: false,
    historical: true,
  };
}

const reasons: Record<string, string> = {
  incompletePricing: 'Missing credit prices prevent a weekly estimate.',
  incompleteCoverage: 'Gaps in local activity prevent a weekly estimate.',
  coldStart: 'No 0% start and not enough reliable data yet for an interval estimate.',
  mixed: 'Local and other activity overlap, so the weekly quota cannot be estimated.',
  conflict: 'Conflicting quota readings prevent a weekly estimate.',
  pending: 'Waiting for the next quota reading to estimate the week.',
  lowDenominator: 'Less than 5% of usage can be attributed to this device.',
  noUsage: 'No local credit usage to estimate the week.',
  shadow: 'An unconfirmed jump in shared usage prevents a weekly estimate.',
  exhaustionBoundary: 'The time the quota ran out is too uncertain for a weekly estimate.',
};

function unavailableReason(estimate: SubscriptionEstimate) {
  const { localCredits, sharedUsedPercent } = estimate;
  if (
    estimate.hiddenReason === 'incompleteCoverage' &&
    estimate.pricingComplete === true &&
    isKnownCost(localCredits) &&
    localCredits > 0 &&
    validPercent(sharedUsedPercent) &&
    sharedUsedPercent > 0 &&
    sharedUsedPercent < 5
  ) {
    return 'Shared usage is below the 5% threshold for a weekly estimate. Local activity records also have gaps.';
  }
  const reason =
    estimate.hiddenReason ??
    (!estimate.pricingComplete
      ? 'incompletePricing'
      : !estimate.coverageComplete
        ? 'incompleteCoverage'
        : '');
  return reasons[reason] ?? 'Not enough reliable data for a weekly estimate.';
}

export function subscriptionDetail(cycle: ResetCycleUsage) {
  const estimate = cycle.usage.subscriptionEstimate;
  if (!estimate) return null;
  const quota = weeklyQuota(estimate, cycle) ?? historicalQuota(estimate, cycle);
  const shared = observedUsage(cycle.usage);
  const { cutoffMs } = estimate;
  return {
    local: localSubtotal(estimate, true),
    localCredits: isKnownCost(estimate.localCredits)
      ? `${creditReading(estimate.localCredits)}${estimate.pricingComplete === true ? '' : ' partial'}`
      : null,
    shared: shared == null ? null : formatObservedPercent(shared),
    cutoff:
      Number.isSafeInteger(cutoffMs) && Number.isFinite(new Date(cutoffMs).getTime())
        ? cutoffMs
        : null,
    weekly: quota ? costReading(quota.weeklyUsd, true, true) : null,
    historical: quota?.historical ?? false,
    reference: quota?.reference ?? false,
    reason: quota
      ? null
      : cycle.endedAt && shared == null
        ? 'No quota reading this cycle.'
        : unavailableReason(estimate),
    interval: quota?.interval,
    external: quota?.external == null ? null : `${Number(quota.external.toPrecision(6))} pp`,
    formula: quota ? `${creditReading(quota.usage)} ÷ ${formatObservedPercent(quota.share)}` : null,
  };
}

export function usageReading(
  period: UsagePeriod | null,
  credits: boolean,
  allowLegacyQuota = false,
) {
  if (!period) return 'No data';
  if (period.subscriptionEstimate) {
    const local = localSubtotal(period.subscriptionEstimate);
    const shared = observedUsage(period);
    const used = local == null ? null : `${local} local`;
    if (shared == null) return used ?? formatMetricValue(period.tokens, 'count', 'row', 'tokens');
    const progress = `${formatObservedPercent(shared)} shared`;
    return used ? `${used} · ${progress}` : progress;
  }
  const tokens = formatMetricValue(period.tokens, 'count', 'row', 'tokens');
  if (period.estimatedCostUsd == null) return tokens;
  const used = costReading(period.estimatedCostUsd, credits);
  if (used === '—') return tokens;
  if (!credits && allowLegacyQuota && period.estimateComplete && period.estimatedLimitUsd != null) {
    return `~${costReading(period.estimatedLimitUsd, credits)} quota · ${used}`;
  }
  return `${used}${period.estimateComplete ? '' : ' partial'} · ${tokens}`;
}
