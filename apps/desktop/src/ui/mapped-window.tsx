import { ArrowLeft, X } from 'lucide-react';
import type { ClientGateway } from '../domain/gateway';
import type { DirectorySnapshot, Progress, WindowEntry } from '../domain/model';
import { AppIcon, IconButton } from './primitives';
import { MediaControls, WindowMenu, type RunAction } from './window-card';

export function MappedWindow({
  entry,
  snapshot,
  gateway,
  run,
  pending,
}: {
  entry: WindowEntry;
  snapshot: DirectorySnapshot;
  gateway: ClientGateway;
  run: RunAction;
  pending: ReadonlySet<string>;
}) {
  const mapping = snapshot.mappings.find(
    (item) => item.windowId === entry.window.id,
  );
  const document = snapshot.documents.find(
    (item) => item.id === mapping?.documentId,
  );
  const progress = entry.window.progress;
  function updateProgress(update: Partial<Progress>) {
    if (progress)
      run(entry.window.id, () =>
        gateway.setProgress(entry.window.id, { ...progress, ...update }),
      );
  }
  return (
    <main className="mapped-view">
      <header className="mapped-header">
        <IconButton
          label="返回窗口列表"
          onClick={() => run('library', () => gateway.showLibrary())}
        >
          <ArrowLeft size={18} />
        </IconButton>
        <AppIcon kind={entry.application.kind} />
        <div className="mapped-heading">
          <h1>{document?.name ?? entry.window.title}</h1>
          <p>{entry.application.name}</p>
        </div>
        <WindowMenu
          entry={entry}
          gateway={gateway}
          run={run}
          pending={pending}
        />
        <IconButton
          label="关闭本地映射"
          onClick={() =>
            run(entry.window.id, () => gateway.closeWindow(entry.window.id))
          }
        >
          <X size={18} />
        </IconButton>
      </header>
      <div className="mapped-stage">
        <p>远端画面将在连接后显示</p>
      </div>
      {(entry.media || progress) && (
        <footer className="mapped-footer">
          {entry.media && (
            <>
              <span className="track-title">
                {entry.media.tracks[entry.media.trackIndex]?.title}
              </span>
              <MediaControls
                entry={entry}
                gateway={gateway}
                run={run}
                pending={pending}
              />
              <span className="demo-label">媒体控制演示 · 无音频</span>
            </>
          )}
          {progress && (
            <div className="progress-controls">
              <label>
                演示进度
                <input
                  aria-label="演示进度"
                  type="range"
                  min="0"
                  max="100"
                  step="1"
                  defaultValue={progress.value}
                  key={progress.value}
                  disabled={pending.has(entry.window.id)}
                  onPointerUp={(event) =>
                    updateProgress({ value: Number(event.currentTarget.value) })
                  }
                  onKeyUp={(event) => {
                    if (
                      [
                        'ArrowLeft',
                        'ArrowRight',
                        'Home',
                        'End',
                        'PageUp',
                        'PageDown',
                      ].includes(event.key)
                    )
                      updateProgress({
                        value: Number(event.currentTarget.value),
                      });
                  }}
                />
                <output>{progress.value}%</output>
              </label>
              <select
                aria-label="进度状态"
                value={progress.state}
                disabled={pending.has(entry.window.id)}
                onChange={(event) =>
                  updateProgress({
                    state: event.target.value as Progress['state'],
                  })
                }
              >
                <option value="normal">正常</option>
                <option value="paused">暂停</option>
                <option value="error">错误</option>
                <option value="indeterminate">不确定</option>
              </select>
            </div>
          )}
        </footer>
      )}
    </main>
  );
}
