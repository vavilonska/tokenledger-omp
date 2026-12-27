import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  antigravityState,
  codexState,
  providerCatalogIndex,
  settingsState,
} from '../test/appFixtures';
import Dashboard from './Dashboard.svelte';
import MetricRenderer from './MetricRenderer.svelte';
import ProviderIcon from './ProviderIcon.svelte';
import UsageTrend from './UsageTrend.svelte';

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe('native visual contract', () => {
  it.each([
    'claude',
    'codex',
    'cursor',
    'antigravity',
    'copilot',
    'devin',
    'grok',
    'opencode',
    'openrouter',
    'zai',
  ])('packages the exact %s provider icon', (providerId) => {
    const { container } = render(ProviderIcon, { providerId });
    const icon = container.querySelector('.provider-icon');
    expect(icon).not.toBeNull();
    const path = icon?.querySelector('path')?.getAttribute('d');
    expect(path?.length).toBeGreaterThan(10);
  });

  it('renders provider marks with their intended brand treatment', () => {
    const claude = render(ProviderIcon, { providerId: 'claude' });
    expect(claude.container.querySelector('path')).toHaveAttribute('fill', '#DE7356');
    cleanup();
    const codex = render(ProviderIcon, { providerId: 'codex' });
    expect(codex.container.querySelector('path')).toHaveAttribute('fill', 'currentColor');
    cleanup();
    const copilot = render(ProviderIcon, { providerId: 'copilot' });
    expect(copilot.container.querySelector('path')).toHaveAttribute('fill', 'currentColor');
    cleanup();
    const cursor = render(ProviderIcon, { providerId: 'cursor' });
    expect(cursor.container.querySelector('path')).toHaveAttribute('fill', 'currentColor');
    cleanup();
    const devin = render(ProviderIcon, { providerId: 'devin' });
    expect(devin.container.querySelector('path')).toHaveAttribute('fill', 'currentColor');
    cleanup();
    const antigravity = render(ProviderIcon, { providerId: 'antigravity' });
    expect(antigravity.container.querySelector('path')).toHaveAttribute('fill', '#4285F4');
    cleanup();
    const grok = render(ProviderIcon, { providerId: 'grok' });
    expect(grok.container.querySelector('path')).toHaveAttribute('fill', 'currentColor');
    cleanup();
    const opencode = render(ProviderIcon, { providerId: 'opencode' });
    expect(opencode.container.querySelector('path')).toHaveAttribute('fill', 'currentColor');
    cleanup();
    const openrouter = render(ProviderIcon, { providerId: 'openrouter' });
    expect(openrouter.container.querySelector('path')).toHaveAttribute('fill', 'currentColor');
    cleanup();
    const zai = render(ProviderIcon, { providerId: 'zai' });
    expect(zai.container.querySelector('path')).toHaveAttribute('fill', 'currentColor');
  });

  it('reuses the Claude mark for Claude account cards', () => {
    const claude = render(ProviderIcon, { providerId: 'claude' });
    const account = render(ProviderIcon, { providerId: 'claude@1234abcd' });

    expect(account.container.innerHTML).toBe(claude.container.innerHTML);
  });

  it('uses the shared hover dwell and grace timing for Usage Trend details', async () => {
    vi.useFakeTimers({ now: new Date(2026, 6, 10, 12) });
    const date = '2026-07-10';
    render(UsageTrend, {
      daily: [{ date, tokens: 42_000, estimatedCostUsd: 0.21, estimateComplete: true }],
      sourceNote: 'From your Codex logs (estimated)',
    });
    const chart = screen.getByRole('group', { name: 'Usage trend chart details' });

    await fireEvent.mouseEnter(chart);
    await vi.advanceTimersByTimeAsync(399);
    expect(screen.queryByRole('complementary')).not.toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(1);
    expect(screen.getByText('Peak · Jul 10')).toBeVisible();
    expect(screen.getByText('$0.21 · 42K tokens')).toBeVisible();
    expect(screen.getByText('From your Codex logs (estimated)')).toBeInTheDocument();

    await fireEvent.mouseLeave(chart);
    await vi.advanceTimersByTimeAsync(179);
    expect(screen.getByText('Peak · Jul 10')).toBeVisible();
    await vi.advanceTimersByTimeAsync(1);
    expect(screen.queryByRole('complementary')).not.toBeInTheDocument();
  });

  it('bridges the hover gap and restores the peak after inspecting a day', async () => {
    vi.useFakeTimers({ now: new Date(2026, 6, 10, 12) });
    render(UsageTrend, {
      daily: [
        { date: '2026-07-09', tokens: 42_000, estimatedCostUsd: 0.21, estimateComplete: true },
        { date: '2026-07-10', tokens: 500, estimatedCostUsd: 0.01, estimateComplete: true },
      ],
      sourceNote: 'From your Codex logs (estimated)',
    });
    const chart = screen.getByRole('group', { name: 'Usage trend chart details' });
    await fireEvent.mouseEnter(chart);
    await vi.advanceTimersByTimeAsync(400);
    const detail = screen.getByRole('complementary');
    expect(detail).toHaveTextContent('Peak · Jul 9');
    await fireEvent.mouseLeave(chart);
    await vi.advanceTimersByTimeAsync(120);
    await fireEvent.mouseEnter(detail);
    await vi.advanceTimersByTimeAsync(200);
    const bars = detail.querySelectorAll<HTMLElement>('.trend-detail__bars i');
    await fireEvent.mouseEnter(bars[bars.length - 1]);
    expect(screen.getByText('$0.01 · 500 tokens')).toBeVisible();
    expect(detail.querySelector('header')).toHaveTextContent('Jul 10');
    expect(detail.querySelectorAll('.trend-detail__bars i.muted')).toHaveLength(30);
    await fireEvent.mouseLeave(detail.querySelector('.trend-detail__bars')!);
    expect(detail).toHaveTextContent('Peak · Jul 9');
    expect(screen.getByText('$0.21 · 42K tokens')).toBeInTheDocument();
    await fireEvent.mouseLeave(detail);
    await vi.advanceTimersByTimeAsync(180);
    expect(detail).not.toBeInTheDocument();
  });

  it.each([
    { hasPrice: true, reading: '$2.13 partial · 2.1M tokens' },
    { hasPrice: false, reading: '2.1M tokens' },
  ])(
    'keeps daily tokens without substituting Codex API prices ($hasPrice)',
    async ({ hasPrice, reading }) => {
      vi.useFakeTimers({ now: new Date(2026, 6, 10, 12) });
      const snapshot = structuredClone(codexState.snapshot!);
      if (hasPrice) snapshot.usage.creditUsage!.daily[0].estimateComplete = false;
      else snapshot.usage.creditUsage = null;
      const settings = settingsState.settings;
      render(MetricRenderer, {
        catalog: providerCatalogIndex,
        snapshot,
        settings,
        layout: settings.providers[0].metrics.find(({ id }) => id === 'codex.trend')!,
        now: Date.now(),
        onSettingsChange: vi.fn(),
      });
      await fireEvent.mouseEnter(screen.getByRole('group', { name: 'Usage trend chart details' }));
      await vi.advanceTimersByTimeAsync(400);
      const detail = screen.getByRole('complementary');
      expect(detail).toHaveTextContent(reading);
      expect(detail).toHaveTextContent('Subscription equivalent');
      expect(detail).not.toHaveTextContent('$3.84');
      await fireEvent.mouseEnter(detail.querySelector('.trend-detail__bars i:last-child')!);
      expect(screen.getByText(reading)).toBeVisible();
    },
  );

  it.each([
    ['codex', 'alwaysVisible'],
    ['codex', 'onDemand'],
    ['antigravity', 'alwaysVisible'],
    ['antigravity', 'onDemand'],
  ] as const)('keeps the %s %s trend outside clipping ancestors', async (id, section) => {
    vi.useFakeTimers({ now: new Date(2026, 6, 10, 12) });
    vi.spyOn(window, 'innerHeight', 'get').mockReturnValue(400);
    vi.spyOn(window, 'innerWidth', 'get').mockReturnValue(320);
    const state = structuredClone(id === 'codex' ? codexState : antigravityState);
    if (id === 'antigravity') {
      state.snapshot!.usage.daily = [
        { date: '2026-07-10', tokens: 12_000, estimatedCostUsd: 1.3, estimateComplete: true },
      ];
    }
    const provider = {
      ...settingsState.settings.providers[0],
      id,
      expanded: true,
      metrics: [{ id: `${id}.trend`, enabled: true, section, pinned: false }],
    };
    const settings = { ...settingsState.settings, showTotalSpend: false, providers: [provider] };
    const noop = () => {};
    const { container, rerender } = render(Dashboard, {
      settings,
      viewState: { providers: { [id]: state } },
      now: Date.now(),
      catalog: providerCatalogIndex,
      renamableProviderIds: [],
      reducedMotion: true,
      updateStatus: null,
      installingUpdate: false,
      updateProgress: null,
      updateError: null,
      onSettingsChange: noop,
      onCustomizationChange: noop,
      onReorderStart: noop,
      onReorderEnd: noop,
      onCustomize: noop,
      onOpenProviderCustomize: noop,
      onRenameProvider: noop,
      onShare: noop,
      onShareTotal: () => false,
      onRefresh: noop,
      onOpenProviderLink: noop,
      onContentMorph: noop,
      onInstallUpdate: noop,
      onOpenUpdatePage: noop,
    });
    const chart = screen.getByRole('group', { name: 'Usage trend chart details' });
    const bounds = vi.spyOn(chart, 'getBoundingClientRect');
    bounds.mockReturnValue(new DOMRect(160, 16, 158, 18));
    vi.spyOn(HTMLElement.prototype, 'offsetHeight', 'get').mockReturnValue(180);
    vi.spyOn(HTMLElement.prototype, 'offsetWidth', 'get').mockReturnValue(240);
    await fireEvent.mouseEnter(chart);
    await vi.advanceTimersByTimeAsync(400);
    const detail = screen.getByRole('complementary');
    expect(container).not.toContainElement(detail);
    expect(detail).toHaveStyle({ top: '46px', left: '72px' });
    expect(detail.querySelector('.trend-detail__axis')).toHaveTextContent(/Jun 10\s*Jul 10/);
    expect(detail).toHaveTextContent(id === 'codex' ? '$2.13 · 2.1M tokens' : '$1.30 · 12K tokens');
    expect(detail).toHaveTextContent(
      id === 'codex'
        ? 'Subscription equivalent'
        : 'Observed Antigravity usage · API list price estimate',
    );

    bounds.mockReturnValue(new DOMRect(48, 360, 150, 18));
    window.dispatchEvent(new Event('resize'));
    expect(detail).toHaveStyle({ top: '168px', left: '8px' });
    await fireEvent.scroll(container);
    expect(detail).not.toBeInTheDocument();
    await fireEvent.mouseEnter(chart);
    await vi.advanceTimersByTimeAsync(400);
    expect(screen.getByRole('complementary')).toHaveStyle({ top: '168px' });
    await rerender({
      settings: {
        ...settings,
        providers: [{ ...provider, expanded: false, enabled: section === 'onDemand' }],
      },
    });
    await vi.advanceTimersByTimeAsync(400);
    expect(screen.queryByRole('complementary')).not.toBeInTheDocument();
  });
});
