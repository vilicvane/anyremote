import workspace from '../demo/workspace.json';
import type { ClientGateway } from '../domain/gateway';
import {
  snapshotSchema,
  type DirectorySnapshot,
  type MediaAction,
  type Progress,
} from '../domain/model';

/** Browser-only acceptance adapter. Desktop state is owned by the Rust host. */
export class BrowserGateway implements ClientGateway {
  async selectDisplay(): Promise<void> {
    throw new Error('此连接没有远端显示器。');
  }

  readonly environment = 'browser' as const;
  private state = snapshotSchema.parse(workspace);
  private readonly listeners = new Set<(snapshot: DirectorySnapshot) => void>();
  private readonly activationListeners = new Set<() => void>();

  async snapshot() {
    return this.state;
  }
  async showLibrary() {
    location.hash = '';
    for (const listener of this.activationListeners) listener();
  }

  async dismissLauncher() {
    // Browser mappings share this tab; dismissing their source must not erase the route.
    if (!location.hash.startsWith('#window/'))
      location.hash = 'launcher-closed';
  }

  async subscribeLauncherActivation(listener: () => void) {
    this.activationListeners.add(listener);
    return () => {
      this.activationListeners.delete(listener);
    };
  }

  async subscribe(listener: (snapshot: DirectorySnapshot) => void) {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  async openWindow(windowId: string) {
    const window = this.state.windows.find((item) => item.id === windowId);
    if (!window) throw new Error('这个窗口已不可用，请刷新窗口列表。');
    const app = this.state.applications.find(
      (item) => item.id === window.applicationId,
    );
    if (
      this.state.backends.find((item) => item.id === app?.backendId)?.status !==
      'online'
    ) {
      throw new Error('后端已离线，请连接后重试。');
    }
    if (!this.state.mappings.some((item) => item.windowId === windowId)) {
      this.commit({
        ...this.state,
        mappings: [...this.state.mappings, { windowId }],
      });
    }
    location.hash = `window/${windowId}`;
  }

  async closeWindow(windowId: string) {
    this.commit({
      ...this.state,
      mappings: this.state.mappings.filter(
        (item) => item.windowId !== windowId,
      ),
    });
    location.hash = '';
  }

  async controlMedia(sessionId: string, action: MediaAction) {
    const current = this.state.mediaSessions.find(
      (item) => item.id === sessionId,
    );
    if (!current) throw new Error('媒体会话已结束。');
    this.commit({
      ...this.state,
      mediaSessions: this.state.mediaSessions.map((media) =>
        media.id !== sessionId
          ? media
          : {
              ...media,
              playing: action === 'toggle' ? !media.playing : media.playing,
              trackIndex:
                action === 'toggle'
                  ? media.trackIndex
                  : (media.trackIndex +
                      (action === 'next' ? 1 : media.tracks.length - 1)) %
                    media.tracks.length,
            },
      ),
    });
  }

  async setWindowAutoMapIgnored(windowId: string, ignored: boolean) {
    const target = this.state.windows.find((item) => item.id === windowId);
    if (!target) throw new Error('这个窗口已不可用，请刷新窗口列表。');
    this.commit({
      ...this.state,
      windows: this.state.windows.map((item) =>
        item.applicationId === target.applicationId
          ? { ...item, autoMapIgnored: ignored }
          : item,
      ),
    });
  }

  async setTrayIconMapped(iconId: string, mapped: boolean) {
    const trays = this.state.trayIcons ?? [];
    if (!trays.some((item) => item.id === iconId))
      throw new Error('远端托盘图标已不可用。');
    this.commit({
      ...this.state,
      trayIcons: trays.map((item) =>
        item.id === iconId ? { ...item, mapped } : item,
      ),
    });
  }

  async setProgress(windowId: string, progress: Progress) {
    const window = this.state.windows.find((item) => item.id === windowId);
    if (!window?.progress) throw new Error('这个窗口不支持进度状态。');
    this.commit({
      ...this.state,
      windows: this.state.windows.map((item) =>
        item.id === windowId ? { ...item, progress } : item,
      ),
    });
  }

  private commit(state: DirectorySnapshot) {
    this.state = snapshotSchema.parse({
      ...state,
      revision: this.state.revision + 1,
    });
    for (const listener of this.listeners) listener(this.state);
  }
}
