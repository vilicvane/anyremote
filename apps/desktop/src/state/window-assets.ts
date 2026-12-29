import type { WindowAssets } from '../domain/gateway';
import type { Artwork, AssetKind } from '../domain/model';

export interface AssetRow {
  windowId?: string;
  iconId: string;
  fallbackIconId?: string;
}

interface Request {
  id: string;
  kind: AssetKind;
  state: 'queued' | 'reading' | 'retry' | 'invalidated' | 'ready';
  value?: Artwork;
  readAt?: number;
  failures?: number;
  // Retaining the decoded image also keeps it warm in the WebView's image cache.
  decoded?: HTMLImageElement;
}

// Each remote preview is at most 640 × 480 (PNG-encoded) and each icon is
// 48 × 48. Keep a bounded working set across scrolling, search, and hiding
// the launcher, even with multiple connected hosts.
const previewLimit = 32;
const iconLimit = 256;
const maxTransientRetries = 4;
const transientRetryBaseMs = 180;
export const previewRefreshMs = 15_000;

export class VisibleWindowAssets {
  private requests = new Map<string, Request>();
  private readonly previews = new Map<string, Request>();
  private readonly icons = new Map<string, Request>();
  private catalog: ReadonlyMap<string, string> = new Map();
  private readonly listeners = new Set<() => void>();
  private thumbnailActive = false;
  private metadataReads = 0;
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
  private version = 0;
  private selected: string | undefined;
  private visible: readonly AssetRow[] = [];

  constructor(private readonly source: WindowAssets | undefined) {}

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };
  getVersion = () => this.version;

  get(id: string, kind: AssetKind) {
    if (kind === 'Thumbnail') return this.previews.get(id)?.value;
    if (kind === 'Icon') return this.icons.get(id)?.value;
    return this.requests.get(`${id}/${kind}`)?.value;
  }

  isDecoded(id: string) {
    return !!this.previews.get(id)?.decoded;
  }

  setCatalog(grants: ReadonlyMap<string, string>) {
    const retained = (id: string) =>
      grants.has(id) && grants.get(id) === this.catalog.get(id);
    let changed = false;
    for (const id of this.previews.keys()) {
      if (!retained(id)) {
        this.previews.delete(id);
        changed = true;
      }
    }
    for (const id of this.icons.keys()) {
      if (!retained(id)) {
        this.icons.delete(id);
        changed = true;
      }
    }
    for (const [key, request] of this.requests) {
      if (!retained(request.id)) {
        this.requests.delete(key);
        changed = true;
      }
    }
    if (!grants.size && this.retryTimer !== undefined) {
      clearTimeout(this.retryTimer);
      this.retryTimer = undefined;
    }
    this.catalog = grants;
    this.update();
    if (changed) this.changed();
  }

  highlight(id?: string) {
    this.selected = id;
    this.update();
  }

  show(rows: readonly AssetRow[]) {
    this.visible = rows;
    this.update();
  }

  invalidate = (id: string, kind: AssetKind) => {
    const request =
      kind === 'Thumbnail'
        ? this.previews.get(id)
        : kind === 'Icon'
          ? this.icons.get(id)
          : this.requests.get(`${id}/${kind}`);
    if (!request) return;
    // Coalesce changes that arrive during a read. Keep the previous confirmed
    // value until a replacement (including an explicit Unavailable) arrives.
    if (request.state === 'reading') {
      request.state = 'invalidated';
    } else if (request.state === 'ready' || request.state === 'retry') {
      request.state = 'queued';
      request.failures = 0;
      this.pump();
    }
  };

  refreshPreviews = () => {
    const now = performance.now();
    for (const request of this.requests.values()) {
      if (
        request.state === 'ready' &&
        (request.value === undefined ||
          (request.kind === 'Thumbnail' &&
            now - (request.readAt ?? 0) >= previewRefreshMs))
      ) {
        request.state = 'queued';
        if (request.value === undefined) request.failures = 0;
      }
    }
    this.pump();
  };

  retryUnresolved() {
    let requeued = false;
    for (const request of this.requests.values()) {
      if (request.state === 'ready' && request.value === undefined) {
        request.state = 'queued';
        request.failures = 0;
        requeued = true;
      }
    }
    if (requeued) this.pump();
  }

  private update() {
    const next = new Map<string, Request>();
    const previews = new Set<string>();
    const retainPreview = (id?: string) => {
      if (
        !id ||
        !this.catalog.has(id) ||
        previews.has(id) ||
        previews.size >= previewLimit
      )
        return;
      previews.add(id);
      const request = this.previews.get(id) ?? {
        id,
        kind: 'Thumbnail',
        state: 'queued',
      };
      next.set(`${id}/Thumbnail`, request);
      // Move every wanted preview after the idle ones before trimming the cache.
      this.previews.delete(id);
      this.previews.set(id, request);
    };
    const retainIcon = (id: string) => {
      const key = `${id}/Icon`;
      const existing = next.get(key) ?? this.icons.get(id);
      const request: Request = existing ?? {
        id,
        kind: 'Icon',
        state: 'queued',
      };
      next.set(key, request);
      this.icons.delete(id);
      this.icons.set(id, request);
      return request;
    };
    const retainProgress = (id: string) => {
      const key = `${id}/TaskbarProgress`;
      const request = next.get(key) ??
        this.requests.get(key) ?? {
          id,
          kind: 'TaskbarProgress',
          state: 'queued',
        };
      next.set(key, request);
      return request;
    };
    retainPreview(this.selected);
    for (const row of this.visible) {
      if (!this.catalog.has(row.iconId)) continue;
      const primary = retainIcon(row.iconId);
      if (
        row.fallbackIconId &&
        this.catalog.has(row.fallbackIconId) &&
        primary.value?.kind === 'unavailable'
      )
        retainIcon(row.fallbackIconId);
      if (row.windowId && this.catalog.has(row.windowId)) {
        retainProgress(row.windowId);
        retainPreview(row.windowId);
      }
    }
    for (const id of this.previews.keys()) {
      if (this.previews.size <= previewLimit) break;
      this.previews.delete(id);
    }
    for (const id of this.icons.keys()) {
      if (this.icons.size <= iconLimit) break;
      this.icons.delete(id);
    }
    const removed = [...this.requests.keys()].some(
      (key) => key.endsWith('/TaskbarProgress') && !next.has(key),
    );
    this.requests = next;
    if (removed) this.changed();
    this.refreshPreviews();
  }

  private changed() {
    ++this.version;
    this.listeners.forEach((listener) => listener());
  }

  private scheduleRetry(delayMs: number) {
    if (this.retryTimer !== undefined) return;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = undefined;
      let woke = false;
      for (const request of this.requests.values()) {
        if (request.state === 'retry') {
          request.state = 'queued';
          woke = true;
        }
      }
      if (woke) this.pump();
    }, delayMs);
  }

  private pump() {
    if (!this.source) return;
    // Capture missing images before refreshing known ones. When WGC is slow,
    // oldest-first refresh prevents the first visible row from starving the last.
    let preview: Request | undefined;
    if (!this.thumbnailActive) {
      for (const request of this.requests.values()) {
        if (request.kind !== 'Thumbnail' || request.state !== 'queued')
          continue;
        if (!preview || (request.readAt ?? -1) < (preview.readAt ?? -1))
          preview = request;
      }
    }
    for (const request of this.requests.values()) {
      if (request.state !== 'queued') continue;
      // One WGC read at a time. The highlighted preview is first in this map,
      // and background captures cannot occupy the two slots for row metadata.
      const thumbnail = request.kind === 'Thumbnail';
      if (thumbnail ? request !== preview : this.metadataReads >= 2) continue;
      if (thumbnail) this.thumbnailActive = true;
      else ++this.metadataReads;
      request.state = 'reading';
      void this.read(this.source, request);
    }
  }

  private async read(source: WindowAssets, request: Request) {
    const { id, kind } = request;
    let value: Artwork | undefined;
    let decoded: HTMLImageElement | undefined;
    let failed = false;
    try {
      value = await source.read(id, kind);
      if (
        kind === 'Thumbnail' &&
        value.kind === 'image' &&
        typeof Image.prototype.decode === 'function'
      ) {
        decoded = new Image();
        decoded.src = value.value.url;
        await decoded.decode();
      }
    } catch {
      // A transient capture/IPC/busy failure must never poison an icon or
      // frame as permanently Unavailable. Preserve any confirmed artwork and
      // schedule a bounded retry while the row remains visible.
      failed = true;
      value = request.value;
      decoded = request.decoded;
    }
    if (kind === 'Thumbnail') this.thumbnailActive = false;
    else --this.metadataReads;
    const current =
      kind === 'Thumbnail'
        ? this.previews.get(id)
        : kind === 'Icon'
          ? this.icons.get(id)
          : this.requests.get(`${id}/${kind}`);
    if (current === request) {
      if (request.state === 'invalidated') {
        request.state = 'queued';
        request.failures = 0;
      } else if (failed) {
        const failures = (request.failures ?? 0) + 1;
        request.failures = failures;
        request.readAt = performance.now();
        if (failures <= maxTransientRetries) {
          request.state = 'retry';
          this.scheduleRetry(Math.min(transientRetryBaseMs * failures, 1000));
        } else {
          request.state = 'ready';
        }
      } else {
        request.state = 'ready';
        request.failures = 0;
        request.value = value ?? { kind: 'unavailable' };
        request.decoded = decoded;
        request.readAt = performance.now();
        this.changed();
        if (
          kind === 'Icon' &&
          this.visible.some((row) => row.iconId === id && row.fallbackIconId)
        ) {
          this.update();
          return;
        }
      }
    }
    this.pump();
  }
}
