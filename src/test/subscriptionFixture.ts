import type { BootstrapState, SubscriptionEstimate, UsageHistory, UsagePeriod } from '../lib/types';
import { codexState, providerCatalog, settingsState } from './appFixtures';

export function subscriptionFixture(apiComplete = true, pricingComplete = true): BootstrapState {
  const state = structuredClone({
    settings: settingsState,
    catalog: providerCatalog,
    usage: { providers: { codex: codexState } },
  });
  const snapshot = state.usage.providers.codex.snapshot!;
  const settings = state.settings.settings;
  settings.autoCheckUpdates = false;
  const provider = state.catalog.providers.find(({ id }) => id === 'codex')!;
  const today = provider.metrics.find(({ id }) => id === 'codex.today')!;
  provider.metrics.push({
    ...today,
    id: 'codex.weeklyCycle',
    label: 'Weekly plan equiv.',
    source: { kind: 'usage', period: 'weeklyCycle' },
  });
  settings.providers[0].metrics = ['codex.weekly', 'codex.weeklyCycle', 'codex.today'].map(
    (id) => ({
      id,
      enabled: true,
      section: 'alwaysVisible',
      pinned: false,
    }),
  );
  snapshot.quotas.find(({ id }) => id === 'weekly')!.usedPercent = 30;
  const estimate: SubscriptionEstimate = {
    localCredits: 250,
    sharedUsedPercent: 30,
    suspectedExternalPp: 10,
    denominatorPercent: 20,
    weeklyCredits: pricingComplete ? 1250 : null,
    pricingComplete,
    coverageComplete: true,
    hiddenReason: pricingComplete ? null : 'incompletePricing',
    algorithmVersion: '1',
    cutoffMs: Date.parse('2099-01-03T12:00:00Z'),
  };
  function history(credits: boolean): UsageHistory {
    const estimateComplete = credits ? pricingComplete : apiComplete;
    const estimatedCostUsd = credits ? 10 : 17;
    const model = 'gpt-6.3-astra';
    const week: UsagePeriod = {
      tokens: 1_000_000,
      estimatedCostUsd,
      estimateComplete,
      costEstimated: true,
      quotaUsedPercent: 30,
      estimatedLimitUsd: 999,
      subscriptionEstimate: { ...estimate },
      modelBreakdown: {
        sourceNote: credits ? 'Codex logs · Subscription equivalent' : 'API list price estimate',
        models: [
          {
            model,
            totalTokens: 1_000_000,
            costUsd: estimatedCostUsd,
            variants: [{ model: 'Codex', totalTokens: 1_000_000, costUsd: estimatedCostUsd }],
          },
        ],
      },
    };
    const cycle = {
      startedAt: '2098-12-31T00:00:00Z',
      scheduledResetAt: '2099-01-07T00:00:00Z',
      usage: week,
      modelUsage: [
        {
          model,
          totalTokens: week.tokens,
          requestCount: 4,
          costUsd: estimatedCostUsd,
          costComplete: estimateComplete,
        },
      ],
    };
    return {
      today: {
        tokens: 282_001,
        estimatedCostUsd: credits ? 2.1808004 : 5.8416008,
        estimateComplete,
        costEstimated: true,
      },
      yesterday: null,
      last30Days: null,
      daily: [],
      unknownModels: [],
      weeklyCycle: week,
      weeklyCycles: [
        cycle,
        {
          startedAt: '2098-12-24T00:00:00Z',
          scheduledResetAt: cycle.startedAt,
          endedAt: cycle.startedAt,
          usage: {
            ...week,
            quotaUsedPercent: 57,
            subscriptionEstimate: {
              ...estimate,
              sharedUsedPercent: 57,
              suspectedExternalPp: null,
              denominatorPercent: null,
              weeklyCredits: null,
              hiddenReason: 'shadow',
              cutoffMs: Date.parse(cycle.startedAt),
            },
          },
        },
      ],
    };
  }
  snapshot.usage = { ...history(false), creditUsage: history(true) };
  return state;
}
