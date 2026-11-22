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
import type { Artwork, AssetKind, DirectorySnapshot } from '../domain/model';
import type { ClipboardExchange } from '../domain/gateway';
import type { RunAction } from './window-card';
import { Launcher } from './launcher';

async function setup(
  mappedWindows: string[] = [],
  clipboard?: ClipboardExchange,
  setMicrophone?: (token: string, enabled: boolean) => Promise<void>,
) {
  const gateway = Object.assign(new BrowserGateway(), {
    reconnectRemote: vi.fn(async () => {}),
    runRemoteCommand: vi
      .fn<(token: string) => Promise<void>>()
      .mockResolvedValue(undefined),
    clipboard,
    setMicrophone,
  });
  for (const windowId of mappedWindows) await gateway.openWindow(windowId);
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
function preview() {
  return screen.getByRole('region', { name: '窗口预览' });
}

const remoteDirectory: DirectorySnapshot = {
  commands: { launchers: [], closeApps: {}, returnControl: null },
  revision: 1,
  mode: 'remote',
  displays: [],
  exchange: null,
  microphone: null,
  backends: [
    {
      id: 'remote-1',
      name: 'Windows Remote',
      hostname: '127.0.0.1',
      description: '',
      status: 'online',
      latencyMs: null,
    },
  ],
  applications: [
    {
      id: 'app-1-2',
      backendId: 'remote-1',
      name: 'Windows 进程 42',
      kind: 'generic',
      iconUrl: null,
      capabilities: { media: false, progress: false },
    },
  ],
  windows: [
    {
      id: 'w-1-3-4',
      applicationId: 'app-1-2',
      title: '会议记录',
      subtitle: '',
      thumbnail: null,
      progress: null,
    },
  ],
  mappings: [{ windowId: 'w-1-3-4' }],
  mediaSessions: [],
};

describe('Windows Remote launcher', () => {
  it('keeps confirmed row artwork when another remote window opens or closes', async () => {
    // Deliver the same initial visibility notification a WebView sends for
    // each newly observed row. Previously all rows were observed again.
    class RowObserver {
      constructor(
        private readonly notify: (
          entries: Partial<IntersectionObserverEntry>[],
        ) => void,
      ) {}
      observe(row: Element) {
        queueMicrotask(() =>
          this.notify([{ target: row, isIntersecting: true }]),
        );
      }
      unobserve() {}
      disconnect() {}
    }
    vi.stubGlobal('IntersectionObserver', RowObserver);
    try {
      const { gateway, replace } = await setup();
      const read = vi.fn(
        async (_id: string, kind: AssetKind): Promise<Artwork> =>
          kind === 'TaskbarProgress'
            ? { kind: 'progress', value: { state: 'normal', value: 37 } }
            : { kind: 'unavailable' },
      );
      Object.assign(gateway, {
        windowAssets: { read, subscribe: async () => () => {} },
      });
      replace(remoteDirectory);
      const first = remoteDirectory.windows[0]!;
      await screen.findByRole('progressbar');
      const originalReads = () =>
        read.mock.calls.filter(([id]) => id === first.id);
      const initialReads = originalReads().length;

      replace({
        ...remoteDirectory,
        windows: [
          ...remoteDirectory.windows,
          { ...first, id: 'w-1-3-5', title: '新窗口' },
        ],
      });
      expect(screen.getByRole('progressbar')).toHaveAttribute(
        'aria-valuenow',
        '37',
      );
      await waitFor(() =>
        expect(screen.getAllByRole('progressbar')).toHaveLength(2),
      );
      replace(remoteDirectory);
      await act(async () => {});
      expect(screen.getByRole('progressbar')).toHaveAttribute(
        'aria-valuenow',
        '37',
      );
      expect(originalReads()).toHaveLength(initialReads);
    } finally {
      vi.unstubAllGlobals();
    }
  });
  it('uses host-scoped commands for launch, normal APP close and session return', async () => {
    const { gateway, replace, user } = await setup();
    const commands = {
      launchers: [{ token: 'launch-1-3-notes', label: '远端记事本' }],
      closeApps: { 'app-1-2': 'close-1-3-2' },
      returnControl: 'return-1-3-4',
    };
    replace({
      ...remoteDirectory,
      commands,
      displays: [
        {
          id: 'd-1-3-1',
          name: '主显示器',
          width: 1920,
          height: 1080,
          primary: true,
          mapped: false,
          backendId: 'remote-1',
        },
      ],
    });
    await user.click(screen.getByRole('option', { name: /远端记事本/ }));
    expect(gateway.runRemoteCommand).toHaveBeenLastCalledWith(
      'launch-1-3-notes',
    );
    fireEvent.contextMenu(screen.getByRole('option', { name: /会议记录/ }));
    await user.click(screen.getByRole('button', { name: '请求关闭远端应用' }));
    expect(gateway.runRemoteCommand).toHaveBeenLastCalledWith('close-1-3-2');
    fireEvent.contextMenu(screen.getByRole('option', { name: /远端桌面/ }));
    await user.click(
      screen.getByRole('button', { name: '将会话控制权交还远端电脑' }),
    );
    expect(gateway.runRemoteCommand).toHaveBeenLastCalledWith('return-1-3-4');
  });
  it('keeps detach, APP close, and session return distinct without desktop access', async () => {
    const { user, replace, gateway } = await setup();
    replace({
      ...remoteDirectory,
      commands: {
        launchers: [],
        closeApps: { 'app-1-2': 'close-app' },
        returnControl: 'return-session',
      },
    });
    const detach = vi
      .spyOn(gateway, 'closeWindow')
      .mockResolvedValue(undefined);
    for (const label of [
      '关闭映射',
      '请求关闭远端应用',
      '将会话控制权交还远端电脑',
    ]) {
      await user.keyboard('{Control>}k{/Control}');
      await user.click(screen.getByRole('button', { name: label }));
    }
    expect(detach).toHaveBeenCalledExactlyOnceWith(
      remoteDirectory.windows[0]!.id,
    );
    expect(gateway.runRemoteCommand.mock.calls).toEqual([
      ['close-app'],
      ['return-session'],
    ]);
  });

  it('can return control from a launcher before an APP starts using the current grant', async () => {
    const { user, replace, gateway } = await setup();
    const directory = {
      ...remoteDirectory,
      windows: [],
      mappings: [],
      commands: {
        launchers: [{ token: 'launch-editor', label: '远端编辑器' }],
        closeApps: {},
        returnControl: 'previous-session',
      },
    };
    replace(directory);
    await user.keyboard('{Control>}k{/Control}');
    replace({
      ...directory,
      revision: 2,
      commands: { ...directory.commands, returnControl: 'current-session' },
    });
    expect(
      screen.getByRole('button', { name: '将会话控制权交还远端电脑' }),
    ).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(gateway.runRemoteCommand).toHaveBeenCalledExactlyOnceWith(
      'current-session',
    );
  });

  it('offers session return in an empty online directory until the grant is withdrawn', async () => {
    const { user, replace, gateway } = await setup();
    const empty = { ...remoteDirectory, windows: [], mappings: [] };
    replace({
      ...empty,
      commands: { ...empty.commands, returnControl: 'return-empty' },
    });
    const button = { name: '将会话控制权交还远端电脑' };
    await user.click(screen.getByRole('button', button));
    expect(gateway.runRemoteCommand).toHaveBeenCalledExactlyOnceWith(
      'return-empty',
    );
    replace({ ...empty, revision: 2 });
    expect(screen.queryByRole('button', button)).toBeNull();
    replace({
      ...remoteDirectory,
      revision: 3,
      commands: { ...empty.commands, returnControl: 'return-full' },
    });
    await user.type(query(), 'not-in-directory');
    expect(screen.queryByRole('button', button)).toBeNull();
  });

  it('sends microphone changes only on request for the selected authorized attachment', async () => {
    let finish!: () => void;
    const setMic = vi.fn<(token: string, enabled: boolean) => Promise<void>>(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve;
        }),
    );
    const { user, replace } = await setup([], undefined, setMic);
    replace(remoteDirectory);
    await user.keyboard('{Control>}k{/Control}');
    expect(screen.queryByRole('button', { name: '开启本机麦克风' })).toBeNull();
    const microphone = {
      targetId: 'w-1-3-4',
      token: 'm-1-3-9',
      enabled: false,
    };
    replace({ ...remoteDirectory, microphone });
    const enable = screen.getByRole('button', { name: '开启本机麦克风' });
    expect(setMic).not.toHaveBeenCalled();
    await user.click(enable);
    expect(setMic).toHaveBeenCalledWith('m-1-3-9', true);
    expect(enable).toHaveAttribute('aria-disabled', 'true');
    await user.click(enable);
    expect(setMic).toHaveBeenCalledTimes(1);
    await act(async () => finish());
    replace({
      ...remoteDirectory,
      microphone: { ...microphone, enabled: true },
    });
    await user.click(screen.getByRole('button', { name: '关闭本机麦克风' }));
    expect(setMic).toHaveBeenLastCalledWith('m-1-3-9', false);
    await act(async () => finish());
    replace({
      ...remoteDirectory,
      microphone: { ...microphone, targetId: 'other' },
    });
    expect(screen.queryByRole('button', { name: '开启本机麦克风' })).toBeNull();
  });
  it('offers clipboard transfer only to the authorized mapping and cancels that exact operation', async () => {
    let finish!: (ok: boolean) => void;
    const start = vi.fn<ClipboardExchange['start']>(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    const cancel = vi.fn(async () => {
      finish(false);
    });
    const { user, replace } = await setup([], { start, cancel });
    replace(remoteDirectory);
    await user.keyboard('{Control>}k{/Control}');
    expect(screen.queryByRole('button', { name: '取回远端剪贴板' })).toBeNull();
    replace({
      ...remoteDirectory,
      exchange: { targetId: remoteDirectory.windows[0]!.id, token: 'x-1-3-8' },
    });
    await user.click(screen.getByRole('button', { name: '取回远端剪贴板' }));
    const operation = start.mock.calls[0]![1];
    expect(start).toHaveBeenCalledWith('x-1-3-8', operation, 'pullClipboard');
    await user.click(screen.getByRole('button', { name: '取消传输' }));
    expect(cancel).toHaveBeenCalledWith('x-1-3-8', operation);
    await waitFor(() =>
      expect(screen.queryByRole('button', { name: '取消传输' })).toBeNull(),
    );
  });

  it('opens the selected remote display and closes the same view from its actions', async () => {
    const { user, replace, gateway, dismiss } = await setup();
    const select = vi
      .spyOn(gateway, 'selectDisplay')
      .mockResolvedValue(undefined);
    const display = {
      id: 'd-1-3-4',
      backendId: 'remote-1',
      name: 'Studio',
      width: 1920,
      height: 1080,
      primary: true,
      mapped: false,
    };
    replace({ ...remoteDirectory, displays: [display] });
    await user.type(query(), '桌面');
    expect(screen.getAllByRole('option')).toHaveLength(1);
    await user.keyboard('{Enter}');
    expect(select).toHaveBeenCalledWith(display.id, true);
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
    replace({ ...remoteDirectory, displays: [{ ...display, mapped: true }] });
    await user.keyboard('{Control>}k{/Control}{Enter}');
    expect(select).toHaveBeenLastCalledWith(display.id, false);
    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('uses the full list width without thumbnails and restores it after window actions', async () => {
    const { user, replace } = await setup();
    replace(remoteDirectory);
    const option = screen.getByRole('option', { name: /会议记录.*已映射/ });
    const content = option.closest('[data-list-only]');
    expect(content).toHaveAttribute('data-list-only', 'true');
    expect(screen.queryByRole('region', { name: '窗口预览' })).toBeNull();
    expect(screen.queryByRole('progressbar')).toBeNull();
    await user.keyboard('{Control>}k{/Control}');
    const panel = screen.getByRole('dialog', { name: '窗口操作' });
    expect(
      within(panel).getByRole('button', { name: '关闭映射' }),
    ).toHaveFocus();
    await user.click(within(panel).getByRole('button', { name: '返回列表' }));
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(content).toHaveAttribute('data-list-only', 'true');
    expect(option).toHaveAttribute('aria-selected', 'true');
    expect(query()).toHaveFocus();

    replace({
      ...remoteDirectory,
      windows: remoteDirectory.windows.map((window) => ({
        ...window,
        thumbnail: { url: '/remote/thumbnail.png', width: 800, height: 600 },
      })),
    });
    expect(content).toHaveAttribute('data-list-only', 'false');
    expect(within(preview()).getByAltText('会议记录的缩略图')).toHaveAttribute(
      'src',
      '/remote/thumbnail.png',
    );
    expect(screen.queryByText('示例')).toBeNull();
  });

  it('reconnects the offline backend from the focused search field', async () => {
    const { user, gateway, replace, dismiss } = await setup();
    replace({
      ...remoteDirectory,
      backends: remoteDirectory.backends.map((backend) => ({
        ...backend,
        status: 'offline',
        description: '与远端的连接已断开。',
      })),
      applications: [],
      windows: [],
      mappings: [],
    });
    expect(
      within(screen.getByRole('listbox')).getByRole('status'),
    ).toHaveTextContent('与远端的连接已断开。');
    expect(screen.getByRole('button', { name: /重新连接/ })).toBeEnabled();
    expect(query()).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(gateway.reconnectRemote).toHaveBeenCalledOnce();
    expect(dismiss).not.toHaveBeenCalled();
  });
});

describe('Carbon launcher', () => {
  it('keeps previews passive while arrows select windows and Enter opens them', async () => {
    const { user, gateway, dismiss } = await setup();
    expect(query()).toHaveFocus();
    expect(
      within(preview()).getByAltText('Workspace notes.txt的缩略图'),
    ).toBeInTheDocument();
    expect(within(preview()).queryByRole('button')).not.toBeInTheDocument();
    await user.keyboard('{ArrowDown}');
    expect(query()).toHaveFocus();
    expect(
      within(preview()).getByAltText('AnyRemote — Workspace的缩略图'),
    ).toBeInTheDocument();
    await user.type(query(), 'terminal');
    for (const option of screen.getAllByRole('option')) {
      expect(option).toHaveAccessibleName(/Windows Terminal/);
    }
    expect(
      within(preview()).getByAltText('AnyRemote workspace的缩略图'),
    ).toBeInTheDocument();
    await user.keyboard('{Enter}');
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'terminal-main' },
    ]);
  });

  it('has no document actions, empty action panel, or stale preview after filtering', async () => {
    const { user, execute } = await setup();
    expect(screen.queryByText('最近修改的文件')).not.toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: '操作' }),
    ).not.toBeInTheDocument();
    await user.keyboard('{Control>}k{/Control}');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    await user.type(query(), '媒体播放器');
    expect(
      screen.queryByRole('button', { name: '操作' }),
    ).not.toBeInTheDocument();
    await user.keyboard('{Control>}k{/Control}');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    await user.clear(query());
    await user.type(query(), 'unavailable-window');
    expect(preview().querySelector('img')).toBeNull();
    await user.keyboard('{Enter}{Control>}k{/Control}');
    expect(execute).not.toHaveBeenCalled();
  });

  it('ignores composing Enter, Escape, arrows and command K', async () => {
    const { user, execute, dismiss } = await setup();
    await user.type(query(), '媒体播放器');
    fireEvent.compositionStart(query());
    fireEvent.keyDown(query(), { key: 'Enter', isComposing: true });
    fireEvent.keyDown(query(), { key: 'Escape' });
    fireEvent.keyDown(query(), { key: 'ArrowDown' });
    fireEvent.keyDown(query(), { key: 'k', ctrlKey: true });
    expect(query()).toHaveValue('媒体播放器');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(execute).not.toHaveBeenCalled();
    expect(dismiss).not.toHaveBeenCalled();
    fireEvent.compositionEnd(query());
    fireEvent.keyDown(query(), { key: 'Enter', keyCode: 229 });
    expect(execute).not.toHaveBeenCalled();
  });

  it('restores query, selection and scroll after operations before clearing and dismissing', async () => {
    const { user, dismiss } = await setup(['music-main']);
    await user.type(query(), '媒体播放器');
    const scroller = screen.getByRole('listbox', {
      name: '窗口',
    }).parentElement!;
    scroller.scrollTop = 70;
    await user.keyboard('{Control>}k{/Control}');
    const panel = screen.getByRole('dialog', { name: '窗口操作' });
    expect(within(panel).queryByRole('combobox')).not.toBeInTheDocument();
    expect(
      within(panel).getByRole('button', { name: '关闭映射' }),
    ).toHaveFocus();
    await user.keyboard('{Escape}');
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(query()).toHaveValue('媒体播放器');
    expect(query()).toHaveFocus();
    expect(scroller.scrollTop).toBe(70);
    expect(
      within(preview()).getByAltText('A quieter place的缩略图'),
    ).toBeInTheDocument();
    await user.keyboard('{Escape}');
    expect(query()).toHaveValue('');
    expect(scroller.scrollTop).toBe(0);
    expect(dismiss).not.toHaveBeenCalled();
    await user.keyboard('{Escape}');
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
  });

  it('preserves the highlighted window on command failure and allows retry', async () => {
    const { user, gateway, dismiss, error } = await setup();
    const opening = vi
      .spyOn(gateway, 'openWindow')
      .mockRejectedValueOnce(new Error('远端窗口暂时无法打开'));
    await user.type(query(), 'terminal');
    await user.keyboard('{Enter}');
    await waitFor(() => expect(error).toHaveBeenCalledOnce());
    expect(dismiss).not.toHaveBeenCalled();
    expect(query()).toHaveValue('terminal');
    expect(
      within(preview()).getByAltText('AnyRemote workspace的缩略图'),
    ).toBeInTheDocument();
    await user.keyboard('{Enter}');
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
    expect(opening).toHaveBeenCalledTimes(2);
  });

  it('keeps the mapping target locked while keyboard navigation stays within actions', async () => {
    const { user, gateway, dismiss } = await setup([
      'music-main',
      'music-main-2',
    ]);
    await user.type(query(), '媒体播放器');
    await user.keyboard('{Control>}k{/Control}');
    const close = screen.getByRole('button', { name: '关闭映射' });
    await user.keyboard('{ArrowDown}{ArrowUp}{Home}{End}');
    expect(close).toHaveFocus();
    await user.tab();
    expect(screen.getByRole('button', { name: '操作' })).toHaveFocus();
    await user.tab();
    expect(screen.getByRole('button', { name: '返回预览' })).toHaveFocus();
    await user.tab();
    expect(close).toHaveFocus();
    await user.keyboard('{Enter}');
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument(),
    );
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'music-main-2' },
    ]);
    expect(query()).toHaveFocus();
    expect(dismiss).not.toHaveBeenCalled();
  });

  it('closes a mapping and returns to preview without dismissing the launcher', async () => {
    const { user, gateway, dismiss } = await setup();
    await act(async () => gateway.openWindow('code-main'));
    await user.keyboard('{Control>}k{/Control}');
    await user.click(screen.getByRole('button', { name: '关闭映射' }));
    await waitFor(() =>
      expect(screen.queryByRole('dialog')).not.toBeInTheDocument(),
    );
    expect(query()).toHaveFocus();
    expect(preview()).toBeInTheDocument();
    expect((await gateway.snapshot()).mappings).toHaveLength(0);
    expect(dismiss).not.toHaveBeenCalled();
  });

  it('recovers focus and rejects stale operations after the target disconnects', async () => {
    const { user, gateway, replace, execute } = await setup(['music-main']);
    await user.type(query(), '媒体播放器');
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
    expect(preview().querySelector('img')).toBeNull();
    await user.keyboard('{Enter}{Control>}k{/Control}');
    expect(execute).not.toHaveBeenCalled();
  });

  it('does not let an older pending command hide a newly activated launcher', async () => {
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

  it('resets focus and returns from actions to preview on native activation', async () => {
    const { user, activate } = await setup(['music-main']);
    await user.type(query(), '媒体播放器');
    await user.click(screen.getByRole('button', { name: '操作' }));
    expect(screen.getByRole('button', { name: '关闭映射' })).toHaveFocus();
    activate();
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(query()).toHaveValue('');
    expect(query()).toHaveFocus();
    expect(
      within(preview()).getByAltText('Workspace notes.txt的缩略图'),
    ).toBeInTheDocument();
  });
});
