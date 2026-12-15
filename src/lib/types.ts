export interface QuotaWindow {
  id: string;
  label: string;
  usedPercent: number;
  resetsAt: string | null;
  periodSeconds: number;
  format: 'percent' | 'dollars' | 'count';
  usedValue: number | null;
  limitValue: number | null;
  unit?: string | null;
  estimated: boolean;
  sourceNote?: string | null;
}

export interface MetricValue {
  number: number;
  kind: 'count' | 'dollars';
  label?: string | null;
  estimated: boolean;
}

export interface ValueMetric {
  id: string;
  label: string;
  values: MetricValue[];
  expiriesAt: string[];
}

export interface StatusMetric {
  id: string;
  label: string;
  text: string;
  tone: 'neutral' | 'positive' | 'warning' | 'danger';
  subtitle?: string | null;
}

export type ResetClaimOutcome = 'success' | 'nothingToReset' | 'noCredit' | 'failed';

export interface ProviderNotice {
  id: string;
  title: string;
  message: string;
  tone: 'info' | 'warning';
}

export interface SubscriptionInterval {
  startMs: number;
  startPercent: number;
  localCredits: number;
}

export interface SubscriptionEstimate {
  localCredits: number | null;
  sharedUsedPercent: number | null;
  suspectedExternalPp: number | null;
  denominatorPercent: number | null;
  weeklyCredits: number | null;
  interval?: SubscriptionInterval | null;
  reference?: boolean;
  pricingComplete: boolean;
  coverageComplete: boolean;
  hiddenReason: string | null;
  algorithmVersion: string;
  cutoffMs: number;
}

export interface UsagePeriod {
  tokens: number;
  estimatedCostUsd: number | null;
  estimatedLimitUsd?: number | null;
  referenceLimitUsd?: number | null;
  quotaUsedPercent?: number | null;
  subscriptionEstimate?: SubscriptionEstimate | null;
  costEstimated: boolean;
  estimateComplete: boolean;
  modelBreakdown?: ModelUsageBreakdown | null;
  unknownModels?: string[];
}

export interface ResetCycleUsage {
  startedAt: string;
  endedAt?: string | null;
  scheduledResetAt: string;
  usage: UsagePeriod;
  modelUsage?: CycleModelUsage[] | null;
}

export interface CycleModelUsage {
  model: string;
  totalTokens: number;
  requestCount: number | null;
  costUsd?: number | null;
  costComplete?: boolean;
}

export interface ModelUsageEntry {
  model: string;
  totalTokens: number;
  cacheReadTokens?: number | null;
  promptTokens?: number | null;
  costUsd: number | null;
  variants?: ModelUsageVariant[] | null;
}

export interface ModelUsageVariant {
  model: string;
  totalTokens: number;
  cacheReadTokens?: number | null;
  promptTokens?: number | null;
  costUsd: number | null;
}

export interface ModelUsageBreakdown {
  models: ModelUsageEntry[];
  sourceNote: string;
}

export interface DailyUsage {
  date: string;
  tokens: number;
  estimatedCostUsd: number | null;
  estimateComplete: boolean;
}

export interface ObservedResetWindows {
  session: boolean;
  weekly: boolean;
}

export interface UsageHistory {
  creditUsage?: UsageHistory | null;
  today: UsagePeriod | null;
  yesterday: UsagePeriod | null;
  last30Days: UsagePeriod | null;
  sessionCycle?: UsagePeriod | null;
  weeklyCycle?: UsagePeriod | null;
  weeklyCycles?: ResetCycleUsage[];
  observedResetWindows?: ObservedResetWindows | null;
  daily: DailyUsage[];
  unknownModels: string[];
}

export interface ProviderSnapshot {
  providerId: string;
  plan: string | null;
  quotas: QuotaWindow[];
  valueMetrics: ValueMetric[];
  statusMetrics: StatusMetric[];
  notices: ProviderNotice[];
  usage: UsageHistory;
  warnings: string[];
  refreshedAt: string;
}

export type ProviderErrorKind =
  | 'authentication'
  | 'permission'
  | 'rateLimited'
  | 'network'
  | 'invalidResponse'
  | 'credentialStorage'
  | 'localData'
  | 'storage'
  | 'internal';

export interface WeeklyQuotaCycle {
  quotaId: string;
  startedAt: string;
  scheduledResetAt: string;
  endedAt: string;
  lastObservedAt: string;
  lastObservedUsedPercent: number;
}

export interface ProviderViewState {
  snapshot: ProviderSnapshot | null;
  weeklyQuotaHistory?: WeeklyQuotaCycle[];
  resetCreditGeneration?: number;
  source: 'none' | 'cache' | 'live';
  refreshing: boolean;
  stale: boolean;
  error: string | null;
  errorKind: ProviderErrorKind | null;
  lastAttemptAt: string | null;
}

export interface UsageViewState {
  providers: Record<string, ProviderViewState>;
  lastFullRefreshAt?: string | null;
  nextRefreshAt?: string | null;
}

export type MetricSection = 'alwaysVisible' | 'onDemand';

export type MetricSource =
  | { kind: 'quota'; sourceId: string; sessionWindow: boolean }
  | { kind: 'quotaOrValue'; sourceId: string; sessionWindow: boolean }
  | { kind: 'value'; sourceId: string }
  | { kind: 'status'; sourceId: string }
  | {
      kind: 'usage';
      period: 'today' | 'yesterday' | 'last30Days' | 'sessionCycle' | 'weeklyCycle';
    }
  | { kind: 'trend' };

export interface TrayMetricDefinition {
  shortLabel: string;
  suffix: string | null;
}

export interface QuotaResetPolicy {
  usagePeriod: Extract<MetricSource, { kind: 'usage' }>['period'] | null;
}

export interface MetricDefinition {
  id: string;
  label: string;
  source: MetricSource;
  pinnable: boolean;
  defaultEnabled: boolean;
  defaultSection: MetricSection;
  defaultPinned: boolean;
  tray: TrayMetricDefinition | null;
  quotaReset?: QuotaResetPolicy | null;
}

export interface ProviderLink {
  label: string;
  url: string;
}

export type ApiKeyStatus = 'notSet' | 'fromEnvironment' | 'fromConfig' | 'saved' | 'overrideActive';

export interface ProviderApiKeyState {
  providerId: string;
  status: ApiKeyStatus;
}

export interface ApiKeyMutationOutcome extends ProviderApiKeyState {
  warning?: string;
}

export interface ProviderDefinition {
  id: string;
  displayName: string;
  shortName: string;
  fallbackEnabled: boolean;
  localUsageSourceNote: string | null;
  links: ProviderLink[];
  metrics: MetricDefinition[];
}

export interface ProviderCatalog {
  providers: ProviderDefinition[];
  apiKeyProviderIds?: string[];
}

export interface MetricLayout {
  id: string;
  enabled: boolean;
  section: MetricSection;
  pinned: boolean;
}

export interface ProviderLayout {
  id: string;
  enabled: boolean;
  detected: boolean;
  expanded: boolean;
  metrics: MetricLayout[];
}

export interface NotificationPreferences {
  almostOut: boolean;
  cuttingItClose: boolean;
  willRunOut: boolean;
}

export interface AppSettings {
  schemaVersion: number;
  providers: ProviderLayout[];
  knownProviderIds: string[];
  providerNames: Record<string, string>;
  showTotalSpend: boolean;
  theme: 'system' | 'light' | 'dark';
  density: 'default' | 'compact';
  language: 'system' | 'english' | 'simplifiedChinese';
  reduceAnimations: boolean;
  windowMode: 'popup' | 'floating';
  menuBarStyle: 'text' | 'bars';
  usageDisplay: 'used' | 'left';
  resetDisplay: 'countdown' | 'exact';
  timeFormat: 'system' | 'twelveHour' | 'twentyFourHour';
  alwaysShowPacing: boolean;
  launchAtLogin: boolean;
  autoCheckUpdates: boolean;
  dismissedUpdateVersion: string | null;
  lastUpdateCheckAt: string | null;
  globalShortcut: string | null;
  logLevel: 'error' | 'warn' | 'info' | 'debug';
  notifications: NotificationPreferences;
  totalSpendMetric: 'cost' | 'costPerMillion' | 'tokens';
  totalSpendPeriod: 'today' | 'yesterday' | 'last30Days';
  detectionNoticeDismissed: boolean;
}

export interface UpdateStatus {
  available: boolean;
  currentVersion: string;
  version: string | null;
  body: string | null;
  installable: boolean;
  releaseUrl: string;
}

export interface UpdateProgress {
  phase: 'downloading' | 'retrying' | 'installing';
  downloaded: number;
  total: number | null;
  percent: number | null;
}

export interface UpdateFailure {
  code: string;
  message: string;
  action: string;
  retryable: boolean;
}

export interface SettingsViewState {
  settings: AppSettings;
  systemLanguage: 'en' | 'zh-CN';
  settingsRevision: number;
  accountRevision: number;
  renamableProviderIds: string[];
  notificationPermission: 'granted' | 'denied' | 'prompt' | 'unavailable';
  integrationError: string | null;
  trayAvailable: boolean;
  platformSummary: string | null;
}

export interface BootstrapState {
  usage: UsageViewState;
  settings: SettingsViewState;
  catalog: ProviderCatalog;
}
