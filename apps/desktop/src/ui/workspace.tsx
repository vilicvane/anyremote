import type { ClientGateway } from '../domain/gateway';
import { windowEntries, type DirectorySnapshot } from '../domain/model';
import { Brand } from './primitives';
import { WindowCard, type RunAction } from './window-card';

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
  return (
    <main className="workspace">
      <header className="workspace-header">
        <Brand />
        <span className="demo-label">示例窗口</span>
      </header>
      <section aria-labelledby="windows-heading">
        <div className="section-heading">
          <h1 id="windows-heading">可用窗口</h1>
          <span>点击以在本地打开</span>
        </div>
        {entries.length ? (
          <div className="window-list">
            {entries.map((entry) => (
              <WindowCard
                key={entry.window.id}
                entry={entry}
                gateway={gateway}
                run={run}
                pending={pending}
              />
            ))}
          </div>
        ) : (
          <p className="empty-state">暂无可用窗口</p>
        )}
      </section>
    </main>
  );
}
