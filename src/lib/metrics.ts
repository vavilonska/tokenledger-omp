import { isQuotaResetElapsed } from './pacing';
import type {
  MetricDefinition,
  ProviderCatalog,
  ProviderDefinition,
  ProviderSnapshot,
  UsageHistory,
} from './types';

export class ProviderCatalogIndex {
  readonly providers: ProviderDefinition[];
  readonly resetQuotas: ReadonlyMap<string, ReadonlyMap<string, string>>;
  readonly #providersById: Map<string, ProviderDefinition>;
  readonly #metricsById: Map<string, MetricDefinition>;
  readonly #apiKeyProviderIds: Set<string>;

  constructor(catalog: ProviderCatalog) {
    this.providers = catalog.providers;
    this.#providersById = new Map();
    this.#metricsById = new Map();
    this.#apiKeyProviderIds = new Set(catalog.apiKeyProviderIds ?? []);
    const resetQuotas = new Map<string, Map<string, string>>();
    this.resetQuotas = resetQuotas;

    for (const provider of catalog.providers) {
      if (this.#providersById.has(provider.id)) {
        throw new Error(`Duplicate provider definition: ${provider.id}`);
      }
      this.#providersById.set(provider.id, provider);
      for (const metric of provider.metrics) {
        if (this.#metricsById.has(metric.id)) {
          throw new Error(`Duplicate metric definition: ${metric.id}`);
        }
        this.#metricsById.set(metric.id, metric);
        if (
          metric.quotaReset &&
          (metric.source.kind === 'quota' || metric.source.kind === 'quotaOrValue')
        ) {
          let quotas = resetQuotas.get(provider.id);
          if (!quotas) {
            quotas = new Map();
            resetQuotas.set(provider.id, quotas);
          }
          quotas.set(metric.source.sourceId, metric.id);
        }
      }
    }
  }

  provider(id: string) {
    return this.#providersById.get(id);
  }

  metric(id: string) {
    return this.#metricsById.get(id);
  }

  currentQuota(snapshot: ProviderSnapshot, definition: MetricDefinition | undefined, now: number) {
    const source = definition?.source;
    if (source?.kind !== 'quota' && source?.kind !== 'quotaOrValue') return undefined;
    return snapshot.quotas.find(
      (quota) =>
        quota.id === source.sourceId &&
        (!definition?.quotaReset || !isQuotaResetElapsed(quota.resetsAt, now)),
    );
  }

  usageWindowExpired(snapshot: ProviderSnapshot, period: string, now: number) {
    if (period !== 'sessionCycle' && period !== 'weeklyCycle') return false;
    const resets = this.resetQuotas.get(snapshot.providerId);
    if (!resets) return false;
    return snapshot.quotas.some((quota) => {
      const id = resets.get(quota.id);
      return (
        id !== undefined &&
        this.metric(id)?.quotaReset?.usagePeriod === period &&
        isQuotaResetElapsed(quota.resetsAt, now)
      );
    });
  }

  displayName(id: string, providerNames?: Record<string, string>) {
    const customName = providerNames?.[id]?.trim();
    if (customName) return customName;
    return this.provider(id)?.displayName ?? id;
  }

  supportsSpend(id: string) {
    return this.provider(id)?.metrics.some((metric) => metric.source.kind === 'usage') ?? false;
  }

  supportsApiKeyConfiguration(id: string) {
    return this.#apiKeyProviderIds.has(id);
  }

  localUsageSourceNote(id: string) {
    const provider = this.provider(id);
    return (
      provider?.localUsageSourceNote ?? `From your ${provider?.displayName ?? id} usage history`
    );
  }
}

export function isKnownCost(value: number | null | undefined): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0;
}

export function usageSourceNote(
  catalog: ProviderCatalogIndex,
  snapshot: ProviderSnapshot,
  usage: UsageHistory,
) {
  return (
    usage.last30Days?.modelBreakdown?.sourceNote ??
    usage.today?.modelBreakdown?.sourceNote ??
    usage.yesterday?.modelBreakdown?.sourceNote ??
    catalog.localUsageSourceNote(snapshot.providerId)
  );
}

export const emptyProviderCatalog = new ProviderCatalogIndex({ providers: [] });
