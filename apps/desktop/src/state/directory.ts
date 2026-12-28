import type { ClientGateway } from '../domain/gateway';
import type { DirectorySnapshot } from '../domain/model';

interface DirectoryState {
  snapshot: DirectorySnapshot | null;
  status: 'loading' | 'ready' | 'error';
  error: string | null;
}

export function errorMessage(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === 'string') return error;
  const lang =
    typeof document !== 'undefined' ? document.documentElement.lang : 'zh-CN';
  return lang.toLowerCase().startsWith('zh')
    ? '操作未完成，请重试。'
    : 'Operation did not complete. Please retry.';
}

/** Subscribe before loading; revisions prevent a slow initial read from losing a newer event. */
export class DirectoryStore {
  private state: DirectoryState = {
    snapshot: null,
    status: 'loading',
    error: null,
  };
  private generation = 0;
  private unsubscribe: (() => void) | undefined;
  private connecting: Promise<void> | undefined;
  private readonly listeners = new Set<() => void>();

  constructor(readonly gateway: ClientGateway) {}

  getSnapshot = () => this.state;
  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  connect = () => {
    const generation = ++this.generation;
    this.unsubscribe?.();
    this.unsubscribe = undefined;
    this.connecting = undefined;
    void this.refresh().catch((error: unknown) => {
      if (generation === this.generation)
        this.set({
          ...this.state,
          status: 'error',
          error: errorMessage(error),
        });
    });
    return () => {
      if (generation !== this.generation) return;
      ++this.generation;
      this.unsubscribe?.();
      this.unsubscribe = undefined;
      this.connecting = undefined;
    };
  };

  async refresh() {
    const generation = this.generation;
    if (!this.unsubscribe) {
      this.connecting ??= this.attach(generation);
      const connecting = this.connecting;
      try {
        await connecting;
      } finally {
        if (this.connecting === connecting) this.connecting = undefined;
      }
    }
    if (generation !== this.generation) return;
    const snapshot = await this.gateway.snapshot();
    if (generation === this.generation) this.accept(snapshot);
  }

  private async attach(generation: number) {
    const stop = await this.gateway.subscribe((snapshot) => {
      if (generation === this.generation) this.accept(snapshot);
    });
    if (generation !== this.generation) stop();
    else this.unsubscribe = stop;
  }

  private accept(snapshot: DirectorySnapshot) {
    if (this.state.snapshot && snapshot.revision < this.state.snapshot.revision)
      return;
    this.set({ snapshot, status: 'ready', error: null });
  }

  private set(state: DirectoryState) {
    this.state = state;
    for (const listener of this.listeners) listener();
  }
}
