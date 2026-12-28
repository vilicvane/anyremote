import { ArrowLeft, X } from 'lucide-react';
import type { ClientGateway } from '../domain/gateway';
import type { Progress, WindowEntry } from '../domain/model';
import { useI18n } from '../i18n/context';
import { AppIcon, IconButton, type RunAction } from './primitives';

export function MappedWindow({
  entry,
  gateway,
  run,
  pending,
}: {
  entry: WindowEntry;
  gateway: ClientGateway;
  run: RunAction;
  pending: ReadonlySet<string>;
}) {
  const { t } = useI18n();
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
          label={t.mappedWindow.backToList}
          onClick={() => run('library', () => gateway.showLibrary())}
        >
          <ArrowLeft size={18} />
        </IconButton>
        <AppIcon application={entry.application} />
        <div className="mapped-heading">
          <h1>{entry.window.title}</h1>
          <p>{entry.application.name}</p>
        </div>
        <IconButton
          label={t.mappedWindow.closeLocalMapping}
          onClick={() =>
            run(entry.window.id, () => gateway.closeWindow(entry.window.id))
          }
        >
          <X size={18} />
        </IconButton>
      </header>
      <div className="mapped-stage">
        <p>{t.mappedWindow.stagePlaceholder}</p>
      </div>
      {progress && (
        <footer className="mapped-footer">
          <div className="progress-controls">
            <label>
              {t.mappedWindow.demoProgress}
              <input
                aria-label={t.mappedWindow.demoProgress}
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
              aria-label={t.mappedWindow.progressStateAria}
              value={progress.state}
              disabled={pending.has(entry.window.id)}
              onChange={(event) =>
                updateProgress({
                  state: event.target.value as Progress['state'],
                })
              }
            >
              <option value="normal">{t.mappedWindow.stateNormal}</option>
              <option value="paused">{t.mappedWindow.statePaused}</option>
              <option value="error">{t.mappedWindow.stateError}</option>
              <option value="indeterminate">
                {t.mappedWindow.stateIndeterminate}
              </option>
            </select>
          </div>
        </footer>
      )}
    </main>
  );
}
