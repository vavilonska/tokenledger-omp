import { ProviderCatalogIndex } from '../lib/metrics';
import type {
  MetricDefinition,
  ProviderCatalog,
  ProviderViewState,
  SettingsViewState,
  UsageViewState,
} from '../lib/types';

function quota(
  id: string,
  label: string,
  sourceId: string,
  sessionWindow = false,
): MetricDefinition {
  return {
    id,
    label,
    source: { kind: 'quota', sourceId, sessionWindow },
    pinnable: true,
    defaultEnabled: true,
    defaultSection: 'onDemand',
    defaultPinned: false,
    tray: { shortLabel: label.slice(0, 1), suffix: null },
  };
}

function usage(
  id: string,
  label: string,
  period: Extract<MetricDefinition['source'], { kind: 'usage' }>['period'],
): MetricDefinition {
  return {
    id,
    label,
    source: { kind: 'usage', period },
    pinnable: true,
    defaultEnabled: true,
    defaultSection: 'onDemand',
    defaultPinned: false,
    tray: { shortLabel: label.slice(0, 1), suffix: null },
  };
}

function trend(id: string): MetricDefinition {
  return {
    id,
    label: 'Usage Trend',
    source: { kind: 'trend' },
    pinnable: false,
    defaultEnabled: true,
    defaultSection: 'alwaysVisible',
    defaultPinned: false,
    tray: null,
  };
}

function value(id: string, label: string, sourceId: string): MetricDefinition {
  return {
    id,
    label,
    source: { kind: 'value', sourceId },
    pinnable: true,
    defaultEnabled: true,
    defaultSection: 'onDemand',
    defaultPinned: false,
    tray: { shortLabel: label.slice(0, 1), suffix: null },
  };
}

export const providerCatalog: ProviderCatalog = {
  apiKeyProviderIds: ['openrouter'],
  providers: [
    {
      id: 'claude',
      displayName: 'Claude',
      shortName: 'Cl',
      fallbackEnabled: false,
      localUsageSourceNote: 'From your Claude usage history (estimated)',
      links: [
        { label: 'Status', url: 'https://status.anthropic.com/' },
        { label: 'Dashboard', url: 'https://claude.ai/settings/usage' },
      ],
      metrics: [
        quota('claude.session', 'Session', 'session', true),
        quota('claude.weekly', 'Weekly', 'weekly'),
        quota('claude.sonnet', 'Sonnet', 'sonnet'),
        quota('claude.fable', 'Fable', 'fable'),
        {
          ...quota('claude.extra', 'Extra Usage', 'extra'),
          source: { kind: 'quotaOrValue', sourceId: 'extra', sessionWindow: false },
        },
        trend('claude.trend'),
        usage('claude.today', 'Today', 'today'),
        usage('claude.yesterday', 'Yesterday', 'yesterday'),
        usage('claude.last30', 'Last 30 Days', 'last30Days'),
      ],
    },
    {
      id: 'codex',
      displayName: 'Codex',
      shortName: 'Cx',
      fallbackEnabled: true,
      localUsageSourceNote: 'From your Codex logs (estimated)',
      links: [
        { label: 'Status', url: 'https://status.openai.com/' },
        { label: 'Dashboard', url: 'https://chatgpt.com/codex/settings/usage' },
      ],
      metrics: [
        quota('codex.session', 'Session', 'session'),
        quota('codex.weekly', 'Weekly', 'weekly'),
        quota('codex.spark', 'Spark', 'spark'),
        quota('codex.sparkWeekly', 'Spark Weekly', 'sparkWeekly'),
        {
          ...quota('codex.creditLimit', 'Credit Limit', 'creditLimit'),
          tray: { shortLabel: 'CL', suffix: null },
        },
        trend('codex.trend'),
        {
          ...quota('codex.credits', 'Extra Usage', 'credits'),
          source: { kind: 'value', sourceId: 'credits' },
        },
        {
          ...quota('codex.rateLimitResets', 'Rate Limit Resets', 'rateLimitResets'),
          source: { kind: 'value', sourceId: 'rateLimitResets' },
          tray: { shortLabel: 'R', suffix: 'resets' },
        },
        usage('codex.today', 'Today', 'today'),
        usage('codex.yesterday', 'Yesterday', 'yesterday'),
        usage('codex.last30', 'Last 30 Days', 'last30Days'),
      ],
    },
    {
      id: 'antigravity',
      displayName: 'Antigravity',
      shortName: 'A',
      fallbackEnabled: false,
      localUsageSourceNote: 'Observed Antigravity usage · API list price estimate',
      links: [],
      metrics: [
        {
          ...quota('antigravity.geminiPro', 'Session', 'geminiPro', true),
          quotaReset: { usagePeriod: 'sessionCycle' },
        },
        {
          ...quota('antigravity.geminiWeekly', 'Weekly', 'geminiWeekly'),
          quotaReset: { usagePeriod: 'weeklyCycle' },
        },
        {
          ...quota('antigravity.claude', 'Claude', 'claude', true),
          quotaReset: { usagePeriod: null },
        },
        {
          ...quota('antigravity.claudeWeekly', 'Claude Weekly', 'claudeWeekly'),
          quotaReset: { usagePeriod: null },
        },
        trend('antigravity.trend'),
        usage('antigravity.sessionCycle', '5h API Value', 'sessionCycle'),
        usage('antigravity.weeklyCycle', 'Weekly API Value', 'weeklyCycle'),
        usage('antigravity.today', 'Today', 'today'),
        usage('antigravity.yesterday', 'Yesterday', 'yesterday'),
        usage('antigravity.last30', 'Last 30 Days', 'last30Days'),
      ],
    },
    {
      id: 'openrouter',
      displayName: 'OpenRouter',
      shortName: 'OR',
      fallbackEnabled: false,
      localUsageSourceNote: null,
      links: [
        { label: 'Activity', url: 'https://openrouter.ai/activity' },
        { label: 'Credits', url: 'https://openrouter.ai/settings/credits' },
      ],
      metrics: [
        quota('openrouter.credits', 'Credits', 'credits'),
        value('openrouter.balance', 'Balance', 'balance'),
        value('openrouter.today', 'Today', 'today'),
        value('openrouter.week', 'This Week', 'week'),
        value('openrouter.month', 'This Month', 'month'),
        quota('openrouter.keyLimit', 'Key Limit', 'keyLimit'),
      ],
    },
  ],
};

export const providerCatalogIndex = new ProviderCatalogIndex(providerCatalog);

export const codexState: ProviderViewState = {
  source: 'live',
  refreshing: false,
  stale: false,
  error: null,
  errorKind: null,
  lastAttemptAt: null,
  snapshot: {
    providerId: 'codex',
    plan: 'Plus',
    refreshedAt: '2026-07-10T10:00:00Z',
    warnings: [],
    quotas: [
      {
        id: 'session',
        label: 'Session',
        usedPercent: 32,
        resetsAt: '2099-01-01T00:00:00Z',
        periodSeconds: 18000,
        format: 'percent',
        usedValue: null,
        limitValue: null,
        estimated: false,
      },
      {
        id: 'weekly',
        label: 'Weekly',
        usedPercent: 59,
        resetsAt: '2099-01-07T00:00:00Z',
        periodSeconds: 604800,
        format: 'percent',
        usedValue: null,
        limitValue: null,
        estimated: false,
      },
      {
        id: 'creditLimit',
        label: 'Credit Limit',
        usedPercent: 12.75625,
        usedValue: 25.5125,
        limitValue: 200,
        unit: 'credits',
        resetsAt: null,
        periodSeconds: 0,
        format: 'percent',
        estimated: false,
      },
    ],
    valueMetrics: [
      {
        id: 'rateLimitResets',
        label: 'Rate Limit Resets',
        values: [{ number: 2, kind: 'count', label: 'available', estimated: false }],
        expiriesAt: ['2099-01-02T00:00:00Z', '2099-01-03T00:00:00Z'],
      },
      {
        id: 'credits',
        label: 'Extra Usage',
        values: [
          { number: 32.84, kind: 'dollars', estimated: true },
          { number: 821, kind: 'count', label: 'credits', estimated: false },
        ],
        expiriesAt: [],
      },
    ],
    statusMetrics: [],
    notices: [],
    usage: {
      creditUsage: {
        today: {
          tokens: 2100000,
          estimatedCostUsd: 2.13,
          costEstimated: true,
          estimateComplete: true,
        },
        yesterday: {
          tokens: 684000,
          estimatedCostUsd: 0.47,
          costEstimated: true,
          estimateComplete: true,
        },
        last30Days: {
          tokens: 3000000,
          estimatedCostUsd: 2.6,
          costEstimated: true,
          estimateComplete: true,
        },
        daily: [
          { date: '2026-07-10', tokens: 2100000, estimatedCostUsd: 2.13, estimateComplete: true },
        ],
        unknownModels: [],
      },
      today: {
        tokens: 2100000,
        estimatedCostUsd: 3.84,
        costEstimated: true,
        estimateComplete: true,
      },
      yesterday: {
        tokens: 684000,
        estimatedCostUsd: 1.27,
        costEstimated: true,
        estimateComplete: true,
      },
      last30Days: {
        tokens: 3000000,
        estimatedCostUsd: 5.11,
        costEstimated: true,
        estimateComplete: true,
      },
      daily: [
        { date: '2026-07-10', tokens: 2100000, estimatedCostUsd: 3.84, estimateComplete: true },
      ],
      unknownModels: [],
    },
  },
};

export const liveState: UsageViewState = { providers: { codex: codexState } };

export const claudeState: ProviderViewState = {
  source: 'live',
  refreshing: false,
  stale: false,
  error: null,
  errorKind: null,
  lastAttemptAt: null,
  snapshot: {
    providerId: 'claude',
    plan: 'Max',
    refreshedAt: '2026-07-11T10:00:00Z',
    warnings: [],
    quotas: [
      {
        id: 'session',
        label: 'Session',
        usedPercent: 20,
        resetsAt: '2099-01-01T00:00:00Z',
        periodSeconds: 18000,
        format: 'percent',
        usedValue: null,
        limitValue: null,
        estimated: false,
      },
      {
        id: 'extra',
        label: 'Extra Usage',
        usedPercent: 25,
        resetsAt: null,
        periodSeconds: 0,
        format: 'dollars',
        usedValue: 12.5,
        limitValue: 50,
        estimated: false,
      },
    ],
    valueMetrics: [],
    statusMetrics: [],
    notices: [],
    usage: { today: null, yesterday: null, last30Days: null, daily: [], unknownModels: [] },
  },
};

export const antigravityState: ProviderViewState = {
  source: 'live',
  refreshing: false,
  stale: false,
  error: null,
  errorKind: null,
  lastAttemptAt: null,
  snapshot: {
    providerId: 'antigravity',
    plan: 'Pro',
    refreshedAt: '2026-07-11T10:00:00Z',
    warnings: [],
    quotas: [
      {
        id: 'geminiPro',
        label: 'Session',
        usedPercent: 0,
        resetsAt: '2099-01-01T00:00:00Z',
        periodSeconds: 18000,
        format: 'percent',
        usedValue: null,
        limitValue: null,
        estimated: false,
      },
      {
        id: 'geminiWeekly',
        label: 'Weekly',
        usedPercent: 13,
        resetsAt: '2099-01-07T00:00:00Z',
        periodSeconds: 604800,
        format: 'percent',
        usedValue: null,
        limitValue: null,
        estimated: false,
      },
    ],
    valueMetrics: [],
    statusMetrics: [],
    notices: [],
    usage: { today: null, yesterday: null, last30Days: null, daily: [], unknownModels: [] },
  },
};

export const settingsState: SettingsViewState = {
  systemLanguage: 'en',
  settingsRevision: 0,
  accountRevision: 0,
  renamableProviderIds: ['claude', 'codex'],
  notificationPermission: 'prompt',
  integrationError: null,
  trayAvailable: true,
  platformSummary: null,
  settings: {
    schemaVersion: 8,
    providerNames: {},
    knownProviderIds: ['claude', 'codex', 'antigravity'],
    showTotalSpend: true,
    theme: 'system',
    density: 'default',
    language: 'system',
    reduceAnimations: false,
    windowMode: 'popup',
    menuBarStyle: 'text',
    usageDisplay: 'left',
    resetDisplay: 'countdown',
    timeFormat: 'system',
    alwaysShowPacing: false,
    launchAtLogin: false,
    autoCheckUpdates: true,
    dismissedUpdateVersion: null,
    lastUpdateCheckAt: null,
    globalShortcut: null,
    logLevel: 'info',
    notifications: { almostOut: false, cuttingItClose: false, willRunOut: false },
    totalSpendMetric: 'cost',
    totalSpendPeriod: 'today',
    detectionNoticeDismissed: true,
    providers: [
      {
        id: 'codex',
        enabled: true,
        detected: true,
        expanded: false,
        metrics: [
          { id: 'codex.session', enabled: true, section: 'alwaysVisible', pinned: true },
          { id: 'codex.weekly', enabled: true, section: 'alwaysVisible', pinned: true },
          { id: 'codex.spark', enabled: true, section: 'onDemand', pinned: false },
          { id: 'codex.sparkWeekly', enabled: true, section: 'onDemand', pinned: false },
          { id: 'codex.creditLimit', enabled: true, section: 'onDemand', pinned: false },
          { id: 'codex.trend', enabled: true, section: 'alwaysVisible', pinned: false },
          { id: 'codex.credits', enabled: true, section: 'onDemand', pinned: false },
          { id: 'codex.rateLimitResets', enabled: true, section: 'onDemand', pinned: false },
          { id: 'codex.today', enabled: true, section: 'onDemand', pinned: false },
          { id: 'codex.yesterday', enabled: true, section: 'onDemand', pinned: false },
          { id: 'codex.last30', enabled: true, section: 'onDemand', pinned: false },
        ],
      },
    ],
  },
};
