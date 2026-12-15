import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  costReading,
  costTooltip,
  creditHistory,
  localQuotaReference,
  usagePeriodLabel,
} from './costDisplay';
import UsageMetric from './UsageMetric.svelte';
import TotalSpend from './TotalSpend.svelte';
import { providerCatalogIndex, settingsState } from '../test/appFixtures';
import type { UsagePeriod } from './types';

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe('Codex subscription dollar display', () => {
  it('leaves the dollar amount intact and distinguishes per-token pricing sources', () => {
    expect(costReading(100, true)).toBe('$100.00');
    expect(costTooltip(100, true)).toBe('$100.00 · Subscription equivalent · 2,500 credits = $100');
    expect(costTooltip(1.2, true, true)).toContain('$1.20/MTok · Subscription equivalent');
    expect(costTooltip(1.2, false, true)).toBe('$1.20/MTok · API list price estimate');
    expect(costReading(NaN, true)).toBe('—');
    expect(costReading(-10, true)).toBe('—');
    expect(costReading(100, false)).toBe('$100.00');
  });

  it('preserves activity but never relabels legacy prices from unpaired periods and dates', () => {
    const raw = { tokens: 100, estimatedCostUsd: 5, costEstimated: true, estimateComplete: true };
    const first = { ...raw, date: '2026-09-01' };
    const second = { ...raw, date: '2026-09-02' };
    const history = {
      today: raw,
      yesterday: raw,
      last30Days: null,
      daily: [first, second],
      unknownModels: [],
    };
    const unpriced = { tokens: 100, estimatedCostUsd: null, estimateComplete: false };
    expect(creditHistory(history).today).toMatchObject(unpriced);
    const creditUsage = {
      ...history,
      today: { ...raw, estimatedCostUsd: 1 },
      yesterday: null,
      daily: [{ ...first, estimatedCostUsd: 1 }],
    };
    const priced = creditHistory({ ...history, creditUsage });
    expect(priced.today).toMatchObject({ estimatedCostUsd: 1 });
    expect(priced.yesterday).toMatchObject(unpriced);
    expect(priced.daily).toMatchObject([
      { estimatedCostUsd: 1 },
      { ...unpriced, date: second.date },
    ]);
    expect(history.yesterday.estimatedCostUsd).toBe(5);
    expect(usagePeriodLabel('Weekly API Value', 'weeklyCycle', true, raw)).toBe(
      'Weekly plan equiv.',
    );
    expect(usagePeriodLabel('5h API Value', 'sessionCycle', true, null)).toBe('5h plan equiv.');
  });

  it('strips a matching API reference from an unpaired credit cycle', () => {
    const usage = {
      tokens: 100,
      costEstimated: true,
      estimateComplete: false,
      estimatedCostUsd: 5,
      quotaUsedPercent: 25,
      referenceLimitUsd: 20,
    };
    const history = creditHistory({
      today: null,
      yesterday: null,
      last30Days: null,
      daily: [],
      unknownModels: [],
      weeklyCycles: [
        {
          startedAt: '2026-12-01T00:00:00Z',
          scheduledResetAt: '2026-12-08T00:00:00Z',
          endedAt: '2026-12-08T00:00:00Z',
          usage,
        },
      ],
    });
    const fallback = history.weeklyCycles![0].usage;
    expect(fallback.quotaUsedPercent).toBe(25);
    expect(fallback.estimatedCostUsd).toBeNull();
    expect(fallback.referenceLimitUsd).toBeUndefined();
  });

  it('shows only the subscription amount for a Codex account in the overview', () => {
    const period = {
      tokens: 100_000,
      estimatedCostUsd: 2,
      costEstimated: true,
      estimateComplete: true,
    };
    const creditUsage = {
      today: { ...period, estimatedCostUsd: 2.5 },
      yesterday: null,
      last30Days: null,
      daily: [],
      unknownModels: [],
    };
    const props = {
      providers: [{ id: 'codex@second', usage: { ...creditUsage, today: period, creditUsage } }],
      settings: settingsState.settings,
      catalog: providerCatalogIndex,
      onChange: vi.fn(),
      onShare: vi.fn(),
    };
    const { container } = render(TotalSpend, props);
    expect(container.querySelector('.spend-legend')).toHaveTextContent('$2.50');
    expect(container).not.toHaveTextContent(/\$2\.00|API USD|Codex credits|62\.5 cr/);
  });

  it('shows anchored dollars on credit usage and model hover details', async () => {
    vi.useFakeTimers();
    render(UsageMetric, {
      label: 'Today',
      credits: true,
      period: {
        tokens: 100_000,
        estimatedCostUsd: 2.5,
        costEstimated: true,
        estimateComplete: true,
        modelBreakdown: {
          sourceNote: 'Codex credit estimate',
          models: [{ model: 'gpt-6-astra', totalTokens: 100_000, costUsd: 2.5 }],
        },
      },
    });
    const reading = screen.getByRole('button', { name: '$2.50 · 100K tokens' });
    expect(reading).not.toHaveAttribute('data-tooltip');
    await fireEvent.mouseEnter(reading);
    await vi.advanceTimersByTimeAsync(400);
    expect(screen.getByText('$2.50').title).toContain('$2.50 · Subscription equivalent');
  });
});

describe('device-local quota reference', () => {
  const period: UsagePeriod = {
    tokens: 100,
    estimatedCostUsd: 2,
    costEstimated: true,
    estimateComplete: false,
    quotaUsedPercent: 0.25,
    referenceLimitUsd: 800,
  };

  it('accepts fractional positive progress without rounding it to zero', () => {
    expect(localQuotaReference(period)).toBe(800);
  });

  it.each<Partial<UsagePeriod>>([
    { estimateComplete: true },
    { referenceLimitUsd: undefined, estimatedLimitUsd: 800 },
    { referenceLimitUsd: 801 },
    { referenceLimitUsd: 0 },
    { referenceLimitUsd: -800 },
    { referenceLimitUsd: Infinity },
    { referenceLimitUsd: NaN },
    { quotaUsedPercent: null },
    { quotaUsedPercent: 0 },
    { quotaUsedPercent: 125, referenceLimitUsd: 1.6 },
    { quotaUsedPercent: Infinity },
    { estimatedCostUsd: null },
    { estimatedCostUsd: 0 },
    { estimatedCostUsd: NaN },
  ])('rejects a missing or inconsistent partial projection: %j', (change) => {
    expect(localQuotaReference({ ...period, ...change })).toBeNull();
  });
});
