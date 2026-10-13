import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { App } from './app';
import { BrowserGateway } from './adapters/browser';
import { DirectoryStore } from './state/directory';

async function setup(mappedWindows: string[] = []) {
  const gateway = new BrowserGateway();
  for (const windowId of mappedWindows) await gateway.openWindow(windowId);
  await gateway.showLibrary();
  render(<App store={new DirectoryStore(gateway)} />);
  const query = await screen.findByRole('combobox', { name: '搜索窗口或应用' });
  return { gateway, query, user: userEvent.setup() };
}

describe('launcher integration', () => {
  it('opens the selected application through the gateway', async () => {
    const { user, gateway, query } = await setup();
    await user.type(query, 'terminal');
    await user.keyboard('{Enter}');
    await screen.findByRole('heading', { name: 'AnyRemote workspace' });
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'terminal-main' },
    ]);
    expect(location.hash).toBe('#window/terminal-main');
  });

  it('opens a window and returns after closing its local mapping', async () => {
    const { user, gateway, query } = await setup();
    await user.type(query, '记事本');
    await user.keyboard('{Enter}');
    await screen.findByRole('heading', { name: 'Workspace notes.txt' });
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'code-main' },
    ]);
    expect(screen.queryByText('最近修改的文件')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '关闭本地映射' }));
    await screen.findByRole('combobox', { name: '搜索窗口或应用' });
    expect((await gateway.snapshot()).mappings).toHaveLength(0);
  });

  it('keeps failed commands visible and allows retry', async () => {
    const { user, gateway, query } = await setup();
    const open = vi
      .spyOn(gateway, 'openWindow')
      .mockRejectedValueOnce(new Error('远端窗口暂时无法打开'));
    await user.type(query, 'terminal');
    await user.keyboard('{Enter}');
    expect(await screen.findByRole('alert')).toHaveTextContent(
      '远端窗口暂时无法打开',
    );
    expect(query).toHaveValue('terminal');
    expect(location.hash).toBe('');
    await user.keyboard('{Enter}');
    await screen.findByRole('heading', { name: 'AnyRemote workspace' });
    expect(open).toHaveBeenCalledTimes(2);
  });

  it('dismisses with Escape and reopens a focused launcher', async () => {
    const { user, query } = await setup();
    expect(query).toHaveFocus();
    await user.keyboard('{Escape}');
    await user.click(
      await screen.findByRole('button', { name: '打开 AnyRemote' }),
    );
    await waitFor(() =>
      expect(
        screen.getByRole('combobox', { name: '搜索窗口或应用' }),
      ).toHaveFocus(),
    );
  });

  it('resets the launcher when its host requests activation', async () => {
    const { user, gateway, query } = await setup(['music-main']);
    await user.type(query, '媒体播放器');
    await user.keyboard('{Control>}k{/Control}');
    expect(screen.getByRole('button', { name: '关闭映射' })).toHaveFocus();
    await act(() => gateway.showLibrary());
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument(),
    );
    expect(query).toHaveValue('');
    expect(query).toHaveFocus();
  });

  it('disposes a host subscription that resolves after the app unmounts', async () => {
    const gateway = new BrowserGateway();
    const stop = vi.fn();
    let finish!: (unsubscribe: () => void) => void;
    vi.spyOn(gateway, 'subscribeLauncherActivation').mockReturnValue(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    const view = render(<App store={new DirectoryStore(gateway)} />);
    view.unmount();
    await act(async () => finish(stop));
    expect(stop).toHaveBeenCalledOnce();
  });
});
