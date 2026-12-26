import { cleanup, fireEvent, render, screen, within } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { codexState, providerCatalogIndex, settingsState } from '../test/appFixtures';
import { subscriptionFixture } from '../test/subscriptionFixture';
import MetricRenderer from './MetricRenderer.svelte';
import { ProviderCatalogIndex } from './metrics';
import CycleUsageDetail from './CycleUsageDetail.svelte';
import TotalSpend from './TotalSpend.svelte';
import UsageMetric from './UsageMetric.svelte';
import { costReading, subscriptionDetail, usageReading } from './costDisplay';
import { setLanguagePreference } from './localization';
import { buildProviderShareRows, renderTotalSpendShareCard } from './shareCard';
import { projectSpend } from './totalSpend';
import type { AppSettings, SubscriptionEstimate, UsageHistory, UsagePeriod } from './types';

const unknown: UsagePeriod = {
  tokens: 2_000,
  estimatedCostUsd: null,
  costEstimated: true,
  estimateComplete: false,
  unknownModels: [],
  modelBreakdown: {
    sourceNote: 'Local request speed unavailable',
    models: [
      {
        model: 'gpt-6.1-sol',
        totalTokens: 2_000,
        costUsd: null,
        variants: [{ model: 'Oh My Pi', totalTokens: 2_000, costUsd: null }],
      },
    ],
  },
};

function history(period: UsagePeriod): UsageHistory {
  return { today: period, yesterday: period, last30Days: period, daily: [], unknownModels: [] };
}

function providers(period: UsagePeriod) {
  const usage = history(period);
  return [{ id: 'codex', usage: { ...usage, creditUsage: usage } }];
}

function renderSpend(period: UsagePeriod, metric: AppSettings['totalSpendMetric'] = 'cost') {
  return render(TotalSpend, {
    providers: providers(period),
    settings: {
      ...settingsState.settings,
      totalSpendPeriod: 'today',
      totalSpendMetric: metric,
    },
    catalog: providerCatalogIndex,
    onChange: vi.fn(),
    onShare: vi.fn(() => true),
  });
}

afterEach(() => {
  cleanup();
  setLanguagePreference('english');
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('device-local Gemini reset windows', () => {
  const period: UsagePeriod = {
    tokens: 2_000,
    estimatedCostUsd: 2,
    costEstimated: true,
    estimateComplete: true,
    quotaUsedPercent: 0.25,
    estimatedLimitUsd: 800,
    modelBreakdown: {
      sourceNote: 'Locally observed Gemini usage · not account or billing totals',
      models: [{ model: 'gemini-4-hydrogen-high', totalTokens: 2_000, costUsd: 2 }],
    },
  };

  it('explains the full quota despite model detail and translates the complete reading', () => {
    render(UsageMetric, { label: '5h API Value', localOnly: true, period });
    const reading = screen.getByRole('button', { name: '~$800.00 quota · $2.00' });
    expect(reading.dataset.tooltip).toContain('Other devices');
    setLanguagePreference('simplifiedChinese');
    expect(reading).toHaveAccessibleName('额度约 $800.00 · $2.00');
    expect(reading.dataset.tooltip).toContain('$2.00 · API 正价估算\n2,000 token');
    expect(reading.dataset.tooltip).toContain('服务器报告已用额度：0.25%\n估算额度：$800.00');
    setLanguagePreference('english');
    expect(reading.dataset.tooltip).toContain('Estimated quota: $800.00');
  });

  it.each([
    [0, '服务器报告已用额度：0%'],
    [null, '无额度观测值'],
  ] as const)('retains local usage without inferring a limit from %s', (percent, note) => {
    render(UsageMetric, {
      label: 'Weekly API Value',
      localOnly: true,
      period: { ...period, quotaUsedPercent: percent, estimatedLimitUsd: null },
    });
    setLanguagePreference('simplifiedChinese');
    const reading = screen.getByRole('button', { name: '$2.00 · 2K token' });
    expect(reading.dataset.tooltip).toContain(`${note}\n暂无额度估算`);
  });

  it('does not infer a partial reference from the legacy estimate alone', () => {
    render(UsageMetric, {
      label: 'Weekly API Value',
      localOnly: true,
      period: { ...period, estimateComplete: false },
    });
    const reading = screen.getByRole('button', { name: '$2.00 partial · 2K tokens' });
    expect(reading.dataset.tooltip).not.toContain('$800');
    setLanguagePreference('simplifiedChinese');
    expect(reading).toHaveAccessibleName('$2.00（部分） · 2K token');
    expect(reading.dataset.tooltip).toContain('服务器报告已用额度：0.25%\n计价不完整');
  });
});

describe.each([false, true])('incomplete pricing consumers (credits=%s)', (credits) => {
  it('keeps unknown-speed tokens visible without claiming an unknown model', () => {
    render(UsageMetric, { label: 'Today', period: unknown, credits });
    const reading = screen.getByRole('button', { name: '2K tokens' });
    expect(reading).toHaveAttribute('data-tooltip', expect.stringContaining('request speed'));
    expect(
      screen.queryByLabelText('This period used a model with unknown pricing'),
    ).not.toBeInTheDocument();
  });

  it('shows complete cache evidence independently of unknown-speed prices in both pricing bases', async () => {
    vi.useFakeTimers();
    const period: UsagePeriod = {
      ...unknown,
      modelBreakdown: {
        sourceNote: 'Local request speed unavailable',
        models: [
          {
            model: 'gpt-6.1-sol',
            totalTokens: 2_000,
            costUsd: null,
            cacheReadTokens: 100,
            promptTokens: 200,
            variants: [
              {
                model: 'Oh My Pi',
                totalTokens: 2_000,
                costUsd: null,
                cacheReadTokens: 100,
                promptTokens: 200,
              },
            ],
          },
        ],
      },
    };
    render(UsageMetric, { label: 'Today', period, credits });
    await fireEvent.mouseEnter(screen.getByRole('button', { name: '2K tokens' }));
    await vi.advanceTimersByTimeAsync(400);
    const detail = screen.getByRole('tooltip');
    expect(detail.querySelector('.model-usage-cache-total')).toHaveTextContent('50%');
    expect(detail.querySelector('.model-usage-variant-cache')).toHaveTextContent('50%');
    expect(detail).toHaveTextContent('Partial estimate');
  });

  it('passes incomplete coverage into model details and uses token shares', async () => {
    vi.useFakeTimers();
    const period: UsagePeriod = {
      ...unknown,
      estimatedCostUsd: 10,
      estimatedLimitUsd: 100,
      modelBreakdown: {
        sourceNote: 'Local usage',
        models: [
          { model: 'gpt-6.1-sol', totalTokens: 1_000, costUsd: 9 },
          { model: 'gpt-6-astra', totalTokens: 1_000, costUsd: 1 },
        ],
      },
    };
    render(UsageMetric, { label: 'Weekly', period, credits });
    const reading = screen.getByRole('button', {
      name: `${costReading(10, credits)} partial · 2K tokens`,
    });
    expect(reading).not.toHaveTextContent('quota');
    await fireEvent.mouseEnter(reading);
    await vi.advanceTimersByTimeAsync(400);
    const detail = screen.getByRole('tooltip', { name: 'Weekly model usage' });
    expect(detail).toHaveTextContent('Shares use tokens');
    expect(screen.getAllByText('50%')).toHaveLength(2);
    expect(detail).toHaveTextContent(`${costReading(9, credits)} partial`);
    expect(detail).not.toHaveTextContent('90%');
  });

  it('renders unknown cycle sources as unavailable, not zero', () => {
    render(CycleUsageDetail, {
      title: 'Weekly',
      credits,
      top: 8,
      onEnter: vi.fn(),
      onLeave: vi.fn(),
      cycles: [
        {
          startedAt: '2026-10-01T00:00:00Z',
          scheduledResetAt: '2026-10-08T00:00:00Z',
          usage: { ...unknown, estimatedLimitUsd: 100 },
        },
      ],
    });
    expect(screen.getByText('Oh My Pi —')).toBeVisible();
    expect(screen.getByText('— used')).toBeVisible();
    if (credits) expect(screen.queryByText('quota unavailable')).not.toBeInTheDocument();
    else expect(screen.getByText('quota unavailable')).toBeVisible();
    expect(screen.getByText('2K tokens')).toBeVisible();
  });

  it('retains mixed cycle subtotals while marking source coverage partial', () => {
    const period = structuredClone(unknown);
    period.estimatedCostUsd = 2;
    period.modelBreakdown!.models.push({
      model: 'Other',
      totalTokens: 100,
      costUsd: 2,
      variants: [{ model: 'gpt-6-astra · Oh My Pi', totalTokens: 100, costUsd: 2 }],
    });
    render(CycleUsageDetail, {
      title: 'Weekly',
      credits,
      top: 8,
      onEnter: vi.fn(),
      onLeave: vi.fn(),
      cycles: [
        {
          startedAt: '2026-10-01T00:00:00Z',
          scheduledResetAt: '2026-10-08T00:00:00Z',
          usage: period,
        },
      ],
    });
    expect(screen.getByText(`Oh My Pi ${costReading(2, credits)} partial`)).toBeVisible();
    expect(screen.getByText(`${costReading(2, credits)} partial used`)).toBeVisible();
  });
});

describe('unpriced subscription overviews', () => {
  it('retains tokens in the cost overview when every request is unpriced', () => {
    renderSpend(unknown);
    expect(screen.getByText('2K tokens')).toBeVisible();
    expect(screen.getByText('No cost data for this period')).toBeVisible();
    expect(screen.getByText('Partial cost estimate')).toBeVisible();
  });

  it('labels the overview subtotal and provider legend as partial', () => {
    renderSpend({ ...unknown, estimatedCostUsd: 2 });
    expect(screen.getByText('$2.00 partial')).toBeVisible();
    expect(screen.getByText('Partial cost estimate')).toBeVisible();
  });

  it('does not present partial cost divided by all tokens as a rate', () => {
    renderSpend({ ...unknown, estimatedCostUsd: 2 }, 'costPerMillion');
    expect(screen.getByText('No cost-per-token data for this period')).toBeVisible();
    expect(screen.getByText('Average covers fully priced providers only')).toBeVisible();
    expect(screen.getByText('2K tokens')).toBeVisible();
  });

  it('exports tokens and explicitly partial provider amounts', () => {
    const snapshot = structuredClone(codexState.snapshot!);
    snapshot.usage = providers(unknown)[0].usage;
    const settings = settingsState.settings;
    const rows = () =>
      buildProviderShareRows(
        providerCatalogIndex,
        snapshot,
        { ...settings.providers[0], expanded: true },
        settings,
        Date.now(),
      );
    expect(rows().find((row) => row.kind === 'text' && row.label === 'Today')).toMatchObject({
      value: '2K tokens',
    });
    snapshot.usage.creditUsage = history({ ...unknown, estimatedCostUsd: 2 });
    expect(rows().find((row) => row.kind === 'text' && row.label === 'Today')).toMatchObject({
      value: '$2.00 partial · 2K tokens',
    });
  });
});

describe('overview coverage and exported summaries', () => {
  it('counts omitted unpriced providers in coverage without erasing known cost', () => {
    const mixed = [
      ...providers(unknown),
      {
        id: 'claude',
        usage: history({
          ...unknown,
          tokens: 1_000_000,
          estimatedCostUsd: 4,
          estimateComplete: true,
        }),
      },
    ];
    expect(projectSpend(mixed, 'today', 'cost')).toMatchObject({
      centerValue: 4,
      totalTokens: 1_002_000,
      estimateComplete: false,
    });
    expect(projectSpend(mixed, 'today', 'costPerMillion')).toMatchObject({
      centerValue: 4,
      estimateComplete: false,
      slices: [{ id: 'claude', value: 4 }],
    });
    expect(
      projectSpend(providers({ ...unknown, estimatedCostUsd: 2 }), 'today', 'costPerMillion'),
    ).toMatchObject({ centerValue: null, estimateComplete: false, slices: [] });
  });

  it.each(['cost', 'costPerMillion'] as const)(
    'exports %s coverage and token-only fallback',
    (metric) => {
      const drawn: string[] = [];
      const context = {
        scale: vi.fn(),
        fillRect: vi.fn(),
        beginPath: vi.fn(),
        roundRect: vi.fn(),
        fill: vi.fn(),
        arc: vi.fn(),
        moveTo: vi.fn(),
        lineTo: vi.fn(),
        closePath: vi.fn(),
        quadraticCurveTo: vi.fn(),
        measureText: (value: string) => ({ width: value.length * 6 }),
        fillText: (value: string) => drawn.push(value),
      };
      vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(
        context as unknown as CanvasRenderingContext2D,
      );
      renderTotalSpendShareCard(providerCatalogIndex, {
        projection: projectSpend(providers(unknown), 'today', metric),
        metric,
        period: 'today',
      });
      expect(drawn).toContain('2K tokens');
      drawn.length = 0;
      const mixed = [
        ...providers(unknown),
        {
          id: 'claude',
          usage: history({
            ...unknown,
            tokens: 1_000_000,
            estimatedCostUsd: 4,
            estimateComplete: true,
          }),
        },
      ];
      renderTotalSpendShareCard(providerCatalogIndex, {
        projection: projectSpend(mixed, 'today', metric),
        metric,
        period: 'today',
      });
      expect(drawn).toContain(metric === 'cost' ? 'Partial estimate' : 'Priced subset only');
      drawn.length = 0;
      const usage = subscriptionFixture().usage.providers.codex.snapshot!.usage;
      renderTotalSpendShareCard(providerCatalogIndex, {
        projection: projectSpend(
          [
            { id: 'codex', usage },
            { id: 'codex@second', usage: history(unknown) },
          ],
          'today',
          metric,
        ),
        metric,
        period: 'today',
      });
      expect(drawn).toContain(metric === 'cost' ? 'Partial estimate' : 'Priced subset only');
      expect(drawn).toContain(metric === 'cost' ? '$2.18' : '$7.73/MTok');
      expect(drawn.join(' ')).not.toMatch(/ cr\b|\$5\.84/);
    },
  );
});

describe('weekly subscription projection', () => {
  function dashboard(apiComplete = true, pricingComplete = true) {
    const state = subscriptionFixture(apiComplete, pricingComplete);
    const settings = state.settings.settings;
    const layout = settings.providers[0];
    const snapshot = state.usage.providers.codex.snapshot!;
    const catalog = new ProviderCatalogIndex(state.catalog);
    const now = Date.parse('2099-01-03T12:00:00Z');
    return {
      settings,
      catalog,
      snapshot,
      now,
      layout: layout.metrics[1],
      onSettingsChange: vi.fn(),
      rows: () => buildProviderShareRows(catalog, snapshot, layout, settings, now),
    };
  }

  it.each([
    [true, true],
    [false, true],
    [true, false],
    [false, false],
  ])(
    'uses subscription pricing for display and export (API complete=%s, plan complete=%s)',
    async (apiComplete, pricingComplete) => {
      vi.useFakeTimers();
      const { rows, ...props } = dashboard(apiComplete, pricingComplete);
      const { snapshot } = props;
      const providers = [{ id: snapshot.providerId, usage: snapshot.usage }];
      const partial = pricingComplete ? '' : ' partial';
      const reading = `$10.00${partial} local · 30% shared`;
      render(MetricRenderer, props);
      const trigger = screen.getByRole('button', { name: reading });
      expect(trigger).not.toHaveAttribute('data-tooltip');
      expect(trigger).not.toHaveAttribute('title');
      expect(rows()[1]).toMatchObject({ label: 'Weekly plan equiv.', value: reading });
      expect(rows()[2]).toMatchObject({ value: `$2.18${partial} · 282K tokens` });
      await fireEvent.mouseEnter(trigger);
      await vi.advanceTimersByTimeAsync(400);
      const detail = screen.getByRole('region', { name: 'Weekly plan equiv. reset cycle history' });
      const section = detail.querySelector('section')!;
      const current = within(section);
      expect(detail).not.toHaveTextContent(/API list price|Credit pricing|\$17|250 cr/);
      expect(current.getByText('Local plan equiv.')).toBeVisible();
      expect(current.getByText(`$10.00${partial}`)).toBeVisible();
      expect(current.getByText('Shared usage')).toBeVisible();
      expect(current.getByText('30%')).toBeVisible();
      expect(current.getByText(`Codex $10.00${partial}`)).toBeVisible();
      expect(current.getByText('1,000,000 tokens')).toBeVisible();
      expect(current.queryByText('Calculation basis')).not.toBeInTheDocument();
      expect(detail).not.toHaveTextContent('Unknown');
      expect(detail).toHaveTextContent(
        'An unconfirmed jump in shared usage prevents a weekly estimate.',
      );
      expect(detail).not.toHaveTextContent('$999');
      if (pricingComplete) {
        expect(current.getByText('Weekly estimate (0% start)')).toBeVisible();
        expect(current.getByText('≈$50.00')).toBeVisible();
        const amount = current.getByRole('button', { name: '$10.00' });
        expect(amount).not.toHaveAttribute('title');
        expect(amount).not.toHaveAttribute('data-tooltip');
        await fireEvent.mouseEnter(amount);
        const basis = current.getByRole('tooltip', { name: 'Calculation basis' });
        expect(amount).toHaveAttribute('aria-describedby', basis.id);
        expect(basis).toHaveTextContent('Cutoff');
        expect(basis).toHaveTextContent('Local credits');
        expect(current.getByText('250 cr ÷ 20%')).toBeVisible();
        expect(current.getByText('10 pp')).toBeVisible();
        await fireEvent.keyDown(amount, { key: 'Escape' });
        expect(basis).not.toBeInTheDocument();
        expect(detail).toBeVisible();
      } else {
        expect(section).toHaveTextContent('Missing credit prices prevent a weekly estimate.');
        expect(section).not.toHaveTextContent('≈');
      }
      const point = within(detail).getByRole('status');
      expect(point).toHaveTextContent('30%');
      expect(point).not.toHaveTextContent('20%');
      await fireEvent.click(current.getByRole('button', { name: 'Show cycle model usage' }));
      expect(within(detail).getByRole('dialog')).toHaveTextContent(
        pricingComplete ? /\$10\.00\s*100%/ : /\$10\.00\s*partial/,
      );
      expect(within(detail).getByRole('dialog')).not.toHaveTextContent(/\$17|250 cr/);
      expect(projectSpend(providers, 'today', 'cost')).toMatchObject({
        centerValue: 2.1808004,
        estimateComplete: pricingComplete,
      });
      expect(projectSpend(providers, 'today', 'tokens').centerValue).toBe(282_001);
    },
  );

  it.each([null, undefined])(
    'never relabels API history when the entire credit branch is %s',
    async (missing) => {
      const { rows, ...props } = dashboard();
      props.snapshot.usage.weeklyCycles![1].usage.referenceLimitUsd = 10 / 0.57;
      props.snapshot.usage.creditUsage = missing;
      props.snapshot.providerId = 'codex@second';
      render(MetricRenderer, props);
      const trigger = screen.getByRole('button', { name: '1M tokens' });
      expect(trigger.dataset.tooltip).not.toMatch(/\$|API/);
      expect(rows().slice(1)).toMatchObject([
        { label: 'Weekly plan equiv.', value: '1M tokens' },
        { value: '282K tokens' },
      ]);
      await fireEvent.click(trigger);
      const detail = screen.getByRole('tooltip', {
        name: 'Weekly plan equiv. reset cycle history',
      });
      expect(detail).not.toHaveTextContent(/\$|API|250 cr/);
      expect(detail).toHaveTextContent('Codex —');
      await fireEvent.click(
        within(detail).getAllByRole('button', { name: 'Show cycle model usage' })[0],
      );
      const dialog = within(detail).getByRole('dialog');
      expect(dialog).toHaveTextContent('1,000,000');
      expect(dialog).not.toHaveTextContent(/\$|API/);
      const providers = [{ id: props.snapshot.providerId, usage: props.snapshot.usage }];
      const options = {
        providers,
        catalog: props.catalog,
        settings: props.settings,
        onChange: vi.fn(),
        onShare: vi.fn(),
      };
      render(TotalSpend, options);
      expect(screen.getByText('Partial cost estimate')).toBeVisible();
      expect(screen.getByText('No cost data for this period')).toBeVisible();
      setLanguagePreference('simplifiedChinese');
      expect(trigger).toHaveAccessibleName('1M token');
      expect(screen.getByText('费用为部分估算')).toBeVisible();
      expect(screen.getByText('此期间暂无费用数据')).toBeVisible();
      setLanguagePreference('english');
      expect(screen.getByText('No cost data for this period')).toBeVisible();
      expect(projectSpend(providers, 'today', 'cost')).toMatchObject({
        totalTokens: 282_001,
        centerValue: null,
        estimateComplete: false,
      });
    },
  );

  it('uses the independent shared percentage, including unknown, even if the old field differs', () => {
    const { snapshot } = dashboard();
    const cycle = snapshot.usage.creditUsage!.weeklyCycles![0];
    cycle.usage.quotaUsedPercent = 91;
    const estimate = cycle.usage.subscriptionEstimate!;
    estimate.sharedUsedPercent = null;
    estimate.suspectedExternalPp = null;
    estimate.denominatorPercent = null;
    estimate.hiddenReason = 'coldStart';
    expect(usageReading(cycle.usage, true)).toBe('$10.00 local');
    render(CycleUsageDetail, { title: 'Weekly plan equiv.', credits: true, cycles: [cycle] });
    expect(screen.getByRole('status')).toHaveTextContent('Unknown');
    expect(screen.queryByText('Shared usage')).not.toBeInTheDocument();
    expect(screen.queryByText('Suspected non-local usage')).not.toBeInTheDocument();
    expect(screen.getByRole('region')).not.toHaveTextContent('91%');
    expect(screen.getByText(/No 0% start and not enough reliable data/)).toBeVisible();
    setLanguagePreference('simplifiedChinese');
    expect(screen.getByText('本周缺少 0% 起点，区间数据暂不足。')).toBeVisible();
    expect(screen.getByText('订阅用量等值')).toBeVisible();
    expect(screen.queryByText('计算依据')).not.toBeInTheDocument();
  });

  it('keeps a non-zero first reading separate from the missing weekly estimate', async () => {
    const { rows, ...props } = dashboard();
    const cycle = props.snapshot.usage.creditUsage!.weeklyCycles![0];
    Object.assign(cycle.usage.subscriptionEstimate!, {
      localCredits: 16_322,
      sharedUsedPercent: 31,
      suspectedExternalPp: null,
      denominatorPercent: null,
      weeklyCredits: null,
      coverageComplete: false,
      hiddenReason: 'coldStart',
    });
    expect(rows()[1]).toMatchObject({ value: '$652.88 local · 31% shared' });
    render(MetricRenderer, props);
    setLanguagePreference('simplifiedChinese');
    const trigger = screen.getByRole('button', { name: '本机 $652.88 · 共享已用 31%' });
    expect(trigger).not.toHaveAttribute('data-tooltip');
    await fireEvent.click(trigger);
    setLanguagePreference('simplifiedChinese');
    const section = screen.getByRole('region').querySelector('section')!;
    await fireEvent.click(within(section).getByRole('button', { name: '$652.88' }));
    setLanguagePreference('simplifiedChinese');
    expect(within(section).getByRole('tooltip', { name: '计算依据' })).toBeVisible();
    expect(section).toHaveTextContent('本周缺少 0% 起点');
    expect(section).toHaveTextContent('16,322 cr');
    expect(section).not.toHaveTextContent(/API|\$17\.00/);
    expect(section).not.toHaveTextContent(/未知|估算分母|疑似非本机|≈/);
  });

  it('shows both the shared threshold and the coverage gap without attributing usage', () => {
    const cycle = dashboard().snapshot.usage.creditUsage!.weeklyCycles![0];
    Object.assign(cycle.usage.subscriptionEstimate!, {
      sharedUsedPercent: 4,
      suspectedExternalPp: null,
      denominatorPercent: null,
      weeklyCredits: null,
      coverageComplete: false,
      hiddenReason: 'incompleteCoverage',
    });
    render(CycleUsageDetail, { title: 'Weekly plan equiv.', credits: true, cycles: [cycle] });
    const card = screen.getByRole('region');
    expect(card).toHaveTextContent('Shared usage is below the 5% threshold for a weekly estimate.');
    expect(card).toHaveTextContent('Local activity records also have gaps.');
    expect(card).not.toHaveTextContent(/attributed|Suspected non-local|≈/);
    setLanguagePreference('simplifiedChinese');
    expect(card).toHaveTextContent('共享进度未达到整周估算所需的 5%，本机用量记录也有缺口。');
  });

  it.each([
    [0, 250, 'incompleteCoverage', 'Gaps in local activity'],
    [5, 250, 'incompleteCoverage', 'Gaps in local activity'],
    [4, 0, 'incompleteCoverage', 'Gaps in local activity'],
    [4, 0, 'noUsage', 'No local credit usage'],
    [4, 250, 'conflict', 'Conflicting quota readings'],
    [4, 250, 'incompletePricing', 'Missing credit prices'],
  ] as const)('keeps %s%% / %s cr / %s distinct', (shared, local, reason, message) => {
    const cycle = dashboard().snapshot.usage.creditUsage!.weeklyCycles![0];
    Object.assign(cycle.usage.subscriptionEstimate!, {
      sharedUsedPercent: shared,
      localCredits: local,
      pricingComplete: reason !== 'incompletePricing',
      weeklyCredits: null,
      coverageComplete: false,
      hiddenReason: reason,
    });
    const detail = subscriptionDetail(cycle);
    expect(detail?.weekly).toBeNull();
    expect(detail?.reason).toContain(message);
  });

  it('keeps a valid historical reference ahead of a low-progress coverage warning', () => {
    const cycle = closedCycle();
    Object.assign(cycle.usage.subscriptionEstimate!, {
      sharedUsedPercent: 4,
      coverageComplete: false,
      hiddenReason: 'incompleteCoverage',
    });
    cycle.usage.referenceLimitUsd = 10 / 0.04;
    expect(subscriptionDetail(cycle)).toMatchObject({
      weekly: '$250.00',
      historical: true,
      reason: null,
    });
  });

  function closedCycle() {
    const cycle = dashboard().snapshot.usage.creditUsage!.weeklyCycles![1];
    cycle.usage.referenceLimitUsd = 10 / 0.57;
    return cycle;
  }

  it.each([
    {
      complete: true,
      amount: 925.43,
      quota: '≈$1,468.94',
      formula: '23,135.75 cr ÷ 63%',
      label: 'Weekly estimate (historical reference)',
      translated: '整周额度估算（历史参考）',
    },
    {
      complete: false,
      amount: 1321.08,
      quota: '≈$2,096.95',
      formula: '33,027 cr ÷ 63%',
      label: 'Weekly estimate (partial pricing)',
      translated: '整周估算（部分计价）',
    },
  ])(
    'discloses the credit basis for $label without hiding pricing gaps or conflicts',
    async ({ complete, amount, quota, formula, label, translated }) => {
      const cycle = closedCycle();
      Object.assign(cycle.usage, {
        estimateComplete: complete,
        estimatedCostUsd: amount,
        referenceLimitUsd: amount / 0.63,
        quotaUsedPercent: 91,
      });
      Object.assign(cycle.usage.subscriptionEstimate!, {
        localCredits: amount * 25,
        sharedUsedPercent: 63,
        pricingComplete: complete,
        hiddenReason: complete ? 'conflict' : 'incompletePricing',
      });
      render(CycleUsageDetail, { title: 'Weekly plan equiv.', credits: true, cycles: [cycle] });
      const card = screen.getByRole('region');
      expect(within(card).getByText(label)).toBeVisible();
      expect(card).not.toHaveTextContent(
        /API|91%|Calculation basis|÷|2,500 credits|official quota/,
      );
      const total = within(card).getByRole('button', { name: quota });
      await fireEvent.mouseEnter(total);
      const basis = within(card).getByRole('tooltip', { name: 'Calculation basis' });
      expect(basis).toHaveTextContent(formula);
      expect(basis).toHaveTextContent('2,500 credits = $100');
      expect(basis).toHaveTextContent('Usage on other devices has not been subtracted.');
      expect(basis).toHaveTextContent('not an official quota');
      if (complete) expect(basis).toHaveTextContent('Quota readings conflict.');
      await fireEvent.mouseLeave(total);
      expect(basis).not.toBeInTheDocument();
      const local = within(card).getByRole('button', {
        name: complete ? '$925.43' : '$1,321.08 partial',
      });
      await fireEvent.focus(local);
      setLanguagePreference('simplifiedChinese');
      expect(within(card).getByText(translated)).toBeVisible();
      const localized = within(card).getByRole('tooltip', { name: '计算依据' });
      expect(localized).toHaveTextContent('本机用量 ÷ 共享已用比例');
      expect(localized).toHaveTextContent('共享进度未剔除其他设备的用量');
      expect(localized).toHaveTextContent('credit 价格可能不全，并非官方额度');
      if (complete) expect(localized).toHaveTextContent('额度读数存在冲突');
      await fireEvent.blur(local);
      expect(localized).not.toBeInTheDocument();
    },
  );

  it('requires a closed window and a matching cutoff, not just a valid reference amount', () => {
    const cycle = closedCycle();
    expect(subscriptionDetail({ ...cycle, endedAt: null })?.weekly).toBeNull();
    const estimate = cycle.usage.subscriptionEstimate!;
    for (const cutoff of [Date.parse(cycle.startedAt), Date.parse(cycle.endedAt!) + 1, NaN]) {
      estimate.cutoffMs = cutoff;
      expect(subscriptionDetail(cycle)?.weekly).toBeNull();
    }
    estimate.cutoffMs = Date.parse(cycle.endedAt!);
    cycle.endedAt = '2098-12-30T23:59:59Z';
    expect(subscriptionDetail(cycle)?.weekly).toBeNull();
  });

  it.each<Partial<SubscriptionEstimate>>([
    { sharedUsedPercent: null },
    { sharedUsedPercent: 0 },
    { sharedUsedPercent: 101 },
    { sharedUsedPercent: 56 },
    { localCredits: 0 },
    { localCredits: null },
    { localCredits: Infinity },
    { localCredits: 249 },
    { weeklyCredits: 1 },
  ])('rejects historical estimates with a conflicting basis: %j', (change) => {
    const cycle = closedCycle();
    Object.assign(cycle.usage.subscriptionEstimate!, change);
    expect(subscriptionDetail(cycle)).toMatchObject({ weekly: null, formula: null });
  });

  it.each([undefined, null, 0, -1, NaN, Infinity, 17 / 0.57])(
    'never infers a historical quota or accepts the API-based amount %s',
    (limit) => {
      const cycle = closedCycle();
      cycle.usage.referenceLimitUsd = limit;
      expect(subscriptionDetail(cycle)).toMatchObject({ weekly: null, formula: null });
    },
  );

  it.each<Partial<SubscriptionEstimate>>([
    { coverageComplete: false },
    { pricingComplete: false },
    { hiddenReason: 'pending' },
    { denominatorPercent: 4, suspectedExternalPp: 26, weeklyCredits: 6250 },
    { suspectedExternalPp: null },
    { sharedUsedPercent: 101 },
    { denominatorPercent: 19 },
    { weeklyCredits: 2500 },
    { weeklyCredits: null },
    { localCredits: null },
  ])('withholds inconsistent or unconfirmed quota: %j', (change) => {
    const cycle = dashboard().snapshot.usage.creditUsage!.weeklyCycles![0];
    Object.assign(cycle.usage.subscriptionEstimate!, change);
    expect(subscriptionDetail(cycle)?.weekly).toBeNull();
    expect(usageReading(cycle.usage, true)).not.toContain('quota');
  });

  function intervalDashboard() {
    const props = dashboard();
    const estimate = props.snapshot.usage.creditUsage!.weeklyCycles![0].usage.subscriptionEstimate!;
    estimate.denominatorPercent = null;
    estimate.suspectedExternalPp = null;
    estimate.weeklyCredits = 1000;
    estimate.interval = {
      startMs: Date.parse('2099-01-02T10:00:00Z'),
      startPercent: 25,
      localCredits: 50,
    };
    return props;
  }

  it('keeps non-zero interval estimates in detail and exposes the basis on focus', async () => {
    const { rows, ...props } = intervalDashboard();
    const local = '$10.00';
    const weekly = '≈$40.00';
    const reading = `${local} local · 30% shared`;
    expect(rows()[1]).toMatchObject({ value: reading });
    render(MetricRenderer, props);
    const trigger = screen.getByRole('button', { name: reading });
    expect(trigger).not.toHaveAttribute('data-tooltip');
    await fireEvent.click(trigger);
    const section = screen.getByRole('region').querySelector('section')!;
    const current = within(section);
    expect(current.getByText('Weekly estimate (interval)')).toBeVisible();
    expect(current.getByText(weekly)).toBeVisible();
    expect(current.getByText(local)).toBeVisible();
    expect(current.queryByText('50 cr ÷ 5%')).not.toBeInTheDocument();
    const amount = current.getByRole('button', { name: local });
    await fireEvent.focus(amount);
    expect(current.getByText('25% → 30%')).toBeVisible();
    expect(current.getByText('50 cr ÷ 5%')).toBeVisible();
    expect(current.getByText('2,500 credits = $100')).toBeVisible();
    const dateTime = new Intl.DateTimeFormat('en', {
      month: 'short',
      day: 'numeric',
      hour: '2-digit',
      minute: '2-digit',
    });
    const estimate = props.snapshot.usage.creditUsage!.weeklyCycles![0].usage.subscriptionEstimate!;
    for (const timestamp of [estimate.interval!.startMs, estimate.cutoffMs]) {
      expect(current.getByText(dateTime.format(timestamp).replace(/\s+/g, ' '))).toBeVisible();
    }
    expect(section).not.toHaveTextContent(/T\d\d:|Unknown|Suspected non-local/);
    setLanguagePreference('simplifiedChinese');
    expect(trigger).toHaveAccessibleName(`本机 ${local} · 共享已用 30%`);
    expect(current.getByText('整周额度估算（区间外推）')).toBeVisible();
    expect(current.getByText('区间用量 ÷ 共享增幅')).toBeVisible();
    expect(current.getByText('共享进度')).toBeVisible();
    expect(current.getByText('客户端分布')).toBeVisible();
    expect(current.getByText('2,500 credit = 100 美元')).toBeVisible();
    await fireEvent.blur(amount);
    expect(current.queryByText('50 cr ÷ 5%')).not.toBeInTheDocument();
  });

  function referenceDashboard() {
    const props = intervalDashboard();
    const cycle = props.snapshot.usage.creditUsage!.weeklyCycles![0];
    const estimate = cycle.usage.subscriptionEstimate!;
    estimate.reference = true;
    estimate.coverageComplete = false;
    estimate.localCredits = 18_500.75;
    estimate.sharedUsedPercent = 31;
    estimate.interval!.startPercent = 0;
    estimate.interval!.localCredits = 18_500.75;
    estimate.weeklyCredits = (18_500.75 * 100) / 31;
    return { props, cycle, estimate };
  }

  it('keeps strict, interval and observed-zero projections ahead of a historical reference', () => {
    const strict = dashboard().snapshot.usage.creditUsage!.weeklyCycles![0];
    const interval = intervalDashboard().snapshot.usage.creditUsage!.weeklyCycles![0];
    const { cycle: local } = referenceDashboard();
    for (const cycle of [strict, interval, local]) {
      cycle.endedAt = cycle.scheduledResetAt;
      const estimate = cycle.usage.subscriptionEstimate!;
      cycle.usage.referenceLimitUsd =
        estimate.localCredits! / 25 / (estimate.sharedUsedPercent! / 100);
    }
    expect(subscriptionDetail(strict)).toMatchObject({ weekly: '$50.00', historical: false });
    expect(subscriptionDetail(interval)).toMatchObject({ weekly: '$40.00', historical: false });
    expect(subscriptionDetail(local)).toMatchObject({
      weekly: '$2,387.19',
      historical: false,
      reference: true,
    });
  });

  it('labels the observed 0% reference and explains the subtotal only on demand', async () => {
    const {
      props: { rows, ...props },
    } = referenceDashboard();
    expect(rows()[1]).toMatchObject({ value: '$740.03 local · 31% shared' });
    render(MetricRenderer, props);
    await fireEvent.click(screen.getByRole('button', { name: '$740.03 local · 31% shared' }));
    const card = screen.getByRole('region');
    const current = within(card.querySelector('section')!);
    setLanguagePreference('simplifiedChinese');
    expect(current.getByText('订阅用量等值')).toBeVisible();
    expect(current.getByText('整周额度估算（按本机记录）')).toBeVisible();
    expect(current.getByText('≈$2,387.19')).toBeVisible();
    expect(card).not.toHaveTextContent(/计算依据|统计截止|2,500 credit|API|区间外推|从 0% 起/);
    const amount = current.getByRole('button', { name: '$740.03' });
    await fireEvent.mouseEnter(amount);
    setLanguagePreference('simplifiedChinese');
    const basis = current.getByRole('tooltip', { name: '计算依据' });
    expect(basis).toHaveTextContent('统计截止');
    expect(basis).toHaveTextContent('本机 credit 小计');
    expect(basis).toHaveTextContent('18,500.75 cr');
    expect(basis).toHaveTextContent('0% → 31%');
    expect(basis).toHaveTextContent('18,500.75 cr ÷ 31%');
    expect(basis).toHaveTextContent('2,500 credit = 100 美元');
    expect(basis).toHaveTextContent(/OMP.*其他设备.*不保证完整/);
    await fireEvent.mouseLeave(amount);
    expect(basis).not.toBeInTheDocument();
    await fireEvent.click(amount);
    expect(current.getByRole('tooltip')).toBeVisible();
    await fireEvent.pointerDown(card);
    expect(current.queryByRole('tooltip')).not.toBeInTheDocument();
  });

  it.each<Partial<SubscriptionEstimate>>([
    { reference: false },
    { reference: undefined },
    { pricingComplete: false },
    { coverageComplete: true },
    { hiddenReason: 'conflict' },
    { denominatorPercent: 31 },
    { suspectedExternalPp: 0 },
    { sharedUsedPercent: 4, weeklyCredits: 18_500.75 * 25 },
    { weeklyCredits: Infinity },
    { weeklyCredits: 18_500.75 },
    { cutoffMs: NaN },
  ])('rejects inconsistent reference projection: %j', (change) => {
    const { cycle, estimate } = referenceDashboard();
    Object.assign(estimate, change);
    expect(subscriptionDetail(cycle)).toMatchObject({
      weekly: null,
      reference: false,
      formula: null,
    });
  });

  it('shows a supplied local reference at exactly 5% without claiming full coverage', () => {
    const { cycle, estimate } = referenceDashboard();
    Object.assign(estimate, {
      interval: null,
      localCredits: 250,
      sharedUsedPercent: 5,
      weeklyCredits: 5000,
    });
    expect(subscriptionDetail(cycle)).toMatchObject({
      weekly: '$200.00',
      reference: true,
      reason: null,
      formula: '250 cr ÷ 5%',
    });
  });

  it('supports full-cycle local-records reference without requiring an OMP 0% interval', async () => {
    const { cycle, estimate } = referenceDashboard();
    estimate.interval = null;
    expect(subscriptionDetail(cycle)).toMatchObject({
      weekly: '$2,387.19',
      reference: true,
      historical: false,
      formula: '18,500.75 cr ÷ 31%',
    });
    render(CycleUsageDetail, { title: 'Weekly plan equiv.', credits: true, cycles: [cycle] });
    const card = screen.getByRole('region');
    expect(within(card).getByText('Weekly estimate (local records)')).toBeVisible();
    const total = within(card).getByRole('button', { name: '≈$2,387.19' });
    await fireEvent.mouseEnter(total);
    const basis = within(card).getByRole('tooltip', { name: 'Calculation basis' });
    expect(basis).toHaveTextContent('Local credits ÷ shared usage');
    expect(basis).toHaveTextContent('18,500.75 cr ÷ 31%');
    expect(basis).toHaveTextContent('Based on local records in this cycle.');
    setLanguagePreference('simplifiedChinese');
    expect(within(card).getByText('整周额度估算（按本机记录）')).toBeVisible();
    expect(within(card).getByRole('tooltip', { name: '计算依据' })).toHaveTextContent(
      '按本周期已记录的本机用量估算。',
    );
  });

  it('shows partial-pricing reference on open cycles when pricing is incomplete', () => {
    const cycle = closedCycle();
    cycle.endedAt = null;
    Object.assign(cycle.usage, {
      estimateComplete: false,
      estimatedCostUsd: 100,
      referenceLimitUsd: 100 / 0.5,
    });
    Object.assign(cycle.usage.subscriptionEstimate!, {
      localCredits: 2500,
      sharedUsedPercent: 50,
      pricingComplete: false,
      hiddenReason: 'incompletePricing',
    });
    expect(subscriptionDetail(cycle)).toMatchObject({
      weekly: '$200.00',
      historical: true,
      formula: '2,500 cr ÷ 50%',
    });
  });

  it('requires the reference to start at an observed zero within this cycle', () => {
    const { cycle, estimate } = referenceDashboard();
    estimate.interval!.startPercent = 1;
    estimate.weeklyCredits = (18_500.75 * 100) / 30;
    expect(subscriptionDetail(cycle)?.weekly).toBeNull();
    estimate.interval!.startPercent = 0;
    estimate.interval!.startMs = Date.parse(cycle.startedAt) - 1;
    estimate.weeklyCredits = (18_500.75 * 100) / 31;
    expect(subscriptionDetail(cycle)?.weekly).toBeNull();
  });

  it('marks an incomplete subtotal but keeps the independently priced interval', () => {
    const cycle = intervalDashboard().snapshot.usage.creditUsage!.weeklyCycles![0];
    cycle.usage.subscriptionEstimate!.pricingComplete = false;
    expect(subscriptionDetail(cycle)).toMatchObject({
      local: '$10.00 partial',
      weekly: '$40.00',
      formula: '50 cr ÷ 5%',
    });
  });

  it.each<Partial<SubscriptionEstimate>>([
    { hiddenReason: 'mixed' },
    { coverageComplete: false },
    { denominatorPercent: 5 },
    { suspectedExternalPp: 0 },
    { localCredits: 49 },
    { sharedUsedPercent: null },
    { sharedUsedPercent: 101 },
    { weeklyCredits: null },
    { weeklyCredits: 5000 },
    { cutoffMs: Date.parse('2099-01-02T10:00:00Z') },
    { cutoffMs: Date.parse('2099-01-08T00:00:00Z') },
    { cutoffMs: NaN },
  ])('rejects an unpaired or unsafe interval: %j', (change) => {
    const cycle = intervalDashboard().snapshot.usage.creditUsage!.weeklyCycles![0];
    Object.assign(cycle.usage.subscriptionEstimate!, change);
    expect(subscriptionDetail(cycle)).toMatchObject({ weekly: null, formula: null });
  });

  it.each([
    { startMs: Date.parse('2098-12-30T23:59:59Z') },
    { startMs: NaN },
    { startPercent: 25.001, localCredits: 49.99 },
    { startPercent: 0, localCredits: 300 },
    { startPercent: NaN },
    { localCredits: 0 },
    { localCredits: Infinity },
    { localCredits: 250 },
  ])('does not substitute the full subtotal for invalid interval data: %j', (change) => {
    const cycle = intervalDashboard().snapshot.usage.creditUsage!.weeklyCycles![0];
    Object.assign(cycle.usage.subscriptionEstimate!.interval!, change);
    expect(subscriptionDetail(cycle)).toMatchObject({ weekly: null, formula: null });
  });

  it('omits absent readings without turning shared progress or local usage into zero', () => {
    const period = dashboard().snapshot.usage.creditUsage!.weeklyCycle!;
    period.subscriptionEstimate!.localCredits = null;
    expect(usageReading(period, true)).toBe('30% shared');
    period.subscriptionEstimate!.sharedUsedPercent = null;
    expect(usageReading(period, true)).toBe('1M tokens');
    period.subscriptionEstimate!.sharedUsedPercent = 0;
    expect(usageReading(period, true)).toBe('0% shared');
  });

  // Standard Astra 6.3: 100K fresh input + 60K of each write TTL + cached reads + 10K output.
  // These are the independent server subtotals, not a second implementation of the rate card.
  it.each([
    { prompt: 272_000, api: 3.0208, equivalent: 2.1808, apiText: '$3.02' },
    { prompt: 272_001, api: 5.8416008, equivalent: 2.1808004, apiText: '$5.84' },
  ])(
    'does not transfer API write and long-context premiums at $prompt tokens',
    async ({ prompt, api, equivalent, apiText }) => {
      const { snapshot, settings, catalog } = dashboard();
      const usage = snapshot.usage;
      usage.today = { ...usage.today!, estimatedCostUsd: api, tokens: prompt + 10_000 };
      usage.creditUsage!.today = { ...usage.today, estimatedCostUsd: equivalent };
      const props = {
        providers: [{ id: 'codex', usage }],
        settings,
        catalog,
        onChange: vi.fn(),
        onShare: vi.fn(() => true),
      };
      const view = render(TotalSpend, props);
      const legend = view.container.querySelector('.spend-legend')!;
      expect(legend).not.toHaveTextContent(apiText);
      const reading = within(legend as HTMLElement).getByText('$2.18');
      expect(reading.dataset.tooltip).toContain('$2.18 · Subscription equivalent');
      expect(reading.dataset.tooltip).not.toContain('API');
      await fireEvent.click(screen.getByRole('button', { name: 'Share Cost Screenshot' }));
      expect(props.onShare).toHaveBeenCalledWith(
        expect.objectContaining({ centerValue: equivalent }),
      );
    },
  );
});
