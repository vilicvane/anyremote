import type {
  AppSettings,
  AppSettingsUpdate,
  Artwork,
  AssetKind,
  DirectorySnapshot,
  EffectiveLocale,
  RemoteProfile,
} from '../domain/model';
import { snapshotSchema } from '../domain/model';
import type { ClientGateway } from '../domain/gateway';

export interface ShowcaseOptions {
  locale: EffectiveLocale;
  theme: 'light' | 'dark' | null;
  frame: 'browser' | 'transparent';
  capture: boolean;
  scrollable: boolean;
}

export function isShowcaseMode(search = location.search): boolean {
  return new URLSearchParams(search).has('showcase');
}

export function parseShowcaseOptions(
  search = location.search,
): ShowcaseOptions {
  const params = new URLSearchParams(search);
  const rawLang = params.get('lang');
  const locale: EffectiveLocale =
    rawLang === 'zh' || rawLang === 'zh-CN' ? 'zh-CN' : 'en';
  const rawTheme = params.get('theme');
  const theme = rawTheme === 'light' || rawTheme === 'dark' ? rawTheme : null;
  const frame =
    params.get('frame') === 'transparent' ? 'transparent' : 'browser';
  const capture = params.get('capture') === '1';
  const scrollable = params.get('scroll') === '1';
  return { locale, theme, frame, capture, scrollable };
}

export function applyShowcaseDocumentAttributes(options: ShowcaseOptions) {
  const root = document.documentElement;
  if (options.theme) {
    root.dataset.showcaseTheme = options.theme;
  } else {
    delete root.dataset.showcaseTheme;
  }

  if (options.frame === 'transparent') {
    root.dataset.showcaseFrame = 'transparent';
  } else {
    delete root.dataset.showcaseFrame;
  }

  if (options.capture) {
    root.dataset.showcaseCapture = 'true';
  } else {
    delete root.dataset.showcaseCapture;
  }
}

function buildShowcaseSnapshot(
  locale: EffectiveLocale,
  scrollable: boolean,
): DirectorySnapshot {
  const zh = locale === 'zh-CN';

  const base = snapshotSchema.parse({
    revision: 1,
    mode: 'remote',
    backends: [
      {
        id: 'workstation',
        name: zh ? '工作站' : 'Workstation',
        hostname: 'STUDIO-PC',
        description: zh
          ? 'Windows 11 · 主力开发机'
          : 'Windows 11 · Primary desktop',
        status: 'online',
        latencyMs: 6,
        appearance: {
          color: 'cobalt',
          colorHex: '#3B8CE2',
          icon: 'anyremote',
        },
        commands: {
          launchers: [],
          closeApps: {
            'app-terminal': 'close-terminal',
            'app-edge': 'close-edge',
            'app-files': 'close-files',
          },
          appSearch: true,
          launchByPath: true,
          returnControl: null,
        },
        trayState: 'ready',
        exchange: {
          targetId: 'win-terminal',
          token: 'exchange-workstation',
        },
        microphone: null,
        sessionAudio: {
          supported: true,
          allowed: true,
        },
        sessionMicrophone: {
          supported: true,
          allowed: true,
          demanded: false,
          capturing: false,
          error: null,
        },
      },
      {
        id: 'home-studio',
        name: zh ? '家用主机' : 'Home Studio',
        hostname: 'HOME-PC',
        description: zh
          ? 'Windows 11 · 影音与创作'
          : 'Windows 11 · Media & creative',
        status: 'online',
        latencyMs: 14,
        appearance: {
          color: 'violet',
          colorHex: '#7454EC',
          icon: 'anyremote',
        },
        commands: {
          launchers: [],
          closeApps: {
            'app-music': 'close-music',
            'app-design': 'close-design',
          },
          appSearch: true,
          launchByPath: true,
          returnControl: null,
        },
        trayState: 'ready',
        exchange: null,
        microphone: null,
        sessionAudio: {
          supported: true,
          allowed: true,
        },
        sessionMicrophone: {
          supported: true,
          allowed: false,
          demanded: false,
          capturing: false,
          error: null,
        },
      },
    ],
    applications: [
      {
        id: 'app-terminal',
        backendId: 'workstation',
        name: 'Windows Terminal',
        iconUrl: '/app-icons/terminal.png',
        kind: 'terminal',
        capabilities: { media: false, progress: false },
      },
      {
        id: 'app-edge',
        backendId: 'workstation',
        name: 'Microsoft Edge',
        iconUrl: '/app-icons/edge.png',
        kind: 'browser',
        capabilities: { media: false, progress: false },
      },
      {
        id: 'app-files',
        backendId: 'workstation',
        name: zh ? '文件资源管理器' : 'File Explorer',
        iconUrl: '/app-icons/files.png',
        kind: 'files',
        capabilities: { media: false, progress: false },
      },
      {
        id: 'app-music',
        backendId: 'home-studio',
        name: zh ? '媒体播放器' : 'Media Player',
        iconUrl: '/app-icons/music.png',
        kind: 'music',
        capabilities: { media: true, progress: false },
      },
      {
        id: 'app-design',
        backendId: 'home-studio',
        name: zh ? '画图' : 'Paint',
        iconUrl: '/app-icons/design.png',
        kind: 'design',
        capabilities: { media: false, progress: false },
      },
    ],
    windows: [
      {
        id: 'win-terminal',
        applicationId: 'app-terminal',
        title: 'AnyRemote workspace',
        subtitle: 'Windows Terminal',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/terminal.png',
          width: 1278,
          height: 639,
        },
      },
      {
        id: 'win-edge',
        applicationId: 'app-edge',
        title: 'AnyRemote — Workspace',
        subtitle: 'Microsoft Edge',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/edge.png',
          width: 1158,
          height: 789,
        },
      },
      {
        id: 'win-files',
        applicationId: 'app-files',
        title: zh ? '项目资料' : 'Project resources',
        subtitle: zh ? '文件资源管理器' : 'File Explorer',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/files.png',
          width: 858,
          height: 869,
        },
      },
      {
        id: 'win-music',
        applicationId: 'app-music',
        title: 'A quieter place',
        subtitle: zh ? '媒体播放器' : 'Media Player',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/music.png',
          width: 1004,
          height: 989,
        },
      },
      {
        id: 'win-design',
        applicationId: 'app-design',
        title: 'Shapes',
        subtitle: zh ? '画图' : 'Paint',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/design.png',
          width: 1386,
          height: 989,
        },
      },
    ],
    displays: [
      {
        id: 'disp-workstation-1',
        backendId: 'workstation',
        name: zh ? '主显示器' : 'Primary Display',
        width: 2880,
        height: 1920,
        primary: true,
        mapped: false,
      },
      {
        id: 'disp-home-1',
        backendId: 'home-studio',
        name: zh ? '主显示器' : 'Primary Display',
        width: 2560,
        height: 1440,
        primary: true,
        mapped: false,
      },
    ],
    trayIcons: [
      {
        id: 'tray-music',
        backendId: 'home-studio',
        title: zh ? '媒体播放器' : 'Media Player',
        appName: zh ? '媒体播放器' : 'Media Player',
        iconUrl: '/app-icons/music.png',
        mapped: true,
      },
    ],
    mediaSessions: [],
    mappings: [{ windowId: 'win-terminal' }, { windowId: 'win-edge' }],
  });

  if (!scrollable) return base;

  return snapshotSchema.parse({
    ...base,
    backends: [
      ...base.backends,
      {
        id: 'dev-server',
        name: zh ? '开发服务器' : 'Dev Server',
        hostname: 'DEV-BOX',
        description: zh ? 'Windows 11 · 构建节点' : 'Windows 11 · Build node',
        status: 'online',
        latencyMs: 18,
        appearance: {
          color: 'emerald',
          colorHex: '#34B36B',
          icon: 'anyremote',
        },
        commands: {
          launchers: [],
          closeApps: {
            'app-dev-terminal': 'close-dev-terminal',
            'app-dev-code': 'close-dev-code',
          },
          appSearch: true,
          launchByPath: true,
          returnControl: null,
        },
        trayState: 'ready',
        exchange: null,
        microphone: null,
        sessionAudio: { supported: true, allowed: false },
        sessionMicrophone: {
          supported: true,
          allowed: false,
          demanded: false,
          capturing: false,
          error: null,
        },
      },
    ],
    applications: [
      ...base.applications,
      {
        id: 'app-code',
        backendId: 'workstation',
        name: zh ? '记事本' : 'Notepad',
        iconUrl: '/app-icons/code.png',
        kind: 'editor',
        capabilities: { media: false, progress: false },
      },
      {
        id: 'app-dev-terminal',
        backendId: 'dev-server',
        name: 'Windows Terminal',
        iconUrl: '/app-icons/terminal.png',
        kind: 'terminal',
        capabilities: { media: false, progress: false },
      },
      {
        id: 'app-dev-code',
        backendId: 'dev-server',
        name: zh ? '记事本' : 'Notepad',
        iconUrl: '/app-icons/code.png',
        kind: 'editor',
        capabilities: { media: false, progress: false },
      },
      {
        id: 'app-dev-files',
        backendId: 'dev-server',
        name: zh ? '文件资源管理器' : 'File Explorer',
        iconUrl: '/app-icons/files.png',
        kind: 'files',
        capabilities: { media: false, progress: false },
      },
    ],
    windows: [
      ...base.windows.slice(0, 3),
      {
        id: 'win-code-1',
        applicationId: 'app-code',
        title: 'Workspace notes.txt',
        subtitle: zh ? '记事本' : 'Notepad',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/code.png',
          width: 700,
          height: 890,
        },
      },
      {
        id: 'win-edge-2',
        applicationId: 'app-edge',
        title: zh ? 'AnyRemote 文档与设计稿' : 'AnyRemote Docs & Design',
        subtitle: 'Microsoft Edge',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/edge.png',
          width: 1158,
          height: 789,
        },
      },
      ...base.windows.slice(3),
      {
        id: 'win-music-2',
        applicationId: 'app-music',
        title: 'Late night acoustic',
        subtitle: zh ? '媒体播放器' : 'Media Player',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/music.png',
          width: 1004,
          height: 989,
        },
      },
      {
        id: 'win-design-2',
        applicationId: 'app-design',
        title: 'Launcher mockup v2',
        subtitle: zh ? '画图' : 'Paint',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/design.png',
          width: 1386,
          height: 989,
        },
      },
      {
        id: 'win-dev-term-1',
        applicationId: 'app-dev-terminal',
        title: 'cargo build --release',
        subtitle: 'Windows Terminal',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/terminal.png',
          width: 1278,
          height: 639,
        },
      },
      {
        id: 'win-dev-code-1',
        applicationId: 'app-dev-code',
        title: 'release-checklist.md',
        subtitle: zh ? '记事本' : 'Notepad',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/code.png',
          width: 700,
          height: 890,
        },
      },
      {
        id: 'win-dev-files-1',
        applicationId: 'app-dev-files',
        title: zh ? '构建产物目录' : 'Release Artifacts',
        subtitle: zh ? '文件资源管理器' : 'File Explorer',
        progress: null,
        thumbnail: {
          url: '/demo-thumbnails/files.png',
          width: 858,
          height: 869,
        },
      },
    ],
    displays: [
      ...base.displays,
      {
        id: 'disp-dev-1',
        backendId: 'dev-server',
        name: zh ? '主显示器' : 'Primary Display',
        width: 2560,
        height: 1440,
        primary: true,
        mapped: false,
      },
    ],
  });
}

/**
 * Deterministic same-source gateway for browser preview and automated README
 * screenshot rendering. Renders the exact real `<Launcher>` panel in `remote`
 * mode using clean, checked-in Windows app assets without needing a live host.
 */
export class ShowcaseGateway implements ClientGateway {
  readonly environment = 'browser' as const;
  private state: DirectorySnapshot;
  private appSettings: AppSettings;
  private readonly listeners = new Set<(snapshot: DirectorySnapshot) => void>();
  private readonly settingsListeners = new Set<
    (settings: AppSettings) => void
  >();

  constructor(options: ShowcaseOptions) {
    this.state = buildShowcaseSnapshot(options.locale, options.scrollable);
    this.appSettings = {
      language: options.locale,
      effectiveLanguage: options.locale,
      autostart: true,
      launcherShortcut: 'Win+R',
      microphoneDeviceId: null,
      buildId: 'showcase',
    };
  }

  readonly settings = {
    get: async () => this.appSettings,
    update: async (patch: AppSettingsUpdate) => {
      const nextLocale =
        patch.language === 'zh-CN' || patch.language === 'en'
          ? patch.language
          : this.appSettings.effectiveLanguage;
      this.appSettings = {
        ...this.appSettings,
        language: patch.language ?? this.appSettings.language,
        effectiveLanguage: nextLocale,
        autostart: patch.autostart ?? this.appSettings.autostart,
        launcherShortcut:
          patch.launcherShortcut !== undefined
            ? patch.launcherShortcut || null
            : this.appSettings.launcherShortcut,
        microphoneDeviceId:
          patch.microphoneDeviceId !== undefined
            ? patch.microphoneDeviceId || null
            : this.appSettings.microphoneDeviceId,
      };
      for (const listener of this.settingsListeners) listener(this.appSettings);
      return this.appSettings;
    },
    subscribe: async (listener: (settings: AppSettings) => void) => {
      this.settingsListeners.add(listener);
      return () => {
        this.settingsListeners.delete(listener);
      };
    },
  };

  readonly windowAssets = {
    read: async (windowId: string, kind: AssetKind): Promise<Artwork> => {
      const win = this.state.windows.find((item) => item.id === windowId);
      if (!win) return { kind: 'unavailable' };
      const app = this.state.applications.find(
        (item) => item.id === win.applicationId,
      );
      if (kind === 'Icon' && app?.iconUrl) {
        return {
          kind: 'image',
          value: { url: app.iconUrl, width: 64, height: 64 },
        };
      }
      if (kind === 'Thumbnail' && win.thumbnail) {
        return { kind: 'image', value: win.thumbnail };
      }
      if (kind === 'TaskbarProgress' && win.progress) {
        return { kind: 'progress', value: win.progress };
      }
      return { kind: 'unavailable' };
    },
    subscribe: async () => () => {},
  };

  readonly clipboard = {
    start: async () => true,
    cancel: async () => {},
  };

  readonly remotes = {
    list: async (): Promise<RemoteProfile[]> =>
      this.state.backends.map((backend) => ({
        id: backend.id,
        name: backend.name,
        address: `${backend.hostname.toLowerCase()}.local:24946`,
        identityPath: `${backend.id}.anyremote.json`,
        autoConnect: true,
        allowMicrophone: backend.sessionMicrophone?.allowed ?? true,
        appearance: {
          color: backend.appearance?.color ?? 'cobalt',
          icon: backend.appearance?.icon ?? 'anyremote',
        },
      })),
    save: async () => {
      throw new Error('Showcase mode is read-only.');
    },
    remove: async () => {},
    connect: async () => {},
    disconnect: async () => {},
    pickIdentity: async () => null,
  };

  async snapshot() {
    return this.state;
  }

  async subscribe(listener: (snapshot: DirectorySnapshot) => void) {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  async setSessionAudio(backendId: string, enabled: boolean) {
    this.commit({
      ...this.state,
      backends: this.state.backends.map((backend) =>
        backend.id === backendId && backend.sessionAudio
          ? {
              ...backend,
              sessionAudio: { ...backend.sessionAudio, allowed: enabled },
            }
          : backend,
      ),
    });
  }

  async setSessionMicrophone(backendId: string, enabled: boolean) {
    this.commit({
      ...this.state,
      backends: this.state.backends.map((backend) =>
        backend.id === backendId && backend.sessionMicrophone
          ? {
              ...backend,
              sessionMicrophone: {
                ...backend.sessionMicrophone,
                allowed: enabled,
              },
            }
          : backend,
      ),
    });
  }

  async openWindow(windowId: string) {
    if (!this.state.mappings.some((item) => item.windowId === windowId)) {
      this.commit({
        ...this.state,
        mappings: [...this.state.mappings, { windowId }],
      });
    }
  }

  async closeWindow(windowId: string) {
    this.commit({
      ...this.state,
      mappings: this.state.mappings.filter(
        (item) => item.windowId !== windowId,
      ),
    });
  }

  async selectDisplay() {}
  async controlMedia() {}
  async setProgress() {}
  async showLibrary() {}
  async dismissLauncher() {}
  async subscribeLauncherActivation() {
    return () => {};
  }

  private commit(state: DirectorySnapshot) {
    this.state = snapshotSchema.parse({
      ...state,
      revision: this.state.revision + 1,
    });
    for (const listener of this.listeners) listener(this.state);
  }
}
