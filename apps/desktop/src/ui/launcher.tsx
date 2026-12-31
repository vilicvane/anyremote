import {
  Fragment,
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type PointerEvent,
} from 'react';
import {
  ArrowLeft,
  ArrowDownToLine,
  ArrowUpFromLine,
  Eye,
  EyeOff,
  FileUp,
  FolderUp,
  AppWindow,
  LogOut,
  Mic,
  MicOff,
  Monitor,
  Ellipsis,
  Search,
  Settings,
  Volume2,
  VolumeX,
  X,
  type LucideIcon,
} from 'lucide-react';
import type {
  ClientGateway,
  ExchangeAction,
  OpenedWindow,
  SettingsTab,
} from '../domain/gateway';
import type { DirectorySnapshot } from '../domain/model';
import { useI18n } from '../i18n/context';
import { localizeBackendDescription } from '../i18n/messages';
import type { Messages } from '../i18n/messages';
import { AppIcon, type RunAction } from './primitives';
import { WindowThumbnail } from './window-thumbnail';
import { RemoteProfiles } from './remote-profiles';
import { RemoteMark } from './remote-mark';
import { resolveRemoteTheme } from './remote-theme';
import { ServerPanel } from './server-panel';
import { GeneralSettingsPanel } from './general-settings';
import { RemoteMenu } from './remote-menu';
import { useWindowAssets } from './use-window-assets';
import type { VisibleWindowAssets } from '../state/window-assets';
import {
  displayItem,
  launcherGroups,
  matches,
  pathLaunchItems,
  remoteLabel,
  type LauncherItem,
} from './launcher-items';
import {
  executableQuery,
  useApplicationSearch,
} from './use-application-search';
import './launcher.css';

interface LauncherAction {
  id:
    | 'closeApp'
    | 'close'
    | 'toggleAutoMap'
    | ExchangeAction
    | 'cancelExchange'
    | 'microphone';
  label: string;
  group: string;
  icon: LucideIcon;
}

function ItemIcon({
  item,
  assets,
}: {
  item: LauncherItem;
  assets: VisibleWindowAssets;
}) {
  const primary = item.iconId && assets.get(item.iconId, 'Icon');
  const icon =
    primary && primary.kind === 'unavailable' && item.fallbackIconId
      ? assets.get(item.fallbackIconId, 'Icon')
      : primary;
  if (icon && icon.kind === 'image') {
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

function primaryLabel(
  entry: LauncherItem | undefined,
  text: Messages['launcher'],
) {
  if (entry?.launch) return text.primaryLaunchApp;
  if (entry && !entry.window)
    return entry.mapped ? text.primaryFocusDesktop : text.primaryOpenDesktop;
  return entry?.mapped ? text.primaryFocusWindow : text.primaryMapWindow;
}

function hasWindowActions(entry?: LauncherItem, canToggleAutoMap = false) {
  return !!(
    entry?.mapped ||
    entry?.window?.window.opening ||
    entry?.closeApp ||
    (canToggleAutoMap && entry?.window?.window.autoMapIgnored !== undefined)
  );
}

function windowActions(
  entry: LauncherItem,
  exchange: boolean,
  transferring: boolean,
  microphone: DirectorySnapshot['backends'][number]['microphone'],
  canToggleAutoMap: boolean,
  text: Messages['launcher'],
): LauncherAction[] {
  const actions: LauncherAction[] = [];
  if (entry.mapped || entry.window?.window.opening)
    actions.push({
      id: 'close',
      label: entry.window ? text.actionUnmap : text.actionExitDesktop,
      group: text.actionGroupMapping,
      icon: X,
    });
  if (canToggleAutoMap && entry.window?.window.autoMapIgnored !== undefined) {
    const ignored = entry.window.window.autoMapIgnored;
    actions.push({
      id: 'toggleAutoMap',
      label: ignored ? text.actionAllowAutoMap : text.actionIgnoreAutoMap,
      group: text.actionGroupMapping,
      icon: ignored ? Eye : EyeOff,
    });
  }
  if (exchange) {
    if (transferring)
      actions.push({
        id: 'cancelExchange',
        label: text.actionCancelTransfer,
        group: text.actionGroupClipboard,
        icon: X,
      });
    else
      actions.push(
        {
          id: 'pushClipboard',
          label: text.actionPushClipboard,
          group: text.actionGroupClipboard,
          icon: ArrowUpFromLine,
        },
        {
          id: 'pullClipboard',
          label: text.actionPullClipboard,
          group: text.actionGroupClipboard,
          icon: ArrowDownToLine,
        },
        {
          id: 'sendFiles',
          label: text.actionSendFiles,
          group: text.actionGroupClipboard,
          icon: FileUp,
        },
        {
          id: 'sendFolders',
          label: text.actionSendFolders,
          group: text.actionGroupClipboard,
          icon: FolderUp,
        },
      );
  }
  if (microphone) {
    actions.push({
      id: 'microphone',
      label: microphone.enabled ? text.actionMicOff : text.actionMicOn,
      icon: microphone.enabled ? MicOff : Mic,
      group: text.actionGroupAudio,
    });
  }
  if (entry.closeApp)
    actions.push({
      id: 'closeApp',
      label: text.actionCloseApp,
      group: text.actionGroupRemoteApp,
      icon: LogOut,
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
  launcherVisible = true,
}: {
  snapshot: DirectorySnapshot;
  gateway: ClientGateway;
  run: RunAction;
  pending: ReadonlySet<string>;
  onDismiss: () => Promise<void>;
  activationCounter: number;
  launcherVisible?: boolean;
}) {
  const { t, locale } = useI18n();
  const id = useId();
  const rootRef = useRef<HTMLElement>(null);
  const queryRef = useRef<HTMLInputElement>(null);
  const mainPaneRef = useRef<HTMLDivElement>(null);
  const resultsRef = useRef<HTMLDivElement>(null);
  const actionButtonsRef = useRef(new Map<string, HTMLButtonElement>());
  const previousTargetRef = useRef<string | null>(null);
  const composingRef = useRef(false);
  const pointerRef = useRef('');
  const currentActivation = useRef(activationCounter);
  const interaction = useRef(0);
  const lastSettingsTabRef = useRef<SettingsTab | null>(null);
  const [lastActivation, setLastActivation] = useState(activationCounter);
  const [query, setQuery] = useState('');
  const [composing, setComposing] = useState(false);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [selectedOfflineId, setSelectedOfflineId] = useState<string | null>(
    null,
  );
  const [targetId, setTargetId] = useState<string | null>(null);
  const [menuId, setMenuId] = useState<string | null>(null);
  const [menuDisplayId, setMenuDisplayId] = useState<string>();
  const returnToMenuButton = useRef<string | null>(null);
  const pageScroll = useRef<number | null>(null);
  const [remotePage, setRemotePage] = useState<
    'add' | SettingsTab | { kind: 'edit'; backendId: string } | null
  >(null);
  const [transfers, setTransfers] = useState(new Map<string, string>());
  const [notice, setNotice] = useState<{ token: string; text: string } | null>(
    null,
  );
  const real = snapshot.mode === 'remote';
  const profiles = real ? gateway.remotes : undefined;
  const hasOnline =
    real && snapshot.backends.some((b) => b.status === 'online');
  const anyConnecting =
    real && snapshot.backends.some((b) => b.status === 'connecting');
  const pathQuery = real ? executableQuery(query) : undefined;
  const asciiComposingQuery =
    composing && /^[a-z0-9\s'\u2019]+$/i.test(query)
      ? query.replace(/['\u2019]/g, '')
      : '';
  const searchQuery = composing ? asciiComposingQuery : query;
  const search = useApplicationSearch(
    gateway,
    snapshot.backends,
    real &&
      !pathQuery &&
      !remotePage &&
      (!composing || asciiComposingQuery.trim().length > 0) &&
      !/[\\/]/.test(searchQuery)
      ? searchQuery
      : '',
  );
  const catalog = useMemo(
    () => launcherGroups(snapshot, search.applications, t.items),
    [snapshot, search.applications, t.items],
  );
  const assetGrants = useMemo(() => {
    const grants = new Map<string, string>();
    for (const { backend, items } of catalog) {
      // Window and launcher icon IDs are bound to `(attempt, session, connection)`.
      // Strip the trailing desktop revision from `launch-scope-<s>-<c>-<g>-<d>`
      // so desktop switches or clearing search never evict valid cached icons.
      const rawScope = backend.commands.launchScope;
      const connectionScope = rawScope
        ? (rawScope.match(/^(.*launch-scope-\d+-\d+)-\d+-\d+$/)?.[1] ??
          rawScope)
        : backend.id;
      for (const entry of items) {
        if (entry.iconId) grants.set(entry.iconId, connectionScope);
        if (entry.fallbackIconId)
          grants.set(entry.fallbackIconId, connectionScope);
      }
      const discoveredTokens = search.knownTokens.get(backend.id);
      if (discoveredTokens && backend.status !== 'offline') {
        for (const token of discoveredTokens) {
          grants.set(token, connectionScope);
        }
      }
    }
    return grants;
  }, [catalog, search.knownTokens]);
  const filterQuery =
    composing && asciiComposingQuery ? asciiComposingQuery : query;
  const groups = filterQuery.trim()
    ? catalog.flatMap((group) => {
        const items = group.items.filter(
          (entry) =>
            entry.matchedByRemote ||
            matches(
              `${entry.title} ${entry.subtitle} ${group.label}`,
              filterQuery,
            ),
        );
        return items.length ? [{ ...group, items }] : [];
      })
    : catalog;
  const visible = pathQuery
    ? pathQuery.path && gateway.launchApplication
      ? pathLaunchItems(pathQuery.path, snapshot.backends, t.items)
      : []
    : groups.flatMap((group) => group.items);
  const menu = catalog.find((group) => group.backend.id === menuId);
  const targetDisplay = menu?.displays.find(
    (display) => display.id === targetId,
  );
  const target =
    menu && targetDisplay
      ? displayItem(targetDisplay, menu.backend, t.items)
      : visible.find((entry) => entry.id === targetId);
  const first = visible[0];
  // Once a path needs a destination, a disconnect must not silently select the
  // surviving host. A fresh path starts a fresh choice.
  const path = pathQuery?.path;
  const solePathId = path && visible.length === 1 ? first?.id : undefined;
  const [pathDefault, setPathDefault] = useState({ path, id: solePathId });
  if (pathDefault.path !== path) setPathDefault({ path, id: solePathId });
  else if (pathDefault.id && pathDefault.id !== solePathId)
    setPathDefault({ path, id: undefined });
  const chooseLaunchTarget =
    !!first?.launch &&
    ((!!path && !pathDefault.id) ||
      visible.some(
        (other) =>
          other.launch &&
          other.backendId !== first.backendId &&
          other.title.localeCompare(first.title, undefined, {
            sensitivity: 'base',
          }) === 0,
      ) ||
      (search.pending && search.searchingMultiple));
  const selected =
    target ??
    visible.find((entry) => entry.id === selectedId) ??
    (chooseLaunchTarget || (selectedId && first?.launch) ? undefined : first);
  const offlineBackends =
    profiles && !query.trim() && !pathQuery && visible.length === 0
      ? snapshot.backends.filter((b) => b.status === 'offline')
      : [];
  const selectedOffline = offlineBackends.length
    ? (offlineBackends.find((b) => b.id === selectedOfflineId) ??
      offlineBackends[0])
    : undefined;
  const multiOfflineChoice = offlineBackends.length > 1;
  const assets = useWindowAssets(
    hasOnline ? gateway.windowAssets : undefined,
    resultsRef,
    selected?.window ? selected.id : undefined,
    assetGrants,
    launcherVisible && !remotePage,
    activationCounter,
  );
  const artwork = selected && assets.get(selected.id, 'Thumbnail');
  const previewWindow = selected?.window;
  const previewIcon =
    previewWindow && assets.get(previewWindow.window.id, 'Icon');
  const previewEntry = previewWindow
    ? {
        ...previewWindow,
        application:
          previewIcon?.kind === 'image'
            ? { ...previewWindow.application, iconUrl: previewIcon.value.url }
            : previewWindow.application,
        window:
          artwork?.kind === 'image'
            ? { ...previewWindow.window, thumbnail: artwork.value }
            : previewWindow.window,
      }
    : previewWindow;
  const showPreview =
    !!selected?.window &&
    (snapshot.mode === 'demo' ||
      snapshot.windows.some((window) => window.thumbnail) ||
      (hasOnline && !!gateway.windowAssets && snapshot.windows.length > 0));
  const selectedBackend = snapshot.backends.find(
    (b) => b.id === selected?.backendId,
  );
  const activeRemote = remotePage
    ? undefined
    : (menu?.backend ?? selectedBackend ?? selectedOffline);
  const launcherTheme = resolveRemoteTheme(activeRemote?.appearance);
  const launcherStyle = {
    '--launcher-accent-light': launcherTheme.accentLight,
    '--launcher-accent-dark': launcherTheme.accentDark,
    '--launcher-primary': launcherTheme.primary,
    '--launcher-primary-hover': launcherTheme.primaryHover,
    '--launcher-primary-ink': launcherTheme.primaryInk,
    '--launcher-primary-kbd-border': launcherTheme.primaryKbdBorder,
  } as CSSProperties;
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
  const canToggleAutoMap = !!gateway.setWindowAutoMapIgnored;
  const actions = target
    ? windowActions(
        target,
        !!exchange,
        transferring,
        microphone,
        canToggleAutoMap,
        t.launcher,
      )
    : [];
  const hasActions = hasWindowActions(selected, canToggleAutoMap);
  const panelOpen = !!(target || menu);
  const firstActionId = actions[0]?.id;
  const modifier = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl';

  if (lastActivation !== activationCounter) {
    setLastActivation(activationCounter);
    setQuery('');
    setComposing(false);
    setSelectedId(null);
    setSelectedOfflineId(null);
    setTargetId(null);
    setMenuId(null);
    setRemotePage(null);
  }
  if (targetId && (!target || !actions.length)) setTargetId(null);
  if (menuId && !menu) setMenuId(null);

  useLayoutEffect(() => {
    currentActivation.current = activationCounter;
    interaction.current++;
    pageScroll.current = null;
    returnToMenuButton.current = null;
    const hadComposition = composingRef.current;
    composingRef.current = false;
    pointerRef.current = '';
    if (hadComposition && document.activeElement === queryRef.current) {
      queryRef.current?.blur();
    }
    queryRef.current?.focus({ preventScroll: true });
    if (resultsRef.current) resultsRef.current.scrollTop = 0;
  }, [activationCounter]);

  useLayoutEffect(() => {
    if (remotePage) return;
    if (pageScroll.current !== null && resultsRef.current) {
      resultsRef.current.scrollTop = pageScroll.current;
      pageScroll.current = null;
    }
    if (!menuId) queryRef.current?.focus({ preventScroll: true });
  }, [remotePage, menuId]);

  useEffect(() => {
    const discard = () => {
      interaction.current++;
    };
    const leave = () => {
      if (gateway.isUacPromptActive) {
        void gateway
          .isUacPromptActive()
          .then((active) => {
            if (!active) discard();
          })
          .catch(discard);
      } else {
        discard();
      }
    };
    window.addEventListener('blur', leave);
    return () => {
      window.removeEventListener('blur', leave);
      discard();
    };
  }, [gateway]);

  const syncStickyHeadings = useCallback(() => {
    const scroller = resultsRef.current;
    const pane = mainPaneRef.current;
    if (!scroller) return;
    const scrollerTop = scroller.getBoundingClientRect().top;
    const headings = scroller.querySelectorAll<HTMLElement>(
      '.launcher-group-heading',
    );
    let stuckDividerY: number | null = null;
    let firstHeadingHeight: number | null = null;
    for (const heading of headings) {
      const body = heading.nextElementSibling as HTMLElement | null;
      const headingRect = heading.getBoundingClientRect();
      if (firstHeadingHeight === null && headingRect.height > 0) {
        firstHeadingHeight = Math.round(headingRect.height);
      }
      const stuck =
        !!body && body.getBoundingClientRect().top < headingRect.bottom - 0.5;
      const pinnedAtTop = headingRect.top >= scrollerTop - 0.5;
      if (stuck) {
        if (heading.dataset.stuck !== 'true') heading.dataset.stuck = 'true';
        if (stuckDividerY === null && pinnedAtTop) {
          stuckDividerY = Math.max(
            1,
            Math.round(headingRect.bottom - scrollerTop),
          );
        }
      } else if (heading.dataset.stuck) {
        delete heading.dataset.stuck;
      }
    }
    if (pane) {
      if (stuckDividerY !== null) {
        if (pane.dataset.hasStuck !== 'true') pane.dataset.hasStuck = 'true';
        pane.style.setProperty('--stuck-divider-y', `${stuckDividerY}px`);
      } else {
        if (pane.dataset.hasStuck) {
          delete pane.dataset.hasStuck;
        }
        if (firstHeadingHeight !== null) {
          pane.style.setProperty(
            '--stuck-divider-y',
            `${firstHeadingHeight}px`,
          );
        }
      }
    }
  }, []);

  useEffect(() => {
    if (!gateway.subscribeFocusRemote) return;
    let disposed = false;
    let stop: (() => void) | undefined;
    void gateway
      .subscribeFocusRemote((backendId) => {
        if (disposed) return;
        interaction.current++;
        setRemotePage(null);
        setTargetId(null);
        setMenuId(null);
        setQuery('');
        const group = catalog.find((item) => item.backend.id === backendId);
        if (group?.items[0]) {
          setSelectedId(group.items[0].id);
        }
        requestAnimationFrame(() => {
          const scroller = resultsRef.current;
          const heading = document.getElementById(`${id}-group-${backendId}`);
          if (!scroller || !heading) return;
          const groupEl = heading.closest(
            '.launcher-group',
          ) as HTMLElement | null;
          const target = groupEl ?? heading;
          const scrollerRect = scroller.getBoundingClientRect();
          const targetRect = target.getBoundingClientRect();
          scroller.scrollTop = Math.max(
            0,
            scroller.scrollTop + (targetRect.top - scrollerRect.top),
          );
          syncStickyHeadings();
        });
      })
      .then((unlisten) => {
        if (disposed) unlisten();
        else stop = unlisten;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      stop?.();
    };
  }, [gateway, catalog, id, syncStickyHeadings]);

  useLayoutEffect(() => {
    syncStickyHeadings();
  }, [syncStickyHeadings, groups.length, query, remotePage]);

  const [serverUpdateFlag, setServerUpdateFlag] = useState(false);
  const refreshServerUpdateRef = useRef<
    ((queueIfBusy?: boolean) => void) | null
  >(null);
  const serverUpdateAvailable = Boolean(
    gateway.localServer && serverUpdateFlag,
  );

  useEffect(() => {
    const localServer = gateway.localServer;
    if (!localServer) {
      refreshServerUpdateRef.current = null;
      return;
    }

    let disposed = false;
    let inFlight = false;
    let rerun = false;
    let stop: (() => void) | undefined;

    const refresh = (queueIfBusy = false) => {
      if (inFlight) {
        if (queueIfBusy) rerun = true;
        return;
      }

      inFlight = true;
      void localServer
        .snapshot()
        .then((snap) => {
          if (!disposed) {
            setServerUpdateFlag(
              Boolean(snap.exclusiveReadiness.serviceUpdateAvailable),
            );
          }
        })
        .catch(() => {})
        .finally(() => {
          inFlight = false;
          if (!disposed && rerun) {
            rerun = false;
            refresh(false);
          }
        });
    };

    const onFocus = () => refresh(false);
    refreshServerUpdateRef.current = refresh;
    refresh(false);
    window.addEventListener('focus', onFocus);

    if (localServer.subscribeChanged) {
      void localServer
        .subscribeChanged(() => refresh(true))
        .then((unlisten) => {
          if (disposed) unlisten();
          else stop = unlisten;
        })
        .catch(() => {});
    }

    return () => {
      disposed = true;
      if (refreshServerUpdateRef.current === refresh) {
        refreshServerUpdateRef.current = null;
      }
      window.removeEventListener('focus', onFocus);
      stop?.();
    };
  }, [gateway.localServer]);

  useEffect(() => {
    if (launcherVisible) {
      refreshServerUpdateRef.current?.(false);
    }
  }, [launcherVisible, activationCounter]);

  useEffect(() => {
    const localServer = gateway.localServer;
    if (!localServer?.subscribeOpen) return;
    let disposed = false;
    let stop: (() => void) | undefined;
    void localServer
      .subscribeOpen(() => {
        if (disposed) return;
        interaction.current++;
        setTargetId(null);
        setMenuId(null);
        lastSettingsTabRef.current = 'server';
        setRemotePage('server');
        void gateway.setLauncherPage?.('remotes');
      })
      .then((unlisten) => {
        if (disposed) unlisten();
        else stop = unlisten;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      stop?.();
    };
  }, [gateway, gateway.localServer]);

  useEffect(() => {
    if (!gateway.subscribeOpenSettings) return;
    let disposed = false;
    let stop: (() => void) | undefined;
    void gateway
      .subscribeOpenSettings((tab) => {
        if (disposed) return;
        interaction.current++;
        setTargetId(null);
        setMenuId(null);
        const resolved: SettingsTab =
          tab === 'manage' && !profiles
            ? 'general'
            : tab === 'server' && !gateway.localServer
              ? 'general'
              : tab;
        lastSettingsTabRef.current = resolved;
        setRemotePage(resolved);
        void gateway.setLauncherPage?.('remotes');
      })
      .then((unlisten) => {
        if (disposed) unlisten();
        else stop = unlisten;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      stop?.();
    };
  }, [gateway, profiles]);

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
    } else if (previousTargetRef.current && !menuId) {
      queryRef.current?.focus({ preventScroll: true });
    }
    previousTargetRef.current = targetId;
  }, [targetId, firstActionId, snapshot.revision, transferring, menuId]);

  useLayoutEffect(() => {
    if (menuId || !returnToMenuButton.current) return;
    const trigger = document.getElementById(returnToMenuButton.current);
    returnToMenuButton.current = null;
    (trigger ?? queryRef.current)?.focus({ preventScroll: true });
  }, [menuId]);

  function dismissPanel(clearMenuReturn = true) {
    if (clearMenuReturn) returnToMenuButton.current = null;
    setTargetId(null);
    setMenuId(null);
  }

  function openActions(entry = selected) {
    if (!entry || !hasWindowActions(entry, canToggleAutoMap)) return;
    interaction.current++;
    setNotice(null);
    setSelectedId(entry.id);
    setTargetId(entry.id);
  }

  function selectResult(id: string, cancelPending = true) {
    if (selected?.id !== id) {
      if (cancelPending) interaction.current++;
      setSelectedId(id);
    }
  }

  function defaultSettingsTab(): SettingsTab {
    const remembered = lastSettingsTabRef.current;
    if (remembered === 'manage' && profiles) return 'manage';
    if (remembered === 'server' && gateway.localServer) return 'server';
    if (remembered === 'general') return 'general';
    if (profiles) return 'manage';
    if (gateway.localServer) return 'server';
    return 'general';
  }

  function navigateRemotePage(page: typeof remotePage) {
    const activation = currentActivation.current;
    if (page === 'manage' || page === 'server' || page === 'general') {
      lastSettingsTabRef.current = page;
    }
    if (page) dismissPanel();
    run('launcher-page', async () => {
      interaction.current++;
      // Apply the native focus and stacking behavior before displaying the page.
      await gateway.setLauncherPage?.(page ? 'remotes' : 'search');
      if (activation === currentActivation.current) {
        if (page) pageScroll.current = resultsRef.current?.scrollTop ?? null;
        setRemotePage(page);
      } else if (page) {
        // Win+R may have reopened search while the native request was in flight.
        await gateway.setLauncherPage?.('search');
      }
    });
  }

  function switchSettingsTab(tab: SettingsTab) {
    lastSettingsTabRef.current = tab;
    setRemotePage(tab);
  }

  function openResult(
    id: string,
    intent: number,
    open: () => Promise<OpenedWindow | void>,
    keepMenu = false,
  ) {
    if (!keepMenu) {
      setSelectedId(id);
      queryRef.current?.focus({ preventScroll: true });
    }
    run(id, async () => {
      try {
        const opened = await open();
        if (intent !== interaction.current) return;
        if (opened) await opened.focus();
        else await onDismiss();
      } catch (error) {
        if (intent === interaction.current) throw error;
      }
    });
  }

  function execute(entry: LauncherItem | undefined, action?: LauncherAction) {
    if (!entry || pending.has(entry.id)) return;
    const intent = ++interaction.current;
    if (!action && entry.window) {
      openResult(entry.id, intent, () => gateway.openWindow(entry.id));
      return;
    }
    if (!action && entry.launch) {
      const { scope, target } = entry.launch;
      const launch = gateway.launchApplication?.bind(gateway);
      const send = gateway.runRemoteCommand?.bind(gateway);
      if (scope && launch) {
        openResult(entry.id, intent, () => {
          const settling =
            target.kind === 'launcher' ? search.settle(scope) : undefined;
          return settling
            ? settling.then(() => launch(scope, target))
            : launch(scope, target);
        });
      } else if (target.kind === 'launcher' && send) {
        run(entry.id, async () => {
          await send(target.token);
          if (intent === interaction.current) setQuery('');
        });
      }
      return;
    }
    if (action?.id === 'toggleAutoMap') {
      const ignored = entry.window?.window.autoMapIgnored;
      if (
        ignored !== undefined &&
        gateway.setWindowAutoMapIgnored &&
        !pending.has(`automap:${entry.id}`)
      ) {
        run(`automap:${entry.id}`, () =>
          gateway.setWindowAutoMapIgnored!(entry.id, !ignored),
        );
      }
      return;
    }
    if (action?.id === 'closeApp') {
      const token = entry.closeApp;
      const send = gateway.runRemoteCommand?.bind(gateway);
      if (!send || !token || pending.has(token)) return;
      run(token, async () => {
        await send(token);
        if (intent !== interaction.current) return;
        setTargetId((current) => (current === entry.id ? null : current));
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
                  ? t.launcher.clipboardPulled
                  : t.launcher.clipboardPushed,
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

    if (!action) {
      openResult(entry.id, intent, () => gateway.selectDisplay(entry.id, true));
      return;
    }
    run(entry.id, async () => {
      if (entry.window) await gateway.closeWindow(entry.id);
      else await gateway.selectDisplay(entry.id, false);
      if (intent === interaction.current) {
        setTargetId((current) => (current === entry.id ? null : current));
      }
    });
  }

  function dismiss() {
    interaction.current++;
    run('launcher-dismiss', onDismiss);
  }

  function editQuery(value: string) {
    interaction.current++;
    setQuery(value);
    setSelectedId(null);
    setSelectedOfflineId(null);
    if (resultsRef.current) resultsRef.current.scrollTop = 0;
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
    if (command && !event.altKey && !event.shiftKey && event.key === ',') {
      event.preventDefault();
      navigateRemotePage(defaultSettingsTab());
      return;
    }
    if (menu && !target) {
      if (event.key === 'Escape') {
        event.preventDefault();
        dismissRemoteMenu();
      }
      return;
    }
    if (command && !event.altKey && event.key.toLowerCase() === 'k') {
      const trigger =
        event.target instanceof HTMLButtonElement
          ? event.target.dataset.remoteMenu
          : undefined;
      if (trigger) {
        event.preventDefault();
        openRemoteMenu(trigger);
        return;
      }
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
        editQuery('');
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
      if (visible.length > 0) {
        const current = visible.findIndex((entry) => entry.id === selected?.id);
        const next =
          visible[
            Math.max(
              0,
              Math.min(
                visible.length - 1,
                current === -1 && event.key === 'ArrowUp'
                  ? visible.length - 1
                  : current + (event.key === 'ArrowDown' ? 1 : -1),
              ),
            )
          ];
        event.preventDefault();
        queryRef.current?.focus({ preventScroll: true });
        if (next) {
          selectResult(next.id);
          if (
            next === visible[0] &&
            (pathQuery || groups[0]?.backend.id === next.backendId) &&
            resultsRef.current
          ) {
            resultsRef.current.scrollTop = 0;
          } else {
            document
              .getElementById(`${id}-window-${next.id}`)
              ?.scrollIntoView({ block: 'nearest' });
          }
        }
      } else if (multiOfflineChoice) {
        const current = offlineBackends.findIndex(
          (backend) => backend.id === selectedOffline?.id,
        );
        const next =
          offlineBackends[
            Math.max(
              0,
              Math.min(
                offlineBackends.length - 1,
                current === -1 && event.key === 'ArrowUp'
                  ? offlineBackends.length - 1
                  : current + (event.key === 'ArrowDown' ? 1 : -1),
              ),
            )
          ];
        event.preventDefault();
        queryRef.current?.focus({ preventScroll: true });
        if (next) {
          interaction.current++;
          setSelectedOfflineId(next.id);
          document
            .getElementById(`${id}-group-heading-${next.id}`)
            ?.scrollIntoView({ block: 'nearest' });
        }
      }
    } else if (event.key === 'Enter' && event.target === queryRef.current) {
      event.preventDefault();
      if (!selected && !query && profiles && !snapshot.backends.length) {
        navigateRemotePage('add');
        return;
      }
      if (!selected && !query && selectedOffline && profiles) {
        if (!pending.has(selectedOffline.id)) {
          run(selectedOffline.id, () => profiles.connect(selectedOffline.id));
        }
        return;
      }
      if (!selected && !query && groups.length === 1) {
        openRemoteMenu(groups[0]!.backend.id);
        return;
      }
      execute(selected);
    }
  }

  function openRemoteMenu(backendId: string) {
    interaction.current++;
    returnToMenuButton.current = `${id}-menu-${backendId}`;
    setMenuDisplayId(undefined);
    setMenuId(backendId);
  }

  function dismissRemoteMenu() {
    interaction.current++;
    setMenuId(null);
  }

  function renderRow(entry: LauncherItem) {
    const taskbar = assets.get(entry.id, 'TaskbarProgress');
    const progress =
      taskbar?.kind === 'progress'
        ? taskbar.value
        : entry.window?.application.capabilities.progress &&
          entry.window.window.progress;
    const rowHasActions = hasWindowActions(entry, canToggleAutoMap);
    const isSelected = selected?.id === entry.id;
    const isTarget = targetId === entry.id;
    const isPending = pending.has(entry.id);
    const statusLabel = entry.mapped
      ? t.launcher.statusMapped
      : entry.window?.window.opening || (entry.window && isPending)
        ? t.launcher.statusMapping
        : null;
    return (
      <div
        key={entry.id}
        className="launcher-row-wrap"
        data-selected={isSelected || undefined}
        data-actions-target={isTarget || undefined}
        data-pending={isPending || undefined}
      >
        <button
          type="button"
          id={`${id}-window-${entry.id}`}
          className="launcher-row"
          role="option"
          data-remote-window-id={real && entry.window ? entry.id : undefined}
          data-launch-remote={entry.launch ? entry.backendId : undefined}
          data-remote-icon-id={real ? entry.iconId : undefined}
          data-remote-fallback-icon-id={real ? entry.fallbackIconId : undefined}
          tabIndex={-1}
          aria-selected={isSelected}
          aria-label={t.launcher.rowAria(
            entry.title,
            entry.subtitle,
            entry.mapped,
            primaryLabel(entry, t.launcher),
          )}
          aria-disabled={isPending}
          onFocus={() => {
            if (!panelOpen) selectResult(entry.id);
          }}
          onPointerMove={(event) => {
            if (!panelOpen)
              pointerSelect(event, () => selectResult(entry.id, false));
          }}
          onContextMenu={(event) => {
            event.preventDefault();
            if (rowHasActions) {
              returnToMenuButton.current = null;
              setMenuId(null);
              openActions(entry);
            } else if (panelOpen) {
              interaction.current++;
              dismissPanel();
              selectResult(entry.id);
              queryRef.current?.focus({ preventScroll: true });
            }
          }}
          onClick={() => {
            if (panelOpen) {
              interaction.current++;
              dismissPanel();
              selectResult(entry.id);
              queryRef.current?.focus({ preventScroll: true });
              return;
            }
            execute(entry);
          }}
        >
          <ItemIcon item={entry} assets={assets} />
          <span className="launcher-copy">
            <span className="launcher-title" title={entry.title}>
              {entry.title}
            </span>
            <span className="launcher-meta">
              <span className="launcher-meta-text">
                {entry.launch && pending.has(entry.id)
                  ? t.launcher.statusLaunching
                  : entry.subtitle}
              </span>
            </span>
          </span>
          {(statusLabel || progress) && (
            <span className="launcher-accessory">
              {statusLabel && (
                <span className="launcher-status">
                  <span>{statusLabel}</span>
                </span>
              )}
              {progress && (
                <span
                  className="launcher-progress"
                  data-state={progress.state}
                  role="progressbar"
                  aria-label={t.launcher.progressAria}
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
          )}
        </button>
        {rowHasActions && (
          <button
            type="button"
            className="launcher-row-menu"
            tabIndex={-1}
            aria-label={t.launcher.windowActionsAria(entry.title)}
            aria-haspopup="dialog"
            aria-expanded={isTarget}
            aria-controls={isTarget ? `${id}-panel` : undefined}
            title={t.launcher.windowActionsTooltip(modifier)}
            onClick={(event) => {
              event.stopPropagation();
              if (isTarget) {
                setTargetId(null);
              } else {
                returnToMenuButton.current = null;
                setMenuId(null);
                openActions(entry);
              }
            }}
          >
            <Ellipsis aria-hidden="true" />
          </button>
        )}
      </div>
    );
  }

  if (remotePage === 'general')
    return (
      <GeneralSettingsPanel
        showRemotes={!!profiles}
        showServer={!!gateway.localServer}
        serverBadge={serverUpdateAvailable}
        showAutostart={gateway.environment === 'desktop'}
        onSelectTab={switchSettingsTab}
        close={() => navigateRemotePage(null)}
      />
    );

  if (remotePage === 'server' && gateway.localServer)
    return (
      <ServerPanel
        localServer={gateway.localServer}
        showRemotes={!!profiles}
        onSelectTab={switchSettingsTab}
        onServiceUpdateChange={setServerUpdateFlag}
        close={() => navigateRemotePage(null)}
      />
    );

  if (
    (remotePage === 'add' ||
      remotePage === 'manage' ||
      (typeof remotePage === 'object' && remotePage?.kind === 'edit')) &&
    profiles
  )
    return (
      <RemoteProfiles
        remotes={profiles}
        backends={snapshot.backends}
        startWithForm={remotePage === 'add'}
        initialEditId={
          typeof remotePage === 'object' && remotePage?.kind === 'edit'
            ? remotePage.backendId
            : undefined
        }
        showServer={!!gateway.localServer}
        serverBadge={serverUpdateAvailable}
        onSelectTab={switchSettingsTab}
        close={() => navigateRemotePage(null)}
      />
    );
  return (
    <main
      ref={rootRef}
      className="launcher"
      style={launcherStyle}
      aria-label={t.launcher.ariaLabel}
      onKeyDown={onKeyDown}
      onCompositionStart={() => {
        composingRef.current = true;
        setComposing(true);
      }}
      onCompositionEnd={() => {
        composingRef.current = false;
        setComposing(false);
      }}
    >
      <div className="launcher-searchbar" data-tauri-drag-region>
        <Search aria-hidden="true" />
        <input
          ref={queryRef}
          type="search"
          value={query}
          placeholder={t.launcher.searchPlaceholder}
          aria-label={t.launcher.searchAriaLabel}
          role="combobox"
          aria-autocomplete="list"
          aria-expanded={visible.length > 0 && !panelOpen}
          aria-controls={
            pathQuery
              ? `${id}-paths`
              : groups
                  .filter((group) => group.items.length)
                  .map((group) => `${id}-items-${group.backend.id}`)
                  .join(' ') || undefined
          }
          aria-activedescendant={
            !panelOpen && selected ? `${id}-window-${selected.id}` : undefined
          }
          autoComplete="off"
          spellCheck={false}
          onFocus={() => {
            if (panelOpen) {
              interaction.current++;
              dismissPanel();
            }
          }}
          onChange={(event) => {
            if (panelOpen) dismissPanel();
            editQuery(event.target.value);
          }}
        />
        {query && (
          <button
            className="launcher-clear"
            aria-label={t.launcher.clearSearch}
            onClick={() => {
              dismissPanel();
              editQuery('');
              queryRef.current?.focus();
            }}
          >
            <X aria-hidden="true" />
          </button>
        )}
        <button
          type="button"
          className="launcher-footer-button remote-manage launcher-settings-entry"
          title={
            serverUpdateAvailable
              ? t.launcher.settingsUpdateTooltip(modifier)
              : t.launcher.settingsTooltip(modifier)
          }
          onClick={() => navigateRemotePage(defaultSettingsTab())}
        >
          <Settings aria-hidden="true" />
          <span>{t.launcher.settingsButton}</span>
          {serverUpdateAvailable && (
            <span className="settings-badge-dot" aria-hidden="true" />
          )}
        </button>
      </div>
      <div
        className="launcher-content"
        data-actions-open={panelOpen}
        data-list-only={!panelOpen && !showPreview}
      >
        <div
          ref={mainPaneRef}
          className="launcher-main-pane"
          data-has-groups={!pathQuery && groups.length > 0 ? 'true' : undefined}
        >
          <div
            ref={resultsRef}
            className="launcher-main"
            onScroll={syncStickyHeadings}
          >
            <div className="launcher-results">
              {pathQuery ? (
                <>
                  {pathQuery.path && (
                    <div className="launcher-section-label">
                      {t.launcher.chooseLaunchRemoteHeading}
                    </div>
                  )}
                  <div
                    id={`${id}-paths`}
                    role="listbox"
                    aria-label={t.launcher.chooseLaunchRemoteAria}
                  >
                    {visible.map(renderRow)}
                  </div>
                </>
              ) : (
                groups.map(({ backend, items, label }) => {
                  const remoteDisplays =
                    backend.status === 'online'
                      ? snapshot.displays.filter(
                          (d) => d.backendId === backend.id,
                        )
                      : [];
                  const quickDisplay =
                    remoteDisplays.find((d) => d.mapped) ??
                    remoteDisplays.find((d) => d.primary) ??
                    remoteDisplays[0];
                  const sessionAudio =
                    backend.status === 'online' &&
                    backend.sessionAudio?.supported
                      ? backend.sessionAudio
                      : null;
                  const sessionMic =
                    backend.status === 'online' &&
                    backend.sessionMicrophone?.supported
                      ? backend.sessionMicrophone
                      : null;
                  const showQuickActions = Boolean(
                    quickDisplay ||
                    (sessionAudio && gateway.setSessionAudio) ||
                    (sessionMic && gateway.setSessionMicrophone),
                  );
                  return (
                    <section
                      key={backend.id}
                      className="launcher-group"
                      aria-labelledby={`${id}-group-${backend.id}`}
                    >
                      <div
                        id={`${id}-group-heading-${backend.id}`}
                        className="launcher-group-heading"
                        data-tauri-drag-region={
                          multiOfflineChoice && backend.status === 'offline'
                            ? undefined
                            : ''
                        }
                        data-offline-selectable={
                          multiOfflineChoice && backend.status === 'offline'
                            ? 'true'
                            : undefined
                        }
                        data-offline-selected={
                          multiOfflineChoice &&
                          selectedOffline?.id === backend.id
                            ? 'true'
                            : undefined
                        }
                        onPointerMove={(event) => {
                          if (
                            !panelOpen &&
                            multiOfflineChoice &&
                            backend.status === 'offline'
                          ) {
                            pointerSelect(event, () =>
                              setSelectedOfflineId(backend.id),
                            );
                          }
                        }}
                        onClick={() => {
                          if (
                            !panelOpen &&
                            multiOfflineChoice &&
                            backend.status === 'offline'
                          ) {
                            interaction.current++;
                            setSelectedOfflineId(backend.id);
                            queryRef.current?.focus({ preventScroll: true });
                          }
                        }}
                      >
                        <div className="launcher-group-label">
                          {real && (
                            <RemoteMark
                              appearance={backend.appearance}
                              size={17}
                            />
                          )}
                          <span
                            id={`${id}-group-${backend.id}`}
                            className="launcher-group-name"
                            title={label}
                          >
                            {label}
                          </span>
                          {backend.status !== 'online' && (
                            <span
                              className="launcher-group-status"
                              title={localizeBackendDescription(
                                backend.description,
                                locale,
                              )}
                            >
                              {
                                {
                                  offline: t.launcher.statusOffline,
                                  connecting: t.launcher.statusConnecting,
                                  restricted: t.launcher.statusRestricted,
                                }[backend.status]
                              }
                            </span>
                          )}
                        </div>
                        {profiles && backend.status === 'offline' && (
                          <button
                            type="button"
                            className="launcher-group-connect"
                            aria-label={t.launcher.connectRemoteAria(label)}
                            disabled={pending.has(backend.id)}
                            onClick={(event) => {
                              event.stopPropagation();
                              if (!pending.has(backend.id)) {
                                setSelectedOfflineId(backend.id);
                                run(backend.id, () =>
                                  profiles.connect(backend.id),
                                );
                              }
                            }}
                            onFocus={() => {
                              interaction.current++;
                              if (multiOfflineChoice)
                                setSelectedOfflineId(backend.id);
                            }}
                          >
                            {pending.has(backend.id)
                              ? t.launcher.primaryConnecting
                              : t.launcher.connectAction}
                          </button>
                        )}
                        {showQuickActions && (
                          <div className="launcher-group-quick-actions">
                            {quickDisplay && (
                              <button
                                type="button"
                                className="launcher-group-quick"
                                data-active={quickDisplay.mapped || undefined}
                                aria-label={
                                  quickDisplay.mapped
                                    ? t.launcher.desktopFocusQuickAria(label)
                                    : t.launcher.desktopOpenQuickAria(label)
                                }
                                aria-pressed={quickDisplay.mapped}
                                title={
                                  quickDisplay.mapped
                                    ? t.remoteMenu.focusDesktop
                                    : t.remoteMenu.openDesktop
                                }
                                disabled={pending.has(quickDisplay.id)}
                                onClick={(event) => {
                                  event.stopPropagation();
                                  if (!pending.has(quickDisplay.id)) {
                                    openResult(
                                      quickDisplay.id,
                                      ++interaction.current,
                                      () =>
                                        gateway.selectDisplay(
                                          quickDisplay.id,
                                          true,
                                        ),
                                      true,
                                    );
                                  }
                                }}
                                onFocus={() => {
                                  interaction.current++;
                                }}
                              >
                                <Monitor aria-hidden="true" />
                              </button>
                            )}
                            {sessionAudio && gateway.setSessionAudio && (
                              <button
                                type="button"
                                className="launcher-group-quick"
                                data-muted={!sessionAudio.allowed || undefined}
                                aria-label={t.launcher.speakerQuickAria(
                                  label,
                                  sessionAudio.allowed,
                                )}
                                aria-pressed={sessionAudio.allowed}
                                title={
                                  sessionAudio.allowed
                                    ? t.launcher.speakerOnTooltip
                                    : t.launcher.speakerOffTooltip
                                }
                                disabled={pending.has(`audio:${backend.id}`)}
                                onClick={(event) => {
                                  event.stopPropagation();
                                  if (!pending.has(`audio:${backend.id}`)) {
                                    run(`audio:${backend.id}`, () =>
                                      gateway.setSessionAudio!(
                                        backend.id,
                                        !sessionAudio.allowed,
                                      ),
                                    );
                                  }
                                }}
                                onFocus={() => {
                                  interaction.current++;
                                }}
                              >
                                {sessionAudio.allowed ? (
                                  <Volume2 aria-hidden="true" />
                                ) : (
                                  <VolumeX aria-hidden="true" />
                                )}
                              </button>
                            )}
                            {sessionMic && gateway.setSessionMicrophone && (
                              <button
                                type="button"
                                className="launcher-group-quick"
                                data-muted={!sessionMic.allowed || undefined}
                                data-live={
                                  (sessionMic.allowed &&
                                    sessionMic.capturing) ||
                                  undefined
                                }
                                aria-label={t.launcher.micQuickAria(
                                  label,
                                  sessionMic.allowed,
                                  sessionMic.capturing,
                                )}
                                aria-pressed={sessionMic.allowed}
                                title={
                                  sessionMic.error
                                    ? `${t.remoteMenu.forwardMicrophone} · ${sessionMic.error}`
                                    : sessionMic.allowed && sessionMic.capturing
                                      ? t.launcher.micLiveTooltip
                                      : sessionMic.allowed
                                        ? t.launcher.micOnTooltip
                                        : t.launcher.micOffTooltip
                                }
                                disabled={pending.has(`mic:${backend.id}`)}
                                onClick={(event) => {
                                  event.stopPropagation();
                                  if (!pending.has(`mic:${backend.id}`)) {
                                    run(`mic:${backend.id}`, () =>
                                      gateway.setSessionMicrophone!(
                                        backend.id,
                                        !sessionMic.allowed,
                                      ),
                                    );
                                  }
                                }}
                                onFocus={() => {
                                  interaction.current++;
                                }}
                              >
                                {sessionMic.allowed ? (
                                  <Mic aria-hidden="true" />
                                ) : (
                                  <MicOff aria-hidden="true" />
                                )}
                                {sessionMic.allowed && sessionMic.capturing && (
                                  <span
                                    className="launcher-quick-live-dot"
                                    aria-hidden="true"
                                  />
                                )}
                              </button>
                            )}
                          </div>
                        )}
                        <button
                          type="button"
                          className="launcher-group-menu"
                          data-remote-menu={backend.id}
                          id={`${id}-menu-${backend.id}`}
                          aria-label={t.launcher.remoteMenuAria(label)}
                          aria-haspopup="dialog"
                          aria-expanded={menuId === backend.id}
                          aria-controls={
                            menuId === backend.id
                              ? `${id}-remote-menu`
                              : undefined
                          }
                          onClick={(event) => {
                            event.stopPropagation();
                            if (menuId === backend.id && !targetId) {
                              dismissRemoteMenu();
                            } else {
                              setTargetId(null);
                              openRemoteMenu(backend.id);
                            }
                          }}
                          onFocus={() => {
                            interaction.current++;
                          }}
                        >
                          <Ellipsis aria-hidden="true" />
                        </button>
                      </div>
                      {items.length > 0 && (
                        <div
                          id={`${id}-items-${backend.id}`}
                          role="listbox"
                          aria-labelledby={`${id}-group-${backend.id}`}
                        >
                          {items.map(renderRow)}
                        </div>
                      )}
                    </section>
                  );
                })
              )}
              {!visible.length &&
                !composing &&
                (query.trim() || !catalog.length) &&
                !(
                  query.trim() &&
                  !pathQuery &&
                  search.pending &&
                  !search.slowPending
                ) && (
                  <div className="launcher-empty">
                    <Search aria-hidden="true" />
                    <span role="status">
                      {pathQuery
                        ? pathQuery.path
                          ? t.launcher.emptyNoPathAllowed
                          : t.launcher.emptyNeedFullExePath
                        : query.trim()
                          ? real && !hasOnline
                            ? anyConnecting
                              ? t.launcher.emptyConnecting
                              : snapshot.backends.length
                                ? t.launcher.emptyOffline
                                : t.launcher.emptyNoRemotes
                            : search.pending
                              ? t.launcher.emptySearching
                              : search.failed.length
                                ? t.launcher.emptySearchIncomplete
                                : t.launcher.emptyNoResults
                          : profiles
                            ? t.launcher.emptyNoRemotes
                            : t.launcher.emptyNoWindows}
                    </span>
                    {profiles && !query.trim() && !catalog.length && (
                      <button
                        type="button"
                        className="remote-link"
                        onClick={() => navigateRemotePage('add')}
                      >
                        {t.launcher.addRemote} <kbd aria-hidden="true">↵</kbd>
                      </button>
                    )}
                  </div>
                )}
            </div>
            {(search.failed.length > 0 || search.truncated) && (
              <div className="launcher-search-note" role="status">
                {search.failed.length > 0 && (
                  <div>
                    {search.failed
                      .map((backend) => remoteLabel(backend, snapshot.backends))
                      .join(t.launcher.searchJoinSep)}
                    {t.launcher.searchFailedSuffix}
                    <button
                      type="button"
                      className="remote-link"
                      onClick={search.retry}
                    >
                      {t.app.retry}
                    </button>
                  </div>
                )}
                {search.truncated && (
                  <span>{t.launcher.searchTruncatedHint}</span>
                )}
              </div>
            )}
          </div>
        </div>
        {target ? (
          <section
            className="launcher-panel"
            id={`${id}-panel`}
            role="dialog"
            aria-label={t.launcher.panelActionsAria}
          >
            <div className="launcher-panel-heading">
              <button
                type="button"
                className="launcher-back"
                data-action-tabstop
                onClick={() => setTargetId(null)}
              >
                <ArrowLeft aria-hidden="true" />
                <span>
                  {menu
                    ? t.launcher.backToRemoteMenu
                    : showPreview
                      ? t.launcher.backToPreview
                      : t.launcher.backToList}
                </span>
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
              aria-label={t.launcher.actionsGroupAria}
            >
              {actions.map((action, index) => {
                const Icon = action.icon;
                const micBusy =
                  action.id === 'microphone' &&
                  !!microphone &&
                  pending.has(microphone.token);
                const autoMapBusy =
                  action.id === 'toggleAutoMap' &&
                  pending.has(`automap:${target.id}`);
                const commandToken =
                  action.id === 'closeApp' ? target.closeApp : undefined;
                const busy =
                  pending.has(target.id) ||
                  micBusy ||
                  autoMapBusy ||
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
                          {micBusy ? t.launcher.switchingMic : action.label}
                        </span>
                      </span>
                    </button>
                  </Fragment>
                );
              })}
              {exchange &&
                (transferring || notice?.token === exchange.token) && (
                  <div className="launcher-action-group" role="status">
                    {transferring ? t.launcher.transferring : notice?.text}
                  </div>
                )}
            </div>
          </section>
        ) : menu ? (
          <RemoteMenu
            key={menu.backend.id}
            id={`${id}-remote-menu`}
            backend={menu.backend}
            displays={menu.displays}
            trayIcons={snapshot.trayIcons}
            pending={pending}
            initialDisplayId={menuDisplayId}
            onInteract={() => {
              interaction.current++;
            }}
            onDisplay={(displayId) => {
              if (!pending.has(displayId))
                openResult(
                  displayId,
                  ++interaction.current,
                  () => gateway.selectDisplay(displayId, true),
                  true,
                );
            }}
            onCloseDisplay={(displayId) => {
              if (!pending.has(displayId))
                run(displayId, async () => {
                  await gateway.selectDisplay(displayId, false);
                });
            }}
            onDisplayActions={(displayId) => {
              interaction.current++;
              setMenuDisplayId(displayId);
              setTargetId(displayId);
            }}
            onToggleTrayIcon={
              gateway.setTrayIconMapped
                ? (icon) =>
                    run(icon.id, () =>
                      gateway.setTrayIconMapped!(icon.id, !icon.mapped),
                    )
                : undefined
            }
            onEdit={
              profiles
                ? () =>
                    navigateRemotePage({
                      kind: 'edit',
                      backendId: menu.backend.id,
                    })
                : undefined
            }
            onConnect={
              profiles
                ? (backendId) =>
                    run(backendId, () => profiles.connect(backendId))
                : undefined
            }
            onDisconnect={
              profiles
                ? (backendId) =>
                    run(backendId, () => profiles.disconnect(backendId))
                : undefined
            }
            onDismiss={dismissRemoteMenu}
          />
        ) : (
          showPreview &&
          previewEntry && (
            <section
              className="launcher-preview"
              aria-label={t.launcher.previewHeading}
            >
              <div className="launcher-preview-heading">
                <span>{t.launcher.previewHeading}</span>
                {snapshot.mode === 'demo' && (
                  <span>{t.launcher.previewDemo}</span>
                )}
              </div>
              <div className="launcher-preview-image">
                <WindowThumbnail
                  key={previewEntry.window.id}
                  entry={previewEntry}
                  decoded={assets.isDecoded(previewEntry.window.id)}
                />
              </div>
            </section>
          )
        )}
      </div>
      <footer className="launcher-footer">
        <div className="launcher-brand" data-tauri-drag-region>
          {activeRemote ? (
            <RemoteMark appearance={activeRemote.appearance} size={17} />
          ) : (
            <img
              src="/mark.svg"
              alt=""
              width="17"
              height="17"
              className="launcher-brand-mark"
            />
          )}
          <span>AnyRemote</span>
        </div>
        {(!menu || target) && (
          <div className="launcher-footer-actions">
            {((first?.launch && !selected) ||
              (!selected && multiOfflineChoice)) && (
              <span className="launcher-pick-hint">
                <kbd>↑</kbd> <kbd>↓</kbd> {t.launcher.pickRemoteHint}
              </span>
            )}
            {(hasActions || target) && (
              <button
                type="button"
                className="launcher-footer-button launcher-more"
                aria-expanded={!!target}
                aria-haspopup="dialog"
                aria-controls={target ? `${id}-panel` : undefined}
                data-action-tabstop={target ? '' : undefined}
                onClick={() => (target ? setTargetId(null) : openActions())}
              >
                <span>{t.launcher.actionsButton}</span>
                <span className="launcher-keys" aria-hidden="true">
                  <kbd>{modifier}</kbd>
                  <kbd>K</kbd>
                </span>
              </button>
            )}
            {(!!selected || (!query && !!selectedOffline && !!profiles)) && (
              <button
                type="button"
                className="launcher-footer-button launcher-primary"
                disabled={
                  !selected && selectedOffline
                    ? pending.has(selectedOffline.id)
                    : !selected || !!target || pending.has(selected.id)
                }
                onClick={() =>
                  !selected && selectedOffline && profiles
                    ? run(selectedOffline.id, () =>
                        profiles.connect(selectedOffline.id),
                      )
                    : execute(selected)
                }
              >
                <span>
                  {!selected && selectedOffline
                    ? pending.has(selectedOffline.id)
                      ? t.launcher.primaryConnecting
                      : t.launcher.primaryConnect
                    : selected?.launch && pending.has(selected.id)
                      ? t.launcher.statusLaunching
                      : selected && !target && pending.has(selected.id)
                        ? selected.window
                          ? t.launcher.primaryMappingPending
                          : t.launcher.primaryOpeningDesktopPending
                        : primaryLabel(selected, t.launcher)}
                </span>
                <kbd aria-hidden="true">↵</kbd>
              </button>
            )}
          </div>
        )}
      </footer>
      <span
        className="launcher-sr"
        role="status"
        aria-live="polite"
        aria-atomic="true"
      >
        {target
          ? t.launcher.srActionsCount(actions.length)
          : t.launcher.srResultsCount(visible.length)}
      </span>
    </main>
  );
}
