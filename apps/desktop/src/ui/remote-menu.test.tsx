import { render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import type { Backend } from '../domain/model';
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
  it('only offers this remote’s authorized desktop and opens it once with Enter', async () => {
    const user = userEvent.setup();
    const menu = props();
    const parentKey = vi.fn();
    render(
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
    expect(screen.getByRole('button', { name: '打开桌面' })).toHaveFocus();
    expect(screen.queryByText('DISPLAY1')).not.toBeInTheDocument();
    expect(screen.queryByText(/Office screen/)).not.toBeInTheDocument();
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
    const manage = vi.fn();
    const view = render(<RemoteMenu {...menu} onManage={manage} />);
    await user.keyboard('{Enter}');
    view.rerender(
      <RemoteMenu {...menu} onManage={manage} pending={new Set(['main'])} />,
    );
    expect(screen.getByText('正在打开桌面…')).toBeVisible();
    expect(screen.getByRole('button', { name: '打开桌面' })).toHaveFocus();
    await user.keyboard('{Enter}{ArrowDown}');
    expect(menu.onDisplay).toHaveBeenCalledTimes(1);
    const settings = screen.getByRole('button', { name: '管理远端' });
    expect(settings).toHaveFocus();
    await user.tab();
    expect(screen.getByRole('button', { name: '返回列表' })).toHaveFocus();
    await user.tab({ shift: true });
    expect(settings).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(manage).toHaveBeenCalledOnce();
  });

  it('revokes desktop commands offline and preserves a restricted session’s real handoff', async () => {
    const user = userEvent.setup();
    const menu = props();
    const connect = vi.fn();
    const handoff = vi.fn();
    const view = render(
      <RemoteMenu
        {...menu}
        backend={{ ...backend, status: 'offline' }}
        onConnect={connect}
        onReturn={handoff}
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
      <RemoteMenu {...menu} backend={restricted} onReturn={handoff} />,
    );
    await user.keyboard('{Enter}');
    expect(handoff).toHaveBeenCalledWith('return-session-a');
    view.rerender(
      <RemoteMenu
        {...menu}
        backend={{
          ...restricted,
          status: 'offline',
          description: '连接已断开',
        }}
        onReturn={handoff}
      />,
    );
    expect(screen.getByRole('status')).toHaveTextContent('连接已断开');
    expect(screen.getByRole('button', { name: '返回列表' })).toHaveFocus();
  });
});
