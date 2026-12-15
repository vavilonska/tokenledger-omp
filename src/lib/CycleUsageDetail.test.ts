import { cleanup, fireEvent, render, screen, within } from '@testing-library/svelte';
import { afterEach, describe, expect, it } from 'vitest';
import CycleUsageDetail from './CycleUsageDetail.svelte';
import { setLanguagePreference } from './localization';
import type { ResetCycleUsage } from './types';

afterEach(() => {
  cleanup();
  setLanguagePreference('english');
});

const cycle: ResetCycleUsage = {
  startedAt: '2026-09-15T09:59:41Z',
  endedAt: null,
  scheduledResetAt: '2026-09-22T09:59:41Z',
  usage: {
    tokens: 3650,
    estimatedCostUsd: 36.5,
    estimatedLimitUsd: 182.5,
    quotaUsedPercent: 20,
    costEstimated: true,
    estimateComplete: true,
    unknownModels: [],
    modelBreakdown: {
      sourceNote: 'Codex + Oh My Pi logs',
      models: [
        {
          model: 'gpt-6-astra',
          totalTokens: 3600,
          costUsd: 36,
          variants: [
            { model: 'Codex', totalTokens: 1000, costUsd: 10 },
            { model: 'Oh My Pi', totalTokens: 2600, costUsd: 26 },
          ],
        },
        {
          model: 'Other',
          totalTokens: 50,
          costUsd: 0.5,
          variants: [
            { model: 'gpt-5.6-luna · Oh My Pi', totalTokens: 30, costUsd: 0.3 },
            { model: 'gpt-5.6-luna · Codex', totalTokens: 20, costUsd: 0.2 },
          ],
        },
      ],
    },
  },
};

describe('reset cycle source totals', () => {
  it.each([false, true])('includes Oh My Pi and folded sources with credits=%s', (credits) => {
    const { container } = render(CycleUsageDetail, {
      title: credits ? 'Weekly plan equiv.' : 'Weekly API Value',
      cycles: [cycle],
      credits,
      top: 0,
      onEnter: () => {},
      onLeave: () => {},
    });
    const omp = screen.getByText('Oh My Pi $26.30');
    expect(omp).toBeVisible();
    expect(omp.title).toContain(credits ? 'Subscription equivalent' : 'API list price');
    expect(screen.getByText('Codex $10.20')).toBeVisible();
    expect(screen.getByText('$36.50 used')).toBeVisible();
    expect(container).not.toHaveTextContent('$182.50');
    expect(container.querySelectorAll('.cycle-sources span')).toHaveLength(2);
  });
});

describe('Antigravity weekly cycle references', () => {
  const current: ResetCycleUsage = {
    startedAt: '2026-07-15T00:00:00Z',
    scheduledResetAt: '2026-07-22T00:00:00Z',
    usage: {
      tokens: 325_000_123,
      estimatedCostUsd: 188.29,
      costEstimated: true,
      estimateComplete: false,
      quotaUsedPercent: 41,
      referenceLimitUsd: 188.29 / 0.41,
    },
  };

  it('keeps partial references separate by cycle and discloses only the selected API basis', async () => {
    const previous = {
      startedAt: '2026-07-08T00:00:00Z',
      scheduledResetAt: current.startedAt,
      endedAt: current.startedAt,
      usage: {
        ...current.usage,
        estimatedCostUsd: 396.46,
        quotaUsedPercent: 93,
        referenceLimitUsd: 396.46 / 0.93,
      },
    };
    const missing = {
      startedAt: '2026-07-03T08:00:00Z',
      scheduledResetAt: previous.startedAt,
      endedAt: previous.startedAt,
      usage: { ...previous.usage, quotaUsedPercent: null },
    };
    render(CycleUsageDetail, {
      title: 'Weekly API Value',
      localOnly: true,
      cycles: [current, previous, missing],
    });
    const card = screen.getByRole('tooltip', { name: 'Weekly API Value reset cycle history' });
    expect(card).not.toHaveTextContent(/Calculation basis|÷|credit|No estimate for/);
    const quota = within(card).getByRole('button', { name: '≈$459.24' });
    const first = within(quota.closest('section')!);
    expect(first.getByText('Quota reference (partial pricing)')).toBeVisible();
    expect(first.getByText('41% observed')).toBeVisible();
    expect(first.getByText('$188.29 partial used')).toBeVisible();
    await fireEvent.focus(quota);
    const basis = first.getByRole('tooltip', { name: 'Calculation basis' });
    expect(quota).toHaveAttribute('aria-describedby', basis.id);
    expect(basis).toHaveTextContent('$188.29 ÷ 41%');
    expect(basis).toHaveTextContent('not an official quota');
    await fireEvent.keyDown(quota, { key: 'Escape' });
    expect(basis).not.toBeInTheDocument();
    const past = within(card).getByRole('button', { name: '$396.46 partial used' });
    await fireEvent.mouseEnter(past);
    setLanguagePreference('simplifiedChinese');
    const second = within(past.closest('section')!);
    expect(second.getByText('额度参考（部分计价）')).toBeVisible();
    expect(second.getByText('≈$426.30')).toBeVisible();
    const explanation = second.getByRole('tooltip', { name: '计算依据' });
    expect(explanation).toHaveTextContent('本机 API 正价 ÷ 本周期已用比例');
    expect(explanation).toHaveTextContent('$396.46 ÷ 93%');
    expect(explanation).toHaveTextContent('并非官方额度');
    expect(card).not.toHaveTextContent(/不推算|credit/);
    const unknown = within(card).getByText('本周期无额度观测值。').closest('section')!;
    expect(unknown).toHaveTextContent('暂无额度估算');
    expect(unknown).not.toHaveTextContent(/≈|93%/);
    await fireEvent.mouseEnter(second.getByRole('button', { name: '显示周期模型用量' }));
    expect(explanation).not.toBeInTheDocument();
    expect(second.getByRole('dialog')).toBeVisible();
  });

  it('keeps a complete estimate distinct from a partial reference and ignores stale values', async () => {
    const props = { title: 'Weekly API Value', localOnly: true };
    const usage = { ...current.usage, estimateComplete: true, estimatedLimitUsd: 188.29 / 0.41 };
    const { rerender } = render(CycleUsageDetail, { ...props, cycles: [{ ...current, usage }] });
    expect(screen.getByText('~$459.24 quota')).toBeVisible();
    expect(screen.queryByText(/Quota reference/)).not.toBeInTheDocument();
    await rerender({
      ...props,
      cycles: [{ ...current, usage: { ...usage, quotaUsedPercent: 93 } }],
    });
    expect(screen.getByText('Quota estimate unavailable')).toBeVisible();
    expect(screen.queryByText(/459\.24/)).not.toBeInTheDocument();
  });
});
