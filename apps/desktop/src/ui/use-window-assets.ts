import {
  useEffect,
  useMemo,
  useSyncExternalStore,
  type RefObject,
} from 'react';
import type { WindowAssets } from '../domain/gateway';
import { VisibleWindowAssets } from '../state/window-assets';

export function useWindowAssets(
  source: WindowAssets | undefined,
  list: RefObject<HTMLDivElement | null>,
  selectedId: string | undefined,
  activation: number,
) {
  const store = useMemo(() => new VisibleWindowAssets(source), [source]);
  useSyncExternalStore(store.subscribe, store.getVersion);

  useEffect(() => {
    if (!source) return;
    let live = true;
    let unsubscribe: (() => void) | undefined;
    void source
      .subscribe(store.invalidate)
      .then((stop) => {
        if (live) unsubscribe = stop;
        else stop();
      })
      .catch(() => {});
    return () => {
      live = false;
      unsubscribe?.();
    };
  }, [source, store]);

  useEffect(() => {
    if (!source) return;
    const select = () =>
      store.highlight(document.hidden ? undefined : selectedId);
    select();
    document.addEventListener('visibilitychange', select);
    return () => {
      document.removeEventListener('visibilitychange', select);
      store.highlight();
    };
  }, [source, store, selectedId, activation]);

  useEffect(() => {
    const root = list.current;
    const options = root?.querySelector('[role="listbox"]');
    if (!source || !root || !options) return;
    const visible = new Map<Element, string>();
    const update = () =>
      store.show(document.hidden ? [] : [...visible.values()]);
    let live = true;
    const observer = new IntersectionObserver(
      (entries) => {
        if (!live) return;
        for (const entry of entries) {
          const id = (entry.target as HTMLElement).dataset.remoteWindowId;
          if (!id || entry.target.parentElement !== options) continue;
          if (entry.isIntersecting) visible.set(entry.target, id);
          else visible.delete(entry.target);
        }
        update();
      },
      { root },
    );
    const observeRow = (row: Node) => {
      if (row instanceof HTMLElement && row.dataset.remoteWindowId)
        observer.observe(row);
    };
    // Live catalog edits and search both reuse keyed rows. Keep observing
    // those rows so their confirmed icon and progress remain available.
    const changes = new MutationObserver((records) => {
      let retired = false;
      for (const record of records) {
        record.removedNodes.forEach((row) => {
          if (row instanceof Element && row.parentElement !== options) {
            observer.unobserve(row);
            if (visible.delete(row)) retired = true;
          }
        });
        record.addedNodes.forEach(observeRow);
      }
      if (retired) update();
    });
    changes.observe(options, { childList: true });
    options.childNodes.forEach(observeRow);
    document.addEventListener('visibilitychange', update);
    return () => {
      live = false;
      changes.disconnect();
      observer.disconnect();
      document.removeEventListener('visibilitychange', update);
      store.show([]);
    };
  }, [source, store, list, activation]);
  return store;
}
