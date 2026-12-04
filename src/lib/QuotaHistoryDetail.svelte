<script lang="ts">
  import { resolvedLanguage } from './localization';
  import type { AppSettings, WeeklyQuotaCycle } from './types';

  interface Props {
    title: string;
    entries: WeeklyQuotaCycle[];
    timeFormat: AppSettings['timeFormat'];
    native?: boolean;
    top?: number;
    onEnter?: () => void;
    onLeave?: () => void;
  }

  let { title, entries, timeFormat, native = false, top = 8, onEnter, onLeave }: Props = $props();
  const dateTime = $derived(
    new Intl.DateTimeFormat(resolvedLanguage(), {
      year: 'numeric',
      month: 'short',
      day: 'numeric',
      hour: 'numeric',
      minute: '2-digit',
      hour12: timeFormat === 'system' ? undefined : timeFormat === 'twelveHour',
    }),
  );
  const percent = new Intl.NumberFormat(resolvedLanguage(), {
    style: 'percent',
    maximumFractionDigits: 2,
  });
</script>

<div
  class="cycle-usage-detail"
  class:detail-card--native={native}
  style={native ? undefined : `top:${top}px;max-height:calc(100dvh - ${top + 8}px)`}
  role={native ? undefined : 'region'}
  aria-label={native ? undefined : title}
  tabindex={native ? undefined : -1}
  onmouseenter={onEnter}
  onmouseleave={onLeave}
>
  <h3>{title}</h3>
  <div class="cycle-usage-list">
    {#each entries as entry (entry.startedAt)}
      <section>
        <div class="cycle-heading">
          <strong>
            {dateTime.format(new Date(entry.startedAt))} – {dateTime.format(
              new Date(entry.endedAt),
            )}
          </strong>
        </div>
        <div class="cycle-values">
          <span>{percent.format(entry.lastObservedUsedPercent / 100)}</span>
          <span>Last observed percentage</span>
        </div>
        <div class="cycle-meta">
          <span>Last observed</span>
          <time datetime={entry.lastObservedAt}
            >{dateTime.format(new Date(entry.lastObservedAt))}</time
          >
        </div>
        {#if entry.scheduledResetAt !== entry.endedAt}
          <div class="cycle-meta">
            <span>Originally scheduled reset</span>
            <time datetime={entry.scheduledResetAt}
              >{dateTime.format(new Date(entry.scheduledResetAt))}</time
            >
          </div>
        {/if}
      </section>
    {/each}
  </div>
  <p>Quota observations, not token usage or billing totals.</p>
</div>
