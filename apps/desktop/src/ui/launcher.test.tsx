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
import type {
  AppSettings,
  Artwork,
  AssetKind,
  Backend,
  DirectorySnapshot,
  InspectedCredential,
  LanguagePreference,
  LocalServerSnapshot,
  PairRemoteDraft,
  RemoteProfileDraft,
  RemoteProfile,
  ServerConfigDraft,
} from '../domain/model';
import type {
  AppSettingsGateway,
  ClientGateway,
  ClipboardExchange,
  LocalServerGateway,
  OpenedWindow,
} from '../domain/gateway';
import type { RemoteLaunchTarget, RemoteSearchResults } from '../domain/model';
import { I18nProvider } from '../i18n/provider';
import type { RunAction } from './primitives';
import { Launcher } from './launcher';

async function setup(
  mappedWindows: string[] = [],
  clipboard?: ClipboardExchange,
  setMicrophone?: (token: string, enabled: boolean) => Promise<void>,
  appSettings?: AppSettingsGateway,
) {
  const gateway = Object.assign(new BrowserGateway(), {
    setLauncherPage: vi
      .fn<(page: 'search' | 'remotes') => Promise<void>>()
      .mockResolvedValue(undefined),
    remotes: {
      list: vi.fn(async (): Promise<RemoteProfile[]> => []),
      save: vi.fn(
        async (draft: RemoteProfileDraft): Promise<RemoteProfile> => ({
          ...draft,
          id: draft.id ?? 'new-remote',
          allowMicrophone: draft.allowMicrophone ?? true,
        }),
      ),
      connect: vi
        .fn<(id: string) => Promise<void>>()
        .mockResolvedValue(undefined),
      disconnect: vi
        .fn<(id: string) => Promise<void>>()
        .mockResolvedValue(undefined),
      remove: vi
        .fn<(id: string) => Promise<void>>()
        .mockResolvedValue(undefined),
      pickIdentity: vi.fn(async (): Promise<string | null> => null),
    },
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
      <I18nProvider settingsGateway={appSettings}>
        <Launcher
          snapshot={snapshot}
          gateway={gateway}
          pending={pending}
          run={run}
          onDismiss={dismiss}
          activationCounter={activationCounter}
        />
      </I18nProvider>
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

function groupMenu(name = 'Windows Remote') {
  return screen.getByRole('button', { name: name + '的远端菜单' });
}

async function setupAppSearch() {
  const harness = await setup();
  const search = vi
    .fn<(scope: string, text: string) => Promise<RemoteSearchResults>>()
    .mockResolvedValue({ applications: [], truncated: false });
  const launch = vi
    .fn<
      (
        scope: string,
        target: RemoteLaunchTarget,
      ) => Promise<OpenedWindow | void>
    >()
    .mockResolvedValue(undefined);
  Object.assign(harness.gateway, {
    searchApplications: search,
    launchApplication: launch,
  });
  function directory(names: string[]) {
    return {
      ...remoteDirectory,
      backends: names.map((name, index) => ({
        ...remoteDirectory.backends[0]!,
        name,
        id: 'remote-' + (index + 1),
        commands: {
          ...remoteDirectory.backends[0]!.commands,
          appSearch: true,
          launchByPath: true,
          launchScope: 'scope-' + (index + 1),
        },
      })),
    };
  }
  return { ...harness, search, launch, directory };
}

describe('remote application launch', () => {
  it('keeps a pasted path local and requires a destination even if another remote goes offline', async () => {
    const { user, launch, search, replace, directory, dismiss } =
      await setupAppSearch();
    const hosts = directory(['工作站', '书房']);
    replace(hosts);
    const path = 'C:\\Program Files\\Recorder.exe';
    await user.paste('"' + path + '"');
    expect(screen.getAllByRole('option')).toHaveLength(2);
    expect(query()).not.toHaveAttribute('aria-activedescendant');
    await user.keyboard('{Enter}');
    expect(launch).not.toHaveBeenCalled();
    hosts.backends[0]!.status = 'offline';
    replace({ ...hosts });
    await user.keyboard('{Enter}');
    expect(launch).not.toHaveBeenCalled();
    await user.keyboard('{ArrowDown}{Enter}');
    expect(launch).toHaveBeenCalledExactlyOnceWith('scope-2', {
      kind: 'path',
      path,
    });
    expect(search).not.toHaveBeenCalled();
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
  });

  it('offers one primary launch for a sole authorized remote and preserves the path on failure', async () => {
    const { user, launch, search, replace, directory, dismiss, error } =
      await setupAppSearch();
    const hosts = directory(['工作站', '书房']);
    hosts.backends[1]!.commands.launchByPath = false;
    replace(hosts);
    const path = 'D:\\Tools\\App.EXE';
    await user.paste(path);
    launch.mockRejectedValueOnce(new Error('应用不存在'));
    await user.keyboard('{Enter}');
    await waitFor(() => expect(error).toHaveBeenCalled());
    expect(query()).toHaveValue(path);
    expect(dismiss).not.toHaveBeenCalled();
    await user.keyboard('{Enter}');
    expect(launch).toHaveBeenLastCalledWith('scope-1', { kind: 'path', path });
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
    for (const invalid of [
      '"' + path + '" --flag',
      '\\\\server\\share\\app.exe',
      '\\\\?\\C:\\App.exe',
      'C:App.exe',
      'C:\\dir\\..\\app.exe',
    ]) {
      await user.clear(query());
      await user.paste(invalid);
      expect(screen.queryByRole('option')).toBeNull();
      await user.keyboard('{Enter}');
    }
    expect(launch).toHaveBeenCalledTimes(2);
    expect(search).not.toHaveBeenCalled();
  });

  it('ranks windows first and deduplicates configured and discovered apps within each remote', async () => {
    const { user, launch, search, replace, directory } = await setupAppSearch();
    const label = '会议记录';
    const item = { token: 'notes', label };
    const hosts = directory(['工作站', '书房']);
    replace({
      ...hosts,
      backends: hosts.backends.map((backend) => ({
        ...backend,
        commands: { ...backend.commands, launchers: [item] },
      })),
    });
    search.mockResolvedValue({ applications: [item], truncated: false });
    await user.paste(label);
    await waitFor(() => expect(search).toHaveBeenCalledTimes(2));
    const options = screen.getAllByRole('option');
    expect(options).toHaveLength(3);
    expect(options[0]).toHaveAccessibleName(/会议记录.*聚焦窗口/);
    expect(
      within(screen.getByRole('listbox', { name: '工作站' })).getAllByRole(
        'option',
      ),
    ).toEqual(options.slice(0, 2));
    expect(options[1]).toHaveAccessibleName(/启动远端应用/);
    await user.click(options[2]!);
    expect(launch).toHaveBeenCalledExactlyOnceWith('scope-2', {
      kind: 'launcher',
      token: 'notes',
    });
  });

  it('coalesces queries per remote and excludes stale results and revoked grants', async () => {
    const { user, launch, search, replace, directory } = await setupAppSearch();
    const hosts = directory(['工作站', '书房']);
    hosts.backends[1]!.commands.appSearch = false;
    replace(hosts);
    let resolveFirst!: (result: RemoteSearchResults) => void;
    search.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveFirst = resolve;
        }),
    );
    search.mockResolvedValue({
      applications: [{ token: 'latest', label: '最新应用' }],
      truncated: false,
    });
    await user.type(query(), 'abc');
    expect(search).toHaveBeenCalledExactlyOnceWith('scope-1', 'a');
    await act(async () =>
      resolveFirst({
        applications: [{ token: 'obsolete', label: '旧应用' }],
        truncated: false,
      }),
    );
    expect(search.mock.calls).toEqual([
      ['scope-1', 'a'],
      ['scope-1', 'abc'],
    ]);
    expect(
      await screen.findByRole('option', { name: /最新应用/ }),
    ).toBeInTheDocument();
    expect(screen.queryByText('旧应用')).toBeNull();
    hosts.backends[0]!.status = 'offline';
    replace({ ...hosts });
    await user.keyboard('{Enter}');
    expect(launch).not.toHaveBeenCalled();
    expect(screen.queryByText('最新应用')).toBeNull();
  });

  it('keeps management open when a previous launch finishes mapping', async () => {
    const { user, launch, replace, directory, dismiss } =
      await setupAppSearch();
    replace(directory(['工作站']));
    let complete!: () => void;
    launch.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          complete = resolve;
        }),
    );
    await user.paste('D:\\tools\\atlas.exe');
    await user.keyboard('{Enter}');
    expect(screen.getByRole('button', { name: '正在启动…' })).toBeDisabled();
    await user.click(screen.getByRole('button', { name: '设置' }));
    await act(async () => complete());
    expect(
      screen.getByRole('heading', { name: '管理远端' }),
    ).toBeInTheDocument();
    expect(dismiss).not.toHaveBeenCalled();
  });

  it('keeps a path selected until its window is ready to take focus', async () => {
    const { user, launch, replace, directory, dismiss } =
      await setupAppSearch();
    replace(directory(['工作站']));
    const focus = vi.fn(async () => {});
    let present!: () => void;
    launch.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          present = () => resolve({ focus });
        }),
    );
    const path = 'D:\\tools\\atlas.exe';
    await user.paste(path);
    await user.keyboard('{Enter}');
    expect(query()).toHaveValue(path);
    expect(query()).toHaveFocus();
    expect(screen.getByRole('option', { selected: true })).toHaveAttribute(
      'aria-disabled',
      'true',
    );
    expect(focus).not.toHaveBeenCalled();
    await act(async () => present());
    expect(focus).toHaveBeenCalledOnce();
    expect(dismiss).not.toHaveBeenCalled();
  });

  it('preserves query and selected searched app across UAC desktop pause and launchScope rotation', async () => {
    const { user, launch, search, replace, directory, error } =
      await setupAppSearch();
    const initial = directory(['工作站']);
    replace(initial);
    search.mockResolvedValue({
      applications: [
        { token: 'r1-launch-1-1-regedit', label: 'Registry Editor' },
      ],
      truncated: false,
    });
    await user.type(query(), 'Registry Editor');
    const option = await screen.findByRole('option', {
      name: /Registry Editor/,
    });
    await user.keyboard('{ArrowDown}');
    expect(option).toHaveAttribute('aria-selected', 'true');

    let rejectUac!: (reason: Error) => void;
    launch.mockImplementationOnce(
      () =>
        new Promise((_resolve, reject) => {
          rejectUac = reject;
        }),
    );
    await user.keyboard('{Enter}');
    expect(launch).toHaveBeenCalledExactlyOnceWith('scope-1', {
      kind: 'launcher',
      token: 'r1-launch-1-1-regedit',
    });

    // Simulate WinSta0\Winlogon pause followed by UAC cancel and DefaultActive resume with rotated launchScope.
    replace({
      ...initial,
      backends: [
        {
          ...initial.backends[0]!,
          status: 'restricted',
          description: '远端已切换至 Windows 登录桌面，窗口映射已暂停。',
          commands: {
            launchers: [],
            closeApps: {},
            returnControl: 'return-1',
          },
        },
      ],
    });
    await act(async () => {
      rejectUac(new Error('远端 UAC 提权已取消。'));
    });
    expect(error).toHaveBeenCalledOnce();
    replace({
      ...initial,
      backends: [
        {
          ...initial.backends[0]!,
          commands: {
            ...initial.backends[0]!.commands,
            launchScope: 'scope-1-rev2',
          },
        },
      ],
    });

    expect(query()).toHaveValue('Registry Editor');
    const restored = await screen.findByRole('option', {
      name: /Registry Editor/,
    });
    expect(restored).toHaveAttribute('aria-selected', 'true');
    await user.keyboard('{Enter}');
    expect(launch).toHaveBeenLastCalledWith('scope-1-rev2', {
      kind: 'launcher',
      token: 'r1-launch-1-1-regedit',
    });
  });

  it('keeps matching searched app rows and icons mounted without empty-state flicker across keystrokes and settles pending search on Enter', async () => {
    vi.stubGlobal('IntersectionObserver', VisibleRowObserver);
    try {
      const { user, gateway, launch, search, replace, directory } =
        await setupAppSearch();
      const emptyRemote = {
        ...directory(['工作站']),
        applications: [],
        windows: [],
        mappings: [],
      };
      const iconRead = vi.fn(
        async (id: string, kind: AssetKind): Promise<Artwork> =>
          kind === 'Icon'
            ? {
                kind: 'image',
                value: { width: 48, height: 48, url: `/${id}.png` },
              }
            : { kind: 'unavailable' },
      );
      Object.assign(gateway, {
        windowAssets: { read: iconRead, subscribe: async () => () => {} },
      });
      replace(emptyRemote);

      const pendingSearches = new Map<
        string,
        (result: RemoteSearchResults) => void
      >();
      search.mockImplementation(
        (_scope, text) =>
          new Promise((resolve) => {
            pendingSearches.set(text, resolve);
          }),
      );

      const calc = { token: 'r1-launch-1-1-calc', label: 'Calculator' };
      const cmd = { token: 'r1-launch-1-1-cmd', label: 'Command Prompt' };
      const code = {
        token: 'r1-launch-1-1-vscode',
        label: 'Visual Studio Code',
      };

      await user.type(query(), 'c');
      expect(screen.queryByText('正在搜索应用…')).toBeNull();

      await act(async () =>
        pendingSearches.get('c')!({
          applications: [calc, cmd, code],
          truncated: false,
        }),
      );
      const codeRow = screen.getByRole('option', {
        name: /Visual Studio Code/,
      });
      await waitFor(() =>
        expect(codeRow.querySelector('img')).toHaveAttribute(
          'src',
          `/${code.token}.png`,
        ),
      );

      await user.type(query(), 'o');
      expect(screen.queryByText('Calculator')).toBeNull();
      expect(screen.queryByText('正在搜索应用…')).toBeNull();
      expect(
        screen.getByRole('option', { name: /Command Prompt/ }),
      ).toBeVisible();
      expect(screen.getByRole('option', { name: /Visual Studio Code/ })).toBe(
        codeRow,
      );
      expect(codeRow.querySelector('img')).toHaveAttribute(
        'src',
        `/${code.token}.png`,
      );

      await act(async () =>
        pendingSearches.get('co')!({
          applications: [cmd, code],
          truncated: false,
        }),
      );

      await user.type(query(), 'de');
      expect(screen.queryByText('Command Prompt')).toBeNull();
      expect(screen.queryByText('正在搜索应用…')).toBeNull();
      expect(screen.getByRole('option', { name: /Visual Studio Code/ })).toBe(
        codeRow,
      );
      expect(codeRow.querySelector('img')).toHaveAttribute(
        'src',
        `/${code.token}.png`,
      );

      await user.keyboard('{Enter}');
      expect(launch).not.toHaveBeenCalled();

      const pendingCodeTerm = pendingSearches.has('code') ? 'code' : 'cod';
      await act(async () =>
        pendingSearches.get(pendingCodeTerm)!({
          applications: [code],
          truncated: false,
        }),
      );
      if (pendingCodeTerm === 'cod' && pendingSearches.has('code')) {
        await act(async () =>
          pendingSearches.get('code')!({
            applications: [code],
            truncated: false,
          }),
        );
      }

      await waitFor(() =>
        expect(launch).toHaveBeenCalledExactlyOnceWith('scope-1', {
          kind: 'launcher',
          token: code.token,
        }),
      );
      expect(
        iconRead.mock.calls.filter(([id]) => id === code.token),
      ).toHaveLength(1);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('shows establishing status instead of mapped until the first window frame presents', async () => {
    const { replace } = await setupAppSearch();
    const openingDirectory: DirectorySnapshot = {
      ...remoteDirectory,
      windows: [
        {
          ...remoteDirectory.windows[0]!,
          title: 'Visual Studio Code',
          opening: true,
        },
      ],
      mappings: [],
    };
    replace(openingDirectory);

    const row = screen.getByRole('option', { name: /Visual Studio Code/ });
    expect(row).toHaveTextContent('正在建立映射…');
    expect(row).not.toHaveTextContent('已映射');

    replace({
      ...openingDirectory,
      revision: 2,
      windows: [{ ...openingDirectory.windows[0]!, opening: false }],
      mappings: [{ windowId: openingDirectory.windows[0]!.id }],
    });
    expect(
      screen.getByRole('option', { name: /Visual Studio Code/ }),
    ).toHaveTextContent('已映射');
    expect(screen.queryByText('正在建立映射…')).toBeNull();
  });

  it('searches normalized ASCII pinyin preedit without flashing empty state and reports connecting status truthfully', async () => {
    const { replace, search, directory } = await setupAppSearch();
    const connecting = directory(['工作站']);
    connecting.applications = [];
    connecting.windows = [];
    connecting.mappings = [];
    connecting.backends[0]!.status = 'connecting';
    replace(connecting);

    fireEvent.change(query(), { target: { value: 'code' } });
    expect(screen.getByText('正在连接远端…')).toBeInTheDocument();
    expect(screen.queryByText('没有找到窗口或应用')).toBeNull();

    const online = directory(['工作站']);
    online.applications = [];
    online.windows = [];
    online.mappings = [];
    search.mockImplementation(async (_scope, text) => ({
      applications:
        text === 'code'
          ? [{ token: 'r1-launch-1-1-vscode', label: 'Visual Studio Code' }]
          : [],
      truncated: false,
    }));
    replace(online);
    fireEvent.change(query(), { target: { value: '' } });

    // Simulate Microsoft Pinyin composing "co'de" and "ji'shi'ben"
    fireEvent.compositionStart(query());
    fireEvent.change(query(), { target: { value: "ji'shi'ben" } });
    expect(screen.queryByText('没有找到窗口或应用')).toBeNull();

    fireEvent.change(query(), { target: { value: "co'de" } });
    expect(
      await screen.findByRole('option', { name: /Visual Studio Code/ }),
    ).toBeInTheDocument();
    fireEvent.compositionEnd(query());
  });
});
function preview() {
  return screen.getByRole('region', { name: '窗口预览' });
}

const remoteDirectory: DirectorySnapshot = {
  revision: 1,
  mode: 'remote',
  displays: [],
  backends: [
    {
      id: 'remote-1',
      name: 'Windows Remote',
      hostname: '127.0.0.1',
      description: '',
      status: 'online',
      latencyMs: null,
      commands: { launchers: [], closeApps: {}, returnControl: null },
      exchange: null,
      microphone: null,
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

function backend(change: Partial<Backend>) {
  return [{ ...remoteDirectory.backends[0]!, ...change }];
}

// Deliver the WebView's initial visibility notification for newly observed rows.
class VisibleRowObserver {
  constructor(
    private readonly notify: (
      entries: Partial<IntersectionObserverEntry>[],
    ) => void,
  ) {}
  observe(row: Element) {
    queueMicrotask(() => this.notify([{ target: row, isIntersecting: true }]));
  }
  unobserve() {}
  disconnect() {}
}

describe('Windows Remote launcher', () => {
  it('keeps each same-title window directly addressable across filtering and directory reordering', async () => {
    const { replace, gateway, user, directory } = await setupAppSearch();
    const state = directory(['办公室', '家里']);
    const app = state.applications[0]!;
    const first = state.windows[0]!;
    const secondApp = { ...app, id: 'app-86', name: 'Windows 进程 86' };
    const otherApp = { ...app, id: 'app-other', backendId: 'remote-2' };
    const second = { ...first, id: 'w-1-3-20', applicationId: secondApp.id };
    const other = { ...first, id: 'w-other', applicationId: otherApp.id };
    state.backends[0]!.commands.launchers = [
      { token: 'notes', label: first.title },
    ];
    const snapshot = {
      ...state,
      applications: [app, secondApp, otherApp],
      windows: [second, other, first],
      mappings: [],
    };
    const open = vi
      .spyOn(gateway as ClientGateway, 'openWindow')
      .mockResolvedValue(undefined);
    replace(snapshot);
    const options = (remote: string) =>
      within(screen.getByRole('listbox', { name: remote })).getAllByRole(
        'option',
      );
    const [two, one, launch] = options('办公室');
    expect(two).toHaveAccessibleName(/会议记录，窗口 2 · Windows 进程 86/);
    expect(one).toHaveTextContent('窗口 1 · Windows 进程 42');
    expect(launch).toHaveAccessibleName(/会议记录，启动远端应用/);
    expect(options('家里')[0]).toHaveAccessibleName(
      /会议记录，Windows 进程 42/,
    );
    await user.click(one!);
    expect(open).toHaveBeenLastCalledWith(first.id);

    replace({ ...snapshot, windows: [first, second, other] });
    expect(options('办公室')[1]).toBe(two);
    await user.click(query());
    await user.paste('86');
    expect(screen.getAllByRole('option')).toEqual([two]);
    expect(two).toHaveTextContent('窗口 2 · Windows 进程 86');
    await user.keyboard('{Enter}');
    expect(open.mock.calls).toEqual([[first.id], [second.id]]);

    replace({ ...snapshot, windows: [second, other] });
    expect(screen.getByRole('option')).toHaveAccessibleName(
      /会议记录，Windows 进程 86/,
    );
  });

  it('scrolls to the first result when preceding remote groups are empty', async () => {
    const { replace, user } = await setup();
    const online = remoteDirectory.backends[0]!;
    const empty = { ...online, id: 'empty', name: '空远端' };
    replace({ ...remoteDirectory, backends: [empty, online] });
    const result = screen.getByRole('option');
    const scroll = vi.fn();
    result.scrollIntoView = scroll;
    await user.keyboard('{ArrowUp}');
    expect(scroll).toHaveBeenCalledExactlyOnceWith({ block: 'nearest' });
    expect(query()).toHaveAttribute('aria-activedescendant', result.id);
  });

  it('keeps empty remote menus reachable and navigates only matching results across groups', async () => {
    const { replace, user, directory } = await setupAppSearch();
    const state = directory(['办公室', '家里', '笔记本']);
    state.backends[0]!.commands.launchers = [
      { token: 'start-one', label: '编辑器' },
    ];
    state.backends[1]!.commands.launchers = [
      { token: 'start-two', label: '画图' },
    ];
    state.backends[2]!.status = 'connecting';
    replace(state);
    expect(
      screen
        .getAllByRole('region')
        .map((group) => group.getAttribute('aria-labelledby'))
        .filter(Boolean),
    ).toHaveLength(3);
    const empty = screen.getByRole('region', { name: '笔记本' });
    expect(within(empty).queryByRole('listbox')).toBeNull();
    expect(within(empty).getByText('正在连接')).toBeVisible();
    await user.keyboard('{ArrowDown}{ArrowDown}');
    const secondGroup = screen.getByRole('listbox', { name: '家里' });
    const item = within(secondGroup).getByRole('option', { selected: true });
    expect(item).toHaveAccessibleName(/画图/);
    expect(query()).toHaveAttribute('aria-activedescendant', item.id);
    await user.click(groupMenu('笔记本'));
    expect(screen.getByRole('dialog', { name: '笔记本' })).toBeVisible();
    await user.keyboard('{Escape}');
    expect(groupMenu('笔记本')).toHaveFocus();
    expect(item).toHaveAttribute('aria-selected', 'true');
    await user.type(query(), '画图');
    expect(groupMenu('家里')).toBeVisible();
    expect(screen.queryByRole('region', { name: '办公室' })).toBeNull();
    expect(screen.queryByRole('region', { name: '笔记本' })).toBeNull();
    await user.clear(query());
    expect(groupMenu('笔记本')).toBeVisible();
  });

  it('keeps a pending desktop in the background after returning to the group or choosing another monitor', async () => {
    const { replace, user, gateway, dismiss } = await setup();
    let present!: () => void;
    const focus = vi.fn(async () => {});
    const select = vi
      .spyOn(gateway as ClientGateway, 'selectDisplay')
      .mockImplementation(
        () =>
          new Promise((resolve) => {
            present = () => resolve({ focus });
          }),
      );
    const display = {
      id: 'first',
      backendId: 'remote-1',
      name: 'Studio',
      width: 1920,
      height: 1080,
      primary: true,
      mapped: false,
    };
    replace({
      ...remoteDirectory,
      displays: [
        display,
        { ...display, id: 'second', name: 'Portrait', primary: false },
      ],
    });
    await user.click(groupMenu());
    await user.keyboard('{Enter}{ArrowDown}');
    expect(select).toHaveBeenCalledExactlyOnceWith('first', true);
    expect(
      screen.getByRole('button', { name: /打开桌面.*Portrait/ }),
    ).toHaveFocus();
    await act(async () => present());
    expect(focus).not.toHaveBeenCalled();
    await user.keyboard('{Enter}{Escape}');
    expect(select).toHaveBeenLastCalledWith('second', true);
    await act(async () => present());
    expect(dismiss).not.toHaveBeenCalled();
    expect(focus).not.toHaveBeenCalled();
    expect(groupMenu()).toHaveFocus();
  });
  it('enters a regular window before opening a form and rejects a late navigation after Win+R', async () => {
    const { replace, gateway, user, activate } = await setup();
    replace({ ...remoteDirectory, windows: [], backends: [] });
    let entered!: () => void;
    gateway.setLauncherPage.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          entered = resolve;
        }),
    );
    await user.keyboard('{Enter}');
    expect(gateway.setLauncherPage).toHaveBeenCalledWith('remotes');
    expect(query()).toBeInTheDocument();
    activate();
    await act(async () => entered());
    expect(gateway.setLauncherPage).toHaveBeenLastCalledWith('search');
    expect(query()).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(screen.getByRole('button', { name: '选择身份文件' })).toHaveFocus();
    expect(gateway.setLauncherPage).toHaveBeenLastCalledWith('remotes');
    await user.keyboard('{Escape}');
    expect(gateway.setLauncherPage).toHaveBeenLastCalledWith('search');
    expect(query()).toHaveFocus();
  });
  it('discards a late native file selection after a fresh launcher activation', async () => {
    const { replace, gateway, user, activate } = await setup();
    replace({
      ...remoteDirectory,
      backends: [],
      applications: [],
      windows: [],
      mappings: [],
    });
    await user.keyboard('{Enter}');
    let finish!: (path: string) => void;
    gateway.remotes.pickIdentity.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    await user.click(screen.getByRole('button', { name: '选择身份文件' }));
    activate();
    expect(query()).toHaveFocus();
    await act(async () => finish('C:/test/late.json'));
    expect(query()).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(
      screen.getByRole('button', { name: '选择身份文件' }),
    ).toBeInTheDocument();
    expect(screen.queryByText('late.json')).toBeNull();
    expect(gateway.remotes.connect).not.toHaveBeenCalled();
  });
  it('opens the first connection from search, preserves the form during composition, and returns focus on Escape', async () => {
    const { replace, user, dismiss, gateway } = await setup();
    replace({
      ...remoteDirectory,
      backends: [],
      applications: [],
      windows: [],
      mappings: [],
    });
    expect(query()).toHaveFocus();
    expect(
      screen.getByRole('button', { name: '添加远端' }),
    ).toBeInTheDocument();
    expect(screen.queryByRole('option')).toBeNull();
    await user.keyboard('{Enter}');
    expect(screen.getByRole('button', { name: '选择身份文件' })).toHaveFocus();
    const name = screen.getByRole('textbox', { name: '名称' });
    await user.click(name);
    expect(name).toHaveFocus();
    fireEvent.keyDown(name, { key: 'Escape', isComposing: true });
    expect(name).toHaveFocus();
    await user.keyboard('{Escape}');
    expect(query()).toHaveFocus();
    expect(gateway.remotes.save).not.toHaveBeenCalled();
    expect(dismiss).not.toHaveBeenCalled();
  });
  it('saves the selected credential path and connects the returned profile once', async () => {
    const { replace, gateway, user } = await setup();
    replace({
      ...remoteDirectory,
      backends: [],
      applications: [],
      windows: [],
      mappings: [],
    });
    await user.click(screen.getByRole('button', { name: '添加远端' }));
    await user.type(screen.getByLabelText('名称'), '工作站');
    await user.type(screen.getByLabelText('连接地址'), '192.0.2.4:24946');
    const identity = screen.getByRole('button', { name: '选择身份文件' });
    await user.click(screen.getByRole('button', { name: '保存并连接' }));
    expect(identity).toHaveFocus();
    expect(gateway.remotes.save).not.toHaveBeenCalled();
    gateway.remotes.pickIdentity
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce('C:/test/workstation.json');
    await user.click(identity);
    expect(identity).toHaveFocus();
    await user.click(identity);
    expect(identity).toHaveTextContent('workstation.json');
    expect(screen.getByLabelText('启动时自动连接')).toBeChecked();
    await user.click(screen.getByRole('button', { name: '保存并连接' }));
    expect(gateway.remotes.save).toHaveBeenCalledExactlyOnceWith({
      name: '工作站',
      address: '192.0.2.4:24946',
      identityPath: 'C:/test/workstation.json',
      autoConnect: true,
      appearance: {
        color: 'cobalt',
        icon: 'anyremote',
      },
    });
    expect(gateway.remotes.connect).toHaveBeenCalledExactlyOnceWith(
      'new-remote',
    );
    expect(query()).toHaveFocus();
  });
  it('keeps an existing target connected on edits and warns before removing live mappings', async () => {
    const { replace, gateway, user } = await setup();
    const profile: RemoteProfile = {
      id: 'remote-1',
      name: '工作站',
      address: '192.0.2.4:24946',
      identityPath: 'C:/test/workstation.json',
      autoConnect: true,
      allowMicrophone: true,
    };
    gateway.remotes.list.mockResolvedValue([profile]);
    replace(remoteDirectory);
    await user.click(screen.getByRole('button', { name: '设置' }));
    await user.click(
      await screen.findByRole('button', { name: '编辑 工作站' }),
    );
    expect(screen.getByLabelText('连接地址')).toBeDisabled();
    expect(screen.getByRole('button', { name: '更换身份文件' })).toBeDisabled();
    await user.click(screen.getByLabelText('启动时自动连接'));
    await user.click(screen.getByRole('button', { name: '保存' }));
    expect(gateway.remotes.save).toHaveBeenCalledExactlyOnceWith({
      id: profile.id,
      name: profile.name,
      address: profile.address,
      identityPath: profile.identityPath,
      autoConnect: false,
      appearance: {
        color: 'cobalt',
        icon: 'anyremote',
      },
    });
    expect(gateway.remotes.connect).not.toHaveBeenCalled();
    expect(gateway.remotes.disconnect).not.toHaveBeenCalled();
    const edit = await screen.findByRole('button', { name: '编辑 工作站' });
    expect(edit).toHaveFocus();
    await user.click(edit);
    await user.type(screen.getByLabelText('名称'), '草稿');
    await user.click(screen.getByRole('button', { name: '删除远端' }));
    expect(screen.getByText(/连接和窗口映射将关闭/)).toBeInTheDocument();
    await user.keyboard('{Enter}');
    expect(gateway.remotes.remove).not.toHaveBeenCalled();
    expect(screen.getByLabelText('名称')).toHaveValue('工作站草稿');
    await user.click(screen.getByRole('button', { name: '删除远端' }));
    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(gateway.remotes.remove).toHaveBeenCalledExactlyOnceWith('remote-1');
  });
  it('selects among multiple offline remotes with arrow keys and connects the chosen one on Enter', async () => {
    const { replace, user, gateway } = await setup();
    const [one] = backend({ status: 'offline', name: '工作站' });
    replace({
      ...remoteDirectory,
      windows: [],
      applications: [],
      mappings: [],
      backends: [one!, { ...one!, id: 'session-only', name: '临时远端' }],
    });
    expect(groupMenu('工作站')).toBeVisible();
    expect(groupMenu('临时远端')).toBeVisible();
    expect(screen.queryByRole('option')).toBeNull();
    expect(
      screen.getByRole('button', { name: '连接 工作站' }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole('button', { name: '连接 临时远端' }),
    ).toBeInTheDocument();
    await user.keyboard('{ArrowDown}{Enter}');
    expect(gateway.remotes.connect).toHaveBeenCalledExactlyOnceWith(
      'session-only',
    );
    expect(query()).toHaveFocus();
  });

  it('offers inline Connect on offline group headers and Disconnect inside the online remote menu', async () => {
    const { replace, user, gateway } = await setup();
    const [online] = backend({ status: 'online', name: '工作站' });
    const [offline] = backend({
      id: 'remote-2',
      status: 'offline',
      name: '书房',
    });
    replace({
      ...remoteDirectory,
      backends: [online!, offline!],
    });
    await user.click(screen.getByRole('button', { name: '连接 书房' }));
    expect(gateway.remotes.connect).toHaveBeenCalledExactlyOnceWith('remote-2');

    await user.click(groupMenu('工作站'));
    await user.click(screen.getByRole('button', { name: '断开' }));
    expect(gateway.remotes.disconnect).toHaveBeenCalledExactlyOnceWith(
      'remote-1',
    );
  });
  it('uses the selected source for duplicate titles even when the other host is offline or has a display', async () => {
    const { replace, user, gateway } = await setup();
    const first = remoteDirectory.backends[0]!;
    const second = {
      ...first,
      id: 'other',
      name: '书房',
      commands: {
        launchers: [
          { token: 'r2-launch-11-21-Code.Stable_2', label: '记事本' },
        ],
        closeApps: {},
        returnControl: 'return-b',
      },
    };
    const base = {
      ...remoteDirectory,
      backends: [
        {
          ...first,
          name: '工作站',
          commands: {
            ...first.commands,
            launchers: [{ token: 'start-a', label: '记事本' }],
          },
        },
        second,
      ],
      displays: [
        {
          id: 'd-a',
          backendId: first.id,
          name: '主屏幕',
          width: 1920,
          height: 1080,
          primary: true,
          mapped: false,
        },
      ],
    };
    replace(base);
    expect(
      within(screen.getByRole('listbox', { name: '工作站' })).getByRole(
        'option',
        { name: /记事本，启动远端应用/ },
      ),
    ).toBeInTheDocument();
    const b = within(screen.getByRole('listbox', { name: '书房' })).getByRole(
      'option',
      { name: /记事本，启动远端应用/ },
    );
    await user.click(b);
    expect(gateway.runRemoteCommand).toHaveBeenCalledExactlyOnceWith(
      'r2-launch-11-21-Code.Stable_2',
    );
    replace({ ...base, backends: [{ ...first, status: 'offline' }, second] });
    await user.type(query(), '书房');
    await user.keyboard('{Enter}');
    expect(gateway.runRemoteCommand).toHaveBeenLastCalledWith(
      'r2-launch-11-21-Code.Stable_2',
    );
    expect(gateway.remotes.connect).not.toHaveBeenCalled();
  });
  it('keeps confirmed row artwork when another remote window opens or closes', async () => {
    vi.stubGlobal('IntersectionObserver', VisibleRowObserver);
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
  it('shares a running window icon with its launch entry and falls back to that entry when the source clears it', async () => {
    vi.stubGlobal('IntersectionObserver', VisibleRowObserver);
    try {
      const { gateway, replace } = await setup();
      const windowId = remoteDirectory.windows[0]!.id;
      const launch = 'r1-launch-1-3-text';
      const idle = 'r1-launch-1-3-idle';
      let windowImage: string | undefined = '/live.png';
      let invalidate!: (id: string, kind: AssetKind) => void;
      const read = vi.fn(
        async (id: string, kind: AssetKind): Promise<Artwork> => {
          const url =
            id === windowId
              ? windowImage
              : id === launch
                ? '/text.png'
                : '/idle.png';
          return kind === 'Icon' && url
            ? { kind: 'image', value: { width: 32, height: 32, url } }
            : { kind: 'unavailable' };
        },
      );
      Object.assign(gateway, {
        windowAssets: {
          read,
          subscribe: async (listener: typeof invalidate) => {
            invalidate = listener;
            return () => {};
          },
        },
      });
      replace({
        ...remoteDirectory,
        backends: backend({
          commands: {
            launchers: [
              { token: launch, label: '文字编辑器' },
              { token: idle, label: '未启动的应用' },
            ],
            launchScope: 'scope-1',
            launcherWindows: { [launch]: windowId },
            closeApps: {},
            returnControl: null,
          },
        }),
      });
      const image = (name: RegExp) =>
        screen.getByRole('option', { name }).querySelector('img');
      await waitFor(() => {
        expect(image(/会议记录/)).toHaveAttribute('src', '/live.png');
        expect(image(/文字编辑器/)).toHaveAttribute('src', '/live.png');
        expect(image(/未启动的应用/)).toHaveAttribute('src', '/idle.png');
      });
      expect(read).not.toHaveBeenCalledWith(launch, 'Icon');
      windowImage = undefined;
      act(() => invalidate(windowId, 'Icon'));
      await waitFor(() =>
        expect(image(/文字编辑器/)).toHaveAttribute('src', '/text.png'),
      );
      expect(image(/会议记录/)).toBeNull();
      expect(image(/未启动的应用/)).toHaveAttribute('src', '/idle.png');
    } finally {
      vi.unstubAllGlobals();
    }
  });
  it('uses host-scoped commands for launch and normal APP close without surfacing return control', async () => {
    const { gateway, replace, user } = await setup();
    const commands = {
      launchers: [{ token: 'launch-1-3-notes', label: '远端记事本' }],
      closeApps: { 'app-1-2': 'close-1-3-2' },
      returnControl: 'return-1-3-4',
    };
    replace({
      ...remoteDirectory,
      backends: backend({ commands }),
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
    await user.click(groupMenu());
    expect(
      screen.queryByRole('button', { name: /交还|Return control/ }),
    ).not.toBeInTheDocument();
  });
  it('keeps detach and APP close distinct without surfacing return control', async () => {
    const { user, replace, gateway } = await setup();
    replace({
      ...remoteDirectory,
      backends: backend({
        commands: {
          launchers: [],
          closeApps: { 'app-1-2': 'close-app' },
          returnControl: 'return-session',
        },
      }),
    });
    const detach = vi
      .spyOn(gateway, 'closeWindow')
      .mockResolvedValue(undefined);
    for (const label of ['取消映射', '请求关闭远端应用']) {
      await user.keyboard('{Control>}k{/Control}');
      expect(
        screen.queryByRole('button', { name: /交还|Return control/ }),
      ).not.toBeInTheDocument();
      await user.click(screen.getByRole('button', { name: label }));
    }
    expect(detach).toHaveBeenCalledExactlyOnceWith(
      remoteDirectory.windows[0]!.id,
    );
    expect(gateway.runRemoteCommand.mock.calls).toEqual([['close-app']]);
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
    replace({ ...remoteDirectory, backends: backend({ microphone }) });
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
      backends: backend({ microphone: { ...microphone, enabled: true } }),
    });
    await user.click(screen.getByRole('button', { name: '关闭本机麦克风' }));
    expect(setMic).toHaveBeenLastCalledWith('m-1-3-9', false);
    await act(async () => finish());
    replace({
      ...remoteDirectory,
      backends: backend({ microphone: { ...microphone, targetId: 'other' } }),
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
      backends: backend({
        exchange: {
          targetId: remoteDirectory.windows[0]!.id,
          token: 'x-1-3-8',
        },
      }),
    });
    await user.click(screen.getByRole('button', { name: '取回远端剪贴板' }));
    const operation = start.mock.calls[0]![1];
    expect(start).toHaveBeenCalledWith('x-1-3-8', operation, 'pullClipboard');
    await user.click(screen.getByRole('button', { name: '取消传输' }));
    expect(cancel).toHaveBeenCalledWith('x-1-3-8', operation);
    await waitFor(() =>
      expect(screen.queryByRole('button', { name: '取消传输' })).toBeNull(),
    );
    expect(
      screen.getByRole('button', { name: '发送文件夹到远端剪贴板…' }),
    ).toBeTruthy();
  });

  it('opens the selected remote display and closes the same view from its actions', async () => {
    const { user, replace, gateway, dismiss } = await setup();
    const select = vi.spyOn(gateway as ClientGateway, 'selectDisplay');
    const focus = vi.fn(async () => {});
    let present!: () => void;
    select
      .mockReturnValueOnce(
        new Promise((resolve) => {
          present = () => resolve({ focus });
        }),
      )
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
    await user.type(query(), '会议');
    expect(screen.queryByRole('option', { name: /Studio/ })).toBeNull();
    // Single unmapped desktop opens directly from the remote header quick action
    // and is not duplicated inside RemoteMenu.
    await user.click(groupMenu());
    expect(
      within(
        screen.getByRole('dialog', { name: 'Windows Remote' }),
      ).queryByRole('button', { name: '打开桌面' }),
    ).toBeNull();
    await user.click(
      screen.getByRole('button', { name: '打开 Windows Remote 的完整桌面' }),
    );
    expect(select).toHaveBeenCalledWith(display.id, true);
    expect(
      screen.getByRole('button', { name: '打开 Windows Remote 的完整桌面' }),
    ).toBeDisabled();
    expect(dismiss).not.toHaveBeenCalled();
    expect(focus).not.toHaveBeenCalled();
    expect(query()).toHaveValue('会议');
    await act(async () => present());
    expect(focus).toHaveBeenCalledOnce();
    replace({ ...remoteDirectory, displays: [{ ...display, mapped: true }] });
    await user.click(screen.getByRole('button', { name: '桌面操作' }));
    await user.click(screen.getByRole('button', { name: '退出桌面' }));
    expect(select).toHaveBeenLastCalledWith(display.id, false);
    expect(dismiss).not.toHaveBeenCalled();
    expect(screen.queryByRole('dialog', { name: '窗口操作' })).toBeNull();
    expect(
      screen.getByRole('dialog', { name: 'Windows Remote' }),
    ).toBeVisible();

    // Direct 1-click Exit Desktop button in Remote Menu also unmaps without opening submenu.
    await user.click(screen.getByRole('button', { name: '退出桌面' }));
    expect(select).toHaveBeenLastCalledWith(display.id, false);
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
      within(panel).getByRole('button', { name: '取消映射' }),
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
    expect(groupMenu()).toBeVisible();
    expect(screen.getByText('离线')).toHaveAttribute(
      'title',
      '与远端的连接已断开。',
    );
    expect(screen.getByRole('button', { name: /^连接$/ })).toBeEnabled();
    expect(query()).toHaveFocus();
    await user.keyboard('{Enter}');
    expect(gateway.remotes.connect).toHaveBeenCalledExactlyOnceWith('remote-1');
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
    expect(screen.queryByRole('region', { name: '窗口预览' })).toBeNull();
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
    const scroller = screen.getByRole('listbox').closest('.launcher-main')!;
    scroller.scrollTop = 70;
    await user.keyboard('{Control>}k{/Control}');
    const panel = screen.getByRole('dialog', { name: '窗口操作' });
    expect(within(panel).queryByRole('combobox')).not.toBeInTheDocument();
    expect(
      within(panel).getByRole('button', { name: '取消映射' }),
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
    await user.click(screen.getByRole('option', { selected: true }));
    await waitFor(() => expect(error).toHaveBeenCalledOnce());
    expect(dismiss).not.toHaveBeenCalled();
    expect(query()).toHaveValue('terminal');
    expect(query()).toHaveFocus();
    expect(
      within(preview()).getByAltText('AnyRemote workspace的缩略图'),
    ).toBeInTheDocument();
    await user.keyboard('{Enter}');
    await waitFor(() => expect(dismiss).toHaveBeenCalledOnce());
    expect(opening).toHaveBeenCalledTimes(2);
  });

  it('focuses an existing rendered mapping directly from the search result', async () => {
    const { user, gateway, dismiss } = await setup(['code-main']);
    const focus = vi.fn(async () => {});
    vi.spyOn(gateway as ClientGateway, 'openWindow').mockResolvedValue({
      focus,
    });
    await user.click(screen.getByRole('option', { name: /已映射/ }));
    expect(focus).toHaveBeenCalledOnce();
    expect(dismiss).not.toHaveBeenCalled();
  });

  it.each(['selection', 'search', 'blur', 'activation'] as const)(
    'leaves focus with the user when %s changes before presentation',
    async (change) => {
      const { gateway, user, activate, dismiss } = await setup();
      const focus = vi.fn(async () => {});
      let present!: () => void;
      vi.spyOn(gateway as ClientGateway, 'openWindow').mockReturnValueOnce(
        new Promise((resolve) => {
          present = () => resolve({ focus });
        }),
      );
      const original = screen.getByRole('option', { selected: true });
      await user.keyboard('{Enter}');
      expect(screen.getByRole('button', { name: '正在映射…' })).toBeDisabled();
      if (change === 'selection') {
        await user.keyboard('{ArrowDown}');
        expect(original).toHaveAttribute('aria-selected', 'false');
      } else if (change === 'search') await user.type(query(), 'terminal');
      else if (change === 'blur') fireEvent(window, new Event('blur'));
      else activate();
      await act(async () => present());
      expect(focus).not.toHaveBeenCalled();
      expect(dismiss).not.toHaveBeenCalled();
    },
  );

  it('keeps pending focus handoff when the pointer passively hovers another row', async () => {
    const { gateway, user } = await setup();
    const focus = vi.fn(async () => {});
    let present!: () => void;
    vi.spyOn(gateway as ClientGateway, 'openWindow').mockReturnValueOnce(
      new Promise((resolve) => {
        present = () => resolve({ focus });
      }),
    );
    const [first, second] = screen.getAllByRole('option');
    expect(first).toBeDefined();
    expect(second).toBeDefined();
    await user.click(first!);
    fireEvent.pointerMove(second!, {
      pointerType: 'mouse',
      clientX: 48,
      clientY: 120,
    });
    await act(async () => present());
    expect(focus).toHaveBeenCalledOnce();
  });

  it('discards a failure after the user moves to another result', async () => {
    const { gateway, user, error } = await setup();
    let fail!: (error: Error) => void;
    vi.spyOn(gateway, 'openWindow').mockReturnValueOnce(
      new Promise<void>((_, reject) => {
        fail = reject;
      }),
    );
    await user.keyboard('{Enter}{ArrowDown}');
    await act(async () => fail(new Error('远端窗口已关闭')));
    expect(error).not.toHaveBeenCalled();
  });

  it('keeps the mapping target locked while keyboard navigation stays within actions', async () => {
    const { user, gateway, dismiss } = await setup([
      'music-main',
      'music-main-2',
    ]);
    await user.type(query(), '媒体播放器');
    await user.keyboard('{Control>}k{/Control}');
    const close = screen.getByRole('button', { name: '取消映射' });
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

  it('keeps the left list interactive for scrolling and switching selection while actions or remote menu are open', async () => {
    const { user, gateway, execute } = await setup([
      'music-main',
      'music-main-2',
    ]);
    await user.type(query(), '媒体播放器');
    await user.keyboard('{Control>}k{/Control}');

    const mainList = document.querySelector('.launcher-main');
    const searchbar = document.querySelector('.launcher-searchbar');
    expect(mainList).not.toHaveAttribute('inert');
    expect(searchbar).not.toHaveAttribute('inert');

    const options = screen.getAllByRole('option');
    expect(options.length).toBeGreaterThanOrEqual(2);
    const firstOption = options[0]!;
    const secondOption =
      options.find(
        (option, index) => index > 0 && option.textContent?.includes('已映射'),
      ) ?? options[1]!;
    const secondTitle =
      secondOption.querySelector('.launcher-title')?.textContent ?? '';
    expect(secondTitle).not.toBe('');

    // Hovering across another row while actions are open must not hijack the locked action target.
    fireEvent.pointerMove(secondOption, {
      pointerType: 'mouse',
      clientX: 40,
      clientY: 120,
    });
    expect(
      screen.getByRole('dialog', { name: '窗口操作' }),
    ).toBeInTheDocument();
    expect(secondOption).toHaveAttribute('aria-selected', 'false');

    // Right-clicking another mapped window switches actions directly to it.
    fireEvent.contextMenu(secondOption);
    expect(
      within(screen.getByRole('dialog', { name: '窗口操作' })).getByText(
        secondTitle,
      ),
    ).toBeInTheDocument();

    // Left-clicking the first window closes actions and switches selection without launching.
    await user.click(firstOption);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(firstOption).toHaveAttribute('aria-selected', 'true');
    expect(query()).toHaveFocus();
    expect(execute).not.toHaveBeenCalled();

    // Re-open actions and focus the search input to dismiss actions and type directly.
    await user.keyboard('{Control>}k{/Control}');
    expect(
      screen.getByRole('dialog', { name: '窗口操作' }),
    ).toBeInTheDocument();
    await user.click(query());
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    // Open remote menu, verify the left list stays non-inert, and click a window to switch back.
    const menuTrigger = screen.getByRole('button', { name: /的远端菜单$/ });
    await user.click(menuTrigger);
    expect(screen.getByRole('dialog')).toBeInTheDocument();
    expect(mainList).not.toHaveAttribute('inert');

    // Clicking the same remote menu button toggles it closed.
    await user.click(menuTrigger);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    // Re-open remote menu and select a window row; focus must stay on search, not jump back to trigger.
    await user.click(menuTrigger);
    await user.click(secondOption);
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(secondOption).toHaveAttribute('aria-selected', 'true');
    expect(query()).toHaveFocus();
    expect((await gateway.snapshot()).mappings).toHaveLength(2);
  });

  it('closes a mapping and returns to preview without dismissing the launcher', async () => {
    const { user, gateway, dismiss } = await setup();
    await act(async () => gateway.openWindow('code-main'));
    await user.keyboard('{Control>}k{/Control}');
    await user.click(screen.getByRole('button', { name: '取消映射' }));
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
    expect(screen.queryByRole('region', { name: '窗口预览' })).toBeNull();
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
    expect(screen.getByRole('button', { name: '取消映射' })).toHaveFocus();
    activate();
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    expect(query()).toHaveValue('');
    expect(query()).toHaveFocus();
    expect(
      within(preview()).getByAltText('Workspace notes.txt的缩略图'),
    ).toBeInTheDocument();
  });
});

describe('online pairing and unified local server panel', () => {
  it('supports one-time pairing links/codes and auto-fills single-file pairing bundles', async () => {
    const { replace, gateway, user } = await setup();
    const pair = vi.fn(
      async (draft: PairRemoteDraft): Promise<RemoteProfile> => ({
        id: 'paired-1',
        name: draft.name ?? '客厅主机',
        address: '192.168.1.25:24946',
        identityPath: 'C:/managed/paired-1.json',
        autoConnect: draft.autoConnect,
        allowMicrophone: true,
      }),
    );
    const inspectIdentity = vi.fn(
      async (path: string): Promise<InspectedCredential> => ({
        path,
        isBundle: true,
        suggestedName: '工作室渲染机',
        suggestedAddress: '10.0.0.8:24946',
      }),
    );
    Object.assign(gateway.remotes, { pair, inspectIdentity });
    replace({
      ...remoteDirectory,
      backends: [],
      applications: [],
      windows: [],
      mappings: [],
    });

    await user.click(screen.getByRole('button', { name: '添加远端' }));
    expect(
      screen.getByRole('tab', { name: '配对码连接', selected: true }),
    ).toBeInTheDocument();

    const uri =
      'anyremote://pair?addr=192.168.1.25:24946&fp=abcd1234&code=wxyz-2345-6789&name=%E5%AE%A2%E5%8E%85%E4%B8%BB%E6%9C%BA';
    const addrField = screen.getByLabelText('地址或链接');
    fireEvent.change(addrField, { target: { value: uri } });
    expect(screen.getByLabelText('一次性配对码')).toHaveValue('WXYZ-2345-6789');
    expect(screen.getByLabelText('名称')).toHaveValue('客厅主机');

    await user.click(screen.getByRole('button', { name: '配对并连接' }));
    expect(pair).toHaveBeenCalledExactlyOnceWith({
      name: '客厅主机',
      pairingInput: uri,
      pairingCode: 'WXYZ-2345-6789',
      autoConnect: true,
      appearance: {
        color: 'cobalt',
        icon: 'anyremote',
      },
    });
    expect(gateway.remotes.connect).toHaveBeenCalledExactlyOnceWith('paired-1');
    expect(query()).toHaveFocus();

    // Verify bundle auto-fill on the file import tab.
    await user.click(screen.getByRole('button', { name: '添加远端' }));
    await user.click(
      screen.getByRole('tab', { name: '导入配对包 / 身份文件' }),
    );
    gateway.remotes.pickIdentity.mockResolvedValueOnce(
      'C:/downloads/studio.anyremote.json',
    );
    await user.click(screen.getByRole('button', { name: '选择身份文件' }));
    await waitFor(() =>
      expect(screen.getByLabelText('名称')).toHaveValue('工作室渲染机'),
    );
    expect(screen.getByLabelText('连接地址')).toHaveValue('10.0.0.8:24946');
    await user.click(screen.getByRole('button', { name: '保存并连接' }));
    expect(gateway.remotes.save).toHaveBeenCalledExactlyOnceWith({
      name: '工作室渲染机',
      address: '10.0.0.8:24946',
      identityPath: 'C:/downloads/studio.anyremote.json',
      autoConnect: true,
      appearance: {
        color: 'cobalt',
        icon: 'anyremote',
      },
    });
  });

  it('manages local server modes, pairing codes, client revocation and exclusive re-arming', async () => {
    const { replace, gateway, user } = await setup();
    let openServerFromTray!: () => void;
    let serverState: LocalServerSnapshot = {
      config: {
        enabled: false,
        serverName: 'WORKSTATION',
        listenAddress: '0.0.0.0:24946',
        allowAppAudio: true,
        allowMicrophone: true,
        allowClipboardExchange: true,
        allowPasskey: true,
        exclusiveUser: 'alice',
        exclusiveDomain: '.',
      },
      defaultServerName: 'WORKSTATION',
      defaultListenAddress: '0.0.0.0:24946',
      sessionAccount: 'WORK-PC\\alice',
      status: 'stopped',
      statusDetail: '',
      autoStartUserLogin: false,
      serverFingerprint: '0123456789abcdef0123456789abcdef',
      candidateAddresses: [
        '100.69.178.77:24946',
        '172.24.112.1:24946',
        '192.168.31.10:24946',
      ],
      activeClientCount: 0,
      activePairing: null,
      authorizedClients: [
        {
          id: 'client-1',
          name: 'MacBook',
          fingerprint: 'fedcba9876543210fedcba9876543210',
          pairedAtMs: 1700000000000,
          online: true,
          remoteAddress: '192.168.1.60:55112',
        },
      ],
      exclusiveReadiness: {
        serviceInstalled: true,
        serviceRunning: true,
        credentialConfigured: true,
        rdsServiceAvailable: true,
        rdsAllowed: true,
        ready: true,
        hostBinaryFound: true,
        tipRegistered: true,
        serviceUpdateAvailable: false,
        serviceUpdateReasons: [],
        installedHostVersion: '0.1.0',
        installedHostBuild: 'abc1234',
        bundledAppVersion: '0.1.0',
      },
    };

    const localServer: LocalServerGateway = {
      snapshot: vi.fn(async () => serverState),
      saveConfig: vi.fn(async (draft: ServerConfigDraft) => {
        serverState = {
          ...serverState,
          config: { ...serverState.config, ...draft },
          status: draft.enabled ? 'running' : 'stopped',
          statusDetail: draft.enabled ? '当前桌面直连运行中' : '本机被控未开启',
        };
        return serverState;
      }),
      generatePairingCode: vi.fn(async () => {
        serverState = {
          ...serverState,
          activePairing: {
            code: 'ABCD-EFGH-JKLM',
            uri: 'anyremote://pair?addr=192.168.1.50:24946&fp=0123&code=ABCD-EFGH-JKLM&name=WORKSTATION',
            addresses: ['192.168.1.50:24946'],
            expiresAtMs: Date.now() + 300_000,
          },
        };
        return serverState;
      }),
      clearPairingCode: vi.fn(async () => {
        serverState = { ...serverState, activePairing: null };
        return serverState;
      }),
      exportPairingBundle: vi.fn(
        async () => 'C:/temp/WORKSTATION.anyremote.json',
      ),
      revokeClient: vi.fn(async (clientId: string) => {
        serverState = {
          ...serverState,
          authorizedClients: serverState.authorizedClients.filter(
            (c) => c.id !== clientId,
          ),
        };
        return serverState;
      }),
      disconnectClients: vi.fn(async () => serverState),
      controlSession: vi.fn(async () => {
        serverState = {
          ...serverState,
          status: 'running',
          statusDetail: '虚拟屏独占会话待命中',
        };
        return serverState;
      }),
      setupService: vi.fn(async (draft) => {
        serverState = {
          ...serverState,
          config: {
            ...serverState.config,
            enabled: draft.autoEnable ? true : serverState.config.enabled,
          },
          status:
            draft.autoEnable || serverState.config.enabled
              ? 'running'
              : 'stopped',
          exclusiveReadiness: {
            ...serverState.exclusiveReadiness,
            serviceInstalled: true,
            serviceRunning: true,
            credentialConfigured: true,
            ready: true,
          },
        };
        return serverState;
      }),
      resetService: vi.fn(async () => {
        serverState = {
          ...serverState,
          config: {
            ...serverState.config,
            enabled: false,
            exclusiveUser: null,
            exclusiveDomain: null,
          },
          status: 'stopped',
          statusDetail: '',
          exclusiveReadiness: {
            ...serverState.exclusiveReadiness,
            serviceInstalled: false,
            serviceRunning: false,
            credentialConfigured: false,
            ready: false,
          },
        };
        return serverState;
      }),
      subscribeOpen: vi.fn(async (listener: () => void) => {
        openServerFromTray = listener;
        return () => {};
      }),
    };

    Object.assign(gateway, { localServer });
    replace(remoteDirectory);
    await waitFor(() =>
      expect(localServer.subscribeOpen).toHaveBeenCalledOnce(),
    );

    // Open via tray callback and verify ordinary-window mode.
    act(() => openServerFromTray());
    expect(gateway.setLauncherPage).toHaveBeenLastCalledWith('remotes');
    expect(
      await screen.findByRole('button', { name: '开启被控' }),
    ).toBeInTheDocument();
    // Stopped state does not repeat redundant detail text below the status pill.
    expect(screen.queryByText('本机被控未开启')).not.toBeInTheDocument();
    expect(screen.queryByText(/自动重新进入独占待命/)).not.toBeInTheDocument();

    // Candidate endpoints render as individual copyable chips with host + port.
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, 'clipboard', {
      value: { writeText },
      configurable: true,
    });
    const addrChip = screen.getByRole('button', {
      name: '复制地址 100.69.178.77:24946',
    });
    expect(addrChip).toHaveTextContent('100.69.178.77:24946');
    expect(
      screen.getByRole('button', { name: '复制地址 192.168.31.10:24946' }),
    ).toHaveTextContent('192.168.31.10:24946');
    await user.click(addrChip);
    expect(writeText).toHaveBeenCalledExactlyOnceWith('100.69.178.77:24946');
    expect(addrChip).toHaveAttribute('data-copied', 'true');

    await user.click(screen.getByRole('button', { name: '开启被控' }));
    expect(localServer.saveConfig).toHaveBeenCalledWith(
      expect.objectContaining({ enabled: true }),
    );
    expect(
      await screen.findByRole('button', { name: '停止被控' }),
    ).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '生成配对码' }));
    expect(await screen.findByLabelText('当前配对码')).toHaveTextContent(
      'ABCD-EFGH-JKLM',
    );

    await user.click(screen.getByRole('button', { name: '吊销 MacBook' }));
    expect(localServer.revokeClient).toHaveBeenCalledExactlyOnceWith(
      'client-1',
    );
    await waitFor(() =>
      expect(screen.queryByText('MacBook')).not.toBeInTheDocument(),
    );

    // Simulate a session error and retry starting the exclusive session.
    serverState = {
      ...serverState,
      status: 'error',
      statusDetail: '会话启动异常',
    };
    await user.click(screen.getByRole('button', { name: '刷新被控状态' }));
    const retry = await screen.findByRole('button', {
      name: '重试启动',
    });
    await user.click(retry);
    expect(localServer.controlSession).toHaveBeenCalledExactlyOnceWith(
      'restart',
    );

    // When exclusiveReadiness.ready is true, the credential setup form is collapsed by default
    // and autostart is no longer duplicated in the Server tab.
    expect(screen.queryByLabelText('Windows 密码')).not.toBeInTheDocument();
    expect(
      screen.queryByText(/自动在后台启动 AnyRemote/),
    ).not.toBeInTheDocument();

    // Expand credential setup: current Windows account is shown read-only (no manual user/domain inputs or separate verify button).
    await user.click(
      screen.getByRole('button', { name: '修改凭据 / 更新服务' }),
    );
    expect(screen.getByText('WORK-PC\\alice')).toBeInTheDocument();
    expect(screen.queryByLabelText('Windows 账户')).not.toBeInTheDocument();
    expect(screen.queryByLabelText('域 / 主机')).not.toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: '验证凭据' }),
    ).not.toBeInTheDocument();

    // Reset service & credentials through two-step inline confirmation, then complete first-time one-click onboarding.
    await user.click(screen.getByRole('button', { name: '重置' }));
    await user.click(screen.getByRole('button', { name: '确认重置' }));
    expect(localServer.resetService).toHaveBeenCalledOnce();
    const enableBtn = await screen.findByRole('button', {
      name: '配置并开启被控',
    });
    await user.type(screen.getByLabelText('Windows 密码'), 'demo-secret');
    await user.click(enableBtn);
    expect(localServer.setupService).toHaveBeenLastCalledWith({
      password: 'demo-secret',
      enableRds: true,
      autoEnable: true,
    });
    expect(
      await screen.findByRole('button', { name: '停止被控' }),
    ).toBeInTheDocument();

    // Allow clearing both Device Name and Listen Address to fall back to defaults.
    const serverNameInput = screen.getByLabelText('本机名称');
    const listenAddressInput = screen.getByLabelText('监听地址');
    expect(serverNameInput).toHaveAttribute('placeholder', 'WORKSTATION');
    expect(listenAddressInput).toHaveAttribute('placeholder', '0.0.0.0:24946');
    await user.clear(serverNameInput);
    await user.clear(listenAddressInput);
    const saveEndpoint = screen.getByRole('button', { name: '保存' });
    await user.click(saveEndpoint);
    expect(localServer.saveConfig).toHaveBeenLastCalledWith(
      expect.objectContaining({
        serverName: '',
        listenAddress: '',
      }),
    );
    await waitFor(() =>
      expect(
        screen.queryByRole('button', { name: '保存' }),
      ).not.toBeInTheDocument(),
    );
    expect(serverNameInput).toHaveValue('');
    expect(listenAddressInput).toHaveValue('');

    // Switch tab to remote connections and Escape back to search.
    await user.click(screen.getByRole('tab', { name: '远端连接' }));
    expect(
      await screen.findByRole('button', { name: '添加远端' }),
    ).toBeInTheDocument();
    await user.keyboard('{Escape}');
    expect(gateway.setLauncherPage).toHaveBeenLastCalledWith('search');
    expect(query()).toHaveFocus();
  });

  it('tracks the highlighted remote accent color across selection and remote menus', async () => {
    const { user, replace } = await setup();
    const initial = await new BrowserGateway().snapshot();
    const appA = initial.applications[0]!;
    const winA = initial.windows[0]!;
    const appB = initial.applications[1]!;
    const winB = initial.windows[1]!;

    const baseBackend = initial.backends[0]!;
    const emptyCommands = {
      launchers: [],
      closeApps: {},
      returnControl: null,
    };

    replace({
      ...initial,
      mode: 'remote',
      backends: [
        {
          ...baseBackend,
          id: 'remote-a',
          name: 'Alpha',
          status: 'online',
          description: 'alpha',
          commands: emptyCommands,
          appearance: { color: 'emerald', colorHex: '#34B36B', icon: 'mark' },
        },
        {
          ...baseBackend,
          id: 'remote-b',
          name: 'Beta',
          status: 'online',
          description: 'beta',
          commands: emptyCommands,
          appearance: { color: 'rose', colorHex: '#E35969', icon: 'mark' },
        },
        {
          ...baseBackend,
          id: 'remote-c',
          name: 'Gamma',
          status: 'offline',
          description: 'gamma',
          commands: emptyCommands,
          appearance: { color: 'violet', colorHex: '#7454EC', icon: 'mark' },
        },
      ],
      applications: [
        { ...appA, id: 'app-a', backendId: 'remote-a' },
        { ...appB, id: 'app-b', backendId: 'remote-b' },
      ],
      windows: [
        { ...winA, id: 'win-a', applicationId: 'app-a' },
        { ...winB, id: 'win-b', applicationId: 'app-b' },
      ],
      displays: [],
    });

    const launcher = screen.getByRole('main', { name: 'AnyRemote 窗口启动器' });
    expect(launcher.style.getPropertyValue('--launcher-primary')).toBe(
      '#1F844B',
    );
    expect(launcher.style.getPropertyValue('--launcher-accent-dark')).toBe(
      '#52CC86',
    );

    await user.keyboard('{ArrowDown}');
    expect(launcher.style.getPropertyValue('--launcher-primary')).toBe(
      '#C53B4B',
    );
    expect(launcher.style.getPropertyValue('--launcher-accent-dark')).toBe(
      '#F47B89',
    );

    await user.click(screen.getByRole('button', { name: 'Gamma的远端菜单' }));
    expect(launcher.style.getPropertyValue('--launcher-primary')).toBe(
      '#6345DC',
    );
    expect(launcher.style.getPropertyValue('--launcher-accent-dark')).toBe(
      '#9680FF',
    );
  });

  it('pins the primary action button to the far right even when window actions are shown', async () => {
    const { replace } = await setup();
    replace(remoteDirectory);

    const actionsBtn = screen.getByRole('button', { name: /^操作/ });
    const primaryBtn = screen.getByRole('button', { name: /^聚焦窗口/ });
    expect(
      actionsBtn.compareDocumentPosition(primaryBtn) &
        Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it('opens unified settings via Ctrl+, and switches UI language and global shortcut live', async () => {
    localStorage.clear();
    let currentSettings: AppSettings = {
      language: 'system',
      effectiveLanguage: 'zh-CN',
      autostart: false,
      launcherShortcut: 'Win+R',
      microphoneDeviceId: null,
      buildId: 'test-build',
    };
    const settingsGateway: AppSettingsGateway = {
      get: vi.fn(async () => currentSettings),
      update: vi.fn(
        async (draft: {
          language?: LanguagePreference;
          autostart?: boolean;
          launcherShortcut?: string;
        }) => {
          const nextLang = draft.language ?? currentSettings.language;
          currentSettings = {
            ...currentSettings,
            language: nextLang,
            effectiveLanguage: nextLang === 'en' ? 'en' : 'zh-CN',
            autostart:
              typeof draft.autostart === 'boolean'
                ? draft.autostart
                : currentSettings.autostart,
            launcherShortcut:
              draft.launcherShortcut !== undefined
                ? draft.launcherShortcut.trim() || null
                : currentSettings.launcherShortcut,
          };
          return currentSettings;
        },
      ),
    };
    try {
      const { replace, user } = await setup(
        [],
        undefined,
        undefined,
        settingsGateway,
      );
      replace(remoteDirectory);

      await user.keyboard('{Control>},{/Control}');
      expect(
        await screen.findByRole('tab', { name: '远端连接', selected: true }),
      ).toBeInTheDocument();

      await user.click(screen.getByRole('tab', { name: '通用' }));
      const langTrigger = await screen.findByRole('combobox', {
        name: '显示语言',
      });
      expect(langTrigger).toHaveTextContent('跟随系统');
      expect(langTrigger).toHaveTextContent('简体中文');

      // Opening the language menu and pressing Escape closes only the dropdown, not Settings.
      await user.click(langTrigger);
      expect(
        screen.getByRole('option', { name: /跟随系统/, selected: true }),
      ).toBeInTheDocument();
      await user.keyboard('{Escape}');
      expect(screen.queryByRole('listbox')).not.toBeInTheDocument();
      expect(
        screen.getByRole('tab', { name: '通用', selected: true }),
      ).toBeInTheDocument();

      // Customize global launcher shortcut via recorder: invalid key stays in recording,
      // Escape cancels without closing Settings, valid Alt+Space saves, Disable clears, Reset restores Win+R.
      const recorder = screen.getByRole('button', {
        name: '修改唤起窗口启动器快捷键',
      });
      await user.click(recorder);
      expect(recorder).toHaveAttribute('aria-pressed', 'true');
      await user.keyboard('a');
      expect(
        screen.getByText('快捷键需包含 Win、Ctrl 或 Alt 修饰键。'),
      ).toBeInTheDocument();
      await user.keyboard('{Escape}');
      expect(recorder).toHaveAttribute('aria-pressed', 'false');
      expect(
        screen.getByRole('tab', { name: '通用', selected: true }),
      ).toBeInTheDocument();

      await user.click(recorder);
      await user.keyboard('{Alt>} {/Alt}');
      await waitFor(() =>
        expect(settingsGateway.update).toHaveBeenCalledWith({
          launcherShortcut: 'Alt+Space',
        }),
      );
      expect(recorder).toHaveTextContent('AltSpace');

      await user.click(screen.getByRole('button', { name: '禁用' }));
      await waitFor(() =>
        expect(settingsGateway.update).toHaveBeenCalledWith({
          launcherShortcut: '',
        }),
      );
      expect(recorder).toHaveTextContent('已禁用');

      await user.click(screen.getByRole('button', { name: '恢复默认' }));
      await waitFor(() =>
        expect(settingsGateway.update).toHaveBeenCalledWith({
          launcherShortcut: 'Win+R',
        }),
      );
      expect(recorder).toHaveTextContent('WinR');

      await user.click(screen.getByRole('combobox', { name: '显示语言' }));
      await user.click(screen.getByRole('option', { name: 'English' }));
      await waitFor(() =>
        expect(screen.getByRole('tab', { name: 'General' })).toHaveAttribute(
          'aria-selected',
          'true',
        ),
      );
      expect(document.documentElement.lang).toBe('en');
      expect(settingsGateway.update).toHaveBeenCalledWith({ language: 'en' });

      await user.keyboard('{Escape}');
      expect(
        screen.getByRole('button', { name: 'Settings' }),
      ).toBeInTheDocument();
      expect(
        screen.getByRole('button', { name: /^Focus Window/ }),
      ).toBeVisible();
    } finally {
      localStorage.clear();
      document.documentElement.lang = 'zh-CN';
    }
  });

  it('surfaces local host service update banner and remote version compatibility hints', async () => {
    const { replace, gateway, user } = await setup();
    let serverState: LocalServerSnapshot = {
      config: {
        enabled: true,
        serverName: 'WORK-PC',
        listenAddress: '0.0.0.0:24946',
        allowAppAudio: true,
        allowMicrophone: true,
        allowClipboardExchange: true,
        allowPasskey: true,
        exclusiveUser: 'alice',
        exclusiveDomain: 'WORK-PC',
      },
      status: 'running',
      statusDetail: '',
      autoStartUserLogin: true,
      serverFingerprint: '0123456789abcdef0123456789abcdef',
      candidateAddresses: ['192.168.1.50:24946'],
      activeClientCount: 0,
      activePairing: null,
      authorizedClients: [],
      exclusiveReadiness: {
        serviceInstalled: true,
        serviceRunning: true,
        credentialConfigured: true,
        rdsServiceAvailable: true,
        rdsAllowed: true,
        ready: true,
        hostBinaryFound: true,
        tipRegistered: false,
        serviceUpdateAvailable: true,
        serviceUpdateReasons: ['binaries', 'config', 'textService'],
        installedHostVersion: '0.1.0',
        installedHostBuild: 'old1234',
        bundledAppVersion: '0.1.0',
      },
    };
    const localServer: LocalServerGateway = {
      snapshot: vi.fn(async () => serverState),
      saveConfig: vi.fn(async () => serverState),
      generatePairingCode: vi.fn(async () => serverState),
      clearPairingCode: vi.fn(async () => serverState),
      exportPairingBundle: vi.fn(async () => null),
      revokeClient: vi.fn(async () => serverState),
      disconnectClients: vi.fn(async () => serverState),
      controlSession: vi.fn(async () => serverState),
      setupService: vi.fn(async () => {
        serverState = {
          ...serverState,
          exclusiveReadiness: {
            ...serverState.exclusiveReadiness,
            tipRegistered: true,
            serviceUpdateAvailable: false,
            serviceUpdateReasons: [],
          },
        };
        return serverState;
      }),
    };
    Object.assign(gateway, { localServer });

    replace({
      ...remoteDirectory,
      backends: [
        {
          ...remoteDirectory.backends[0]!,
          compatibility: {
            state: 'hostOlder',
            hostVersion: '0.1.0',
            clientVersion: '0.2.0',
            hostBuild: 'old1234',
            protocolVersion: 4,
          },
        },
      ],
    });

    await waitFor(() =>
      expect(screen.getByRole('button', { name: '设置' })).toHaveAttribute(
        'title',
        expect.stringContaining('本机被控服务有可用更新'),
      ),
    );

    await user.click(
      screen.getByRole('button', { name: 'Windows Remote的远端菜单' }),
    );
    expect(
      screen.getByText(/宿主机版本较旧（0\.1\.0 < 客户端 0\.2\.0）/),
    ).toBeInTheDocument();
    await user.keyboard('{Escape}');

    await user.click(screen.getByRole('button', { name: '设置' }));
    await user.click(await screen.findByRole('tab', { name: '本机被控' }));
    expect(await screen.findByText('本机被控服务需要更新')).toBeInTheDocument();
    expect(
      screen.getByText(/新版本服务程序、服务配置迁移、远端输入法组件/),
    ).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '立即更新服务' }));
    expect(localServer.setupService).toHaveBeenCalledWith(
      expect.objectContaining({ enableRds: true }),
    );
    await waitFor(() =>
      expect(screen.queryByText('本机被控服务需要更新')).toBeNull(),
    );

    await user.click(screen.getByRole('button', { name: '返回搜索' }));
    const settingsAfterUpdate = await screen.findByRole('button', {
      name: '设置',
    });
    expect(settingsAfterUpdate.querySelector('.settings-badge-dot')).toBeNull();
    expect(settingsAfterUpdate).not.toHaveAttribute(
      'title',
      expect.stringContaining('本机被控服务有可用更新'),
    );
  });

  it('refreshes the settings update badge when the launcher regains focus or is reactivated', async () => {
    const { replace, gateway, activate } = await setup();
    let serverState: LocalServerSnapshot = {
      config: {
        enabled: true,
        serverName: 'WORK-PC',
        listenAddress: '0.0.0.0:24946',
        allowAppAudio: true,
        allowMicrophone: true,
        allowClipboardExchange: true,
        allowPasskey: true,
        exclusiveUser: 'alice',
        exclusiveDomain: 'WORK-PC',
      },
      status: 'running',
      statusDetail: '',
      autoStartUserLogin: true,
      serverFingerprint: '0123456789abcdef0123456789abcdef',
      candidateAddresses: ['192.168.1.50:24946'],
      activeClientCount: 0,
      activePairing: null,
      authorizedClients: [],
      exclusiveReadiness: {
        serviceInstalled: true,
        serviceRunning: true,
        credentialConfigured: true,
        rdsServiceAvailable: true,
        rdsAllowed: true,
        ready: true,
        hostBinaryFound: true,
        tipRegistered: true,
        serviceUpdateAvailable: false,
        serviceUpdateReasons: [],
        installedHostVersion: '0.1.0',
        installedHostBuild: 'abc1234',
        bundledAppVersion: '0.1.0',
      },
    };
    const localServer: LocalServerGateway = {
      snapshot: vi.fn(async () => serverState),
      saveConfig: vi.fn(async () => serverState),
      generatePairingCode: vi.fn(async () => serverState),
      clearPairingCode: vi.fn(async () => serverState),
      exportPairingBundle: vi.fn(async () => null),
      revokeClient: vi.fn(async () => serverState),
      disconnectClients: vi.fn(async () => serverState),
      controlSession: vi.fn(async () => serverState),
      setupService: vi.fn(async () => serverState),
    };
    Object.assign(gateway, { localServer });
    replace(remoteDirectory);

    const settingsButton = await screen.findByRole('button', { name: '设置' });
    await waitFor(() => expect(localServer.snapshot).toHaveBeenCalledTimes(1));
    expect(settingsButton.querySelector('.settings-badge-dot')).toBeNull();

    serverState = {
      ...serverState,
      exclusiveReadiness: {
        ...serverState.exclusiveReadiness,
        serviceUpdateAvailable: true,
        serviceUpdateReasons: ['binaries'],
      },
    };
    act(() => {
      window.dispatchEvent(new Event('focus'));
    });

    await waitFor(() =>
      expect(
        settingsButton.querySelector('.settings-badge-dot'),
      ).not.toBeNull(),
    );

    serverState = {
      ...serverState,
      exclusiveReadiness: {
        ...serverState.exclusiveReadiness,
        serviceUpdateAvailable: false,
        serviceUpdateReasons: [],
      },
    };
    act(() => {
      activate();
    });

    await waitFor(() =>
      expect(settingsButton.querySelector('.settings-badge-dot')).toBeNull(),
    );
  });

  it('exposes desktop, speaker, and microphone quick toggles in remote header and microphone device selection in general settings', async () => {
    let currentSettings: AppSettings = {
      language: 'system',
      effectiveLanguage: 'zh-CN',
      autostart: false,
      launcherShortcut: 'Win+R',
      microphoneDeviceId: null,
      buildId: 'test-build',
    };
    const settingsGateway: AppSettingsGateway = {
      get: vi.fn(async () => currentSettings),
      listMicrophones: vi.fn(async () => [
        { id: 'mic-default', name: 'Surface Mic Array', isDefault: true },
        { id: 'mic-usb', name: 'USB Headset Mic', isDefault: false },
      ]),
      update: vi.fn(async (draft) => {
        currentSettings = {
          ...currentSettings,
          microphoneDeviceId:
            draft.microphoneDeviceId !== undefined
              ? draft.microphoneDeviceId.trim() || null
              : currentSettings.microphoneDeviceId,
        };
        return currentSettings;
      }),
    };
    const setSessionAudio = vi.fn(async () => {});
    const setSessionMicrophone = vi.fn(async () => {});
    const { replace, gateway, user } = await setup(
      [],
      undefined,
      undefined,
      settingsGateway,
    );
    const selectDisplay = vi
      .spyOn(gateway, 'selectDisplay')
      .mockResolvedValue();
    Object.assign(gateway, { setSessionAudio, setSessionMicrophone });

    replace({
      ...remoteDirectory,
      backends: [
        {
          ...remoteDirectory.backends[0]!,
          sessionAudio: { supported: true, allowed: true },
          sessionMicrophone: {
            supported: true,
            allowed: true,
            demanded: true,
            capturing: true,
          },
        },
      ],
      displays: [
        {
          id: 'display-1',
          backendId: 'remote-1',
          name: 'DISPLAY1',
          width: 2560,
          height: 1440,
          primary: true,
          mapped: false,
        },
      ],
    });

    const desktopBtn = screen.getByRole('button', {
      name: '打开 Windows Remote 的完整桌面',
    });
    const speakerBtn = screen.getByRole('button', {
      name: '关闭 Windows Remote 远端音频',
    });
    const micBtn = screen.getByRole('button', {
      name: '关闭 Windows Remote 麦克风转发（录音中）',
    });
    expect(micBtn.querySelector('.launcher-quick-live-dot')).not.toBeNull();

    await user.click(speakerBtn);
    expect(setSessionAudio).toHaveBeenCalledExactlyOnceWith('remote-1', false);

    await user.click(micBtn);
    expect(setSessionMicrophone).toHaveBeenCalledExactlyOnceWith(
      'remote-1',
      false,
    );

    await user.click(desktopBtn);
    expect(selectDisplay).toHaveBeenCalledExactlyOnceWith('display-1', true);

    await user.click(screen.getByRole('button', { name: '设置' }));
    await user.click(await screen.findByRole('tab', { name: '通用' }));
    const micSelect = await screen.findByRole('combobox', {
      name: '麦克风设备',
    });
    await waitFor(() =>
      expect(micSelect).toHaveTextContent('Surface Mic Array'),
    );
    await user.click(micSelect);
    await user.click(screen.getByRole('option', { name: 'USB Headset Mic' }));
    await waitFor(() =>
      expect(settingsGateway.update).toHaveBeenCalledWith({
        microphoneDeviceId: 'mic-usb',
      }),
    );
  });

  it('opens window actions via mouse ellipsis button and toggles auto-map blacklist', async () => {
    const { user, gateway, replace } = await setup();
    const toggleSpy = vi.spyOn(gateway, 'setWindowAutoMapIgnored');
    const base = await gateway.snapshot();
    replace({
      ...base,
      windows: base.windows.map((win, index) =>
        index === 0 ? { ...win, autoMapIgnored: false } : win,
      ),
    });
    const firstWindow = base.windows[0]!;
    const menuBtn = screen.getByRole('button', {
      name: `${firstWindow.title}的操作菜单`,
    });
    await user.click(menuBtn);
    const ignoreBtn = await screen.findByRole('button', {
      name: '不自动映射此应用',
    });
    await user.click(ignoreBtn);
    expect(toggleSpy).toHaveBeenCalledWith(firstWindow.id, true);

    replace({
      ...base,
      revision: base.revision + 2,
      windows: base.windows.map((win, index) =>
        index === 0 ? { ...win, autoMapIgnored: true } : win,
      ),
    });
    const allowBtn = await screen.findByRole('button', {
      name: '恢复自动映射',
    });
    await user.click(allowBtn);
    expect(toggleSpy).toHaveBeenCalledWith(firstWindow.id, false);
  });
});
