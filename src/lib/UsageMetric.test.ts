import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import UsageMetric from './UsageMetric.svelte';
describe('UsageMetric model detail', () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it.each(['Today', 'Yesterday', 'Last 30 Days'])(
    'shows weighted cache rates for %s and its models and variants despite partial pricing',
    async (label) => {
      vi.useFakeTimers();
      render(UsageMetric, {
        label,
        period: {
          tokens: 10_000,
          estimatedCostUsd: null,
          costEstimated: true,
          estimateComplete: false,
          modelBreakdown: {
            sourceNote: 'From local logs',
            models: [
              {
                model: 'large',
                totalTokens: 9_000,
                costUsd: null,
                cacheReadTokens: 10,
                promptTokens: 100,
              },
              {
                model: 'Other',
                totalTokens: 1_000,
                costUsd: null,
                cacheReadTokens: 900,
                promptTokens: 900,
                variants: [
                  {
                    model: 'small · OMP',
                    totalTokens: 1_000,
                    costUsd: null,
                    cacheReadTokens: 900,
                    promptTokens: 900,
                  },
                ],
              },
            ],
          },
        },
      });
      await fireEvent.mouseEnter(screen.getByRole('button'));
      await vi.advanceTimersByTimeAsync(400);
      const detail = screen.getByRole('tooltip', { name: `${label} model usage` });
      expect(detail.querySelector('.model-usage-cache-total')).toHaveTextContent('Cache rate91%');
      expect(detail.querySelectorAll('.model-usage-row')[0]).toHaveTextContent('Cache rate10%');
      expect(detail.querySelector('.model-usage-variant-cache')).toHaveTextContent(
        'Cache rate100%',
      );
      expect(detail).toHaveTextContent('90%');
      expect(detail).toHaveTextContent('Partial estimate');
    },
  );

  it.each([
    { read: 0, prompt: 100, expected: '0%' },
    { read: 1234, prompt: 10_000, expected: '12.3%' },
    { read: 199, prompt: 200, expected: '99.5%' },
    { read: 100, prompt: 100, expected: '100%' },
    { read: 0, prompt: 0, expected: 'Unknown' },
    { read: null, prompt: 100, expected: 'Unknown' },
    { read: undefined, prompt: undefined, expected: 'Unknown' },
  ])(
    'distinguishes zero and unknown cache evidence: $expected',
    async ({ read, prompt, expected }) => {
      vi.useFakeTimers();
      render(UsageMetric, {
        label: 'Today',
        period: {
          tokens: 500,
          estimatedCostUsd: 0.03,
          costEstimated: true,
          estimateComplete: true,
          modelBreakdown: {
            sourceNote: 'Local logs',
            models: [
              {
                model: 'model',
                totalTokens: 500,
                costUsd: 0.03,
                cacheReadTokens: read,
                promptTokens: prompt,
              },
            ],
          },
        },
      });
      await fireEvent.mouseEnter(screen.getByRole('button'));
      await vi.advanceTimersByTimeAsync(400);
      const detail = screen.getByRole('tooltip');
      expect(detail.querySelector('.model-usage-cache-total')).toHaveTextContent(
        `Cache rate${expected}`,
      );
      expect(detail.querySelector('.model-usage-row .model-usage-cache')).toHaveTextContent(
        `Cache rate${expected}`,
      );
    },
  );

  it('does not present a known subtotal as the complete period cache rate', async () => {
    vi.useFakeTimers();
    render(UsageMetric, {
      label: 'Today',
      period: {
        tokens: 1_000,
        estimatedCostUsd: 1,
        costEstimated: true,
        estimateComplete: true,
        modelBreakdown: {
          sourceNote: 'Local logs',
          models: [
            {
              model: 'known',
              totalTokens: 900,
              costUsd: 0.9,
              cacheReadTokens: 90,
              promptTokens: 100,
            },
            { model: 'legacy', totalTokens: 100, costUsd: 0.1 },
          ],
        },
      },
    });
    await fireEvent.mouseEnter(screen.getByRole('button'));
    await vi.advanceTimersByTimeAsync(400);
    const detail = screen.getByRole('tooltip');
    expect(detail.querySelector('.model-usage-cache-total')).toHaveTextContent('Unknown');
    expect(detail.querySelector('.model-usage-row .model-usage-cache')).toHaveTextContent('90%');
  });

  it('reveals the ranked real model names after the reference hover dwell', async () => {
    vi.useFakeTimers();
    render(UsageMetric, {
      label: 'Today',
      period: {
        tokens: 2_000,
        estimatedCostUsd: 0.04,
        costEstimated: true,
        estimateComplete: true,
        unknownModels: [],
        modelBreakdown: {
          sourceNote: 'From your Codex logs (estimated)',
          models: [
            { model: 'gpt-5.4', totalTokens: 1_100, costUsd: 0.03 },
            { model: 'gpt-5.3-codex', totalTokens: 900, costUsd: 0.01 },
          ],
        },
      },
    });

    const reading = screen.getByRole('button', { name: '$0.04 · 2K tokens' });
    await fireEvent.mouseEnter(reading);
    expect(screen.queryByRole('tooltip', { name: 'Today model usage' })).not.toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(400);

    const detail = screen.getByRole('tooltip', { name: 'Today model usage' });
    expect(detail).toHaveTextContent('gpt-5.4');
    expect(detail).toHaveTextContent('gpt-5.3-codex');
    expect(detail).toHaveTextContent('75%');
    expect(detail).toHaveTextContent('25%');
  });

  it('shows the unknown model warning without inventing a model breakdown', () => {
    render(UsageMetric, {
      label: 'Today',
      period: {
        tokens: 0,
        estimatedCostUsd: null,
        costEstimated: true,
        estimateComplete: false,
        unknownModels: ['future-unpriced-model'],
        modelBreakdown: null,
      },
    });

    expect(screen.getByLabelText('This period used a model with unknown pricing')).toHaveAttribute(
      'data-tooltip',
      'Unknown model found\n- future-unpriced-model',
    );
    expect(screen.queryByRole('tooltip')).not.toBeInTheDocument();
  });

  it('labels incomplete cost as partial without an approximation prefix', () => {
    render(UsageMetric, {
      label: 'Today',
      period: {
        tokens: 500,
        estimatedCostUsd: 0.03,
        costEstimated: true,
        estimateComplete: false,
        unknownModels: ['future-unpriced-model'],
        modelBreakdown: null,
      },
    });

    const reading = screen.getByRole('button', { name: '$0.03 partial · 500 tokens' });
    expect(reading).toHaveAttribute(
      'data-tooltip',
      '$0.03 · API list price estimate\n500 tokens\nPartial estimate: some usage has unknown model pricing or request speed',
    );
    expect(reading).not.toHaveTextContent('~');
    expect(screen.getByLabelText('This period used a model with unknown pricing')).toBeVisible();
  });

  it.each(['5h API Value', 'Weekly API Value'])(
    'distinguishes a partial same-window reference from a complete quota in %s',
    (label) => {
      render(UsageMetric, {
        label,
        localOnly: true,
        period: {
          tokens: 725_000,
          estimatedCostUsd: 188.29,
          quotaUsedPercent: 41,
          referenceLimitUsd: 188.29 / 0.41,
          costEstimated: true,
          estimateComplete: false,
        },
      });
      const reading = screen.getByRole('button', { name: '≈$459.24 reference · $188.29 partial' });
      expect(reading.dataset.tooltip).toContain('Quota reference: $459.24');
      expect(reading.dataset.tooltip).toContain('Server quota used: 41%');
      expect(reading.dataset.tooltip).not.toContain('no quota estimate');
    },
  );

  it('compacts large row values while keeping exact tooltip figures', () => {
    render(UsageMetric, {
      label: 'Last 30 Days',
      period: {
        tokens: 1_506_025_363,
        estimatedCostUsd: 2_059.07,
        costEstimated: true,
        estimateComplete: true,
        unknownModels: [],
        modelBreakdown: null,
      },
    });

    expect(screen.getByRole('button', { name: '$2.1K · 1.5B tokens' })).toHaveAttribute(
      'data-tooltip',
      '$2,059.07\n1,506,025,363 tokens\nEstimated locally, so it may be off',
    );
  });

  it('lets the model detail replace the generic estimate tooltip', () => {
    render(UsageMetric, {
      label: 'Today',
      period: {
        tokens: 500,
        estimatedCostUsd: 0.03,
        costEstimated: true,
        estimateComplete: true,
        unknownModels: [],
        modelBreakdown: {
          sourceNote: 'From local logs (estimated)',
          models: [{ model: 'gpt-5.4', totalTokens: 500, costUsd: 0.03 }],
        },
      },
    });

    expect(screen.getByRole('button', { name: '$0.03 · 500 tokens' })).not.toHaveAttribute(
      'data-tooltip',
    );
  });

  it('never infers a 5h subscription quota from a legacy API limit', () => {
    render(UsageMetric, {
      label: '5h plan equiv.',
      credits: true,
      allowLegacyQuota: true,
      period: {
        tokens: 3_000,
        estimatedCostUsd: 25,
        estimatedLimitUsd: 125,
        quotaUsedPercent: 20,
        costEstimated: true,
        estimateComplete: true,
      },
    });
    const reading = screen.getByRole('button', { name: '$25.00 · 3K tokens' });
    expect(reading.dataset.tooltip).toContain('$25.00 · Subscription equivalent');
    expect(reading.dataset.tooltip).toContain('3,000 tokens');
    expect(reading.dataset.tooltip).not.toMatch(/API|\$125|quota/);
  });

  it('shows 5h subscription dollars and both local clients despite old source labels', async () => {
    vi.useFakeTimers();
    render(UsageMetric, {
      label: '5h plan equiv.',
      credits: true,
      allowLegacyQuota: true,
      period: {
        tokens: 3_000,
        estimatedCostUsd: 25,
        estimatedLimitUsd: 125,
        quotaUsedPercent: 20,
        costEstimated: true,
        estimateComplete: true,
        unknownModels: [],
        modelBreakdown: {
          sourceNote: 'Codex + Oh My Pi logs · API list price estimate',
          models: [
            {
              model: 'gpt-5.6-sol',
              totalTokens: 3_000,
              costUsd: 25,
              variants: [
                { model: 'Codex', totalTokens: 1_000, costUsd: 10 },
                { model: 'Oh My Pi', totalTokens: 2_000, costUsd: 15 },
              ],
            },
          ],
        },
      },
    });

    const reading = screen.getByRole('button', { name: '$25.00 · 3K tokens' });
    expect(reading).not.toHaveAttribute('data-tooltip');
    await fireEvent.mouseEnter(reading);
    await vi.advanceTimersByTimeAsync(400);

    const detail = screen.getByRole('tooltip', { name: '5h plan equiv. model usage' });
    expect(detail).toHaveTextContent('Codex');
    expect(detail).toHaveTextContent('Oh My Pi');
    expect(detail).not.toHaveTextContent('API');
    expect(detail).toHaveTextContent('Codex + Oh My Pi logs · Subscription equivalent');
    for (const price of ['$25.00', '$10.00', '$15.00'])
      expect(screen.getByText(price).title).toContain(`${price} · Subscription equivalent`);
  });

  it('shows server-observed reset cycles instead of fixed seven-day buckets', async () => {
    vi.useFakeTimers();
    const period = {
      tokens: 3_000,
      estimatedCostUsd: 25,
      estimatedLimitUsd: 125,
      quotaUsedPercent: 20,
      costEstimated: true,
      estimateComplete: true,
      unknownModels: [],
      modelBreakdown: {
        sourceNote: 'Codex + Oh My Pi logs · API list price estimate',
        models: [
          {
            model: 'gpt-5.6-sol',
            totalTokens: 3_000,
            costUsd: 25,
            variants: [
              { model: 'Codex', totalTokens: 1_000, costUsd: 10 },
              { model: 'Oh My Pi', totalTokens: 2_000, costUsd: 15 },
            ],
          },
        ],
      },
    };
    render(UsageMetric, {
      label: 'Weekly API Value',
      period,
      cycles: [
        {
          startedAt: '2026-08-30T06:36:48Z',
          endedAt: null,
          scheduledResetAt: '2026-09-06T06:36:48Z',
          usage: period,
        },
      ],
    });

    await fireEvent.mouseEnter(screen.getByRole('button', { name: '$25.00 · 3K tokens' }));
    await vi.advanceTimersByTimeAsync(400);

    const detail = screen.getByRole('tooltip', {
      name: 'Weekly API Value reset cycle history',
    });
    expect(detail).toHaveTextContent('Actual reset cycles');
    expect(detail).toHaveTextContent('$25.00 used');
    expect(detail).not.toHaveTextContent('$125.00');
    expect(detail).toHaveTextContent('quota unavailable');
    expect(detail).toHaveTextContent('Codex $10.00');
    expect(detail).toHaveTextContent('Oh My Pi $15.00');
    expect(detail).toHaveTextContent('reset cause is not inferred');
  });
});
