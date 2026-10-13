import {
  Fragment,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent,
} from 'react';
import {
  ArrowLeft,
  AudioLines,
  PanelsTopLeft,
  Pause,
  Play,
  Search,
  SkipBack,
  SkipForward,
  X,
  type LucideIcon,
} from 'lucide-react';
import type { ClientGateway } from '../domain/gateway';
import {
  windowEntries,
  type DirectorySnapshot,
  type MediaAction,
  type WindowEntry,
} from '../domain/model';
import { AppIcon } from './primitives';
import type { RunAction } from './window-card';
import { WindowThumbnail } from './window-thumbnail';
import './launcher.css';

interface LauncherAction {
  id: string;
  label: string;
  detail?: string;
  group: string;
  icon: LucideIcon;
  command:
    | { type: 'close' }
    | { type: 'media'; sessionId: string; action: MediaAction };
}

function matches(value: string, query: string) {
  const text = value.normalize('NFKC').toLocaleLowerCase();
  return query
    .normalize('NFKC')
    .toLocaleLowerCase()
    .trim()
    .split(/\s+/)
    .every((token) => text.includes(token));
}

function primaryLabel(entry: WindowEntry | undefined) {
  return entry?.mapped ? '聚焦窗口' : '映射窗口';
}

function windowActions(entry: WindowEntry): LauncherAction[] {
  const actions: LauncherAction[] = [];
  const media = entry.application.capabilities.media && entry.media;

  if (media) {
    actions.push(
      {
        id: 'toggle',
        label: media.playing ? '暂停' : '播放',
        detail: media.tracks[media.trackIndex]!.title,
        group: '播放控制',
        icon: media.playing ? Pause : Play,
        command: { type: 'media', sessionId: media.id, action: 'toggle' },
      },
      {
        id: 'previous',
        label: '上一曲',
        group: '播放控制',
        icon: SkipBack,
        command: { type: 'media', sessionId: media.id, action: 'previous' },
      },
      {
        id: 'next',
        label: '下一曲',
        group: '播放控制',
        icon: SkipForward,
        command: { type: 'media', sessionId: media.id, action: 'next' },
      },
    );
  }

  if (entry.mapped) {
    actions.push({
      id: 'close',
      label: '关闭映射',
      group: '映射',
      icon: X,
      command: { type: 'close' },
    });
  }

  return actions;
}

export function Launcher({
  snapshot,
  gateway,
  run,
  pending,
  onDismiss,
  activationCounter,
}: {
  snapshot: DirectorySnapshot;
  gateway: ClientGateway;
  run: RunAction;
  pending: ReadonlySet<string>;
  onDismiss: () => Promise<void>;
  activationCounter: number;
}) {
  const id = useId();
  const rootRef = useRef<HTMLElement>(null);
  const queryRef = useRef<HTMLInputElement>(null);
  const resultsRef = useRef<HTMLDivElement>(null);
  const actionButtonsRef = useRef(new Map<string, HTMLButtonElement>());
  const previousTargetRef = useRef<string | null>(null);
  const composingRef = useRef(false);
  const pointerRef = useRef('');
  const currentActivation = useRef(activationCounter);
  const [lastActivation, setLastActivation] = useState(activationCounter);
  const [query, setQuery] = useState('');
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [targetId, setTargetId] = useState<string | null>(null);
  const entries = windowEntries(snapshot).filter(
    (entry) => entry.backend.status === 'online',
  );
  const visible = entries.filter((entry) =>
    matches(`${entry.window.title} ${entry.application.name}`, query),
  );
  const target = entries.find((entry) => entry.window.id === targetId);
  const selected =
    target ??
    visible.find((entry) => entry.window.id === selectedId) ??
    visible[0];
  const actions = target ? windowActions(target) : [];
  const hasActions = !!selected && windowActions(selected).length > 0;
  const firstActionId = actions[0]?.id;
  const modifier = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl';

  if (lastActivation !== activationCounter) {
    setLastActivation(activationCounter);
    setQuery('');
    setSelectedId(null);
    setTargetId(null);
  }
  if (targetId && (!target || !actions.length)) setTargetId(null);

  useLayoutEffect(() => {
    currentActivation.current = activationCounter;
    composingRef.current = false;
    pointerRef.current = '';
    queryRef.current?.focus({ preventScroll: true });
    if (resultsRef.current) resultsRef.current.scrollTop = 0;
  }, [activationCounter]);

  useLayoutEffect(() => {
    if (targetId && firstActionId) {
      // Entering actions moves actual keyboard focus, without a second search.
      // If the focused action disappears, recover to the first remaining one.
      if (
        previousTargetRef.current !== targetId ||
        document.activeElement === document.body
      ) {
        actionButtonsRef.current
          .get(firstActionId)
          ?.focus({ preventScroll: true });
      }
    } else if (previousTargetRef.current) {
      queryRef.current?.focus({ preventScroll: true });
    }
    previousTargetRef.current = targetId;
  }, [targetId, firstActionId, snapshot.revision]);

  function openActions(entry = selected) {
    if (!entry || !windowActions(entry).length) return;
    setSelectedId(entry.window.id);
    setTargetId(entry.window.id);
  }

  function execute(entry: WindowEntry | undefined, action?: LauncherAction) {
    if (!entry) return;
    const command = action?.command;
    const key = command?.type === 'media' ? command.sessionId : entry.window.id;
    if (pending.has(key)) return;
    const activation = activationCounter;

    run(key, async () => {
      if (!command) {
        await gateway.openWindow(entry.window.id);
        if (activation === currentActivation.current) await onDismiss();
      } else if (command.type === 'close') {
        await gateway.closeWindow(entry.window.id);
        if (activation === currentActivation.current) {
          setTargetId((current) =>
            current === entry.window.id ? null : current,
          );
        }
      } else {
        await gateway.controlMedia(command.sessionId, command.action);
      }
    });
  }

  function dismiss() {
    run('launcher-dismiss', onDismiss);
  }

  function pointerSelect(event: PointerEvent, select: () => void) {
    if (event.pointerType !== 'mouse') return;
    const position = `${event.clientX},${event.clientY}`;
    if (pointerRef.current === position) return;
    pointerRef.current = position;
    select();
  }

  function onKeyDown(event: KeyboardEvent<HTMLElement>) {
    if (
      composingRef.current ||
      event.nativeEvent.isComposing ||
      event.keyCode === 229
    ) {
      return;
    }
    const command = event.ctrlKey || event.metaKey;
    if (command && !event.altKey && event.key.toLowerCase() === 'k') {
      if (target || hasActions) {
        event.preventDefault();
        if (target) setTargetId(null);
        else openActions();
      }
      return;
    }
    if (event.key === 'Escape') {
      event.preventDefault();
      if (target) setTargetId(null);
      else if (query) {
        setQuery('');
        setSelectedId(null);
        if (resultsRef.current) resultsRef.current.scrollTop = 0;
        queryRef.current?.focus({ preventScroll: true });
      } else dismiss();
      return;
    }
    if (target && event.key === 'Tab' && !command && !event.altKey) {
      const buttons = Array.from(
        rootRef.current!.querySelectorAll<HTMLButtonElement>(
          '[data-action-tabstop]',
        ),
      );
      const current = buttons.indexOf(
        document.activeElement as HTMLButtonElement,
      );
      const next =
        (current + (event.shiftKey ? -1 : 1) + buttons.length) % buttons.length;
      event.preventDefault();
      buttons[next]?.focus({ preventScroll: true });
      return;
    }
    if (command || event.altKey || event.shiftKey) return;
    if (target && ['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) {
      const current = actions.findIndex(
        (action) => actionButtonsRef.current.get(action.id) === event.target,
      );
      const next =
        event.key === 'Home'
          ? 0
          : event.key === 'End'
            ? actions.length - 1
            : Math.max(
                0,
                Math.min(
                  actions.length - 1,
                  current + (event.key === 'ArrowDown' ? 1 : -1),
                ),
              );
      event.preventDefault();
      actionButtonsRef.current
        .get(actions[next]!.id)
        ?.focus({ preventScroll: true });
      return;
    }
    if (!target && (event.key === 'ArrowDown' || event.key === 'ArrowUp')) {
      const current = visible.findIndex(
        (entry) => entry.window.id === selected?.window.id,
      );
      const next =
        visible[
          Math.max(
            0,
            Math.min(
              visible.length - 1,
              current + (event.key === 'ArrowDown' ? 1 : -1),
            ),
          )
        ];
      event.preventDefault();
      queryRef.current?.focus({ preventScroll: true });
      if (next) {
        setSelectedId(next.window.id);
        if (next === visible[0] && resultsRef.current) {
          resultsRef.current.scrollTop = 0;
        } else {
          document
            .getElementById(`${id}-window-${next.window.id}`)
            ?.scrollIntoView({ block: 'nearest' });
        }
      }
    } else if (event.key === 'Enter' && event.target === queryRef.current) {
      event.preventDefault();
      execute(selected);
    }
  }

  return (
    <main
      ref={rootRef}
      className="launcher"
      aria-label="AnyRemote 窗口启动器"
      onKeyDown={onKeyDown}
      onCompositionStart={() => {
        composingRef.current = true;
      }}
      onCompositionEnd={() => {
        composingRef.current = false;
      }}
    >
      <div
        className="launcher-searchbar"
        data-tauri-drag-region
        inert={!!target}
      >
        <Search aria-hidden="true" />
        <input
          ref={queryRef}
          type="search"
          value={query}
          placeholder="搜索窗口或应用…"
          aria-label="搜索窗口或应用"
          role="combobox"
          aria-autocomplete="list"
          aria-expanded="true"
          aria-controls={`${id}-windows`}
          aria-activedescendant={
            selected ? `${id}-window-${selected.window.id}` : undefined
          }
          autoComplete="off"
          spellCheck={false}
          onChange={(event) => {
            setQuery(event.target.value);
            setSelectedId(null);
            if (resultsRef.current) resultsRef.current.scrollTop = 0;
          }}
        />
        {query && (
          <button
            className="launcher-clear"
            aria-label="清除搜索"
            onClick={() => {
              setQuery('');
              setSelectedId(null);
              if (resultsRef.current) resultsRef.current.scrollTop = 0;
              queryRef.current?.focus();
            }}
          >
            <X aria-hidden="true" />
          </button>
        )}
      </div>
      <div className="launcher-content" data-actions-open={!!target}>
        <div ref={resultsRef} className="launcher-main" inert={!!target}>
          <div className="launcher-section-label" data-tauri-drag-region>
            <span>{query ? '搜索结果' : '可用窗口'}</span>
            <span>{visible.length}</span>
          </div>
          <div
            className="launcher-results"
            id={`${id}-windows`}
            role="listbox"
            aria-label="窗口"
          >
            {visible.map((entry) => {
              const media = entry.application.capabilities.media && entry.media;
              const progress =
                entry.application.capabilities.progress &&
                entry.window.progress;
              return (
                <button
                  type="button"
                  key={entry.window.id}
                  id={`${id}-window-${entry.window.id}`}
                  className="launcher-row"
                  role="option"
                  tabIndex={-1}
                  aria-selected={selected?.window.id === entry.window.id}
                  aria-label={`${entry.window.title}，${entry.application.name}，${entry.mapped ? '已映射，聚焦窗口' : '映射窗口'}`}
                  aria-disabled={pending.has(entry.window.id)}
                  onFocus={() => setSelectedId(entry.window.id)}
                  onPointerMove={(event) =>
                    pointerSelect(event, () => setSelectedId(entry.window.id))
                  }
                  onContextMenu={(event) => {
                    event.preventDefault();
                    openActions(entry);
                  }}
                  onClick={() => execute(entry)}
                >
                  <AppIcon application={entry.application} />
                  <span className="launcher-copy">
                    <span className="launcher-title" title={entry.window.title}>
                      {entry.window.title}
                    </span>
                    <span className="launcher-meta">
                      <span className="launcher-meta-text">
                        {entry.application.name}
                        {media &&
                        media.tracks[media.trackIndex]!.title !==
                          entry.window.title
                          ? ` · ${media.tracks[media.trackIndex]!.title}`
                          : ''}
                      </span>
                    </span>
                  </span>
                  <span className="launcher-accessory">
                    <span className="launcher-status">
                      {media &&
                        (media.playing ? (
                          <AudioLines aria-label="正在播放" />
                        ) : (
                          <Pause aria-label="已暂停" />
                        ))}
                      {entry.mapped && <span>已映射</span>}
                    </span>
                    {progress && (
                      <span
                        className="launcher-progress"
                        data-state={progress.state}
                        role="progressbar"
                        aria-label="远端任务进度"
                        aria-valuenow={
                          progress.state === 'indeterminate'
                            ? undefined
                            : progress.value
                        }
                        aria-valuemin={0}
                        aria-valuemax={100}
                      >
                        <span
                          style={{
                            width:
                              progress.state === 'indeterminate'
                                ? '40%'
                                : `${progress.value}%`,
                          }}
                        />
                      </span>
                    )}
                  </span>
                </button>
              );
            })}
            {!visible.length && (
              <div className="launcher-empty">
                <Search aria-hidden="true" />
                <span>{query ? '没有找到窗口' : '暂无可用窗口'}</span>
              </div>
            )}
          </div>
        </div>
        {target ? (
          <section
            className="launcher-panel"
            id={`${id}-panel`}
            role="dialog"
            aria-label="窗口操作"
          >
            <div className="launcher-panel-heading">
              <button
                type="button"
                className="launcher-back"
                aria-label="返回预览"
                data-action-tabstop
                onClick={() => setTargetId(null)}
              >
                <ArrowLeft aria-hidden="true" />
                <span>返回预览</span>
                <kbd aria-hidden="true">Esc</kbd>
              </button>
            </div>
            <div className="launcher-panel-identity">
              <AppIcon application={target.application} />
              <div className="launcher-copy">
                <div className="launcher-title" title={target.window.title}>
                  {target.window.title}
                </div>
                <div className="launcher-meta">{target.application.name}</div>
              </div>
            </div>
            <div
              className="launcher-action-list"
              role="group"
              aria-label="操作"
            >
              {actions.map((action, index) => {
                const Icon = action.icon;
                const busy = pending.has(
                  action.command.type === 'media'
                    ? action.command.sessionId
                    : target.window.id,
                );
                return (
                  <Fragment key={action.id}>
                    {action.group !== actions[index - 1]?.group && (
                      <div className="launcher-action-group">
                        {action.group}
                      </div>
                    )}
                    <button
                      ref={(button) => {
                        if (button)
                          actionButtonsRef.current.set(action.id, button);
                        else actionButtonsRef.current.delete(action.id);
                      }}
                      type="button"
                      className="launcher-row launcher-action"
                      aria-label={`${action.label}${action.detail ? `，${action.detail}` : ''}`}
                      aria-disabled={busy}
                      data-action={action.command.type}
                      data-action-tabstop
                      onClick={() => execute(target, action)}
                    >
                      <Icon aria-hidden="true" />
                      <span className="launcher-copy">
                        <span className="launcher-title">{action.label}</span>
                        {action.detail && (
                          <span className="launcher-meta">
                            <span className="launcher-meta-text">
                              {action.detail}
                            </span>
                          </span>
                        )}
                      </span>
                    </button>
                  </Fragment>
                );
              })}
            </div>
          </section>
        ) : (
          <section className="launcher-preview" aria-label="窗口预览">
            {selected ? (
              <>
                <div className="launcher-preview-heading">
                  <span>窗口预览</span>
                  <span>示例</span>
                </div>
                <div className="launcher-preview-image">
                  <WindowThumbnail
                    key={`${selected.window.id}:${selected.window.thumbnail?.url ?? ''}`}
                    entry={selected}
                  />
                </div>
              </>
            ) : (
              <div className="launcher-preview-empty">暂无窗口预览</div>
            )}
          </section>
        )}
      </div>
      <footer className="launcher-footer">
        <div className="launcher-brand" data-tauri-drag-region>
          <PanelsTopLeft aria-hidden="true" />
          <span>AnyRemote</span>
        </div>
        <div className="launcher-footer-actions">
          <button
            type="button"
            className="launcher-footer-button launcher-primary"
            disabled={!selected || !!target || pending.has(selected.window.id)}
            onClick={() => execute(selected)}
          >
            <span>{primaryLabel(selected)}</span>
            <kbd aria-hidden="true">↵</kbd>
          </button>
          {(hasActions || target) && (
            <>
              <span className="launcher-divider" aria-hidden="true" />
              <button
                type="button"
                className="launcher-footer-button launcher-more"
                aria-expanded={!!target}
                aria-haspopup="dialog"
                aria-controls={target ? `${id}-panel` : undefined}
                data-action-tabstop={target ? '' : undefined}
                onClick={() => (target ? setTargetId(null) : openActions())}
              >
                <span>操作</span>
                <span className="launcher-keys" aria-hidden="true">
                  <kbd>{modifier}</kbd>
                  <kbd>K</kbd>
                </span>
              </button>
            </>
          )}
        </div>
      </footer>
      <span
        className="launcher-sr"
        role="status"
        aria-live="polite"
        aria-atomic="true"
      >
        {target ? `${actions.length} 个操作` : `${visible.length} 个窗口`}
      </span>
    </main>
  );
}
