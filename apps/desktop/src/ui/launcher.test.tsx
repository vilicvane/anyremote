import { useEffect, useState } from 'react';
import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';
import { BrowserGateway } from '../adapters/browser';
import type { DirectorySnapshot } from '../domain/model';
import type { RunAction } from './window-card';
import { Launcher } from './launcher';

async function setup() {
  const gateway = new BrowserGateway();
  const initial = await gateway.snapshot();
  const dismiss = vi.fn(async () => {});
  const error = vi.fn();
  const execute = vi.fn<(key: string) => void>();
  let replaceSnapshot!: (snapshot: DirectorySnapshot) => void;
  let activate!: () => void;

  function Harness() {
    const [snapshot, setSnapshot] = useState(initial);
    const [pending, setPending] = useState<ReadonlySet<string>>(new Set());
    const [activationCounter, setActivationCounter] = useState(0);
    replaceSnapshot = setSnapshot;
    activate = () => setActivationCounter((value) => value + 1);

    useEffect(() => {
      let unsubscribe: (() => void) | undefined;
      void gateway.subscribe(setSnapshot).then((value) => {
        unsubscribe = value;
      });
      return () => unsubscribe?.();
    }, []);

    const run: RunAction = (key, action) => {
      execute(key);
      setPending(new Set([key]));
      void action()
        .catch(error)
        .finally(() => setPending(new Set()));
    };

    return (
      <Launcher
        snapshot={snapshot}
        gateway={gateway}
        pending={pending}
        run={run}
        onDismiss={dismiss}
        activationCounter={activationCounter}
      />
    );
  }

  render(<Harness />);
  return {
    gateway,
    dismiss,
    error,
    execute,
    user: userEvent.setup(),
    replace: (snapshot: DirectorySnapshot) =>
      act(() => replaceSnapshot(snapshot)),
    activate: () => act(() => activate()),
  };
}

function query() {
  return screen.getByRole('combobox', { name: '搜索窗口或应用' });
}

function actionQuery() {
  return screen.getByRole('combobox', { name: '搜索当前窗口的操作或文件' });
}

describe('Carbon launcher', () => {
  it('filters windows, moves selection with arrows, and dismisses after opening succeeds', async () => {
    const { user, gateway, dismiss } = await setup();
    expect(query()).toHaveFocus();
    expect(
      within(screen.getByRole('listbox', { name: '窗口' })).getAllByRole(
        'option',
      ),
    ).toHaveLength(6);
    await user.keyboard('{ArrowDown}');
    expect(query()).toHaveFocus();
    expect(
      screen.getByRole('option', { name: /把灵感留在这里/ }),
    ).toHaveAttribute('aria-selected', 'true');
    await user.type(query(), 'terminal');
    expect(screen.getAllByRole('option')).toHaveLength(1);
    await user.keyboard('{Enter}');
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'terminal-main', documentId: null },
    ]);
  });

  it('ignores composing Enter, Escape, arrows and command K', async () => {
    const { user, execute, dismiss } = await setup();
    await user.type(query(), '客户端');
    fireEvent.compositionStart(query());
    fireEvent.keyDown(query(), { key: 'Enter', isComposing: true });
    fireEvent.keyDown(query(), { key: 'Escape' });
    fireEvent.keyDown(query(), { key: 'ArrowDown' });
    fireEvent.keyDown(query(), { key: 'k', ctrlKey: true });
    expect(query()).toHaveValue('客户端');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(execute).not.toHaveBeenCalled();
    expect(dismiss).not.toHaveBeenCalled();
    fireEvent.compositionEnd(query());
    fireEvent.keyDown(query(), { key: 'Enter', keyCode: 229 });
    expect(execute).not.toHaveBeenCalled();
  });

  it('restores query, selection and scroll when escaping the action panel before clearing and dismissing', async () => {
    const { user, dismiss } = await setup();
    await user.type(query(), '客户端');
    const list = screen.getByRole('listbox', { name: '窗口' });
    list.scrollTop = 70;
    await user.keyboard('{Control>}k{/Control}');
    expect(actionQuery()).toHaveFocus();
    await user.type(actionQuery(), 'workspace');
    await user.keyboard('{Escape}');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(query()).toHaveValue('客户端');
    expect(query()).toHaveFocus();
    expect(list.scrollTop).toBe(70);
    expect(
      screen.getByRole('option', { name: /AnyRemote · 客户端/ }),
    ).toHaveAttribute('aria-selected', 'true');
    await user.keyboard('{Escape}');
    expect(query()).toHaveValue('');
    expect(dismiss).not.toHaveBeenCalled();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
  });

  it('opens filtered recent files through the gateway and preserves the panel on a failed command', async () => {
    const { user, gateway, dismiss, error } = await setup();
    let reject!: (reason: Error) => void;
    const opening = vi.spyOn(gateway, 'openWindow').mockReturnValue(
      new Promise<void>((_, fail) => {
        reject = fail;
      }),
    );
    await user.keyboard('{Control>}k{/Control}');
    await user.type(actionQuery(), 'workspace');
    await user.keyboard('{Enter}{Enter}');
    expect(opening).toHaveBeenCalledOnce();
    expect(opening).toHaveBeenCalledWith('code-main', 'workspace-tsx');
    expect(dismiss).not.toHaveBeenCalled();
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    await act(async () => reject(new Error('远端窗口暂时无法打开')));
    expect(error).toHaveBeenCalled();
    expect(actionQuery()).toHaveValue('workspace');
    expect(actionQuery()).toHaveFocus();
    expect(dismiss).not.toHaveBeenCalled();
    opening.mockRestore();
    await user.keyboard('{Enter}');
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
    expect((await gateway.snapshot()).mappings[0]?.documentId).toBe(
      'workspace-tsx',
    );
  });

  it('keeps media controls open and follows authoritative snapshot updates', async () => {
    const { user, gateway, dismiss } = await setup();
    await user.type(query(), '音乐');
    await user.keyboard('{Control>}k{/Control}');
    await user.click(screen.getByRole('option', { name: /^播放，/ }));
    await screen.findByRole('option', { name: /^暂停，/ });
    expect((await gateway.snapshot()).mediaSessions[0]?.playing).toBe(true);
    expect(dismiss).not.toHaveBeenCalled();
    await user.click(screen.getByRole('option', { name: '下一曲' }));
    expect(
      await screen.findByRole('option', { name: /暂停，Between the lines/ }),
    ).toBeInTheDocument();
    expect(screen.getByRole('option', { name: '下一曲' })).toHaveFocus();
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('closes a mapping without dismissing the launcher', async () => {
    const { user, gateway, dismiss } = await setup();
    await act(async () => gateway.openWindow('code-main'));
    await user.keyboard('{Control>}k{/Control}');
    await user.click(screen.getByRole('option', { name: '关闭映射' }));
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument(),
    );
    expect(query()).toHaveFocus();
    expect((await gateway.snapshot()).mappings).toHaveLength(0);
    expect(dismiss).not.toHaveBeenCalled();
  });

  it('returns focus to action search when a media update removes the filtered action', async () => {
    const { user, gateway, dismiss } = await setup();
    const media = (await gateway.snapshot()).mediaSessions[0]!;
    await act(async () => gateway.controlMedia(media.id, 'toggle'));
    const open = vi.spyOn(gateway, 'openWindow');
    await user.type(query(), '音乐');
    await user.keyboard('{Control>}k{/Control}');
    await user.type(actionQuery(), '暂停');
    await user.click(screen.getByRole('option', { name: /^暂停，/ }));
    await waitFor(() => expect(actionQuery()).toHaveFocus());
    expect(screen.getByText('没有匹配的操作或文件')).toBeInTheDocument();
    await user.keyboard('{Enter}');
    expect(open).not.toHaveBeenCalled();
    expect(dismiss).not.toHaveBeenCalled();
  });

  it('recovers focus and cannot execute stale actions after the target disconnects', async () => {
    const { user, gateway, replace, dismiss, execute } = await setup();
    await user.keyboard('{Control>}k{/Control}');
    const state = await gateway.snapshot();
    replace({
      ...state,
      revision: state.revision + 1,
      backends: state.backends.map((backend) => ({
        ...backend,
        status: 'offline',
      })),
    });
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(query()).toHaveFocus();
    expect(screen.getByText('暂无可用窗口')).toBeInTheDocument();
    await user.keyboard('{Enter}{Control>}k{/Control}');
    expect(execute).not.toHaveBeenCalled();
    expect(dismiss).not.toHaveBeenCalled();
  });

  it('resets on native activation and does not let an older pending command hide a newly activated launcher', async () => {
    const { user, gateway, activate, dismiss } = await setup();
    let resolve!: () => void;
    vi.spyOn(gateway, 'openWindow').mockReturnValue(
      new Promise<void>((done) => {
        resolve = done;
      }),
    );
    await user.type(query(), 'terminal');
    await user.keyboard('{Enter}');
    activate();
    expect(query()).toHaveValue('');
    expect(query()).toHaveFocus();
    await act(async () => resolve());
    expect(dismiss).not.toHaveBeenCalled();
  });

  it('focuses search on reactivation instead of restoring the old action panel trigger', async () => {
    const { user, activate } = await setup();
    await user.type(query(), '客户端');
    await user.click(screen.getByRole('button', { name: '操作' }));
    expect(actionQuery()).toHaveFocus();

    activate();

    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(query()).toHaveValue('');
    expect(query()).toHaveFocus();
  });
});
