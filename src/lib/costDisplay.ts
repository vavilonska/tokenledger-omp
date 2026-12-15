import { formatMetricNumber, formatMetricValue, formatObservedPercent } from './metricFormat';
import type { SubscriptionEstimate, UsageHistory, UsagePeriod } from './types';

export const CREDITS_PER_USD = 25;
export const CREDIT_ANCHOR = '2,500 credits = $100';

export function costReading(usd: number | null | undefined, credits = false, full = false) {
  if (usd == null) return '—';
  if (!credits) return formatMetricNumber(usd, 'dollars', full ? 'full' : 'row');
  return creditReading(usd * CREDITS_PER_USD, full);
}

function creditReading(value: number, full: boolean) {
  const number =
    full || Math.abs(value) < 1000
      ? value.toLocaleString('en-US', { maximumFractionDigits: 2 })
      : formatMetricNumber(value, 'count', 'row');
  return `${number} cr`;
}

export function costTooltip(usd: number | null | undefined, credits = false, perMillion = false) {
  if (usd == null) return credits ? 'Credit estimate unavailable' : undefined;
  const unit = perMillion ? '/MTok' : '';
  return credits
    ? `${costReading(usd, true, true)}${unit} ≈ ${formatMetricNumber(usd, 'dollars', 'full')} USD${unit} · Subscription equivalent · ${CREDIT_ANCHOR}`
    : `${formatMetricNumber(usd, 'dollars', 'full')}${unit} · API list price estimate`;
}

export function creditHistory(history: UsageHistory): UsageHistory {
  return (
    history.creditUsage ?? {
      today: null,
      yesterday: null,
      last30Days: null,
      daily: [],
      unknownModels: [],
    }
  );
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
  if (periodId === 'weeklyCycle' && period?.subscriptionEstimate && !credits)
    return 'Weekly plan equiv.';
  if (credits && periodId === 'sessionCycle') return '5h Credits';
  if (credits && periodId === 'weeklyCycle') return 'Weekly Credits';
  return label;
}

export function observedUsage(period: UsagePeriod) {
  return period.subscriptionEstimate
    ? period.subscriptionEstimate.sharedUsedPercent
    : period.quotaUsedPercent;
}

// Never reconstruct a withheld quota, or use the legacy API-derived limit as a plan value.
function weeklyQuota(estimate: SubscriptionEstimate) {
  const {
    localCredits: c,
    sharedUsedPercent: p,
    suspectedExternalPp: e,
    denominatorPercent: d,
    weeklyCredits: q,
  } = estimate;
  if (
    estimate.hiddenReason !== null ||
    !estimate.pricingComplete ||
    !estimate.coverageComplete ||
    c == null ||
    !(c > 0) ||
    p == null ||
    !(p <= 100) ||
    e == null ||
    !(e >= 0) ||
    d == null ||
    !(d >= 5 && d <= p) ||
    Math.abs(p - e - d) > 1e-9 ||
    q == null ||
    !(q > 0) ||
    !Number.isFinite(q) ||
    Math.abs((q * d) / 100 - c) > c * 1e-9
  )
    return null;
  return q;
}

const reasons: Record<string, string> = {
  incompletePricing: 'Credit pricing is incomplete.',
  incompleteCoverage: 'Local activity coverage is incomplete.',
  coldStart: 'Not enough observations since the reset.',
  mixed: 'Local and shared usage changes overlap.',
  conflict: 'Quota observations conflict.',
  pending: 'Waiting for the next quota observation.',
  lowDenominator: 'The estimation denominator is below 5%.',
  noUsage: 'No positive local credit usage.',
  shadow: 'Unconfirmed change in shared usage.',
  exhaustionBoundary: 'The exhaustion cutoff is uncertain.',
};

function percent(value: number | null) {
  return value == null ? 'Unknown' : formatObservedPercent(value);
}

export function subscriptionFacts(estimate: SubscriptionEstimate) {
  const external = estimate.suspectedExternalPp;
  const facts = [
    `Shared usage: ${percent(estimate.sharedUsedPercent)}`,
    `Suspected non-local usage: ${external == null ? 'Unknown' : `${Number(external.toPrecision(6))} pp`}`,
    `Estimation denominator: ${percent(estimate.denominatorPercent)}`,
  ];
  if (weeklyQuota(estimate) == null) {
    const reason =
      estimate.hiddenReason ??
      (!estimate.pricingComplete
        ? 'incompletePricing'
        : !estimate.coverageComplete
          ? 'incompleteCoverage'
          : '');
    facts.push(`Quota hidden: ${reasons[reason] ?? 'Insufficient evidence.'}`);
  }
  facts.push(`Cutoff: ${new Date(estimate.cutoffMs).toISOString()}`);
  return facts;
}

export function subscriptionReading(
  estimate: SubscriptionEstimate,
  credits: boolean,
  detail = false,
) {
  const amount = (value: number) => {
    const full = detail || value < 10_000;
    return credits ? creditReading(value, full) : costReading(value / CREDITS_PER_USD, false, full);
  };
  const local = estimate.localCredits;
  const used =
    local == null ? '—' : `${amount(local)}${estimate.pricingComplete ? '' : ' partial'}`;
  const quota = weeklyQuota(estimate);
  if (detail) {
    return quota == null ? `${used} local` : `~${amount(quota)} quota · ${used} local`;
  }
  return quota == null
    ? `${used} · ${percent(estimate.sharedUsedPercent)} shared`
    : `~${amount(quota)} quota · ${used}`;
}

export function usageReading(
  period: UsagePeriod | null,
  credits: boolean,
  allowLegacyQuota = false,
) {
  if (!period) return credits ? 'Credit estimate unavailable' : 'No data';
  if (period.subscriptionEstimate) return subscriptionReading(period.subscriptionEstimate, credits);
  const tokens = formatMetricValue(period.tokens, 'count', 'row', 'tokens');
  if (period.estimatedCostUsd === null) return tokens;
  const used = costReading(period.estimatedCostUsd, credits);
  if (allowLegacyQuota && period.estimateComplete && period.estimatedLimitUsd != null) {
    return `~${costReading(period.estimatedLimitUsd, credits)} quota · ${used}`;
  }
  return `${used}${period.estimateComplete ? '' : ' partial'} · ${tokens}`;
}

export function apiSubtotal(period: UsagePeriod) {
  const partial = !period.estimateComplete && period.estimatedCostUsd != null;
  return `API subtotal at cutoff: ${costReading(period.estimatedCostUsd, false, true)}${partial ? ' partial' : ''}`;
}

export function subscriptionTooltip(period: UsagePeriod, credits: boolean) {
  const estimate = period.subscriptionEstimate;
  if (!estimate) return undefined;
  return [
    credits ? 'Weekly Credits' : 'Subscription equivalent',
    subscriptionReading(estimate, credits, true),
    credits ? `Subscription equivalent · ${subscriptionReading(estimate, false, true)}` : undefined,
    CREDIT_ANCHOR,
    ...subscriptionFacts(estimate),
    credits ? undefined : apiSubtotal(period),
    formatMetricValue(period.tokens, 'count', 'full', 'tokens'),
  ]
    .filter(Boolean)
    .join('\n');
}
