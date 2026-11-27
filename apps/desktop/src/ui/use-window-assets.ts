import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useSyncExternalStore,
  type RefObject,
} from 'react';
import type { WindowAssets } from '../domain/gateway';
import {
  previewRefreshMs,
  VisibleWindowAssets,
  type AssetRow,
} from '../state/window-assets';

export function useWindowAssets(
  source: WindowAssets | undefined,
  list: RefObject<HTMLDivElement | null>,
  selectedId: string | undefined,
  grants: ReadonlyMap<string, string>,
  browsing: boolean,
  activation: number,
) {
  const store = useMemo(() => new VisibleWindowAssets(source), [source]);
  useSyncExternalStore(store.subscribe, store.getVersion);

  useLayoutEffect(() => {
    store.setCatalog(grants);
  }, [store, grants]);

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
      store.setCatalog(new Map());
    };
  }, [source, store]);

  useEffect(() => {
    if (!source || !browsing) return;
    const select = () =>
      store.highlight(document.hidden ? undefined : selectedId);
    select();
    document.addEventListener('visibilitychange', select);
    return () => {
      document.removeEventListener('visibilitychange', select);
      store.highlight();
    };
  }, [source, store, selectedId, browsing, activation]);

  useEffect(() => {
    const root = list.current;
    const options = root?.querySelector('.launcher-results');
    if (!source || !browsing || !root || !options) return;
    const visible = new Set<HTMLElement>();
    const rows = () => {
      const result: AssetRow[] = [];
      for (const row of visible) {
        const {
          remoteWindowId: windowId,
          remoteIconId,
          remoteFallbackIconId: fallbackIconId,
        } = row.dataset;
        const iconId = remoteIconId ?? windowId;
        if (iconId) result.push({ windowId, iconId, fallbackIconId });
      }
      return result;
    };
    let timer: number | undefined;
    const update = () => {
      const active = document.hidden ? [] : rows();
      store.show(active);
      // Window pixels have no general change notification. Refresh only while
      // actual windows are visible in the launcher; offscreen entries stay cached.
      if (active.some((row) => row.windowId)) {
        timer ??= window.setInterval(store.refreshPreviews, previewRefreshMs);
      } else {
        window.clearInterval(timer);
        timer = undefined;
      }
    };
    let live = true;
    const observer = new IntersectionObserver(
      (entries) => {
        if (!live) return;
        for (const entry of entries) {
          const row = entry.target;
          if (!(row instanceof HTMLElement) || !options.contains(row)) continue;
          if (entry.isIntersecting) visible.add(row);
          else visible.delete(row);
        }
        update();
      },
      { root },
    );
    const visitRows = (node: Node, visit: (row: HTMLElement) => void) => {
      if (!(node instanceof HTMLElement)) return;
      if (node.matches('[role="option"]')) visit(node);
      else node.querySelectorAll<HTMLElement>('[role="option"]').forEach(visit);
    };
    const changes = new MutationObserver((records) => {
      let dirty = false;
      for (const record of records) {
        if (record.type === 'attributes') {
          if (
            record.target instanceof HTMLElement &&
            visible.has(record.target)
          )
            dirty = true;
          continue;
        }
        record.removedNodes.forEach((node) =>
          visitRows(node, (row) => {
            if (!options.contains(row)) {
              observer.unobserve(row);
              if (visible.delete(row)) dirty = true;
            }
          }),
        );
        record.addedNodes.forEach((node) =>
          visitRows(node, (row) => {
            if (options.contains(row)) observer.observe(row);
          }),
        );
      }
      if (dirty) update();
    });
    changes.observe(options, {
      childList: true,
      subtree: true,
      attributeFilter: [
        'data-remote-window-id',
        'data-remote-icon-id',
        'data-remote-fallback-icon-id',
      ],
    });
    options
      .querySelectorAll<HTMLElement>('[role="option"]')
      .forEach((row) => observer.observe(row));
    document.addEventListener('visibilitychange', update);
    return () => {
      live = false;
      changes.disconnect();
      observer.disconnect();
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', update);
      store.show([]);
    };
  }, [source, store, list, browsing, activation]);
  return store;
}
