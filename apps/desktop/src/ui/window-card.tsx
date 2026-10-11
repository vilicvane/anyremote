import * as Menu from '@radix-ui/react-dropdown-menu';
import {
  Check,
  FileClock,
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

export function WindowMenu({
  entry,
  gateway,
  run,
  pending,
}: { entry: WindowEntry } & Actions) {
  const hasDocuments =
    entry.application.capabilities.recentDocuments &&
    entry.documents.length > 0;
  if (!hasDocuments && !entry.mapped) return null;

  return (
    <Menu.Root>
      <Menu.Trigger asChild>
        <button
          className="icon-button"
          aria-label={`${entry.application.name} 的窗口菜单`}
          disabled={pending.has(entry.window.id)}
        >
          <MoreHorizontal size={19} />
        </button>
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Content className="dropdown" align="end" sideOffset={6}>
          {hasDocuments && (
            <>
              <Menu.Label>最近修改的文件</Menu.Label>
              {entry.documents.map((doc) => (
                <Menu.Item
                  key={doc.id}
                  onSelect={() =>
                    run(entry.window.id, () =>
                      gateway.openWindow(entry.window.id, doc.id),
                    )
                  }
                >
                  <FileClock size={15} />
                  <span>
                    {doc.name}
                    <small>{doc.location}</small>
                  </span>
                </Menu.Item>
              ))}
            </>
          )}
          {entry.mapped && (
            <>
              {hasDocuments && <Menu.Separator />}
              <Menu.Item
                className="danger"
                onSelect={() =>
                  run(
                    entry.window.id,
                    () => gateway.closeWindow(entry.window.id),
                    '本地映射已关闭',
                  )
                }
              >
                <X size={15} />
                关闭本地映射
              </Menu.Item>
            </>
          )}
        </Menu.Content>
      </Menu.Portal>
    </Menu.Root>
  );
}

export function WindowCard({
  entry,
  gateway,
  run,
  pending,
}: { entry: WindowEntry } & Actions) {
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
    <article className="window-card">
      <button
        type="button"
        className="window-open"
        aria-label={`${entry.mapped ? '聚焦' : '映射'} ${entry.window.title}`}
        disabled={busy || entry.backend.status !== 'online'}
        onClick={() =>
          run(entry.window.id, () => gateway.openWindow(entry.window.id))
        }
      >
        <span className="window-preview" aria-hidden="true">
          <AppIcon kind={entry.application.kind} />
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
        <WindowMenu
          entry={entry}
          gateway={gateway}
          run={run}
          pending={pending}
        />
      </div>
    </article>
  );
}
