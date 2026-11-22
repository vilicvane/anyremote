import type { WindowAssets } from '../domain/gateway';
import type { Artwork, AssetKind } from '../domain/model';

interface Request {
  id: string;
  kind: AssetKind;
  started: boolean;
  value?: Artwork;
}

/** Only the highlighted thumbnail and the rows currently on screen are retained. */
export class VisibleWindowAssets {
  private requests = new Map<string, Request>();
  private readonly listeners = new Set<() => void>();
  private active = 0;
  private version = 0;
  private selected: string | undefined;
  private visible: readonly string[] = [];

  constructor(private readonly source: WindowAssets | undefined) {}

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };
  getVersion = () => this.version;

  get(id: string, kind: AssetKind) {
    return this.requests.get(`${id}/${kind}`)?.value;
  }

  highlight(id?: string) {
    this.selected = id;
    this.update();
  }

  show(ids: readonly string[]) {
    this.visible = ids;
    this.update();
  }

  invalidate = (id: string, kind: AssetKind) => {
    const key = `${id}/${kind}`;
    if (!this.requests.has(key)) return;
    this.requests.set(key, { id, kind, started: false });
    this.changed();
    this.pump();
  };

  private update() {
    const next = new Map<string, Request>();
    const retain = (id: string, kind: AssetKind) => {
      const key = `${id}/${kind}`;
      next.set(key, this.requests.get(key) ?? { id, kind, started: false });
    };
    if (this.selected) retain(this.selected, 'Thumbnail');
    for (const id of this.visible) {
      retain(id, 'Icon');
      retain(id, 'TaskbarProgress');
    }
    const removed = [...this.requests.keys()].some((key) => !next.has(key));
    this.requests = next;
    if (removed) this.changed();
    this.pump();
  }

  private changed() {
    ++this.version;
    this.listeners.forEach((listener) => listener());
  }

  private pump() {
    if (!this.source) return;
    for (const [key, request] of this.requests) {
      if (this.active >= 3) break;
      if (request.started) continue;
      request.started = true;
      ++this.active;
      // A result queued before a selection change or invalidation cannot replace its successor.
      void this.source
        .read(request.id, request.kind)
        .catch((): Artwork => ({ kind: 'unavailable' }))
        .then((value) => {
          --this.active;
          if (this.requests.get(key) === request) {
            request.value = value;
            this.changed();
          }
          this.pump();
        });
    }
  }
}
