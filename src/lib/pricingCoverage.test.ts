import { cleanup, fireEvent, render, screen, within } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { codexState, providerCatalogIndex, settingsState } from '../test/appFixtures';
import { subscriptionFixture } from '../test/subscriptionFixture';
import MetricRenderer from './MetricRenderer.svelte';
import { ProviderCatalogIndex } from './metrics';
import CycleUsageDetail from './CycleUsageDetail.svelte';
import TotalSpend from './TotalSpend.svelte';
import UsageMetric from './UsageMetric.svelte';
import { costReading, usageReading } from './costDisplay';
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

function renderSpend(
  period: UsagePeriod,
  credits: boolean,
  metric: AppSettings['totalSpendMetric'] = 'cost',
) {
  return render(TotalSpend, {
    providers: providers(period),
    settings: {
      ...settingsState.settings,
      costDisplay: credits ? 'codexCredits' : 'apiUsd',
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

  it('never extrapolates from a partial subtotal', () => {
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
    expect(screen.getByText('quota unavailable')).toBeVisible();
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

  it('retains tokens in the cost overview when every request is unpriced', () => {
    renderSpend(unknown, credits);
    expect(screen.getByText('2K tokens')).toBeVisible();
    expect(screen.getByText('No cost data for this period')).toBeVisible();
    expect(
      screen.getByText(credits ? 'Partial credit estimate' : 'Partial cost estimate'),
    ).toBeVisible();
  });

  it('labels the overview subtotal and provider legend as partial', () => {
    renderSpend({ ...unknown, estimatedCostUsd: 2 }, credits);
    expect(screen.getByText(`${costReading(2, credits)} partial`)).toBeVisible();
    expect(
      screen.getByText(credits ? 'Partial credit estimate' : 'Partial cost estimate'),
    ).toBeVisible();
  });

  it('does not present partial cost divided by all tokens as a rate', () => {
    renderSpend({ ...unknown, estimatedCostUsd: 2 }, credits, 'costPerMillion');
    expect(screen.getByText('No cost-per-token data for this period')).toBeVisible();
    expect(screen.getByText('Average covers fully priced providers only')).toBeVisible();
    expect(screen.getByText('2K tokens')).toBeVisible();
  });

  it('exports tokens and explicitly partial provider amounts', () => {
    const snapshot = structuredClone(codexState.snapshot!);
    snapshot.usage = providers(unknown)[0].usage;
    const settings = {
      ...settingsState.settings,
      costDisplay: credits ? ('codexCredits' as const) : ('apiUsd' as const),
    };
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
    snapshot.usage.today = { ...unknown, estimatedCostUsd: 2 };
    snapshot.usage.creditUsage = history(snapshot.usage.today);
    expect(rows().find((row) => row.kind === 'text' && row.label === 'Today')).toMatchObject({
      value: `${costReading(2, credits)} partial · 2K tokens`,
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
          'codexCredits',
        ),
        metric,
        period: 'today',
      });
      expect(drawn).toContain(metric === 'cost' ? 'Partial estimate' : 'Priced subset only');
      expect(drawn).toContain(metric === 'cost' ? '54.52 cr' : 'cr/MTok');
      expect(drawn.join(' ')).not.toContain('$');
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
      rows: (display: AppSettings['costDisplay']) =>
        buildProviderShareRows(
          catalog,
          snapshot,
          layout,
          { ...settings, costDisplay: display },
          now,
        ),
    };
  }

  it.each([
    [true, true],
    [false, true],
    [true, false],
    [false, false],
  ])(
    'separates API coverage %s from credit coverage %s on switch and export',
    async (apiComplete, pricingComplete) => {
      vi.useFakeTimers();
      const { rows, ...props } = dashboard(apiComplete, pricingComplete);
      const { snapshot, settings } = props;
      const providers = [{ id: snapshot.providerId, usage: snapshot.usage }];
      const apiReading = pricingComplete ? '~$50.00 quota · $10.00' : '$10.00 partial · 30% shared';
      const creditReading = pricingComplete
        ? '~1,250 cr quota · 250 cr'
        : '250 cr partial · 30% shared';
      const apiSubtotal = `API subtotal at cutoff: $17.00${apiComplete ? '' : ' partial'}`;
      const card = render(MetricRenderer, props);
      const trigger = screen.getByRole('button', { name: apiReading });
      expect(trigger.dataset.tooltip).toContain('Subscription equivalent');
      expect(trigger.dataset.tooltip).toContain(apiSubtotal);
      expect(trigger.dataset.tooltip).not.toContain('$999');
      expect(rows('apiUsd')[1]).toMatchObject({ label: 'Weekly plan equiv.', value: apiReading });
      expect(rows('codexCredits')[1]).toMatchObject({
        label: 'Weekly Credits',
        value: creditReading,
      });
      expect(rows('apiUsd')[0]).toEqual(rows('codexCredits')[0]);
      await fireEvent.mouseEnter(trigger);
      await vi.advanceTimersByTimeAsync(400);
      const detail = screen.getByRole('tooltip');
      const current = within(detail.querySelector('section')!);
      expect(current.getByText(apiSubtotal)).toBeVisible();
      expect(current.getByText('Shared usage: 30%')).toBeVisible();
      expect(current.getByText('Suspected non-local usage: 10 pp')).toBeVisible();
      expect(current.getByText('Estimation denominator: 20%')).toBeVisible();
      expect(detail).toHaveTextContent('Suspected non-local usage: Unknown');
      expect(detail).toHaveTextContent('Estimation denominator: Unknown');
      expect(detail).toHaveTextContent('Quota hidden: Unconfirmed change in shared usage.');
      expect(detail).not.toHaveTextContent('$999');
      if (!pricingComplete)
        expect(detail).toHaveTextContent('Quota hidden: Credit pricing is incomplete.');
      const point = within(detail).getByRole('status');
      expect(point).toHaveTextContent('30%');
      expect(point).not.toHaveTextContent('20%');
      await fireEvent.click(current.getByRole('button', { name: 'Show cycle model usage' }));
      expect(within(detail).getByRole('dialog')).toHaveTextContent(
        apiComplete ? /\$17\.00\s*100%/ : /\$17\.00\s*partial/,
      );
      await card.rerender({ ...props, settings: { ...settings, costDisplay: 'codexCredits' } });
      expect(trigger).toHaveAccessibleName(creditReading);
      expect(point).toHaveTextContent('30%');
      expect(detail).not.toHaveTextContent('API subtotal');
      expect(detail).not.toHaveTextContent('$17');
      expect(within(detail).getByRole('dialog')).toHaveTextContent(
        pricingComplete ? /250 cr\s*100%/ : /250 cr\s*partial/,
      );
      await card.rerender(props);
      expect(trigger).toHaveAccessibleName(apiReading);
      expect(detail).toHaveTextContent(apiSubtotal);
      expect(projectSpend(providers, 'today', 'cost', 'apiUsd')).toMatchObject({
        credits: false,
        centerValue: 5.8416008,
        estimateComplete: apiComplete,
      });
      expect(projectSpend(providers, 'today', 'cost', 'codexCredits')).toMatchObject({
        credits: true,
        centerValue: 2.1808004,
        estimateComplete: pricingComplete,
      });
      expect(projectSpend(providers, 'today', 'tokens', 'codexCredits')).toEqual(
        projectSpend(providers, 'today', 'tokens', 'apiUsd'),
      );
    },
  );

  it.each([null, undefined])(
    'never relabels API history when the entire credit branch is %s',
    (missing) => {
      const { rows, ...props } = dashboard();
      props.snapshot.usage.creditUsage = missing;
      props.snapshot.providerId = 'codex@second';
      props.settings.costDisplay = 'codexCredits';
      render(MetricRenderer, props);
      const trigger = screen.getByRole('button', { name: 'Credit estimate unavailable' });
      expect(trigger).toBeDisabled();
      expect(trigger).not.toHaveAttribute('data-tooltip');
      expect(rows('codexCredits').slice(1)).toMatchObject([
        { value: 'Credit estimate unavailable' },
        { value: 'Credit estimate unavailable' },
      ]);
      const providers = [{ id: props.snapshot.providerId, usage: props.snapshot.usage }];
      const options = {
        providers,
        catalog: props.catalog,
        settings: props.settings,
        onChange: vi.fn(),
        onShare: vi.fn(),
      };
      render(TotalSpend, options);
      expect(screen.getByText('Partial credit estimate')).toBeVisible();
      expect(screen.getByText('No cost data for this period')).toBeVisible();
      setLanguagePreference('simplifiedChinese');
      expect(trigger).toHaveAccessibleName('暂无 credit 估算');
      expect(screen.getByText('credit 为部分估算')).toBeVisible();
      expect(screen.getByText('此期间暂无费用数据')).toBeVisible();
      setLanguagePreference('english');
      expect(screen.getByText('No cost data for this period')).toBeVisible();
      expect(projectSpend(providers, 'today', 'cost', 'codexCredits')).toMatchObject({
        centerValue: null,
        estimateComplete: false,
      });
      expect(projectSpend(providers, 'today', 'cost', 'apiUsd').centerValue).toBe(5.8416008);
    },
  );

  it('uses the independent shared percentage, including unknown, even if the old field differs', () => {
    const { snapshot } = dashboard();
    const cycle = snapshot.usage.weeklyCycles![0];
    cycle.usage.quotaUsedPercent = 91;
    const estimate = cycle.usage.subscriptionEstimate!;
    estimate.sharedUsedPercent = null;
    estimate.suspectedExternalPp = null;
    estimate.denominatorPercent = null;
    estimate.hiddenReason = 'coldStart';
    render(CycleUsageDetail, { title: 'Weekly plan equiv.', cycles: [cycle] });
    expect(screen.getByRole('status')).toHaveTextContent('Unknown');
    expect(screen.getByText('Shared usage: Unknown')).toBeVisible();
    expect(screen.getByText('Suspected non-local usage: Unknown')).toBeVisible();
    expect(screen.getByText('Estimation denominator: Unknown')).toBeVisible();
    expect(screen.getByRole('tooltip')).not.toHaveTextContent('91%');
    setLanguagePreference('simplifiedChinese');
    expect(screen.getByText('共享已用：未知')).toBeVisible();
    expect(screen.getByText('疑似非本机用量：未知')).toBeVisible();
    expect(screen.getByText('未显示估算额度：重置后观测不足。')).toBeVisible();
  });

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
    const period = dashboard().snapshot.usage.weeklyCycle!;
    Object.assign(period.subscriptionEstimate!, change);
    for (const credits of [true, false]) {
      const reading = usageReading(period, credits);
      expect(reading).not.toContain('quota');
      expect(reading).toContain('shared');
    }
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
      expect(view.container.querySelector('.spend-legend')).toHaveTextContent(apiText);
      await view.rerender({ ...props, settings: { ...settings, costDisplay: 'codexCredits' } });
      const reading = screen.getByText('54.52 cr');
      expect(reading.dataset.tooltip).toContain('$2.18 USD · Subscription equivalent');
      expect(reading.dataset.tooltip).not.toContain('API');
      await fireEvent.click(screen.getByRole('button', { name: 'Share Cost Screenshot' }));
      expect(props.onShare).toHaveBeenCalledWith(
        expect.objectContaining({ centerValue: equivalent, credits: true }),
      );
      await view.rerender(props);
      expect(view.container.querySelector('.spend-legend')).toHaveTextContent(apiText);
    },
  );
});
