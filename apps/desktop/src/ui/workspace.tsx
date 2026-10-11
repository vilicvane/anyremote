import {
  Fragment,
  useCallback,
  useLayoutEffect,
  useRef,
  useState,
} from 'react';
import type { ClientGateway } from '../domain/gateway';
import { windowEntries, type DirectorySnapshot } from '../domain/model';
import { Brand } from './primitives';
import { WindowCard, WindowDetails, type RunAction } from './window-card';

export function Workspace({
  snapshot,
  gateway,
  run,
  pending,
}: {
  snapshot: DirectorySnapshot;
  gateway: ClientGateway;
  run: RunAction;
  pending: ReadonlySet<string>;
}) {
  const entries = windowEntries(snapshot).filter(
    (entry) => entry.backend.status === 'online',
  );
  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [columns, setColumns] = useState(1);
  const gridRef = useRef<HTMLDivElement>(null);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const cards = useRef(new Map<string, HTMLElement>());
  const previousExpandedId = useRef<string | null>(null);
  const hasEntries = entries.length > 0;
  const selected = entries.find(
    (entry) =>
      entry.window.id === expandedId &&
      (entry.mapped ||
        (entry.application.capabilities.recentDocuments &&
          entry.documents.length > 0)),
  );
  const selectedIndex = entries.findIndex(
    (entry) => entry.window.id === selected?.window.id,
  );
  if (expandedId && !selected) setExpandedId(null);

  useLayoutEffect(() => {
    const grid = gridRef.current;
    if (!grid) return;

    const updateColumns = () => {
      // Read the actual CSS grid tracks, so expansion follows responsive layout.
      const tracks = getComputedStyle(grid).gridTemplateColumns;
      setColumns(tracks && tracks !== 'none' ? tracks.split(' ').length : 1);
    };
    updateColumns();
    const observer = new ResizeObserver(updateColumns);
    observer.observe(grid);
    return () => observer.disconnect();
  }, [hasEntries]);

  const focusCard = useCallback((id: string) => {
    const card = cards.current.get(id);
    const trigger = card?.querySelector<HTMLButtonElement>(
      '[data-details-trigger]',
    );
    (trigger ?? card ?? headingRef.current)?.focus();
  }, []);

  useLayoutEffect(() => {
    const previous = previousExpandedId.current;
    if (previous && !expandedId) {
      // The remote window or its last action may disappear while expanded.
      if (document.activeElement === document.body) focusCard(previous);
    }
    previousExpandedId.current = expandedId;
  }, [expandedId, focusCard]);

  const collapse = (restoreFocus: boolean) => {
    setExpandedId(null);
    if (restoreFocus && expandedId) focusCard(expandedId);
  };

  return (
    <main
      className="workspace"
      onKeyDown={(event) => {
        if (event.key === 'Escape' && selected) {
          event.preventDefault();
          collapse(true);
        }
      }}
    >
      <header className="workspace-header">
        <Brand />
        <span className="demo-label">示例窗口</span>
      </header>
      <section aria-labelledby="windows-heading">
        <div className="section-heading">
          <h1 ref={headingRef} id="windows-heading" tabIndex={-1}>
            可用窗口
          </h1>
        </div>
        {entries.length ? (
          <div ref={gridRef} className="window-grid">
            {entries.map((entry) => (
              <Fragment key={entry.window.id}>
                <WindowCard
                  ref={(element) => {
                    if (element) cards.current.set(entry.window.id, element);
                    else cards.current.delete(entry.window.id);
                  }}
                  entry={entry}
                  gateway={gateway}
                  run={run}
                  pending={pending}
                  expanded={selected?.window.id === entry.window.id}
                  onToggleDetails={() =>
                    setExpandedId((current) =>
                      current === entry.window.id ? null : entry.window.id,
                    )
                  }
                  onOpenWindow={() => collapse(false)}
                />
                {selected?.window.id === entry.window.id && (
                  <WindowDetails
                    entry={selected}
                    row={Math.floor(selectedIndex / columns) + 2}
                    gateway={gateway}
                    run={run}
                    pending={pending}
                    onClose={() => collapse(true)}
                    onCommand={() => {
                      // Commands can remove the menu button or disable mapping.
                      cards.current.get(selected.window.id)?.focus();
                      collapse(false);
                    }}
                  />
                )}
              </Fragment>
            ))}
          </div>
        ) : (
          <p className="empty-state">暂无可用窗口</p>
        )}
      </section>
    </main>
  );
}
