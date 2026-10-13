import {
  Fragment,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent,
} from 'react';
import {
  AudioLines,
  FileClock,
  Focus,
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
import './launcher.css';

interface LauncherAction {
  id: string;
  label: string;
  detail?: string;
  group?: string;
  icon: LucideIcon;
  command:
    | { type: 'open'; documentId?: string }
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
  const actions: LauncherAction[] = [
    {
      id: 'open',
      label: primaryLabel(entry),
      icon: entry.mapped ? Focus : PanelsTopLeft,
      command: { type: 'open' },
    },
  ];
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

  if (entry.application.capabilities.recentDocuments) {
    actions.push(
      ...entry.documents.map((document): LauncherAction => ({
        id: `file-${document.id}`,
        label: document.name,
        detail: document.location,
        group: '最近修改的文件',
        icon: FileClock,
        command: { type: 'open', documentId: document.id },
      })),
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
  const panelRef = useRef<HTMLDivElement>(null);
  const actionQueryRef = useRef<HTMLInputElement>(null);
  const actionListRef = useRef<HTMLDivElement>(null);
  const moreRef = useRef<HTMLButtonElement>(null);
  const returnFocusRef = useRef<HTMLElement | null>(null);
  const composingRef = useRef(false);
  const pointerRef = useRef('');
  const currentActivation = useRef(activationCounter);
  const [lastActivation, setLastActivation] = useState(activationCounter);
  const [query, setQuery] = useState('');
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [targetId, setTargetId] = useState<string | null>(null);
  const [actionQuery, setActionQuery] = useState('');
  const [selectedActionId, setSelectedActionId] = useState('open');
  const entries = windowEntries(snapshot).filter(
    (entry) => entry.backend.status === 'online',
  );
  const visible = entries.filter((entry) =>
    matches(`${entry.window.title} ${entry.application.name}`, query),
  );
  const selected =
    visible.find((entry) => entry.window.id === selectedId) ?? visible[0];
  const target = entries.find((entry) => entry.window.id === targetId);
  const actions = target
    ? windowActions(target).filter((action) =>
        matches(
          `${action.label} ${action.detail ?? ''} ${action.group ?? ''}`,
          actionQuery,
        ),
      )
    : [];
  const selectedAction =
    actions.find((action) => action.id === selectedActionId) ?? actions[0];
  const modifier = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl';

  if (lastActivation !== activationCounter) {
    setLastActivation(activationCounter);
    setQuery('');
    setSelectedId(null);
    setTargetId(null);
  }
  if (targetId && !target) setTargetId(null);

  useLayoutEffect(() => {
    currentActivation.current = activationCounter;
    composingRef.current = false;
    // A fresh activation starts at search, even if the previous popup left an
    // action panel open. Its old return target belongs to that earlier visit.
    returnFocusRef.current = null;
    queryRef.current?.focus({ preventScroll: true });
    if (resultsRef.current) resultsRef.current.scrollTop = 0;
  }, [activationCounter]);

  useLayoutEffect(() => {
    if (targetId) {
      actionQueryRef.current?.focus({ preventScroll: true });
    } else if (returnFocusRef.current) {
      const previous = returnFocusRef.current;
      returnFocusRef.current = null;
      const available =
        previous.isConnected &&
        !(previous instanceof HTMLButtonElement && previous.disabled);
      (available ? previous : queryRef.current)?.focus({ preventScroll: true });
    }
  }, [targetId]);

  useLayoutEffect(() => {
    // A media update can remove a focused action from filtered results.
    if (document.activeElement === document.body) {
      (targetId ? actionQueryRef : queryRef).current?.focus({
        preventScroll: true,
      });
    }
  }, [targetId, snapshot.revision]);

  useEffect(() => {
    if (!targetId) return;

    const closeOutside = (event: globalThis.PointerEvent) => {
      if (!(event.target instanceof Node)) return;
      if (
        panelRef.current?.contains(event.target) ||
        moreRef.current?.contains(event.target)
      ) {
        return;
      }
      // Clicking another application must not pull focus back into this one.
      if (!rootRef.current?.contains(event.target))
        returnFocusRef.current = null;
      setTargetId(null);
    };
    document.addEventListener('pointerdown', closeOutside);
    return () => document.removeEventListener('pointerdown', closeOutside);
  }, [targetId]);

  function openActions(entry = selected) {
    if (!entry) return;
    returnFocusRef.current = document.activeElement as HTMLElement | null;
    setSelectedId(entry.window.id);
    setActionQuery('');
    setSelectedActionId('open');
    setTargetId(entry.window.id);
  }

  function execute(entry: WindowEntry | undefined, action?: LauncherAction) {
    if (!entry) return;
    const command = action?.command ?? { type: 'open' as const };
    const key = command.type === 'media' ? command.sessionId : entry.window.id;
    if (pending.has(key)) return;
    const activation = activationCounter;

    run(key, async () => {
      if (command.type === 'open') {
        await gateway.openWindow(entry.window.id, command.documentId);
        if (activation === currentActivation.current) await onDismiss();
      } else if (command.type === 'close') {
        await gateway.closeWindow(entry.window.id);
        if (activation === currentActivation.current) setTargetId(null);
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
      event.preventDefault();
      if (target) setTargetId(null);
      else openActions();
      return;
    }
    if (event.key === 'Escape') {
      event.preventDefault();
      if (target) setTargetId(null);
      else if (query) {
        setQuery('');
        setSelectedId(null);
        queryRef.current?.focus({ preventScroll: true });
      } else dismiss();
      return;
    }
    if (command || event.altKey || event.shiftKey) return;
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const ids = target
        ? actions.map((action) => action.id)
        : visible.map((entry) => entry.window.id);
      const current = target ? selectedAction?.id : selected?.window.id;
      const index = current ? ids.indexOf(current) : -1;
      const next =
        ids[
          Math.max(
            0,
            Math.min(
              ids.length - 1,
              index + (event.key === 'ArrowDown' ? 1 : -1),
            ),
          )
        ];
      (target ? actionQueryRef : queryRef).current?.focus({
        preventScroll: true,
      });
      if (next) {
        if (target) setSelectedActionId(next);
        else setSelectedId(next);
        document
          .getElementById(`${id}-${target ? 'action' : 'window'}-${next}`)
          ?.scrollIntoView({ block: 'nearest' });
      }
    } else if (
      event.key === 'Enter' &&
      (event.target === queryRef.current ||
        event.target === actionQueryRef.current)
    ) {
      event.preventDefault();
      if (target) {
        if (selectedAction) execute(target, selectedAction);
      } else execute(selected);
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
      <div className="launcher-main" inert={!!target}>
        <div className="launcher-searchbar" data-tauri-drag-region>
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
                queryRef.current?.focus();
              }}
            >
              <X aria-hidden="true" />
            </button>
          )}
        </div>
        <div className="launcher-section-label" data-tauri-drag-region>
          <span>{query ? '搜索结果' : '可用窗口'}</span>
          <span>{visible.length}</span>
        </div>
        <div
          ref={resultsRef}
          className="launcher-results"
          id={`${id}-windows`}
          role="listbox"
          aria-label="窗口"
        >
          {visible.map((entry) => {
            const media = entry.application.capabilities.media && entry.media;
            const progress =
              entry.application.capabilities.progress && entry.window.progress;
            return (
              <button
                type="button"
                key={entry.window.id}
                id={`${id}-window-${entry.window.id}`}
                className="launcher-row"
                role="option"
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
                <AppIcon kind={entry.application.kind} />
                <span className="launcher-copy">
                  <span className="launcher-title" title={entry.window.title}>
                    {entry.window.title}
                  </span>
                  <span className="launcher-meta">
                    <span className="launcher-meta-text">
                      {entry.application.name}
                      {media
                        ? ` · ${media.tracks[media.trackIndex]!.title}`
                        : ''}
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
                </span>
                <span className="launcher-accessory">
                  {media &&
                    (media.playing ? (
                      <AudioLines aria-label="正在播放" />
                    ) : (
                      <Pause aria-label="已暂停" />
                    ))}
                  {entry.mapped && <span>已映射</span>}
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
      {target && (
        <div
          ref={panelRef}
          className="launcher-panel"
          id={`${id}-panel`}
          role="dialog"
          aria-label="窗口操作"
        >
          <div className="launcher-panel-identity">
            <AppIcon kind={target.application.kind} />
            <span className="launcher-copy">
              <span className="launcher-title">{target.window.title}</span>
              <span className="launcher-meta">{target.application.name}</span>
            </span>
          </div>
          <div className="launcher-panel-search">
            <Search aria-hidden="true" />
            <input
              ref={actionQueryRef}
              value={actionQuery}
              type="search"
              placeholder="搜索操作或文件…"
              aria-label="搜索当前窗口的操作或文件"
              role="combobox"
              aria-autocomplete="list"
              aria-expanded="true"
              aria-controls={`${id}-actions`}
              aria-activedescendant={
                selectedAction ? `${id}-action-${selectedAction.id}` : undefined
              }
              autoComplete="off"
              spellCheck={false}
              onChange={(event) => {
                setActionQuery(event.target.value);
                setSelectedActionId('open');
                if (actionListRef.current) actionListRef.current.scrollTop = 0;
              }}
            />
          </div>
          <div
            ref={actionListRef}
            className="launcher-action-list"
            id={`${id}-actions`}
            role="listbox"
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
                  {action.group &&
                    action.group !== actions[index - 1]?.group && (
                      <div
                        className="launcher-action-group"
                        role="presentation"
                      >
                        {action.group}
                      </div>
                    )}
                  <button
                    type="button"
                    id={`${id}-action-${action.id}`}
                    className="launcher-row launcher-action"
                    role="option"
                    aria-label={`${action.label}${action.detail ? `，${action.detail}` : ''}`}
                    aria-selected={selectedAction?.id === action.id}
                    aria-disabled={busy}
                    data-action={action.command.type}
                    onFocus={() => setSelectedActionId(action.id)}
                    onPointerMove={(event) =>
                      pointerSelect(event, () => setSelectedActionId(action.id))
                    }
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
                    {action.id === 'open' && <kbd aria-hidden="true">↵</kbd>}
                  </button>
                </Fragment>
              );
            })}
            {!actions.length && (
              <div className="launcher-empty">
                <Search aria-hidden="true" />
                <span>没有匹配的操作或文件</span>
              </div>
            )}
          </div>
        </div>
      )}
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
          <span className="launcher-divider" aria-hidden="true" />
          <button
            ref={moreRef}
            type="button"
            className="launcher-footer-button launcher-more"
            disabled={!selected}
            aria-expanded={!!target}
            aria-controls={`${id}-panel`}
            onClick={() => (target ? setTargetId(null) : openActions())}
          >
            <span>操作</span>
            <span className="launcher-keys" aria-hidden="true">
              <kbd>{modifier}</kbd>
              <kbd>K</kbd>
            </span>
          </button>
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
