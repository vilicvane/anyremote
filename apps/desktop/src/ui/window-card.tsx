import * as Dialog from '@radix-ui/react-dialog';
import * as Menu from '@radix-ui/react-dropdown-menu';
import { Fragment, useRef, useState } from 'react';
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
  panel,
}: { entry: WindowEntry } & Actions & {
    panel?: {
      open: boolean;
      onOpenChange: (open: boolean) => void;
      focusCard: () => void;
    };
  }) {
  const triggerRef = useRef<HTMLButtonElement>(null);
  const selectedCommand = useRef(false);
  const hasDocuments =
    entry.application.capabilities.recentDocuments &&
    entry.documents.length > 0;
  if (!hasDocuments && !entry.mapped) return null;

  const commands: WindowCommand[] = hasDocuments
    ? entry.documents.map((doc) => ({
        id: `document:${doc.id}`,
        name: doc.name,
        location: doc.location,
        perform: () =>
          run(entry.window.id, () =>
            gateway.openWindow(entry.window.id, doc.id),
          ),
      }))
    : [];
  if (entry.mapped) {
    commands.push({
      id: 'close-mapping',
      name: '关闭本地映射',
      destructive: true,
      perform: () =>
        run(
          entry.window.id,
          () => gateway.closeWindow(entry.window.id),
          '本地映射已关闭',
        ),
    });
  }
  const trigger = (
    <button
      ref={triggerRef}
      className="icon-button"
      aria-label={`${entry.application.name} 的窗口菜单`}
      tabIndex={panel?.open ? -1 : undefined}
      disabled={!panel && pending.has(entry.window.id)}
    >
      <MoreHorizontal size={19} />
    </button>
  );

  if (panel) {
    return (
      <Dialog.Root
        modal={false}
        open={panel.open}
        onOpenChange={panel.onOpenChange}
      >
        <Dialog.Trigger asChild>{trigger}</Dialog.Trigger>
        <Dialog.Content
          className="card-menu-panel"
          aria-describedby={undefined}
          onCloseAutoFocus={(event) => {
            // Commands may disable or remove the trigger while awaiting the host.
            if (
              selectedCommand.current ||
              (!triggerRef.current?.isConnected &&
                document.activeElement === document.body)
            ) {
              event.preventDefault();
              panel.focusCard();
            }
            selectedCommand.current = false;
          }}
        >
          <div className="card-menu-heading">
            <Dialog.Title>
              <span className="visually-hidden">
                {entry.application.name}：
              </span>
              {hasDocuments ? '最近修改的文件' : '窗口操作'}
            </Dialog.Title>
            <Dialog.Close asChild>
              <button className="icon-button" aria-label="收起窗口菜单">
                <X size={17} />
              </button>
            </Dialog.Close>
          </div>
          <div className="card-menu-items">
            {commands.map((command, index) => (
              <button
                key={command.id}
                type="button"
                disabled={pending.has(entry.window.id)}
                className={`window-command${command.destructive ? ' danger' : ''}${command.destructive && index > 0 ? ' separated' : ''}`}
                onClick={() => {
                  selectedCommand.current = true;
                  panel.onOpenChange(false);
                  command.perform();
                }}
              >
                <WindowCommandLabel command={command} />
              </button>
            ))}
          </div>
        </Dialog.Content>
      </Dialog.Root>
    );
  }

  return (
    <Menu.Root>
      <Menu.Trigger asChild>{trigger}</Menu.Trigger>
      <Menu.Portal>
        <Menu.Content className="dropdown" align="end" sideOffset={6}>
          {hasDocuments && <Menu.Label>最近修改的文件</Menu.Label>}
          {commands.map((command, index) => (
            <Fragment key={command.id}>
              {command.destructive && index > 0 && <Menu.Separator />}
              <Menu.Item
                className={command.destructive ? 'danger' : undefined}
                onSelect={command.perform}
              >
                <WindowCommandLabel command={command} />
              </Menu.Item>
            </Fragment>
          ))}
        </Menu.Content>
      </Menu.Portal>
    </Menu.Root>
  );
}

interface WindowCommand {
  id: string;
  name: string;
  location?: string;
  destructive?: boolean;
  perform: () => void;
}

function WindowCommandLabel({ command }: { command: WindowCommand }) {
  return (
    <>
      {command.destructive ? <X size={15} /> : <FileClock size={15} />}
      <span>
        <span title={command.name}>{command.name}</span>
        {command.location && (
          <small title={command.location}>{command.location}</small>
        )}
      </span>
    </>
  );
}

export function WindowCard({
  entry,
  gateway,
  run,
  pending,
}: { entry: WindowEntry } & Actions) {
  const cardRef = useRef<HTMLElement>(null);
  const [menuOpen, setMenuOpen] = useState(false);
  const hasMenu =
    entry.mapped ||
    (entry.application.capabilities.recentDocuments &&
      entry.documents.length > 0);
  if (menuOpen && !hasMenu) setMenuOpen(false);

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
    <article ref={cardRef} className="window-card" tabIndex={-1}>
      <button
        type="button"
        className="window-open"
        inert={menuOpen}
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
        <div inert={menuOpen} aria-hidden={menuOpen || undefined}>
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
        </div>
        <WindowMenu
          entry={entry}
          gateway={gateway}
          run={run}
          pending={pending}
          panel={{
            open: menuOpen,
            onOpenChange: setMenuOpen,
            focusCard: () => cardRef.current?.focus(),
          }}
        />
      </div>
    </article>
  );
}
