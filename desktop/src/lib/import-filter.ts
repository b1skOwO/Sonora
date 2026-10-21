//! Shared import filtering. The "exclude instrumentals" setting drops tracks
//! whose title names an instrumental version from every import flow.

import { useSettingsStore } from '../stores/settings';

const INSTRUMENTAL_TITLE = /instrumental/i;

/** Whether a title names an instrumental version ("Song (Instrumental)"). */
export function isInstrumentalTitle(title: string | null | undefined): boolean {
  return !!title && INSTRUMENTAL_TITLE.test(title);
}

/** Whether the user asked to drop instrumental-titled tracks on import. */
export function excludeInstrumentalsEnabled(): boolean {
  return useSettingsStore.getState().excludeInstrumentals;
}

/** Drop instrumental-titled items unless the setting is on. */
export function filterInstrumentals<T>(
  items: readonly T[],
  titleOf: (item: T) => string | null | undefined,
): T[] {
  if (!excludeInstrumentalsEnabled()) return items.slice();
  return items.filter((item) => !isInstrumentalTitle(titleOf(item)));
}
