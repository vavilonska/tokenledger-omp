import { Channel, invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { AppSettings, ModelUsageBreakdown, ResetCycleUsage, WeeklyQuotaCycle } from './types';

export type DetailContent =
  | {
      kind: 'model';
      title: string;
      breakdown: ModelUsageBreakdown;
      estimateComplete: boolean;
      credits: boolean;
    }
  | {
      kind: 'cycle';
      title: string;
      cycles: ResetCycleUsage[];
      credits: boolean;
      localOnly?: boolean;
    }
  | {
      kind: 'quotaHistory';
      title: string;
      entries: WeeklyQuotaCycle[];
      timeFormat: AppSettings['timeFormat'];
    }
  | {
      kind: 'reset';
      title: string;
      count: number;
      expiries: string[];
      now: number;
      timeFormat: 'system' | 'twelveHour' | 'twentyFourHour';
    };

export interface DetailPresentation {
  id: number;
  content: DetailContent;
  appearance: { theme?: 'light' | 'dark'; density?: string; language: string };
  focus: boolean;
}

export interface DetailAnchor {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface DetailRequest extends DetailPresentation {
  anchor: DetailAnchor;
  resetCreditGeneration?: number;
}

export type DetailInteractionKind = 'enter' | 'leave' | 'focus' | 'blur' | 'escape' | 'closed';

export interface DetailInteraction {
  id: number;
  kind: DetailInteractionKind;
}

const DETAIL_INTERACTION_EVENT = 'detail-popover-interaction';

export function openDetailPopover(request: DetailRequest) {
  return invoke<void>('detail_open', { request });
}

export function closeDetailPopover(id: number) {
  return invoke<void>('detail_close', { id });
}

export function onDetailInteraction(handler: (interaction: DetailInteraction) => void) {
  return listen<DetailInteraction>(DETAIL_INTERACTION_EVENT, ({ payload }) => handler(payload), {
    target: 'main',
  });
}

export function detailPopoverReady(handler: (presentation: DetailPresentation | null) => void) {
  return invoke<void>('detail_ready', { content: new Channel(handler) });
}

export function resizeDetailPopover(id: number, height: number) {
  return invoke<void>('detail_resize', { id, height });
}

export function sendDetailInteraction(id: number, kind: Exclude<DetailInteractionKind, 'closed'>) {
  return invoke<void>('detail_interaction', { id, kind });
}
