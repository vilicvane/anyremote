import * as Menu from '@radix-ui/react-dropdown-menu';
import {
  ArrowUpRight,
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
          <Menu.Item
            onSelect={() =>
              run(entry.window.id, () => gateway.openWindow(entry.window.id))
            }
          >
            <ArrowUpRight size={15} />
            {entry.mapped ? '聚焦本地窗口' : '映射到本地'}
          </Menu.Item>
          {entry.application.capabilities.recentDocuments &&
            entry.documents.length > 0 && (
              <>
                <Menu.Separator />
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
              <Menu.Separator />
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
  return (
    <article className={`window-card ${entry.mapped ? 'is-mapped' : ''}`}>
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
          ) : (
            <ArrowUpRight className="open-arrow" size={16} />
          )}
        </span>
      </button>
      <div className="window-actions">
        {entry.media ? (
          <div className="card-media">
            <span
              className="track-title"
              title={entry.media.tracks[entry.media.trackIndex]?.title}
            >
              {entry.media.tracks[entry.media.trackIndex]?.title}
            </span>
            <MediaControls
              entry={entry}
              gateway={gateway}
              run={run}
              pending={pending}
            />
          </div>
        ) : entry.window.progress ? (
          <span className={`inline-progress ${entry.window.progress.state}`}>
            <span>
              <i style={{ width: `${entry.window.progress.value}%` }} />
            </span>
            {entry.window.progress.value}%
          </span>
        ) : null}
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
