import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import type { Backend } from '../domain/model';
import { I18nContext } from '../i18n/context';
import {
  MESSAGES,
  isIdleOfflineDescription,
  localizeBackendDescription,
} from '../i18n/messages';
import { RemoteMenu } from './remote-menu';

const backend: Backend = {
  id: 'studio',
  name: '工作室',
  hostname: 'studio',
  description: '',
  status: 'online',
  latencyMs: null,
  commands: { launchers: [], closeApps: {}, returnControl: null },
  exchange: null,
  microphone: null,
};
const display = {
  id: 'main',
  backendId: 'studio',
  name: 'DISPLAY1',
  primary: true,
  width: 2560,
  height: 1440,
  mapped: false,
};
function props() {
  return {
    backend,
    displays: [display],
    pending: new Set<string>(),
    onDismiss: vi.fn(),
    onDisplay: vi.fn(),
    onDisplayActions: vi.fn(),
  };
}

describe('remote group menu', () => {
  it('omits a duplicate Open Desktop row for a single unmapped display, and keeps Focus Desktop when mapped', async () => {
    const user = userEvent.setup();
    const menu = props();
    const parentKey = vi.fn();
    const view = render(
      <div onKeyDown={parentKey}>
        <RemoteMenu
          {...menu}
          displays={[
            display,
            {
              ...display,
              id: 'other',
              backendId: 'office',
              name: 'Office screen',
            },
          ]}
        />
      </div>,
    );
    expect(screen.getByRole('dialog', { name: '工作室' })).toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: '打开桌面' }),
    ).not.toBeInTheDocument();
    expect(screen.queryByText('DISPLAY1')).not.toBeInTheDocument();
    expect(screen.queryByText(/Office screen/)).not.toBeInTheDocument();

    // Once mapped, the menu exposes Focus Desktop / Desktop Actions.
    view.rerender(
      <div onKeyDown={parentKey}>
        <RemoteMenu
          {...menu}
          displays={[
            { ...display, mapped: true },
            {
              ...display,
              id: 'other',
              backendId: 'office',
              name: 'Office screen',
              mapped: true,
            },
          ]}
        />
      </div>,
    );
    const focusButton = screen.getByRole('button', { name: '聚焦桌面' });
    focusButton.focus();
    await user.keyboard('{Enter}');
    expect(menu.onDisplay.mock.calls).toEqual([['main']]);
    expect(parentKey).not.toHaveBeenCalled();
  });

  it('labels each display and retains the target for mapped actions and keyboard return', async () => {
    const user = userEvent.setup();
    const menu = props();
    const secondary = { ...display, id: 'right', primary: false, mapped: true };
    const displays = [display, secondary];
    const interaction = vi.fn();
    const view = render(
      <RemoteMenu
        {...menu}
        displays={displays}
        initialDisplayId="right"
        onInteract={interaction}
      />,
    );
    const actions = screen.getByRole('button', {
      name: 'DISPLAY1（2）的桌面操作',
    });
    expect(actions).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(menu.onDisplayActions).toHaveBeenCalledWith('right');
    await user.keyboard('{ArrowUp}{Enter}');
    expect(menu.onDisplay).toHaveBeenCalledWith('right');
    await user.keyboard('{Home}');
    expect(
      screen.getByRole('button', { name: '打开桌面 · DISPLAY1（1）' }),
    ).toHaveFocus();
    // A refresh can revoke a display while its action owns focus.
    view.rerender(
      <RemoteMenu {...menu} displays={[secondary]} onInteract={interaction} />,
    );
    expect(screen.getByRole('button', { name: '聚焦桌面' })).toHaveFocus();
    expect(interaction.mock.calls.length).toBeGreaterThan(1);
    await user.keyboard('{Escape}');
    expect(menu.onDismiss).toHaveBeenCalledOnce();
  });

  it('keeps a pending desktop open without repeating the request and allows keyboard exit', async () => {
    const user = userEvent.setup();
    const menu = props();
    const secondary = {
      ...display,
      id: 'right',
      name: 'DISPLAY2',
      primary: false,
    };
    const displays = [display, secondary];
    const edit = vi.fn();
    const view = render(
      <RemoteMenu {...menu} displays={displays} onEdit={edit} />,
    );
    await user.keyboard('{Enter}');
    view.rerender(
      <RemoteMenu
        {...menu}
        displays={displays}
        onEdit={edit}
        pending={new Set(['main'])}
      />,
    );
    expect(screen.getByText('正在打开桌面… · DISPLAY1')).toBeVisible();
    expect(
      screen.getByRole('button', { name: '打开桌面 · DISPLAY1' }),
    ).toHaveFocus();
    await user.keyboard('{Enter}{ArrowDown}{ArrowDown}');
    expect(menu.onDisplay).toHaveBeenCalledTimes(1);
    const editButton = screen.getByRole('button', { name: '编辑' });
    expect(editButton).toHaveFocus();
    await user.tab();
    expect(screen.getByRole('button', { name: '返回列表' })).toHaveFocus();
    await user.tab({ shift: true });
    expect(editButton).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(edit).toHaveBeenCalledOnce();
  });

  it('revokes desktop commands offline and offers Disconnect when restricted without return-control clutter', async () => {
    const user = userEvent.setup();
    const menu = props();
    const connect = vi.fn();
    const disconnect = vi.fn();
    const view = render(
      <RemoteMenu
        {...menu}
        backend={{ ...backend, status: 'offline' }}
        onConnect={connect}
        onDisconnect={disconnect}
      />,
    );
    expect(
      screen.queryByRole('button', { name: '打开桌面' }),
    ).not.toBeInTheDocument();
    await user.keyboard('{Enter}');
    expect(connect).toHaveBeenCalledWith('studio');
    const restricted: Backend = {
      ...backend,
      status: 'restricted',
      commands: { ...backend.commands, returnControl: 'return-session-a' },
    };
    view.rerender(
      <RemoteMenu {...menu} backend={restricted} onDisconnect={disconnect} />,
    );
    expect(
      screen.queryByRole('button', { name: /交还|Return control/ }),
    ).not.toBeInTheDocument();
    await user.keyboard('{Enter}');
    expect(disconnect).toHaveBeenCalledWith('studio');
    view.rerender(
      <RemoteMenu
        {...menu}
        backend={{
          ...restricted,
          status: 'offline',
          description: '连接已断开',
        }}
      />,
    );
    expect(screen.getByRole('status')).toHaveTextContent('连接已断开');
    expect(screen.getByRole('button', { name: '返回列表' })).toHaveFocus();
  });

  it('distinguishes loading vs empty tray catalogs and toggles opt-in tray mapping', async () => {
    const user = userEvent.setup();
    const menu = props();
    const toggleTray = vi.fn();

    const view = render(
      <RemoteMenu
        {...menu}
        backend={{ ...backend, trayState: 'loading' }}
        onToggleTrayIcon={toggleTray}
      />,
    );
    expect(screen.getByText('远端托盘图标')).toBeVisible();
    expect(screen.getByRole('status')).toHaveTextContent(
      '正在读取远端托盘图标…',
    );

    view.rerender(
      <RemoteMenu
        {...menu}
        backend={{ ...backend, trayState: 'ready' }}
        trayIcons={[]}
        onToggleTrayIcon={toggleTray}
      />,
    );
    expect(screen.getByRole('status')).toHaveTextContent(
      '当前远端没有活动的托盘图标',
    );

    const trayOne = {
      id: 'studio-tray-1-1-101',
      backendId: 'studio',
      title: 'OneDrive - Personal',
      appName: 'Microsoft OneDrive',
      iconUrl: 'data:image/png;base64,iVBORw0KGgo=',
      mapped: false,
    };
    const trayOtherRemote = {
      id: 'office-tray-1-1-202',
      backendId: 'office',
      title: 'Office Tray',
      appName: 'Office',
      iconUrl: null,
      mapped: true,
    };
    view.rerender(
      <RemoteMenu
        {...menu}
        backend={{ ...backend, trayState: 'ready' }}
        trayIcons={[trayOne, trayOtherRemote]}
        onToggleTrayIcon={toggleTray}
      />,
    );
    expect(screen.queryByText('Office Tray')).not.toBeInTheDocument();

    const trayButton = screen.getByRole('button', {
      name: /OneDrive - Personal/,
    });
    expect(trayButton).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByText('已映射')).not.toBeInTheDocument();

    trayButton.focus();
    await user.keyboard('{Enter}');
    expect(trayButton).toHaveFocus();
    expect(toggleTray).toHaveBeenCalledWith(trayOne);

    view.rerender(
      <RemoteMenu
        {...menu}
        backend={{ ...backend, trayState: 'ready' }}
        trayIcons={[{ ...trayOne, mapped: true }]}
        onToggleTrayIcon={toggleTray}
      />,
    );
    const mappedButton = screen.getByRole('button', {
      name: /OneDrive - Personal/,
    });
    expect(mappedButton).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('已映射')).toBeVisible();

    await user.click(mappedButton);
    expect(toggleTray).toHaveBeenLastCalledWith({ ...trayOne, mapped: true });
  });

  it('offers direct single-word Edit and Disconnect actions in the remote menu', async () => {
    const user = userEvent.setup();
    const menu = props();
    const onEdit = vi.fn();
    const onDisconnect = vi.fn();
    render(
      <RemoteMenu {...menu} onEdit={onEdit} onDisconnect={onDisconnect} />,
    );
    expect(
      screen.queryByRole('button', { name: /管理|Manage/ }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '编辑' }));
    expect(onEdit).toHaveBeenCalledOnce();
    await user.click(screen.getByRole('button', { name: '断开' }));
    expect(onDisconnect).toHaveBeenCalledExactlyOnceWith('studio');
  });

  it('localizes Rust connection status descriptions in English mode', () => {
    expect(localizeBackendDescription('正在连接 Windows Remote…', 'en')).toBe(
      'Connecting to remote…',
    );
    expect(localizeBackendDescription('正在等待远端独占会话就绪…', 'en')).toBe(
      'Waiting for exclusive remote session…',
    );
    expect(
      localizeBackendDescription('Windows Remote 连接已断开：timeout', 'en'),
    ).toBe('Remote connection lost: timeout');
    expect(localizeBackendDescription('尚未连接。', 'zh-CN')).toBe(
      '尚未连接。',
    );
    expect(isIdleOfflineDescription('已断开连接。')).toBe(true);
    expect(isIdleOfflineDescription('Disconnected.')).toBe(true);
    expect(isIdleOfflineDescription('正在唤醒远端独占会话…')).toBe(false);

    const menu = props();
    render(
      <I18nContext.Provider
        value={{
          locale: 'en',
          preference: 'en',
          settings: null,
          t: MESSAGES.en,
          setLanguage: async () => {},
          setAutostart: async () => {},
          setLauncherShortcut: async () => {},
          setMicrophoneDevice: async () => {},
        }}
      >
        <RemoteMenu
          {...menu}
          backend={{
            ...backend,
            status: 'connecting',
            description: '正在唤醒远端独占会话…',
          }}
          displays={[]}
        />
      </I18nContext.Provider>,
    );
    expect(screen.getByRole('status')).toHaveTextContent(
      'Waking exclusive remote session…',
    );
  });
});
