import type { WindowAssets } from '../domain/gateway';
import type { Artwork, AssetKind } from '../domain/model';

interface Request {
  id: string;
  kind: AssetKind;
  state: 'queued' | 'reading' | 'invalidated' | 'ready';
  value?: Artwork;
}

/** Only the highlighted thumbnail and the rows currently on screen are retained. */
export class VisibleWindowAssets {
  private requests = new Map<string, Request>();
  private readonly listeners = new Set<() => void>();
  private thumbnailActive = false;
  private metadataReads = 0;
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
    const request = this.requests.get(`${id}/${kind}`);
    if (!request) return;
    // Keep the last confirmed value on this visible row while rereading it.
    // An event during the read needs at most one subsequent request.
    switch (request.state) {
      case 'reading':
        request.state = 'invalidated';
        break;
      case 'ready':
        request.state = 'queued';
        this.pump();
        break;
    }
  };

  private update() {
    const next = new Map<string, Request>();
    const retain = (id: string, kind: AssetKind) => {
      const key = `${id}/${kind}`;
      next.set(key, this.requests.get(key) ?? { id, kind, state: 'queued' });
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
      if (request.state !== 'queued') continue;
      // Windows captures one catalog thumbnail at a time. Leave subsequent
      // highlights here until that slot is free so arrowing past a window
      // never queues its obsolete capture ahead of the final selection.
      const thumbnail = request.kind === 'Thumbnail';
      if (thumbnail ? this.thumbnailActive : this.metadataReads >= 2) continue;
      if (thumbnail) this.thumbnailActive = true;
      else ++this.metadataReads;
      request.state = 'reading';
      // A result queued before a selection change or invalidation cannot replace its successor.
      void this.source
        .read(request.id, request.kind)
        .catch((): Artwork => ({ kind: 'unavailable' }))
        .then((value) => {
          if (thumbnail) this.thumbnailActive = false;
          else --this.metadataReads;
          if (this.requests.get(key) === request) {
            if (request.state === 'invalidated') {
              request.state = 'queued';
            } else {
              request.state = 'ready';
              request.value = value;
              this.changed();
            }
          }
          this.pump();
        });
    }
  }
}
