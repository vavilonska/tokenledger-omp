import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import { tick } from 'svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { subscriptionFixture } from '../test/subscriptionFixture';
import DetailPopoverHost from './DetailPopoverHost.svelte';
import type { DetailPresentation } from './detailPopoverProtocol';
import { setLanguagePreference } from './localization';
import type { ResetCycleUsage } from './types';

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({
  invoke: mocks.invoke,
  Channel: class {
    constructor(readonly onmessage: (message: DetailPresentation | null) => void) {}
  },
}));

type ContentChannel = { onmessage: (presentation: DetailPresentation | null) => void };
let channel: ContentChannel | undefined;

const modelDetail = {
  id: 12,
  appearance: { theme: 'dark', density: 'compact', language: 'zh-CN' },
  focus: false,
  content: {
    kind: 'model',
    title: 'Usage details',
    breakdown: {
      sourceNote: 'Local logs',
      models: [{ model: 'sample-model', totalTokens: 10_000, costUsd: 2 }],
    },
    estimateComplete: true,
    credits: false,
  },
} satisfies DetailPresentation;

const currentCycle = {
  startedAt: '2026-01-01T00:00:00Z',
  endedAt: null,
  scheduledResetAt: '2026-01-08T00:00:00Z',
  usage: { tokens: 320, estimatedCostUsd: 2, costEstimated: true, estimateComplete: true },
  modelUsage: [{ model: 'sample-model', totalTokens: 320, costUsd: 2, requestCount: 4 }],
} satisfies ResetCycleUsage;

function send(payload: DetailPresentation | null) {
  channel!.onmessage(payload);
  return tick();
}

async function mountHost() {
  render(DetailPopoverHost);
  await waitFor(() => expect(channel).toBeDefined());
}

beforeEach(() => {
  channel = undefined;
  mocks.invoke.mockReset().mockImplementation(async (command, args) => {
    if (command === 'detail_ready') channel = args.content;
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  setLanguagePreference('english');
  delete document.documentElement.dataset.theme;
  delete document.documentElement.dataset.density;
});

describe('native detail host', () => {
  it('keeps fractional observed quota separate from local tokens in both languages', async () => {
    await mountHost();
    const detail = {
      id: 30,
      appearance: { language: 'zh-CN' },
      focus: false,
      content: {
        kind: 'cycle',
        title: 'Weekly API Value',
        localOnly: true,
        credits: false,
        cycles: [
          {
            ...currentCycle,
            usage: { ...currentCycle.usage, quotaUsedPercent: 0.25, estimatedLimitUsd: 800 },
          },
          {
            ...currentCycle,
            startedAt: '2025-12-25T00:00:00Z',
            endedAt: currentCycle.startedAt,
            scheduledResetAt: currentCycle.startedAt,
          },
        ],
      },
    } satisfies DetailPresentation;
    await send(detail);
    const card = await screen.findByRole('tooltip', { name: '每周 API 正价重置周期历史' });
    expect(card).toHaveTextContent('额度约 $800.00');
    expect(card).toHaveTextContent('已观测 0.25%');
    expect(card).not.toHaveTextContent('本机 API 正价 ÷ 本周期已用比例');
    expect(card).toHaveTextContent('暂无额度估算');
    expect(card).toHaveTextContent('本周期无额度观测值。');
    const amount = within(card).getByRole('button', { name: '额度约 $800.00' });
    await fireEvent.focus(amount);
    const explanation = await within(card).findByRole('tooltip', { name: '计算依据' });
    expect(explanation).toHaveTextContent('$2.00 ÷ 0.25%');
    expect(explanation).toHaveTextContent('多设备使用或切换账号');
    await fireEvent.blur(amount);
    const chart = within(card).getByRole('group', { name: '观测额度消耗（%）' });
    const [past, current] = within(chart).getAllByRole('button');
    expect(current).toHaveAccessibleName(/：0\.25%$/);
    expect(past).toHaveAccessibleName(/：未知$/);
    await fireEvent.click(past);
    expect(within(card).getByRole('status')).toHaveTextContent('未知');
    await send({ ...detail, appearance: { language: 'en' } });
    expect(card).toHaveTextContent('~$800.00 quota');
    await fireEvent.mouseEnter(within(card).getByRole('button', { name: '~$800.00 quota' }));
    expect(card).toHaveTextContent('Local API value ÷ cycle usage');
    expect(card).toHaveTextContent('requests observed on this device');
    expect(card).toHaveTextContent('No quota reading this cycle.');
  });

  it('renders the first presentation sent during readiness and sizes to the card, not the viewport', async () => {
    let notifyResize: (() => void) | undefined;
    vi.stubGlobal(
      'ResizeObserver',
      class {
        constructor(readonly resize: () => void) {}
        observe() {
          notifyResize = this.resize;
        }
        disconnect() {
          notifyResize = undefined;
        }
      },
    );
    let contentHeight = 420.2;
    vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (
      this: HTMLElement,
    ) {
      const isViewport = this.matches('section');
      return new DOMRect(0, 0, 280, isViewport ? 160 : contentHeight);
    });
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === 'detail_ready') {
        channel = args.content;
        await send(modelDetail);
      }
    });

    render(DetailPopoverHost);
    const card = await screen.findByRole('tooltip');
    expect(card).toHaveTextContent('sample-model');
    await waitFor(() => expect(card).toHaveTextContent('缓存命中率'));
    expect(document.documentElement).toHaveAttribute('lang', 'zh-CN');
    expect(document.documentElement).toHaveAttribute('data-theme', 'dark');
    expect(document.documentElement).toHaveAttribute('data-density', 'compact');
    expect(mocks.invoke).toHaveBeenCalledWith('detail_resize', { id: 12, height: 421 });
    const viewport = screen.getByRole('region');
    expect(viewport).not.toHaveFocus();
    await fireEvent.pointerEnter(viewport);
    await fireEvent.pointerLeave(viewport);
    expect(mocks.invoke).toHaveBeenCalledWith('detail_interaction', { id: 12, kind: 'enter' });
    expect(mocks.invoke).toHaveBeenCalledWith('detail_interaction', { id: 12, kind: 'leave' });

    contentHeight = 503;
    notifyResize!();
    expect(mocks.invoke).toHaveBeenCalledWith('detail_resize', { id: 12, height: 503 });

    await send({ ...modelDetail, appearance: { language: 'en' } });
    expect(card).toHaveTextContent('Cache rate');
    expect(document.documentElement).toHaveAttribute('lang', 'en');
    expect(document.documentElement).not.toHaveAttribute('data-theme');
    expect(document.documentElement).not.toHaveAttribute('data-density');
    await send(null);
    expect(screen.queryByRole('tooltip')).not.toBeInTheDocument();
  });

  it('dismisses the weekly basis before the nested models and native viewport', async () => {
    await mountHost();
    const cycle =
      subscriptionFixture().usage.providers.codex.snapshot!.usage.creditUsage!.weeklyCycles![0];
    const id = 31;
    await send({
      id,
      appearance: { language: 'en' },
      focus: true,
      content: {
        kind: 'cycle',
        title: 'Weekly plan equiv.',
        credits: true,
        cycles: [cycle],
      },
    });
    const region = screen.getByRole('region', { name: 'Weekly plan equiv.' });
    const amount = within(region).getByRole('button', { name: '$10.00' });
    const models = within(region).getByRole('button', { name: 'Show cycle model usage' });
    await fireEvent.mouseEnter(models);
    await fireEvent.mouseEnter(amount);
    expect(region).toHaveFocus();
    const basis = within(region).getByRole('tooltip', { name: 'Calculation basis' });
    expect(basis).toHaveTextContent('250 cr ÷ 20%');
    await fireEvent.keyDown(region, { key: 'Escape' });
    expect(basis).not.toBeInTheDocument();
    expect(within(region).getByRole('dialog')).toBeVisible();
    await fireEvent.keyDown(region, { key: 'Escape' });
    expect(within(region).queryByRole('dialog')).not.toBeInTheDocument();
    expect(mocks.invoke).not.toHaveBeenCalledWith('detail_interaction', { id, kind: 'escape' });
    await fireEvent.keyDown(region, { key: 'Escape' });
    expect(mocks.invoke).toHaveBeenCalledWith('detail_interaction', { id, kind: 'escape' });
  });

  it('dismisses a hover-only model disclosure before closing the focused Weekly viewport', async () => {
    await mountHost();
    const id = 32;
    const escape = { id, kind: 'escape' };
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === 'detail_interaction' && args.id === id && args.kind === 'escape')
        await send(null);
    });
    await send({
      id,
      appearance: { language: 'en' },
      focus: true,
      content: {
        kind: 'cycle',
        title: 'Weekly API usage',
        cycles: [currentCycle],
        credits: false,
      },
    });
    const region = screen.getByRole('region', { name: 'Weekly API usage' });
    const trigger = within(region).getByRole('button', { name: 'Show cycle model usage' });
    expect(region).toHaveFocus();
    await fireEvent.mouseEnter(trigger);
    expect(region).toHaveFocus();
    expect(within(region).getByRole('dialog', { name: 'Cycle model usage' })).toBeVisible();

    await fireEvent.keyDown(region, { key: 'Escape' });
    expect(within(region).queryByRole('dialog')).not.toBeInTheDocument();
    expect(trigger).toHaveAttribute('aria-expanded', 'false');
    expect(region).toHaveFocus();
    expect(mocks.invoke).not.toHaveBeenCalledWith('detail_interaction', escape);

    await fireEvent.keyDown(region, { key: 'Escape' });
    expect(mocks.invoke).toHaveBeenCalledWith('detail_interaction', escape);
    expect(region).not.toBeInTheDocument();
  });

  it('claims only through the detail command, using the displayed card ID and selected expiry', async () => {
    await mountHost();
    mocks.invoke.mockImplementation(async (command) => {
      if (command === 'detail_claim_codex_reset_credit') return 'success';
    });
    const expiresAt = '2026-01-03T00:00:00Z';
    const otherExpiry = '2026-01-04T00:00:00Z';
    await send({
      id: 14,
      appearance: { language: 'en' },
      focus: true,
      content: {
        kind: 'reset',
        title: 'Rate Limit Resets',
        count: 2,
        expiries: [expiresAt, otherExpiry],
        now: Date.parse('2026-01-01T00:00:00Z'),
        timeFormat: 'twentyFourHour',
      },
    });
    const dialog = screen.getByRole('dialog', { name: 'Rate Limit Resets details' });
    await fireEvent.click(within(dialog).getAllByRole('button', { name: /Use reset expiring/ })[1]);
    await fireEvent.click(within(dialog).getByRole('button', { name: 'Use reset' }));
    expect(await within(dialog).findByText('Reset applied.')).toBeVisible();
    expect(mocks.invoke).toHaveBeenCalledWith('detail_claim_codex_reset_credit', {
      presentationId: 14,
      expiresAt: otherExpiry,
      redeemRequestId: expect.any(String),
    });
    expect(
      mocks.invoke.mock.calls.some(([command]) => command === 'claim_codex_reset_credit'),
    ).toBe(false);
  });
});
