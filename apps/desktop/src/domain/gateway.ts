import type {
  Artwork,
  AssetKind,
  DirectorySnapshot,
  MediaAction,
  Progress,
  RemoteProfile,
  RemoteProfileDraft,
} from './model';

export interface RemoteProfiles {
  list(): Promise<RemoteProfile[]>;
  save(draft: RemoteProfileDraft): Promise<RemoteProfile>;
  remove(id: string): Promise<void>;
  connect(id: string): Promise<void>;
  disconnect(id: string): Promise<void>;
  pickIdentity(): Promise<string | null>;
}

export interface WindowAssets {
  read(windowId: string, kind: AssetKind): Promise<Artwork>;
  subscribe(
    listener: (windowId: string, kind: AssetKind) => void,
  ): Promise<() => void>;
}

export type ExchangeAction = 'pushClipboard' | 'pullClipboard' | 'sendFiles';
export interface ClipboardExchange {
  start(
    token: string,
    operation: string,
    action: ExchangeAction,
  ): Promise<boolean>;
  cancel(token: string, operation: string): Promise<void>;
}

/** Session data and intent boundary. Native handles and transport details stay in adapters. */
export interface ClientGateway {
  runRemoteCommand?(token: string): Promise<void>;
  readonly environment: 'desktop' | 'browser';
  readonly windowAssets?: WindowAssets;
  readonly remotes?: RemoteProfiles;
  readonly clipboard?: ClipboardExchange;
  setMicrophone?(token: string, enabled: boolean): Promise<void>;
  snapshot(): Promise<DirectorySnapshot>;
  subscribe(
    listener: (snapshot: DirectorySnapshot) => void,
  ): Promise<() => void>;
  openWindow(windowId: string): Promise<void>;
  closeWindow(windowId: string): Promise<void>;
  selectDisplay(displayId: string, open: boolean): Promise<void>;
  controlMedia(sessionId: string, action: MediaAction): Promise<void>;
  setProgress(windowId: string, progress: Progress): Promise<void>;
  showLibrary(): Promise<void>;
  /** Dismiss the launcher without closing mappings or ending the session. */
  dismissLauncher(): Promise<void>;
  /** A native shortcut or entry point requested a fresh launcher interaction. */
  subscribeLauncherActivation(listener: () => void): Promise<() => void>;
}
