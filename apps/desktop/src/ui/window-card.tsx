import { useLayoutEffect, useRef, type Ref } from 'react';
import {
  Check,
  MoreHorizontal,
  Pause,
  Play,
  SkipBack,
  SkipForward,
  X,
} from 'lucide-react';
import type { ClientGateway } from '../domain/gateway';
import type { WindowEntry } from '../domain/model';
import { AppIcon, IconButton } from './primitives';

export type RunAction = (
  key: string,
  action: () => Promise<void>,
  success?: string,
) => void;
interface Actions {
  gateway: ClientGateway;
  run: RunAction;
  pending: ReadonlySet<string>;
}

export function MediaControls({
  entry,
  gateway,
  run,
  pending,
}: { entry: WindowEntry } & Actions) {
  const media = entry.media;
  if (!media || !entry.application.capabilities.media) return null;
  const disabled = pending.has(media.id);
  return (
    <div className="media-controls" aria-label="媒体控制">
      <IconButton
        label="上一曲"
        disabled={disabled}
        onClick={() =>
          run(media.id, () => gateway.controlMedia(media.id, 'previous'))
        }
      >
        <SkipBack size={15} />
      </IconButton>
      <IconButton
        label={media.playing ? '暂停' : '播放'}
        disabled={disabled}
        className="play-button"
        onClick={() =>
          run(media.id, () => gateway.controlMedia(media.id, 'toggle'))
        }
      >
        {media.playing ? (
          <Pause size={14} fill="currentColor" />
        ) : (
          <Play size={14} fill="currentColor" />
        )}
      </IconButton>
      <IconButton
        label="下一曲"
        disabled={disabled}
        onClick={() =>
          run(media.id, () => gateway.controlMedia(media.id, 'next'))
        }
      >
        <SkipForward size={15} />
      </IconButton>
    </div>
  );
}

export function WindowDetails({
  entry,
  gateway,
  run,
  pending,
  row,
  onClose,
  onCommand,
}: {
  entry: WindowEntry;
  row: number;
  onClose: () => void;
  onCommand: () => void;
} & Actions) {
  const detailsRef = useRef<HTMLElement>(null);

  useLayoutEffect(() => {
    const details = detailsRef.current;
    if (!details) return;
    details.focus({ preventScroll: true });
    details.scrollIntoView({ block: 'nearest' });
  }, [entry.window.id]);

  return (
    <section
      ref={detailsRef}
      role="region"
      id="window-details"
      aria-label={`${entry.application.name} 的窗口操作`}
      className="window-details"
      style={{ gridRow: row }}
      tabIndex={-1}
    >
      <header className="window-details-heading">
        <h2>
          <span>{entry.application.name}</span>
          <span className="details-divider" aria-hidden="true">
            ·
          </span>
          窗口操作
        </h2>
        <button
          type="button"
          className="icon-button"
          aria-label="收起窗口菜单"
          onClick={onClose}
        >
          <X size={17} />
        </button>
      </header>
      {entry.mapped && (
        <footer className="window-details-footer">
          <button
            type="button"
            disabled={pending.has(entry.window.id)}
            className="window-command danger"
            onClick={() => {
              onCommand();
              run(
                entry.window.id,
                () => gateway.closeWindow(entry.window.id),
                '本地映射已关闭',
              );
            }}
          >
            <X size={15} />
            <span>关闭本地映射</span>
          </button>
        </footer>
      )}
    </section>
  );
}

export function WindowCard({
  entry,
  gateway,
  run,
  pending,
  expanded,
  onToggleDetails,
  onOpenWindow,
  ref,
}: {
  entry: WindowEntry;
  expanded: boolean;
  onToggleDetails: () => void;
  onOpenWindow: () => void;
  ref?: Ref<HTMLElement>;
} & Actions) {
  const busy = pending.has(entry.window.id);
  const trackTitle = entry.media?.tracks[entry.media.trackIndex]?.title;
  const progress = entry.window.progress;
  const progressState = {
    normal: '进行中',
    paused: '已暂停',
    error: '发生错误',
    indeterminate: '进行中',
  };
  return (
    <article
      ref={ref}
      className="window-card"
      data-window-id={entry.window.id}
      data-expanded={expanded || undefined}
      tabIndex={-1}
    >
      <button
        type="button"
        className="window-open"
        aria-label={`${entry.mapped ? '聚焦' : '映射'} ${entry.window.title}`}
        title={trackTitle}
        disabled={busy || entry.backend.status !== 'online'}
        onClick={() => {
          onOpenWindow();
          run(entry.window.id, async () => {
            const opened = await gateway.openWindow(entry.window.id);
            await opened?.focus();
          });
        }}
      >
        <span className="window-preview" aria-hidden="true">
          <AppIcon application={entry.application} />
        </span>
        <span className="window-caption">
          <span className="window-info">
            <strong title={entry.window.title}>{entry.window.title}</strong>
            <span title={entry.application.name}>{entry.application.name}</span>
          </span>
          {busy ? (
            <span className="window-status">正在打开…</span>
          ) : entry.mapped ? (
            <Check className="mapped-check" size={16} aria-label="已映射" />
          ) : null}
        </span>
      </button>
      <div className="window-actions">
        {entry.media ? (
          <div className="card-media">
            {trackTitle && (
              <span className="track-title" title={trackTitle}>
                {trackTitle}
              </span>
            )}
            <MediaControls
              entry={entry}
              gateway={gateway}
              run={run}
              pending={pending}
            />
          </div>
        ) : null}
        {progress && (
          <div
            className={`window-progress ${progress.state}`}
            role="progressbar"
            aria-label={`${entry.window.title}进度`}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={
              progress.state === 'indeterminate' ? undefined : progress.value
            }
            aria-valuetext={
              progress.state === 'indeterminate'
                ? progressState[progress.state]
                : `${progressState[progress.state]} ${progress.value}%`
            }
          >
            <span className="progress-detail">
              {progress.state === 'normal'
                ? `${progress.value}%`
                : progressState[progress.state]}
            </span>
            <span className="progress-track">
              <i style={{ width: `${progress.value}%` }} />
            </span>
          </div>
        )}
        {entry.mapped && (
          <button
            type="button"
            className="icon-button"
            data-details-trigger
            aria-label={`${entry.application.name} 的窗口菜单`}
            aria-expanded={expanded}
            aria-controls={expanded ? 'window-details' : undefined}
            onClick={onToggleDetails}
          >
            {expanded ? <X size={17} /> : <MoreHorizontal size={19} />}
          </button>
        )}
      </div>
    </article>
  );
}
