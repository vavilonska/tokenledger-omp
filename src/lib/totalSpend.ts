import { creditHistory } from './costDisplay';
import { isKnownCost } from './metrics';
import { supportsCodexCredits } from './providerIconPaths';
import type { AppSettings, UsageHistory, UsagePeriod } from './types';

export interface SpendProvider {
  id: string;
  usage: UsageHistory;
}

export interface SpendSlice {
  id: string;
  value: number;
  period: UsagePeriod;
}

export interface SpendProjection {
  slices: SpendSlice[];
  centerValue: number | null;
  totalTokens: number;
  costEstimated: boolean;
  estimateComplete: boolean;
}

function valueFor(period: UsagePeriod, metric: AppSettings['totalSpendMetric']): number | null {
  if (metric === 'tokens') return period.tokens > 0 ? period.tokens : null;
  const cost = period.estimatedCostUsd;
  if (!isKnownCost(cost)) return null;
  if (metric === 'costPerMillion') {
    return period.estimateComplete && period.tokens > 0 ? (cost / period.tokens) * 1_000_000 : null;
  }
  return cost;
}

export function projectSpend(
  providers: SpendProvider[],
  periodSelection: AppSettings['totalSpendPeriod'],
  metric: AppSettings['totalSpendMetric'],
): SpendProjection {
  const slices: SpendSlice[] = [];
  let totalTokens = 0;
  let estimateComplete = true;
  for (const { id, usage } of providers) {
    const history = supportsCodexCredits(id) ? creditHistory(usage) : usage;
    const period = history[periodSelection];
    if (!period) continue;
    totalTokens += period.tokens;
    if (!period.estimateComplete || (period.tokens > 0 && !isKnownCost(period.estimatedCostUsd)))
      estimateComplete = false;
    const value = valueFor(period, metric);
    if (value !== null) slices.push({ id, value, period });
  }
  slices.sort((left, right) => right.value - left.value || left.id.localeCompare(right.id));

  if (slices.length === 0) {
    return {
      slices,
      centerValue: null,
      totalTokens,
      costEstimated: false,
      estimateComplete,
    };
  }

  const centerValue =
    metric === 'costPerMillion'
      ? (() => {
          const totalCost = slices.reduce(
            (sum, slice) => sum + (slice.period.estimatedCostUsd ?? 0),
            0,
          );
          const totalTokens = slices.reduce((sum, slice) => sum + slice.period.tokens, 0);
          return totalTokens > 0 ? (totalCost / totalTokens) * 1_000_000 : null;
        })()
      : slices.reduce((sum, slice) => sum + slice.value, 0);

  return {
    slices,
    centerValue,
    totalTokens,
    costEstimated: metric !== 'tokens' && slices.some((slice) => slice.period.costEstimated),
    estimateComplete,
  };
}

export function emptySpendMessage(metric: AppSettings['totalSpendMetric']) {
  if (metric === 'tokens') return 'No token data for this period';
  if (metric === 'costPerMillion') return 'No cost-per-token data for this period';
  return 'No cost data for this period';
}
