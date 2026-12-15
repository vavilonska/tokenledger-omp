<script lang="ts">
  import { onMount } from 'svelte';
  import { claimDetailCodexResetCredit } from './backend';
  import CycleUsageDetail from './CycleUsageDetail.svelte';
  import ModelUsageDetail from './ModelUsageDetail.svelte';
  import QuotaHistoryDetail from './QuotaHistoryDetail.svelte';
  import ResetCreditsDetail from './ResetCreditsDetail.svelte';
  import {
    detailPopoverReady,
    resizeDetailPopover,
    sendDetailInteraction,
    type DetailInteractionKind,
    type DetailPresentation,
  } from './detailPopoverProtocol';
  import { installLocalization, setLanguagePreference } from './localization';

  let presentation = $state.raw<DetailPresentation | null>(null);
  let viewport = $state<HTMLElement>();
  const shouldFocus = $derived(presentation?.focus ?? false);

  function focusViewport() {
    if (shouldFocus && viewport && !viewport.contains(document.activeElement)) {
      viewport.focus({ preventScroll: true });
    }
  }

  $effect(focusViewport);

  function report(kind: Exclude<DetailInteractionKind, 'closed'>) {
    if (presentation) void sendDetailInteraction(presentation.id, kind).catch(console.error);
  }

  function dismissOnEscape(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || event.isComposing || !presentation)
      return;
    event.preventDefault();
    report('escape');
  }

  function measure(node: HTMLElement, id: number) {
    let previousHeight = 0;
    const resize = () => {
      if (presentation?.id !== id) return;
      // This element is in flow below the work-area scroll container, so resizing the
      // native viewport does not cap the measured height or feed back into it.
      const height = Math.ceil(node.getBoundingClientRect().height);
      if (height <= 0 || height === previousHeight) return;
      previousHeight = height;
      void resizeDetailPopover(id, height).catch(console.error);
    };
    const observer = new ResizeObserver(resize);
    observer.observe(node);
    resize();
    return { destroy: () => observer.disconnect() };
  }

  onMount(() => {
    const root = document.documentElement;
    root.dataset.detailPopover = '';
    const stopLocalization = installLocalization();
    let disposed = false;

    void detailPopoverReady((next) => {
      if (disposed) return;
      if (next) {
        const { theme, density, language } = next.appearance;
        if (theme) root.dataset.theme = theme;
        else delete root.dataset.theme;
        if (density) root.dataset.density = density;
        else delete root.dataset.density;
        if (root.lang !== language) {
          setLanguagePreference(language === 'zh-CN' ? 'simplifiedChinese' : 'english');
        }
      }
      presentation = next;
    }).catch(console.error);

    return () => {
      disposed = true;
      stopLocalization();
      delete root.dataset.detailPopover;
    };
  });
</script>

<svelte:window onfocus={focusViewport} onkeydown={dismissOnEscape} />

{#if presentation}
  {@const content = presentation.content}
  {@const id = presentation.id}
  {#key id}
    <section
      bind:this={viewport}
      class="detail-viewport"
      aria-label={content.title}
      tabindex="-1"
      onpointerenter={() => report('enter')}
      onpointerleave={() => report('leave')}
      onfocusin={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget as Node | null)) report('focus');
      }}
      onfocusout={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget as Node | null)) report('blur');
      }}
    >
      <div use:measure={id}>
        {#if content.kind === 'model'}
          <ModelUsageDetail
            native
            title={content.title}
            breakdown={content.breakdown}
            estimateComplete={content.estimateComplete}
            credits={content.credits}
          />
        {:else if content.kind === 'cycle'}
          <CycleUsageDetail
            native
            title={content.title}
            cycles={content.cycles}
            credits={content.credits}
            localOnly={content.localOnly}
          />
        {:else if content.kind === 'quotaHistory'}
          <QuotaHistoryDetail
            native
            title={content.title}
            entries={content.entries}
            timeFormat={content.timeFormat}
          />
        {:else}
          <ResetCreditsDetail
            native
            title={content.title}
            count={content.count}
            expiries={content.expiries}
            now={content.now}
            timeFormat={content.timeFormat}
            onClaim={(expiry, requestId) => claimDetailCodexResetCredit(id, expiry, requestId)}
            onDismiss={() => report('escape')}
          />
        {/if}
      </div>
    </section>
  {/key}
{/if}

<style>
  :global(html[data-detail-popover]),
  :global(html[data-detail-popover] body),
  :global(html[data-detail-popover] #app) {
    max-width: none;
    background: transparent;
  }

  .detail-viewport {
    height: 100%;
    overflow: auto;
    overscroll-behavior: contain;
  }

  .detail-viewport:focus-visible {
    outline: 2px solid var(--meter-fill);
    outline-offset: -2px;
  }
</style>
