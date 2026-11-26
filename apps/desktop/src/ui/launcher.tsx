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
  ArrowDownToLine,
  ArrowUpFromLine,
  FileUp,
  AppWindow,
  LogOut,
  Mic,
  MicOff,
  Monitor,
  MonitorUp,
  PanelsTopLeft,
  Search,
  X,
  type LucideIcon,
} from 'lucide-react';
import type { ClientGateway, ExchangeAction } from '../domain/gateway';
import {
  windowEntries,
  type DirectorySnapshot,
  type WindowEntry,
} from '../domain/model';
import { AppIcon } from './primitives';
import type { RunAction } from './window-card';
import { WindowThumbnail } from './window-thumbnail';
import { RemoteProfiles } from './remote-profiles';
import { useWindowAssets } from './use-window-assets';
import type { VisibleWindowAssets } from '../state/window-assets';
import './launcher.css';

interface LauncherAction {
  id:
    | 'closeApp'
    | 'returnControl'
    | 'close'
    | ExchangeAction
    | 'cancelExchange'
    | 'microphone';
  label: string;
  group: string;
  icon: LucideIcon;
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

interface LauncherItem {
  id: string;
  backendId: string;
  title: string;
  subtitle: string;
  mapped: boolean;
  window?: WindowEntry;
  launch?: boolean;
  closeApp?: string;
  returnControl?: string;
}

function launcherItems(snapshot: DirectorySnapshot): LauncherItem[] {
  const windows = windowEntries(snapshot).filter(
    (entry) => entry.backend.status === 'online',
  );
  const displays = snapshot.displays.filter((display) =>
    snapshot.backends.some(
      (backend) =>
        backend.id === display.backendId && backend.status === 'online',
    ),
  );
  // APP-only sessions still need a way to hand control back. Use the
  // existing actions panel, including when only a launcher is available.
  const appSessionReturn = (backendId: string) =>
    displays.some((display) => display.backendId === backendId)
      ? undefined
      : (snapshot.backends.find((backend) => backend.id === backendId)?.commands
          .returnControl ?? undefined);
  const items = [
    ...windows.map((entry) => {
      const token = entry.backend.commands.closeApps[entry.application.id];
      return {
        id: entry.window.id,
        backendId: entry.backend.id,
        title: entry.window.title,
        subtitle: entry.application.name,
        mapped: entry.mapped,
        window: entry,
        closeApp: token,
        returnControl: appSessionReturn(entry.backend.id),
      };
    }),
    ...displays.map((display) => ({
      id: display.id,
      backendId: display.backendId,
      title: displays.length > 1 ? `远端桌面 · ${display.name}` : '远端桌面',
      subtitle: `${display.primary ? '主显示器' : '显示器'} · ${display.width} × ${display.height}`,
      mapped: display.mapped,
      returnControl:
        snapshot.backends.find((backend) => backend.id === display.backendId)
          ?.commands.returnControl ?? undefined,
    })),
    ...snapshot.backends.flatMap((backend) =>
      backend.status === 'online'
        ? backend.commands.launchers.map(({ token, label }) => ({
            id: token,
            backendId: backend.id,
            title: label,
            subtitle: '启动远端应用',
            mapped: false,
            launch: true,
            returnControl: appSessionReturn(backend.id),
          }))
        : [],
    ),
  ];
  if (snapshot.mode !== 'remote' || snapshot.backends.length < 2) return items;
  // Expose the origin only where titles collide across different hosts.
  const origins = new Map<string, Set<string>>();
  for (const entry of items) {
    const hosts = origins.get(entry.title) ?? new Set<string>();
    hosts.add(entry.backendId);
    origins.set(entry.title, hosts);
  }
  for (const entry of items) {
    if (origins.get(entry.title)!.size < 2) continue;
    const backend = snapshot.backends.find((b) => b.id === entry.backendId)!;
    const name = snapshot.backends.some(
      (b) => b.id !== backend.id && b.name === backend.name,
    )
      ? backend.hostname
      : backend.name;
    entry.subtitle += ' · ' + name;
  }
  return items;
}

function ItemIcon({
  item,
  assets,
}: {
  item: LauncherItem;
  assets: VisibleWindowAssets;
}) {
  const icon = assets.get(item.id, 'Icon');
  if (icon?.kind === 'image') {
    return (
      <img
        className="app-icon"
        src={icon.value.url}
        alt=""
        width={36}
        height={36}
        draggable={false}
      />
    );
  }
  if (item.launch)
    return (
      <AppWindow className="app-icon app-icon-fallback" aria-hidden="true" />
    );
  return item.window ? (
    <AppIcon application={item.window.application} />
  ) : (
    <Monitor className="app-icon app-icon-fallback" aria-hidden="true" />
  );
}

function primaryLabel(entry: LauncherItem | undefined) {
  if (entry?.launch) return '启动应用';
  if (entry && !entry.window) return entry.mapped ? '聚焦桌面' : '打开桌面';
  return entry?.mapped ? '聚焦窗口' : '映射窗口';
}

function hasWindowActions(entry?: LauncherItem) {
  return !!(entry?.mapped || entry?.closeApp || entry?.returnControl);
}

function windowActions(
  entry: LauncherItem,
  exchange: boolean,
  transferring: boolean,
  microphone: DirectorySnapshot['backends'][number]['microphone'],
): LauncherAction[] {
  const actions: LauncherAction[] = [];
  if (entry.mapped)
    actions.push({ id: 'close', label: '关闭映射', group: '映射', icon: X });
  if (exchange) {
    if (transferring)
      actions.push({
        id: 'cancelExchange',
        label: '取消传输',
        group: '剪贴板',
        icon: X,
      });
    else
      actions.push(
        {
          id: 'pushClipboard',
          label: '发送本机剪贴板',
          group: '剪贴板',
          icon: ArrowUpFromLine,
        },
        {
          id: 'pullClipboard',
          label: '取回远端剪贴板',
          group: '剪贴板',
          icon: ArrowDownToLine,
        },
        {
          id: 'sendFiles',
          label: '发送文件到远端剪贴板…',
          group: '剪贴板',
          icon: FileUp,
        },
      );
  }
  if (microphone) {
    actions.push({
      id: 'microphone',
      label: microphone.enabled ? '关闭本机麦克风' : '开启本机麦克风',
      icon: microphone.enabled ? MicOff : Mic,
      group: '音频',
    });
  }
  if (entry.closeApp)
    actions.push({
      id: 'closeApp',
      label: '请求关闭远端应用',
      group: '远端应用',
      icon: LogOut,
    });
  if (entry.returnControl)
    actions.push({
      id: 'returnControl',
      label: '将会话控制权交还远端电脑',
      group: 'Windows 会话',
      icon: MonitorUp,
    });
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
  const [remotePage, setRemotePage] = useState<'add' | 'manage' | null>(null);
  const [transfers, setTransfers] = useState(new Map<string, string>());
  const [notice, setNotice] = useState<{ token: string; text: string } | null>(
    null,
  );
  const real = snapshot.mode === 'remote';
  const profiles = real ? gateway.remotes : undefined;
  const remote =
    real && snapshot.backends.length === 1 ? snapshot.backends[0] : undefined;
  const hasOnline =
    real && snapshot.backends.some((b) => b.status === 'online');
  const chooseOffline =
    !!profiles &&
    !query &&
    snapshot.backends.length > 1 &&
    snapshot.backends.every((b) => b.status === 'offline');
  const reconnect =
    remote?.status === 'offline' && profiles
      ? () => profiles.connect(remote.id)
      : undefined;
  const connectionMessage =
    remote && remote.status !== 'online' ? remote.description : undefined;
  const entries = launcherItems(snapshot);
  const visible = entries.filter((entry) =>
    matches(
      `${entry.title} ${entry.subtitle} ${real ? (snapshot.backends.find((b) => b.id === entry.backendId)?.name ?? '') : ''}`,
      query,
    ),
  );
  const target = entries.find((entry) => entry.id === targetId);
  const selected =
    target ?? visible.find((entry) => entry.id === selectedId) ?? visible[0];
  const assets = useWindowAssets(
    hasOnline && !remotePage ? gateway.windowAssets : undefined,
    resultsRef,
    selected?.window ? selected.id : undefined,
    activationCounter,
  );
  const artwork = selected && assets.get(selected.id, 'Thumbnail');
  const previewWindow = selected?.window;
  const previewEntry =
    previewWindow && artwork?.kind === 'image'
      ? {
          ...previewWindow,
          window: { ...previewWindow.window, thumbnail: artwork.value },
        }
      : previewWindow;
  const showPreview =
    snapshot.mode === 'demo' ||
    snapshot.windows.some((window) => window.thumbnail) ||
    (hasOnline && !!gateway.windowAssets && snapshot.windows.length > 0);
  const selectedBackend = snapshot.backends.find(
    (b) => b.id === selected?.backendId,
  );
  const exchange =
    selectedBackend?.exchange?.targetId === selected?.id && gateway.clipboard
      ? selectedBackend?.exchange
      : null;
  const currentTransfer = exchange && transfers.get(exchange.token);
  const transferring = !!currentTransfer;
  const microphone =
    selectedBackend?.microphone?.targetId === selected?.id &&
    gateway.setMicrophone
      ? (selectedBackend?.microphone ?? null)
      : null;
  const actions = target
    ? windowActions(target, !!exchange, transferring, microphone)
    : [];
  const hasActions = hasWindowActions(selected);
  const firstActionId = actions[0]?.id;
  const modifier = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl';

  if (lastActivation !== activationCounter) {
    setLastActivation(activationCounter);
    setQuery('');
    setSelectedId(null);
    setTargetId(null);
    setRemotePage(null);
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
    if (!remotePage) queryRef.current?.focus({ preventScroll: true });
  }, [remotePage]);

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
  }, [targetId, firstActionId, snapshot.revision, transferring]);

  function openActions(entry = selected) {
    if (!entry || !hasWindowActions(entry)) return;
    setNotice(null);
    setSelectedId(entry.id);
    setTargetId(entry.id);
  }

  function execute(entry: LauncherItem | undefined, action?: LauncherAction) {
    if (!entry) return;
    if (pending.has(entry.id)) return;
    const activation = activationCounter;

    if (
      action?.id === 'closeApp' ||
      action?.id === 'returnControl' ||
      (!action && entry.launch)
    ) {
      const token = !action
        ? entry.id
        : action.id === 'closeApp'
          ? entry.closeApp
          : entry.returnControl;
      const send = gateway.runRemoteCommand?.bind(gateway);
      if (!send || !token || pending.has(token)) return;
      run(token, async () => {
        await send(token);
        if (activation !== currentActivation.current) return;
        setTargetId((current) => (current === entry.id ? null : current));
        if (!action && entry.launch) setQuery('');
      });
      return;
    }
    if (action?.id === 'microphone') {
      if (
        microphone?.targetId === entry.id &&
        gateway.setMicrophone &&
        !pending.has(microphone.token)
      ) {
        const { token, enabled } = microphone;
        run(token, () => gateway.setMicrophone!(token, !enabled));
      }
      return;
    }
    if (action && action.id !== 'close') {
      const clipboard = gateway.clipboard;
      const permission = selectedBackend?.exchange;
      if (!clipboard || !permission || permission.targetId !== entry.id) return;
      const token = permission.token;
      if (action.id === 'cancelExchange') {
        if (currentTransfer) {
          run(`cancel-${currentTransfer}`, () =>
            clipboard.cancel(token, currentTransfer),
          );
        }
        return;
      }
      if (transferring) return;
      const operation = crypto.randomUUID();
      const intent = action.id;
      setTransfers((active) => new Map(active).set(token, operation));
      setNotice(null);
      run(operation, async () => {
        try {
          if (await clipboard.start(token, operation, intent)) {
            setNotice({
              token,
              text:
                intent === 'pullClipboard'
                  ? '已更新本机剪贴板'
                  : '已发送到远端剪贴板',
            });
          }
        } finally {
          setTransfers((active) => {
            if (active.get(token) !== operation) return active;
            const remaining = new Map(active);
            remaining.delete(token);
            return remaining;
          });
        }
      });
      return;
    }

    run(entry.id, async () => {
      if (!action) {
        if (entry.window) await gateway.openWindow(entry.id);
        else await gateway.selectDisplay(entry.id, true);
        if (activation === currentActivation.current) await onDismiss();
      } else {
        if (entry.window) await gateway.closeWindow(entry.id);
        else await gateway.selectDisplay(entry.id, false);
        if (activation === currentActivation.current) {
          setTargetId((current) => (current === entry.id ? null : current));
        }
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
      const current = visible.findIndex((entry) => entry.id === selected?.id);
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
        setSelectedId(next.id);
        if (next === visible[0] && resultsRef.current) {
          resultsRef.current.scrollTop = 0;
        } else {
          document
            .getElementById(`${id}-window-${next.id}`)
            ?.scrollIntoView({ block: 'nearest' });
        }
      }
    } else if (event.key === 'Enter' && event.target === queryRef.current) {
      event.preventDefault();
      if (chooseOffline) {
        setRemotePage('manage');
        return;
      }
      if (!selected && !query && profiles && !snapshot.backends.length) {
        setRemotePage('add');
        return;
      }
      if (!selected && !query && reconnect) {
        run('reconnect', reconnect);
        return;
      }
      execute(selected);
    }
  }

  if (remotePage && profiles)
    return (
      <RemoteProfiles
        remotes={profiles}
        backends={snapshot.backends}
        startWithForm={remotePage === 'add'}
        close={() => setRemotePage(null)}
      />
    );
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
            selected ? `${id}-window-${selected.id}` : undefined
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
        {profiles && snapshot.backends.length > 0 && !chooseOffline && (
          <button
            type="button"
            className="launcher-footer-button remote-manage"
            onClick={() => setRemotePage('manage')}
          >
            管理远端
          </button>
        )}
      </div>
      <div
        className="launcher-content"
        data-actions-open={!!target}
        data-list-only={!target && !showPreview}
      >
        <div ref={resultsRef} className="launcher-main" inert={!!target}>
          <div className="launcher-section-label" data-tauri-drag-region>
            <span>
              {query
                ? '搜索结果'
                : snapshot.displays.length
                  ? '窗口与桌面'
                  : '可用窗口'}
            </span>
            <span>{visible.length}</span>
          </div>
          <div
            className="launcher-results"
            id={`${id}-windows`}
            role="listbox"
            aria-label="窗口"
          >
            {visible.map((entry) => {
              const taskbar = assets.get(entry.id, 'TaskbarProgress');
              const progress =
                taskbar?.kind === 'progress'
                  ? taskbar.value
                  : entry.window?.application.capabilities.progress &&
                    entry.window.window.progress;
              return (
                <button
                  type="button"
                  key={entry.id}
                  id={`${id}-window-${entry.id}`}
                  className="launcher-row"
                  role="option"
                  data-remote-window-id={
                    real && entry.window ? entry.id : undefined
                  }
                  tabIndex={-1}
                  aria-selected={selected?.id === entry.id}
                  aria-label={`${entry.title}，${entry.subtitle}，${entry.mapped ? '已映射，' : ''}${primaryLabel(entry)}`}
                  aria-disabled={pending.has(entry.id)}
                  onFocus={() => setSelectedId(entry.id)}
                  onPointerMove={(event) =>
                    pointerSelect(event, () => setSelectedId(entry.id))
                  }
                  onContextMenu={(event) => {
                    event.preventDefault();
                    openActions(entry);
                  }}
                  onClick={() => execute(entry)}
                >
                  <ItemIcon item={entry} assets={assets} />
                  <span className="launcher-copy">
                    <span className="launcher-title" title={entry.title}>
                      {entry.title}
                    </span>
                    <span className="launcher-meta">
                      <span className="launcher-meta-text">
                        {entry.subtitle}
                      </span>
                    </span>
                  </span>
                  <span className="launcher-accessory">
                    <span className="launcher-status">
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
                <span role="status">
                  {query
                    ? '没有找到窗口'
                    : connectionMessage ||
                      (chooseOffline
                        ? '所有远端均未连接'
                        : profiles && !snapshot.backends.length
                          ? '尚未连接远端'
                          : '暂无可用窗口')}
                </span>
                {profiles &&
                  !query &&
                  (!snapshot.backends.length || chooseOffline) && (
                    <button
                      type="button"
                      className="remote-link"
                      onClick={() =>
                        setRemotePage(chooseOffline ? 'manage' : 'add')
                      }
                    >
                      {chooseOffline ? '管理远端' : '添加远端'}{' '}
                      <kbd aria-hidden="true">↵</kbd>
                    </button>
                  )}
                {!query &&
                  !entries.length &&
                  gateway.runRemoteCommand &&
                  snapshot.backends.map((backend) => {
                    const token = backend.commands.returnControl;
                    return (
                      token && (
                        <button
                          key={token}
                          type="button"
                          className="launcher-return"
                          disabled={pending.has(token)}
                          onClick={() => {
                            if (!pending.has(token))
                              run(token, () =>
                                gateway.runRemoteCommand!(token),
                              );
                          }}
                        >
                          将会话控制权交还
                          {snapshot.backends.length === 1
                            ? '远端电脑'
                            : backend.name}
                        </button>
                      )
                    );
                  })}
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
                data-action-tabstop
                onClick={() => setTargetId(null)}
              >
                <ArrowLeft aria-hidden="true" />
                <span>{showPreview ? '返回预览' : '返回列表'}</span>
                <kbd aria-hidden="true">Esc</kbd>
              </button>
            </div>
            <div className="launcher-panel-identity">
              <ItemIcon item={target} assets={assets} />
              <div className="launcher-copy">
                <div className="launcher-title" title={target.title}>
                  {target.title}
                </div>
                <div className="launcher-meta">{target.subtitle}</div>
              </div>
            </div>
            <div
              className="launcher-action-list"
              role="group"
              aria-label="操作"
            >
              {actions.map((action, index) => {
                const Icon = action.icon;
                const micBusy =
                  action.id === 'microphone' &&
                  !!microphone &&
                  pending.has(microphone.token);
                const commandToken =
                  action.id === 'returnControl' || action.id === 'closeApp'
                    ? target[action.id]
                    : undefined;
                const busy =
                  pending.has(target.id) ||
                  micBusy ||
                  (!!commandToken && pending.has(commandToken));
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
                      aria-label={action.label}
                      aria-disabled={busy}
                      data-action={action.id}
                      data-action-tabstop
                      onClick={() => execute(target, action)}
                    >
                      <Icon aria-hidden="true" />
                      <span className="launcher-copy">
                        <span className="launcher-title">
                          {micBusy ? '正在切换麦克风…' : action.label}
                        </span>
                      </span>
                    </button>
                  </Fragment>
                );
              })}
              {exchange &&
                (transferring || notice?.token === exchange.token) && (
                  <div className="launcher-action-group" role="status">
                    {transferring ? '正在传输…' : notice?.text}
                  </div>
                )}
            </div>
          </section>
        ) : (
          showPreview && (
            <section className="launcher-preview" aria-label="窗口预览">
              {selected && previewEntry ? (
                <>
                  <div className="launcher-preview-heading">
                    <span>窗口预览</span>
                    {snapshot.mode === 'demo' && <span>示例</span>}
                  </div>
                  <div className="launcher-preview-image">
                    <WindowThumbnail key={selected.id} entry={previewEntry} />
                  </div>
                </>
              ) : (
                <div className="launcher-preview-empty">
                  {selected?.launch
                    ? '启动后可选择窗口'
                    : selected && !selected.window
                      ? '暂无桌面预览'
                      : '暂无窗口预览'}
                </div>
              )}
            </section>
          )
        )}
      </div>
      <footer className="launcher-footer">
        <div className="launcher-brand" data-tauri-drag-region>
          <PanelsTopLeft aria-hidden="true" />
          <span>AnyRemote</span>
        </div>
        <div className="launcher-footer-actions">
          {(!!selected || (!query && reconnect)) && (
            <button
              type="button"
              className="launcher-footer-button launcher-primary"
              disabled={
                reconnect
                  ? pending.has('reconnect')
                  : !selected || !!target || pending.has(selected.id)
              }
              onClick={() =>
                reconnect ? run('reconnect', reconnect) : execute(selected)
              }
            >
              <span>
                {!selected && reconnect ? '重新连接' : primaryLabel(selected)}
              </span>
              <kbd aria-hidden="true">↵</kbd>
            </button>
          )}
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
