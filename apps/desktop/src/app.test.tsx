import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it } from 'vitest';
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
    expect(screen.getAllByRole('article')).toHaveLength(24);
    expect(screen.getAllByRole('button')).toHaveLength(24);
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
      screen.getByRole('button', { name: '映射 AnyRemote · 客户端' }),
    );
    await user.click(
      screen.getByRole('button', { name: 'Visual Studio Code 的窗口菜单' }),
    );
    await user.click(screen.getByRole('menuitem', { name: /workspace.tsx/ }));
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
    await user.click(screen.getByRole('button', { name: '映射 专注，此刻' }));
    await screen.findByRole('heading', { name: '专注，此刻' });
    await user.click(screen.getByRole('button', { name: '播放' }));
    expect(screen.getByRole('button', { name: '暂停' })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '下一曲' }));
    await user.click(screen.getByRole('button', { name: '返回窗口列表' }));
    await user.click(screen.getByRole('button', { name: '聚焦 专注，此刻' }));
    expect(screen.getByRole('button', { name: '暂停' })).toBeInTheDocument();
    await waitFor(() =>
      expect(screen.getByText('Between the lines')).toBeInTheDocument(),
    );
  });
  it('restores keyboard focus after dismissing the window menu', async () => {
    const { user } = await setup();
    await user.click(
      screen.getByRole('button', { name: '映射 AnyRemote · 客户端' }),
    );
    const trigger = screen.getByRole('button', {
      name: 'Visual Studio Code 的窗口菜单',
    });
    trigger.focus();
    await user.keyboard('{Enter}');
    await screen.findByRole('menu');
    await user.keyboard('{Escape}');
    await waitFor(() =>
      expect(screen.queryByRole('menu')).not.toBeInTheDocument(),
    );
    expect(trigger).toHaveFocus();
  });
});
