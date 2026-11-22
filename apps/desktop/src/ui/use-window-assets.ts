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
  windowIds: string,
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
    if (!source || !root || !windowIds) return;
    const rows = root.querySelectorAll<HTMLElement>('[data-remote-window-id]');
    const visible = new Set<string>();
    const update = () => store.show(document.hidden ? [] : [...visible]);
    const observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          const id = (entry.target as HTMLElement).dataset.remoteWindowId;
          if (!id) continue;
          if (entry.isIntersecting) visible.add(id);
          else visible.delete(id);
        }
        update();
      },
      { root },
    );
    rows.forEach((row) => observer.observe(row));
    document.addEventListener('visibilitychange', update);
    return () => {
      observer.disconnect();
      document.removeEventListener('visibilitychange', update);
      store.show([]);
    };
  }, [source, store, list, windowIds, activation]);
  return store;
}
