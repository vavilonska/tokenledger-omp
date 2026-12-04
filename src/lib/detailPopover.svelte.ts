import { onDestroy, tick, untrack } from 'svelte';
import {
  closeDetailPopover,
  onDetailInteraction,
  openDetailPopover,
  type DetailAnchor,
  type DetailContent,
  type DetailInteraction,
  type DetailPresentation,
  type DetailRequest,
} from './detailPopoverProtocol';

const CROSSING_DELAY = 300;
const INLINE_CLOSE_DELAY = 180;
let lastRequestId = 0;
let active: ((restoreFocus: boolean) => void) | undefined;

export function dismissActiveDetail(restoreFocus = false): boolean {
  if (!active) return false;
  active(restoreFocus);
  return true;
}

function readAppearance(): DetailPresentation['appearance'] {
  const root = document.documentElement;
  const { theme, density } = root.dataset;
  return {
    theme: theme === 'light' || theme === 'dark' ? theme : undefined,
    density,
    language: root.lang || 'en',
  };
}

interface Options {
  content: () => DetailContent | null;
  resetCreditGeneration?: () => number | undefined;
  estimatedHeight: () => number;
  hoverDelay: number;
}

export function createDetailPopover(options: Options) {
  let mode = $state<'closed' | 'native' | 'inline'>('closed');
  let anchor = $state.raw<DetailAnchor>();
  let appearance = $state.raw<DetailPresentation['appearance']>();
  let wantsFocus = $state(false);
  let listenerReady = $state(false);
  let id = 0;
  let openResetCreditGeneration: number | undefined;
  let reopenRequiresPress = false;
  let trigger: HTMLButtonElement | undefined;
  let row: HTMLElement | null | undefined;
  let showTimer: ReturnType<typeof setTimeout> | undefined;
  let hideTimer: ReturnType<typeof setTimeout> | undefined;
  let stopListening: (() => void) | undefined;
  let appearanceObserver: MutationObserver | undefined;
  let resizeObserver: ResizeObserver | undefined;
  let pendingOpen: DetailRequest | undefined;
  let sendingOpen = false;
  let triggerHovered = false;
  let rowHovered = false;
  let triggerFocused = false;
  let panelHovered = false;
  let panelFocused = false;
  let awaitingFocus = false;
  let restoringFocus = false;
  let top = $state(8);

  function inlineCard() {
    return mode === 'inline' ? (row?.nextElementSibling as HTMLElement | undefined) : undefined;
  }

  function releaseBridge() {
    pendingOpen = undefined;
    stopListening?.();
    stopListening = undefined;
    appearanceObserver?.disconnect();
    appearanceObserver = undefined;
    listenerReady = false;
    appearance = undefined;
  }

  async function closeNative(requestId: number) {
    try {
      await closeDetailPopover(requestId);
    } catch {
      // The session must still close locally if its webview bridge is gone.
    }
  }

  function close(restoreFocus = false, nativeAlreadyClosed = false) {
    if (active !== close) return;
    active = undefined;
    clearTimeout(showTimer);
    clearTimeout(hideTimer);
    showTimer = hideTimer = undefined;
    if (mode === 'native' && !nativeAlreadyClosed) void closeNative(id);
    releaseBridge();
    resizeObserver?.disconnect();
    resizeObserver = undefined;
    row?.removeEventListener('mouseenter', rowEnter);
    row?.removeEventListener('mouseleave', rowLeave);
    document.removeEventListener('pointerdown', outsidePointer, true);
    document.removeEventListener('visibilitychange', visibilityChanged);
    window.removeEventListener('keydown', handleEscape);
    window.removeEventListener('resize', updateAnchor);
    window.removeEventListener('scroll', ancestorScrolled, true);
    mode = 'closed';
    wantsFocus = false;
    panelHovered = panelFocused = awaitingFocus = false;
    rowHovered = triggerHovered = false;
    const previous = trigger;
    trigger = undefined;
    triggerFocused = false;
    row = undefined;
    if (restoreFocus && previous?.isConnected) {
      restoringFocus = true;
      previous.focus({ preventScroll: true });
      restoringFocus = false;
    }
  }

  function outsidePointer(event: PointerEvent) {
    if (!(event.target instanceof Node)) return;
    if (trigger?.contains(event.target) || inlineCard()?.contains(event.target)) return;
    close();
  }

  function visibilityChanged() {
    if (document.hidden) close();
  }

  function handleEscape(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || event.isComposing) return;
    event.preventDefault();
    close(true);
  }

  function ancestorScrolled(event: Event) {
    if (
      event.target === document ||
      (event.target instanceof Node && event.target.contains(row ?? null))
    ) {
      close();
    }
  }

  function updateAnchor() {
    if (!row) return;
    const { x, y, width, height } = row.getBoundingClientRect();
    if (
      !anchor ||
      anchor.x !== x ||
      anchor.y !== y ||
      anchor.width !== width ||
      anchor.height !== height
    ) {
      anchor = { x, y, width, height };
    }
    if (mode === 'inline') {
      const bottom = trigger?.getBoundingClientRect().bottom ?? y + height;
      top = Math.max(8, Math.min(bottom + 7, window.innerHeight - options.estimatedHeight() - 8));
    }
  }

  function hold() {
    clearTimeout(hideTimer);
    hideTimer = undefined;
  }

  function deferClose() {
    if (active !== close) return;
    if (
      triggerHovered ||
      rowHovered ||
      triggerFocused ||
      panelHovered ||
      panelFocused ||
      awaitingFocus
    ) {
      hold();
      return;
    }
    if (mode === 'closed') {
      close();
      return;
    }
    hold();
    hideTimer = setTimeout(
      () => {
        if (!inlineCard()?.contains(document.activeElement)) close();
      },
      mode === 'native' ? CROSSING_DELAY : INLINE_CLOSE_DELAY,
    );
  }

  function rowEnter() {
    rowHovered = true;
    hold();
  }

  function rowLeave() {
    rowHovered = triggerHovered = false;
    deferClose();
  }

  function handleInteraction(interaction: DetailInteraction) {
    if (active !== close || mode !== 'native' || interaction.id !== id) return;
    switch (interaction.kind) {
      case 'closed':
        close(false, true);
        break;
      case 'escape':
        close(true, true);
        break;
      case 'enter':
        panelHovered = true;
        hold();
        break;
      case 'leave':
        panelHovered = false;
        deferClose();
        break;
      case 'focus':
        awaitingFocus = false;
        triggerFocused = false;
        panelFocused = true;
        hold();
        break;
      case 'blur':
        awaitingFocus = false;
        panelFocused = false;
        deferClose();
        break;
    }
  }

  async function focusInline(requestId: number) {
    await tick();
    if (active === close && id === requestId) inlineCard()?.focus({ preventScroll: true });
  }

  function closeIfResetGenerationChanged() {
    if (openResetCreditGeneration === options.resetCreditGeneration?.()) return false;
    // A native close can return focus to the trigger. Don't open the next observation on focus.
    reopenRequiresPress = true;
    untrack(close);
    return true;
  }

  function fallback(requestId: number) {
    if (active !== close || id !== requestId || mode !== 'native') return;
    if (closeIfResetGenerationChanged()) return;
    void closeNative(requestId);
    releaseBridge();
    awaitingFocus = false;
    mode = 'inline';
    updateAnchor();
    if (wantsFocus) void focusInline(id);
    else deferClose();
  }

  async function publishOpen() {
    if (sendingOpen) return;
    sendingOpen = true;
    // Keep content, geometry and focus in source order even while the child initializes.
    while (pendingOpen) {
      const request = pendingOpen;
      pendingOpen = undefined;
      try {
        await openDetailPopover(request);
        if (request.focus && active === close && id === request.id && awaitingFocus) {
          // If the OS declined activation, don't keep the card alive after focus and hover leave.
          awaitingFocus = false;
          deferClose();
        }
      } catch {
        fallback(request.id);
      }
    }
    sendingOpen = false;
  }

  async function connect(requestId: number) {
    try {
      const stop = await onDetailInteraction(handleInteraction);
      if (active !== close || id !== requestId || mode !== 'native') {
        stop();
        return;
      }
      stopListening = stop;
      listenerReady = true;
    } catch {
      fallback(requestId);
    }
  }

  function show() {
    showTimer = undefined;
    if (active !== close) return;
    if (!options.content()) {
      close();
      return;
    }
    if ('__TAURI_INTERNALS__' in window) {
      openResetCreditGeneration = options.resetCreditGeneration?.();
      mode = 'native';
      appearance = readAppearance();
      appearanceObserver = new MutationObserver(() => (appearance = readAppearance()));
      appearanceObserver.observe(document.documentElement, {
        attributes: true,
        attributeFilter: ['data-theme', 'data-density', 'lang'],
      });
      void connect(id);
    } else {
      mode = 'inline';
      awaitingFocus = false;
      if (wantsFocus) void focusInline(id);
    }
    updateAnchor();
  }

  function activate(event: Event) {
    const button = event.currentTarget as HTMLButtonElement;
    if (active !== close) {
      dismissActiveDetail();
      active = close;
      id = lastRequestId = Math.max(Date.now(), lastRequestId + 1);
      trigger = button;
      row = button.parentElement;
      rowHovered = row?.matches(':hover') ?? false;
      row?.addEventListener('mouseenter', rowEnter);
      row?.addEventListener('mouseleave', rowLeave);
      document.addEventListener('pointerdown', outsidePointer, true);
      document.addEventListener('visibilitychange', visibilityChanged);
      window.addEventListener('keydown', handleEscape);
      window.addEventListener('resize', updateAnchor);
      window.addEventListener('scroll', ancestorScrolled, true);
      if (row && typeof ResizeObserver !== 'undefined') {
        resizeObserver = new ResizeObserver(updateAnchor);
        resizeObserver.observe(row);
        const page = row.closest('.screen-page');
        if (page) resizeObserver.observe(page);
      }
    }
    hold();
  }

  function preview(event: MouseEvent | FocusEvent) {
    if (restoringFocus || reopenRequiresPress || !options.content()) return;
    activate(event);
    if (event.type === 'focus') triggerFocused = true;
    else triggerHovered = true;
    if (mode === 'closed' && !showTimer) showTimer = setTimeout(show, options.hoverDelay);
  }

  function press(event: MouseEvent) {
    if (!options.content()) return;
    if (mode === 'native') closeIfResetGenerationChanged();
    reopenRequiresPress = false;
    if (active === close && mode !== 'closed' && wantsFocus) {
      close(true);
      return;
    }
    activate(event);
    clearTimeout(showTimer);
    showTimer = undefined;
    wantsFocus = true;
    awaitingFocus = mode !== 'inline';
    if (mode === 'closed') show();
    else if (mode === 'inline') void focusInline(id);
  }

  $effect(() => {
    if (mode === 'closed') return;
    if (mode === 'native' && closeIfResetGenerationChanged()) return;
    const content = options.content();
    if (!content) {
      untrack(() => close());
      return;
    }
    if (mode === 'inline') {
      untrack(updateAnchor);
      return;
    }
    if (!listenerReady || !anchor || !appearance) return;
    pendingOpen = { id, anchor, content, appearance, focus: wantsFocus };
    if (openResetCreditGeneration !== undefined) {
      pendingOpen.resetCreditGeneration = openResetCreditGeneration;
    }
    void untrack(publishOpen);
  });

  onDestroy(close);

  return {
    get expanded() {
      return mode !== 'closed';
    },
    get inline() {
      return mode === 'inline';
    },
    get top() {
      return top;
    },
    preview,
    press,
    triggerLeave() {
      triggerHovered = false;
      deferClose();
    },
    triggerBlur() {
      triggerFocused = false;
      deferClose();
    },
    panelEnter() {
      panelHovered = true;
      hold();
    },
    panelLeave() {
      panelHovered = false;
      deferClose();
    },
    dismiss() {
      close(true);
    },
  };
}
