import type { DirectorySnapshot, MediaAction, Progress } from './model';

/** Session data and intent boundary. Native handles and transport details stay in adapters. */
export interface ClientGateway {
  readonly environment: 'desktop' | 'browser';
  snapshot(): Promise<DirectorySnapshot>;
  subscribe(
    listener: (snapshot: DirectorySnapshot) => void,
  ): Promise<() => void>;
  openWindow(windowId: string, documentId?: string): Promise<void>;
  closeWindow(windowId: string): Promise<void>;
  controlMedia(sessionId: string, action: MediaAction): Promise<void>;
  setProgress(windowId: string, progress: Progress): Promise<void>;
  showLibrary(): Promise<void>;
  /** Dismiss the launcher without closing mappings or ending the session. */
  dismissLauncher(): Promise<void>;
  /** A native shortcut or entry point requested a fresh launcher interaction. */
  subscribeLauncherActivation(listener: () => void): Promise<() => void>;
}
