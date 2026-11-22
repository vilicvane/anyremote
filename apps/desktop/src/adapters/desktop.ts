import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { z } from 'zod';
import type {
  ClientGateway,
  ClipboardExchange,
  WindowAssets,
} from '../domain/gateway';
import {
  snapshotSchema,
  assetKindSchema,
  artworkSchema,
  type DirectorySnapshot,
  type MediaAction,
  type Progress,
} from '../domain/model';

export class DesktopGateway implements ClientGateway {
  readonly environment = 'desktop' as const;
  async setMicrophone(token: string, enabled: boolean): Promise<void> {
    await invoke('set_remote_microphone', { token, enabled });
  }
  readonly clipboard: ClipboardExchange = {
    start: (token, operation, action) =>
      invoke('exchange_clipboard', { token, operation, action }),
    cancel: (token, operation) =>
      invoke('cancel_exchange', { token, operation }),
  };
  readonly windowAssets: WindowAssets = {
    read: async (windowId, kind) =>
      artworkSchema.parse(
        await invoke('read_window_asset', { windowId, kind }),
      ),
    subscribe: async (listener) =>
      listen<unknown>('window-asset-changed', (event) => {
        const changed = z
          .tuple([z.string(), assetKindSchema])
          .safeParse(event.payload);
        if (changed.success) listener(...changed.data);
      }),
  };

  async runRemoteCommand(token: string): Promise<void> {
    await invoke('run_remote_command', { token });
  }

  async reconnectRemote() {
    await invoke('reconnect_remote');
  }

  async snapshot() {
    return snapshotSchema.parse(await invoke('directory_snapshot'));
  }
  async showLibrary() {
    await invoke('show_library');
  }

  async dismissLauncher() {
    await invoke('dismiss_launcher');
  }

  async subscribeLauncherActivation(listener: () => void) {
    return listen('launcher-activated', listener);
  }

  async subscribe(listener: (snapshot: DirectorySnapshot) => void) {
    return listen<unknown>('directory-changed', (event) => {
      const result = snapshotSchema.safeParse(event.payload);
      // An invalid event must never replace the last complete, valid snapshot.
      if (result.success) listener(result.data);
      else console.error('Invalid directory event', result.error);
    });
  }

  async openWindow(windowId: string) {
    await invoke('open_mapped_window', { windowId });
  }

  async closeWindow(windowId: string) {
    await invoke('close_mapped_window', { windowId });
  }

  async selectDisplay(displayId: string, open: boolean) {
    await invoke('select_remote_display', { displayId, open });
  }

  async controlMedia(sessionId: string, action: MediaAction) {
    await invoke('control_media', { sessionId, action });
  }

  async setProgress(windowId: string, progress: Progress) {
    await invoke('set_window_progress', { windowId, progress });
  }
}
