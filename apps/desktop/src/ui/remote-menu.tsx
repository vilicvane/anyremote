import { useId, useLayoutEffect, useRef, type KeyboardEvent } from 'react';
import {
  AppWindow,
  ArrowLeft,
  Ellipsis,
  LogOut,
  Monitor,
  MonitorUp,
  Pencil,
  Plug,
  Settings2,
  Unplug,
} from 'lucide-react';
import type {
  Backend,
  DirectorySnapshot,
  RemoteTrayIcon,
} from '../domain/model';
import { useI18n } from '../i18n/context';
import { localizeBackendDescription } from '../i18n/messages';

interface RemoteMenuProps {
  id?: string;
  backend: Backend;
  displays: DirectorySnapshot['displays'];
  trayIcons?: readonly RemoteTrayIcon[];
  pending: ReadonlySet<string>;
  initialDisplayId?: string;
  onDisplay: (id: string) => void;
  onCloseDisplay?: (id: string) => void;
  onDisplayActions: (id: string) => void;
  onToggleTrayIcon?: (icon: RemoteTrayIcon) => void;
  onConnect?: (id: string) => void;
  onDisconnect?: (id: string) => void;
  onReturn?: (token: string) => void;
  onEdit?: () => void;
  onManage?: () => void;
  onInteract?: () => void;
  onDismiss: () => void;
}

const availableButton = 'button:not([aria-disabled="true"]):enabled';

function menuKeys(event: KeyboardEvent<HTMLElement>, dismiss: () => void) {
  if (
    event.nativeEvent.isComposing ||
    event.keyCode === 229 ||
    event.ctrlKey ||
    event.metaKey ||
    event.altKey
  )
    return;
  if (event.key === 'Enter' || event.key === ' ') {
    // Let the focused native button activate once, without invoking search.
    event.stopPropagation();
    return;
  }
  if (event.key === 'Escape') {
    event.preventDefault();
    event.stopPropagation();
    dismiss();
    return;
  }
  const tab = event.key === 'Tab';
  if (
    !tab &&
    (event.shiftKey ||
      !['ArrowUp', 'ArrowDown', 'Home', 'End'].includes(event.key))
  )
    return;
  const selector = tab
    ? availableButton
    : `.remote-menu-list ${availableButton}`;
  const buttons = Array.from(
    event.currentTarget.querySelectorAll<HTMLButtonElement>(selector),
  );
  event.preventDefault();
  event.stopPropagation();
  if (!buttons.length) return;
  const current = buttons.findIndex(
    (button) => button === document.activeElement,
  );
  const previous = event.key === 'ArrowUp' || (tab && event.shiftKey);
  let next: number;
  if (event.key === 'Home') next = 0;
  else if (event.key === 'End') next = buttons.length - 1;
  else if (current < 0) next = previous ? buttons.length - 1 : 0;
  else next = (current + (previous ? -1 : 1) + buttons.length) % buttons.length;
  buttons[next]?.focus();
}

export function RemoteMenu({
  id,
  backend,
  displays,
  trayIcons = [],
  pending,
  initialDisplayId,
  onDisplay,
  onCloseDisplay,
  onDisplayActions,
  onToggleTrayIcon,
  onConnect,
  onDisconnect,
  onReturn,
  onEdit,
  onManage,
  onInteract,
  onDismiss,
}: RemoteMenuProps) {
  const { t, locale } = useI18n();
  const heading = useId();
  const panel = useRef<HTMLElement>(null);
  const previousBackend = useRef<string | null>(null);
  const lastFocused = useRef<HTMLElement | null>(null);
  const online = backend.status === 'online';
  const screens = online
    ? displays.filter((d) => d.backendId === backend.id)
    : [];
  const multiple = screens.length > 1;
  const trayState = backend.trayState ?? 'unsupported';
  const showTrays =
    online && (trayState === 'loading' || trayState === 'ready');
  const trays = showTrays
    ? trayIcons.filter((item) => item.backendId === backend.id)
    : [];
  const connect = backend.status === 'offline' && onConnect;
  const disconnect = backend.status !== 'offline' && onDisconnect;
  // A restricted session can explicitly offer to give remote control back.
  const handoff =
    (online || backend.status === 'restricted') &&
    onReturn &&
    backend.commands.returnControl;
  const statusOnly =
    !screens.length &&
    !showTrays &&
    !connect &&
    !disconnect &&
    !handoff &&
    !onEdit &&
    !onManage;

  useLayoutEffect(() => {
    const root = panel.current;
    if (!root) return;
    const entering = previousBackend.current !== backend.id;
    const lostButton =
      document.activeElement === document.body &&
      lastFocused.current &&
      !lastFocused.current.isConnected;
    previousBackend.current = backend.id;
    if (!entering && !lostButton) return;
    const choices = root.querySelectorAll<HTMLButtonElement>(
      `.remote-menu-list ${availableButton}`,
    );
    const previous =
      entering && initialDisplayId
        ? Array.from(choices).find(
            (b) => b.dataset.displayActions === initialDisplayId,
          )
        : undefined;
    const first =
      previous ??
      choices[0] ??
      root.querySelector<HTMLButtonElement>('.launcher-back');
    first?.focus();
  });

  return (
    <section
      role="dialog"
      aria-labelledby={heading}
      id={id}
      ref={panel}
      className="launcher-panel remote-menu"
      onKeyDown={(event) => menuKeys(event, onDismiss)}
      onFocusCapture={(event) => {
        if (lastFocused.current !== event.target) onInteract?.();
        lastFocused.current = event.target;
      }}
    >
      <div className="launcher-panel-heading">
        <button type="button" className="launcher-back" onClick={onDismiss}>
          <ArrowLeft aria-hidden="true" />
          <span>{t.remoteMenu.backToList}</span>
          <kbd aria-hidden="true">Esc</kbd>
        </button>
      </div>
      <h2 id={heading} className="remote-menu-title">
        {backend.name}
      </h2>
      {online &&
        backend.compatibility &&
        backend.compatibility.state !== 'compatible' && (
          <p className="remote-menu-compat" role="status">
            {backend.compatibility.state === 'hostOlder'
              ? t.profiles.compatHostOlder(
                  backend.compatibility.hostVersion,
                  backend.compatibility.clientVersion,
                )
              : t.profiles.compatClientOlder(
                  backend.compatibility.hostVersion,
                  backend.compatibility.clientVersion,
                )}
          </p>
        )}
      <div className="launcher-action-list remote-menu-list">
        {screens.map((screen, index) => {
          const label = screen.mapped
            ? t.remoteMenu.focusDesktop
            : t.remoteMenu.openDesktop;
          const name = screen.name.trim();
          const duplicate =
            name &&
            screens.some(
              (other) => other.id !== screen.id && other.name.trim() === name,
            );
          const identity = !name
            ? t.remoteMenu.displayFallback(index + 1)
            : duplicate
              ? t.remoteMenu.displayDuplicate(name, index + 1)
              : name;
          const title = multiple ? `${label} · ${identity}` : label;
          const busy = pending.has(screen.id);
          const pendingLabel = screen.mapped
            ? t.remoteMenu.focusingDesktop
            : t.remoteMenu.openingDesktop;
          const visibleLabel = busy ? pendingLabel : label;
          return (
            <div className="remote-menu-display" key={screen.id}>
              <button
                type="button"
                className="launcher-row launcher-action"
                aria-label={title}
                aria-disabled={busy}
                aria-busy={busy}
                onClick={() => {
                  if (!busy) onDisplay(screen.id);
                }}
              >
                <Monitor aria-hidden="true" />
                <span className="launcher-copy">
                  <span className="launcher-title" title={title}>
                    {multiple ? `${visibleLabel} · ${identity}` : visibleLabel}
                  </span>
                  {multiple && (
                    <span className="launcher-meta">
                      {screen.primary && t.remoteMenu.primaryPrefix}
                      {screen.width} × {screen.height}
                    </span>
                  )}
                </span>
              </button>
              {screen.mapped && onCloseDisplay && (
                <button
                  type="button"
                  className="remote-menu-more remote-menu-exit-desktop"
                  aria-label={
                    multiple
                      ? t.remoteMenu.exitDesktopFor(identity)
                      : t.remoteMenu.exitDesktop
                  }
                  title={t.remoteMenu.exitDesktop}
                  aria-disabled={busy}
                  onClick={() => {
                    if (!busy) onCloseDisplay(screen.id);
                  }}
                >
                  <LogOut aria-hidden="true" />
                </button>
              )}
              {screen.mapped && (
                <button
                  type="button"
                  className="remote-menu-more"
                  data-display-actions={screen.id}
                  aria-label={
                    multiple
                      ? t.remoteMenu.desktopActionsFor(identity)
                      : t.remoteMenu.desktopActions
                  }
                  title={t.remoteMenu.desktopActions}
                  aria-disabled={busy}
                  onClick={() => {
                    if (!busy) onDisplayActions(screen.id);
                  }}
                >
                  <Ellipsis aria-hidden="true" />
                </button>
              )}
            </div>
          );
        })}
        {(connect || disconnect || handoff || onEdit || onManage) && (
          <div className="remote-menu-commands">
            {connect && (
              <button
                type="button"
                className="launcher-row launcher-action"
                aria-disabled={pending.has(backend.id)}
                onClick={() => {
                  if (!pending.has(backend.id)) connect(backend.id);
                }}
              >
                <Plug aria-hidden="true" />
                <span className="launcher-title">
                  {t.remoteMenu.connectRemote}
                </span>
              </button>
            )}
            {disconnect && (
              <button
                type="button"
                className="launcher-row launcher-action"
                aria-disabled={pending.has(backend.id)}
                onClick={() => {
                  if (!pending.has(backend.id)) disconnect(backend.id);
                }}
              >
                <Unplug aria-hidden="true" />
                <span className="launcher-title">
                  {t.remoteMenu.disconnectRemote}
                </span>
              </button>
            )}
            {handoff && (
              <button
                type="button"
                className="launcher-row launcher-action"
                aria-disabled={pending.has(handoff)}
                onClick={() => {
                  if (!pending.has(handoff)) onReturn(handoff);
                }}
              >
                <MonitorUp aria-hidden="true" />
                <span className="launcher-title">
                  {t.remoteMenu.returnControl}
                </span>
              </button>
            )}
            {onEdit && (
              <button
                type="button"
                className="launcher-row launcher-action"
                onClick={onEdit}
              >
                <Pencil aria-hidden="true" />
                <span className="launcher-title">
                  {t.remoteMenu.editConfig}
                </span>
              </button>
            )}
            {onManage && (
              <button
                type="button"
                className="launcher-row launcher-action"
                onClick={onManage}
              >
                <Settings2 aria-hidden="true" />
                <span className="launcher-title">
                  {t.remoteMenu.manageRemotes}
                </span>
              </button>
            )}
          </div>
        )}
        {showTrays && (
          <div className="remote-menu-trays">
            <div className="launcher-action-group">
              {t.remoteMenu.traySectionTitle}
            </div>
            {trayState === 'loading' ? (
              <p role="status" className="remote-menu-note">
                {t.remoteMenu.trayLoading}
              </p>
            ) : trays.length === 0 ? (
              <p role="status" className="remote-menu-note">
                {t.remoteMenu.trayEmpty}
              </p>
            ) : (
              trays.map((icon) => {
                const busy = pending.has(icon.id) || !onToggleTrayIcon;
                const subtitle = pending.has(icon.id)
                  ? icon.mapped
                    ? t.remoteMenu.trayUnmapping
                    : t.remoteMenu.trayMapping
                  : icon.appName && icon.appName !== icon.title
                    ? icon.appName
                    : undefined;
                return (
                  <button
                    type="button"
                    key={icon.id}
                    className="launcher-row launcher-action remote-tray-row"
                    data-remote-tray-id={icon.id}
                    aria-pressed={icon.mapped}
                    aria-disabled={busy}
                    aria-busy={pending.has(icon.id)}
                    onClick={() => {
                      if (!busy) onToggleTrayIcon(icon);
                    }}
                  >
                    {icon.iconUrl ? (
                      <img
                        className="remote-tray-icon"
                        src={icon.iconUrl}
                        alt=""
                        width={18}
                        height={18}
                        draggable={false}
                      />
                    ) : (
                      <AppWindow aria-hidden="true" />
                    )}
                    <span className="launcher-copy">
                      <span className="launcher-title" title={icon.title}>
                        {icon.title}
                      </span>
                      {subtitle && (
                        <span className="launcher-meta">
                          <span className="launcher-meta-text">{subtitle}</span>
                        </span>
                      )}
                    </span>
                    <span className="remote-tray-status">
                      {icon.mapped && <span>{t.remoteMenu.trayMapped}</span>}
                    </span>
                  </button>
                );
              })
            )}
          </div>
        )}
        {statusOnly && (
          <p role="status" className="launcher-action-group">
            {localizeBackendDescription(backend.description, locale) ||
              {
                online: t.remoteMenu.statusOnline,
                offline: t.remoteMenu.statusOffline,
                connecting: t.remoteMenu.statusConnecting,
                restricted: t.remoteMenu.statusRestricted,
              }[backend.status]}
          </p>
        )}
      </div>
    </section>
  );
}
