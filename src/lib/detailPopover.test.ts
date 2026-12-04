import { cleanup, fireEvent, render, screen } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { codexState, providerCatalogIndex, settingsState } from '../test/appFixtures';
import Dashboard from './Dashboard.svelte';
import DetailPopoverHost from './DetailPopoverHost.svelte';
import type { DetailInteraction, DetailPresentation, DetailRequest } from './detailPopoverProtocol';
import type { ResetCycleUsage, UsagePeriod } from './types';
import UsageMetric from './UsageMetric.svelte';

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({
  invoke: mocks.invoke,
  Channel: class {
    constructor(readonly onmessage: (message: DetailPresentation | null) => void) {}
  },
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: mocks.listen }));

const period: UsagePeriod = {
  tokens: 1_200,
  estimatedCostUsd: 0.12,
  costEstimated: true,
  estimateComplete: true,
  modelBreakdown: {
    models: [{ model: 'local-model', totalTokens: 1_200, costUsd: 0.12 }],
    sourceNote: 'Fixture usage',
  },
};
const cycles: ResetCycleUsage[] = [
  {
    startedAt: '2026-01-01T00:00:00Z',
    scheduledResetAt: '2026-01-01T05:00:00Z',
    usage: period,
    modelUsage: [{ model: 'local-model', totalTokens: 1_200, requestCount: 3 }],
  },
];

type Deliver = (event: { payload: DetailInteraction }) => void;
const openRequests = () =>
  mocks.invoke.mock.calls.flatMap(([name, args]) =>
    name === 'detail_open' ? [args.request as DetailRequest] : [],
  );

let deliver: Deliver;
const unlisten = vi.fn();

beforeEach(() => {
  vi.useFakeTimers();
  Object.defineProperty(window, '__TAURI_INTERNALS__', { value: {}, configurable: true });
  mocks.invoke.mockReset().mockResolvedValue(undefined);
  mocks.listen.mockReset().mockImplementation(async (_name, handler: Deliver) => {
    deliver = handler;
    return unlisten;
  });
  unlisten.mockClear();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  Reflect.deleteProperty(window, '__TAURI_INTERNALS__');
  delete document.documentElement.dataset.theme;
  delete document.documentElement.dataset.density;
  document.documentElement.lang = '';
});

describe('desktop detail popover', () => {
  it('opens the original model data at the complete row and bridges the hover gap', async () => {
    document.documentElement.dataset.theme = 'dark';
    document.documentElement.dataset.density = 'compact';
    document.documentElement.lang = 'zh-CN';
    render(UsageMetric, { label: 'Yesterday', period });
    const trigger = screen.getByRole('button');
    const row = trigger.parentElement!;
    vi.spyOn(row, 'getBoundingClientRect').mockReturnValue(new DOMRect(6, 120, 292, 26));

    await fireEvent.mouseEnter(trigger);
    await vi.advanceTimersByTimeAsync(399);
    expect(openRequests()).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    const [opened] = openRequests();
    expect(opened).toMatchObject({
      anchor: { x: 6, y: 120, width: 292, height: 26 },
      appearance: { theme: 'dark', density: 'compact', language: 'zh-CN' },
      content: { kind: 'model', title: 'Yesterday', breakdown: period.modelBreakdown },
      focus: false,
    });
    expect(mocks.listen).toHaveBeenCalledWith('detail-popover-interaction', expect.any(Function), {
      target: 'main',
    });
    expect(trigger).toHaveAttribute('aria-expanded', 'true');
    expect(screen.queryByRole('tooltip')).not.toBeInTheDocument();

    await fireEvent.mouseLeave(trigger);
    await fireEvent.mouseLeave(row);
    await vi.advanceTimersByTimeAsync(200);
    deliver({ payload: { id: opened.id, kind: 'enter' } });
    await vi.advanceTimersByTimeAsync(500);
    expect(trigger).toHaveAttribute('aria-expanded', 'true');
    expect(mocks.invoke).not.toHaveBeenCalledWith('detail_close', { id: opened.id });

    deliver({ payload: { id: opened.id, kind: 'leave' } });
    await vi.advanceTimersByTimeAsync(300);
    expect(trigger).toHaveAttribute('aria-expanded', 'false');
    expect(mocks.invoke).toHaveBeenCalledWith('detail_close', { id: opened.id });
    expect(unlisten).toHaveBeenCalledOnce();
  });

  it('retains only the latest update while native presentation is pending', async () => {
    let resolve!: () => void;
    mocks.invoke.mockReturnValueOnce(new Promise<void>((done) => (resolve = done)));
    const { rerender } = render(UsageMetric, { label: 'Today', period, cycles });
    await fireEvent.click(screen.getByRole('button'));
    const [opened] = openRequests();

    await rerender({ label: 'Today', period, cycles: [{ ...cycles[0], modelUsage: [] }] });
    const updated = [{ ...cycles[0], modelUsage: null }];
    await rerender({ label: 'Today', period, cycles: updated });
    expect(openRequests()).toHaveLength(1);

    resolve();
    await vi.advanceTimersByTimeAsync(0);
    expect(openRequests()).toHaveLength(2);
    expect(openRequests().at(-1)).toMatchObject({
      id: opened.id,
      content: { kind: 'cycle', cycles: updated },
    });
  });

  it('requires fresh native confirmation for a new reset generation at the same expiry', async () => {
    let present!: (presentation: DetailPresentation | null) => void;
    let presentedId: number | undefined;
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === 'detail_ready') {
        present = args.content.onmessage;
      } else if (command === 'detail_open') {
        const { id, appearance, content, focus } = args.request as DetailRequest;
        presentedId = id;
        present({ id, appearance, content, focus });
      } else if (command === 'detail_close' && args.id === presentedId) {
        presentedId = undefined;
        present(null);
      } else if (command === 'detail_claim_codex_reset_credit') {
        return 'success';
      }
    });

    render(DetailPopoverHost);
    const codex = settingsState.settings.providers[0];
    const now = Date.parse(codexState.snapshot!.refreshedAt);
    const stateFor = (resetCreditGeneration: number) => ({
      providers: { codex: { ...codexState, resetCreditGeneration } },
    });
    const noop = () => {};
    const { rerender } = render(Dashboard, {
      viewState: stateFor(10),
      settings: {
        ...settingsState.settings,
        showTotalSpend: false,
        providers: [
          {
            ...codex,
            expanded: true,
            metrics: codex.metrics.filter((metric) => metric.id === 'codex.rateLimitResets'),
          },
        ],
      },
      now,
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
    const trigger = screen.getByRole('button', { name: 'Rate Limit Resets: 2 available' });
    const name = 'Rate Limit Resets details';
    const confirmation = { name: 'Use this reset?' };

    await fireEvent.click(trigger);
    const [opened] = openRequests();
    expect(opened).toMatchObject({ resetCreditGeneration: 10, content: { kind: 'reset' } });
    expect(opened.content).not.toHaveProperty('resetCreditGeneration');
    await fireEvent.click(screen.getAllByRole('button', { name: /Use reset expiring/ })[0]);
    expect(screen.getByRole('group', confirmation)).toBeVisible();

    await rerender({ now: now + 60_000 });
    expect(openRequests().at(-1)).toMatchObject({
      id: opened.id,
      resetCreditGeneration: 10,
      content: { now: now + 60_000 },
    });
    expect(screen.getByRole('group', confirmation)).toBeVisible();

    const beforeChange = openRequests().length;
    await rerender({ viewState: stateFor(11) });
    expect(mocks.invoke).toHaveBeenCalledWith('detail_close', { id: opened.id });
    expect(screen.queryByRole('dialog', { name })).not.toBeInTheDocument();
    expect(trigger).toHaveAttribute('aria-expanded', 'false');
    await fireEvent.focus(trigger);
    await vi.advanceTimersByTimeAsync(350);
    expect(openRequests()).toHaveLength(beforeChange);

    await fireEvent.click(trigger);
    const reopened = openRequests().at(-1)!;
    expect(reopened.id).not.toBe(opened.id);
    expect(reopened).toMatchObject({
      resetCreditGeneration: 11,
      content: {
        kind: 'reset',
        expiries: ['2099-01-02T00:00:00Z', '2099-01-03T00:00:00Z'],
      },
    });
    expect(screen.getByRole('dialog', { name })).toBeVisible();
    expect(screen.queryByRole('group', confirmation)).not.toBeInTheDocument();
    expect(
      mocks.invoke.mock.calls.some(([command]) => command.endsWith('claim_codex_reset_credit')),
    ).toBe(false);

    await fireEvent.click(screen.getAllByRole('button', { name: /Use reset expiring/ })[0]);
    await fireEvent.click(screen.getByRole('button', { name: 'Use reset' }));
    expect(mocks.invoke).toHaveBeenCalledWith('detail_claim_codex_reset_credit', {
      presentationId: reopened.id,
      expiresAt: '2099-01-02T00:00:00Z',
      redeemRequestId: expect.any(String),
    });
  });

  it('uses the focusable inline card if native presentation fails', async () => {
    mocks.invoke.mockRejectedValueOnce(new Error('No detail window'));
    render(UsageMetric, { label: 'Today', period });
    const trigger = screen.getByRole('button');
    await fireEvent.click(trigger);
    const inline = await screen.findByRole('tooltip', { name: 'Today model usage' });
    expect(inline).toHaveTextContent('local-model');
    await vi.waitFor(() => expect(inline).toHaveFocus());
    await fireEvent.keyDown(inline, { key: 'Escape' });
    expect(inline).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });
});
