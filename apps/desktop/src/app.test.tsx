import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { App } from './app';
import { BrowserGateway } from './adapters/browser';
import { DirectoryStore } from './state/directory';

async function setup() {
  const gateway = new BrowserGateway();
  render(<App store={new DirectoryStore(gateway)} />);
  await screen.findByRole('heading', { name: '可用窗口' });
  return { gateway, user: userEvent.setup() };
}

describe('workspace acceptance', () => {
  it('lists available windows and opens the selected application', async () => {
    const { user, gateway } = await setup();
    expect(screen.getAllByRole('article')).toHaveLength(6);
    await user.click(
      screen.getByRole('button', { name: '映射 anyremote / main' }),
    );
    await screen.findByRole('heading', { name: 'anyremote / main' });
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'terminal-main', documentId: null },
    ]);
  });
  it('opens a recent document from its window menu and closes the local mapping', async () => {
    const { user, gateway } = await setup();
    await user.click(
      screen.getByRole('button', { name: 'Visual Studio Code 的窗口菜单' }),
    );
    const panel = await screen.findByRole('region', { name: /的窗口操作/ });
    expect(
      within(panel).queryByRole('button', { name: /映射到本地|聚焦本地窗口/ }),
    ).not.toBeInTheDocument();
    await user.click(
      within(panel).getByRole('button', { name: /workspace.tsx/ }),
    );
    await screen.findByRole('heading', { name: 'workspace.tsx' });
    expect((await gateway.snapshot()).mappings[0]?.documentId).toBe(
      'workspace-tsx',
    );
    await user.click(screen.getByRole('button', { name: '关闭本地映射' }));
    await screen.findByRole('heading', { name: '可用窗口' });
    expect((await gateway.snapshot()).mappings).toHaveLength(0);
  });
  it('preserves media intent when returning through the launcher', async () => {
    const { user } = await setup();
    await user.click(screen.getByRole('button', { name: '播放' }));
    await user.click(screen.getByRole('button', { name: '映射 专注，此刻' }));
    await screen.findByRole('heading', { name: '专注，此刻' });
    expect(screen.getByRole('button', { name: '暂停' })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '下一曲' }));
    await user.click(screen.getByRole('button', { name: '返回窗口列表' }));
    expect(screen.getByRole('button', { name: '暂停' })).toBeInTheDocument();
    await waitFor(() =>
      expect(screen.getByText('Between the lines')).toBeInTheDocument(),
    );
  });
  it('restores keyboard focus after dismissing the window menu', async () => {
    const { user } = await setup();
    const trigger = screen.getByRole('button', {
      name: 'Visual Studio Code 的窗口菜单',
    });
    trigger.focus();
    await user.keyboard('{Enter}');
    await screen.findByRole('region', { name: /的窗口操作/ });
    await user.keyboard('{Escape}');
    await waitFor(() =>
      expect(
        screen.queryByRole('region', { name: /的窗口操作/ }),
      ).not.toBeInTheDocument(),
    );
    expect(trigger).toHaveFocus();
  });
  it('dismisses the panel and opens another window with a single click', async () => {
    const { user, gateway } = await setup();
    await user.click(
      screen.getByRole('button', { name: 'Visual Studio Code 的窗口菜单' }),
    );
    await screen.findByRole('region', { name: /的窗口操作/ });
    await user.click(
      screen.getByRole('button', { name: '映射 anyremote / main' }),
    );
    await screen.findByRole('heading', { name: 'anyremote / main' });
    expect(
      screen.queryByRole('region', { name: /的窗口操作/ }),
    ).not.toBeInTheDocument();
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'terminal-main', documentId: null },
    ]);
  });
  it('keeps focus on the source while a command is pending or fails', async () => {
    const { user, gateway } = await setup();
    let rejectCommand!: (reason: Error) => void;
    vi.spyOn(gateway, 'openWindow').mockReturnValue(
      new Promise<void>((_, reject) => {
        rejectCommand = reject;
      }),
    );
    const trigger = screen.getByRole('button', {
      name: 'Visual Studio Code 的窗口菜单',
    });
    const card = trigger.closest('article');
    await user.click(trigger);
    await user.click(
      within(
        await screen.findByRole('region', { name: /的窗口操作/ }),
      ).getByRole('button', {
        name: /workspace.tsx/,
      }),
    );
    await waitFor(() => expect(card).toHaveFocus());
    expect(
      screen.getByRole('button', { name: '映射 AnyRemote · 客户端' }),
    ).toBeDisabled();
    await act(async () => rejectCommand(new Error('远端窗口暂时无法打开')));
    expect(await screen.findByRole('alert')).toHaveTextContent(
      '远端窗口暂时无法打开',
    );
    expect(card).toHaveFocus();
    expect(
      screen.getByRole('button', { name: '映射 AnyRemote · 客户端' }),
    ).toBeEnabled();
  });
  it('restores card focus when its last menu action disappears', async () => {
    const { user, gateway } = await setup();
    await user.click(screen.getByRole('button', { name: '映射 专注，此刻' }));
    await user.click(
      await screen.findByRole('button', { name: '返回窗口列表' }),
    );
    const trigger = screen.getByRole('button', { name: '音乐 的窗口菜单' });
    const card = trigger.closest('article');
    await user.click(trigger);
    await screen.findByRole('region', { name: /的窗口操作/ });
    await act(async () => gateway.closeWindow('music-main'));
    await waitFor(() =>
      expect(
        screen.queryByRole('region', { name: /的窗口操作/ }),
      ).not.toBeInTheDocument(),
    );
    await waitFor(() => expect(card).toHaveFocus());
  });
});
