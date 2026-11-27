import { useId, useLayoutEffect, useRef, type KeyboardEvent } from 'react';
import {
  ArrowLeft,
  Ellipsis,
  Monitor,
  MonitorUp,
  Plug,
  Settings2,
} from 'lucide-react';
import type { Backend, DirectorySnapshot } from '../domain/model';

interface RemoteMenuProps {
  id?: string;
  backend: Backend;
  displays: DirectorySnapshot['displays'];
  pending: ReadonlySet<string>;
  initialDisplayId?: string;
  onDisplay: (id: string) => void;
  onDisplayActions: (id: string) => void;
  onConnect?: (id: string) => void;
  onReturn?: (token: string) => void;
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
  pending,
  initialDisplayId,
  onDisplay,
  onDisplayActions,
  onConnect,
  onReturn,
  onManage,
  onInteract,
  onDismiss,
}: RemoteMenuProps) {
  const heading = useId();
  const panel = useRef<HTMLElement>(null);
  const previousBackend = useRef<string | null>(null);
  const lastFocused = useRef<HTMLElement | null>(null);
  const online = backend.status === 'online';
  const screens = online
    ? displays.filter((d) => d.backendId === backend.id)
    : [];
  const multiple = screens.length > 1;
  const connect = backend.status === 'offline' && onConnect;
  // A restricted session can explicitly offer to give remote control back.
  const handoff =
    (online || backend.status === 'restricted') &&
    onReturn &&
    backend.commands.returnControl;
  const statusOnly = !screens.length && !connect && !handoff && !onManage;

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
          <span>返回列表</span>
          <kbd aria-hidden="true">Esc</kbd>
        </button>
      </div>
      <h2 id={heading} className="remote-menu-title">
        {backend.name}
      </h2>
      <div className="launcher-action-list remote-menu-list">
        {screens.map((screen, index) => {
          const label = screen.mapped ? '聚焦桌面' : '打开桌面';
          const name = screen.name.trim();
          const duplicate =
            name &&
            screens.some(
              (other) => other.id !== screen.id && other.name.trim() === name,
            );
          const identity = !name
            ? `显示器 ${index + 1}`
            : duplicate
              ? `${name}（${index + 1}）`
              : name;
          const title = multiple ? `${label} · ${identity}` : label;
          const busy = pending.has(screen.id);
          const pendingLabel = screen.mapped
            ? '正在聚焦桌面…'
            : '正在打开桌面…';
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
                      {screen.primary && '主显示器 · '}
                      {screen.width} × {screen.height}
                    </span>
                  )}
                </span>
              </button>
              {screen.mapped && (
                <button
                  type="button"
                  className="remote-menu-more"
                  data-display-actions={screen.id}
                  aria-label={multiple ? `${identity}的桌面操作` : '桌面操作'}
                  title="桌面操作"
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
        {(connect || handoff || onManage) && (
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
                <span className="launcher-title">连接远端</span>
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
                <span className="launcher-title">将会话控制权交还远端电脑</span>
              </button>
            )}
            {onManage && (
              <button
                type="button"
                className="launcher-row launcher-action"
                onClick={onManage}
              >
                <Settings2 aria-hidden="true" />
                <span className="launcher-title">管理远端</span>
              </button>
            )}
          </div>
        )}
        {statusOnly && (
          <p role="status" className="launcher-action-group">
            {backend.description ||
              {
                online: '已连接',
                offline: '未连接',
                connecting: '正在连接',
                restricted: '会话受限',
              }[backend.status]}
          </p>
        )}
      </div>
    </section>
  );
}
