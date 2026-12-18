import { expect, it, vi } from 'vitest';
import { VisibleWindowAssets, previewRefreshMs } from './window-assets';
import type { Artwork, AssetKind } from '../domain/model';

const rows = (...ids: string[]) =>
  ids.map((id) => ({ windowId: id, iconId: id }));
const grants = (ids: readonly string[], scope = 'host') =>
  new Map(ids.map((id) => [id, scope]));

it('bounds reads, prioritizes the current thumbnail and discards retired replies', async () => {
  const pending: {
    id: string;
    kind: AssetKind;
    finish: (asset: Artwork) => void;
  }[] = [];
  const store = new VisibleWindowAssets({
    subscribe: async () => () => {},
    read: (id, kind) =>
      new Promise((finish) => pending.push({ id, kind, finish })),
  });
  store.setCatalog(grants(['old', 'new', 'a', 'b', 'c', 'd']));
  store.highlight('old');
  store.show(rows('a', 'b', 'c', 'd'));
  expect(pending).toHaveLength(3);
  store.highlight('new');
  store.setCatalog(grants(['new', 'a', 'b', 'c', 'd']));
  pending[0]!.finish({
    kind: 'image',
    value: { url: 'old', width: 1, height: 1 },
  });
  await vi.waitFor(() => expect(pending).toHaveLength(4));
  expect(pending[3]!).toMatchObject({ id: 'new', kind: 'Thumbnail' });
  expect(store.get('old', 'Thumbnail')).toBeUndefined();
  store.invalidate('new', 'Thumbnail');
  pending[3]!.finish({
    kind: 'image',
    value: { url: 'outdated', width: 1, height: 1 },
  });
  await vi.waitFor(() => expect(pending).toHaveLength(5));
  expect(store.get('new', 'Thumbnail')).toBeUndefined();
  pending[4]!.finish({
    kind: 'image',
    value: { url: 'current', width: 2, height: 1 },
  });
  await vi.waitFor(() =>
    expect(store.get('new', 'Thumbnail')).toMatchObject({
      value: { url: 'current' },
    }),
  );
  store.show([]);
  store.highlight();
  expect(store.get('new', 'Thumbnail')).toMatchObject({
    value: { url: 'current' },
  });
  store.setCatalog(grants([]));
  expect(store.get('new', 'Thumbnail')).toBeUndefined();
});

it('keeps visible progress steady and coalesces changes during a read', async () => {
  const progress = (value: number): Artwork => ({
    kind: 'progress',
    value: { state: 'normal', value },
  });
  const replies: ((asset: Artwork) => void)[] = [];
  const store = new VisibleWindowAssets({
    subscribe: async () => () => {},
    read: async (_, kind) =>
      kind === 'TaskbarProgress'
        ? new Promise<Artwork>((resolve) => replies.push(resolve))
        : { kind: 'unavailable' },
  });
  const read = () => store.get('w', 'TaskbarProgress');
  const invalidate = () => store.invalidate('w', 'TaskbarProgress');
  store.setCatalog(grants(['w']));
  store.show(rows('w'));
  replies[0]!(progress(37));
  await vi.waitFor(() => expect(read()).toEqual(progress(37)));

  invalidate();
  invalidate();
  invalidate();
  expect(read()).toEqual(progress(37));
  expect(replies).toHaveLength(2);
  replies[1]!(progress(50));
  await vi.waitFor(() => expect(replies).toHaveLength(3));
  expect(read()).toEqual(progress(37));
  replies[2]!(progress(74));
  await vi.waitFor(() => expect(read()).toEqual(progress(74)));

  invalidate();
  replies[3]!({ kind: 'unavailable' });
  await vi.waitFor(() => expect(read()).toEqual({ kind: 'unavailable' }));
  store.show([]);
  expect(read()).toBeUndefined();
});

it('skips intermediate keyboard selections during a capture and leaves room for row metadata', async () => {
  const pending: {
    id: string;
    kind: AssetKind;
    finish: (asset: Artwork) => void;
  }[] = [];
  const store = new VisibleWindowAssets({
    subscribe: async () => () => {},
    read: (id, kind) =>
      new Promise((finish) => pending.push({ id, kind, finish })),
  });
  store.setCatalog(grants(['one', 'two', 'three']));
  store.show(rows('one', 'two', 'three'));
  store.highlight('one');
  store.highlight('two');
  store.highlight('three');
  const thumbnails = () => pending.filter((r) => r.kind === 'Thumbnail');
  expect(pending).toHaveLength(3);
  expect(thumbnails().map((r) => r.id)).toEqual(['one']);
  for (const r of pending.filter((r) => r.kind !== 'Thumbnail'))
    r.finish({ kind: 'unavailable' });
  await vi.waitFor(() => expect(pending).toHaveLength(5));
  expect(thumbnails().map((r) => r.id)).toEqual(['one']);
  thumbnails()[0]!.finish({ kind: 'unavailable' });
  await vi.waitFor(() =>
    expect(thumbnails().map((r) => r.id)).toEqual(['one', 'three']),
  );
  expect(store.get('one', 'Thumbnail')).toEqual({ kind: 'unavailable' });
  expect(store.get('two', 'Thumbnail')).toBeUndefined();
});

it('prefetches a visible window before highlight and keeps its frame during refresh and transient errors', async () => {
  let now = 0;
  const clock = vi.spyOn(performance, 'now').mockImplementation(() => now);
  const replies: Array<{
    id: string;
    resolve: (value: Artwork) => void;
    reject: () => void;
  }> = [];
  const image = (url: string): Artwork => ({
    kind: 'image',
    value: { url, width: 2, height: 1 },
  });
  try {
    const store = new VisibleWindowAssets({
      subscribe: async () => () => {},
      read: async (id, kind) =>
        kind === 'Thumbnail'
          ? new Promise<Artwork>((resolve, reject) =>
              replies.push({ id, resolve, reject }),
            )
          : { kind: 'unavailable' },
    });
    store.setCatalog(grants(['a', 'b']));
    store.highlight('a');
    store.show(rows('a', 'b'));
    replies[0]!.resolve(image('a1'));
    await vi.waitFor(() => expect(replies[1]?.id).toBe('b'));
    replies[1]!.resolve(image('b1'));
    await vi.waitFor(() =>
      expect(store.get('b', 'Thumbnail')).toEqual(image('b1')),
    );
    store.highlight('b');
    expect(replies).toHaveLength(2);
    store.show([]);
    store.highlight();
    now += previewRefreshMs + 1;
    store.refreshPreviews();
    expect(replies).toHaveLength(2);
    store.highlight('b');
    expect(store.get('b', 'Thumbnail')).toEqual(image('b1'));
    replies[2]!.reject();
    await vi.waitFor(() =>
      expect(store.get('b', 'Thumbnail')).toEqual(image('b1')),
    );
    store.invalidate('b', 'Thumbnail');
    await vi.waitFor(() => expect(replies[3]?.id).toBe('b'));
    replies[3]!.resolve({ kind: 'unavailable' });
    await vi.waitFor(() =>
      expect(store.get('b', 'Thumbnail')).toEqual({ kind: 'unavailable' }),
    );
    store.setCatalog(grants([]));
    expect(store.get('a', 'Thumbnail')).toBeUndefined();
  } finally {
    clock.mockRestore();
  }
});

it('bounds cached frames across searches and prefers recently revisited windows', async () => {
  const ids = Array.from({ length: 33 }, (_, index) => String(index));
  const reads: string[] = [];
  const store = new VisibleWindowAssets({
    subscribe: async () => () => {},
    read: async (id, kind) => {
      if (kind !== 'Thumbnail') return { kind: 'unavailable' };
      reads.push(id);
      return { kind: 'image', value: { url: id, width: 1, height: 1 } };
    },
  });
  store.setCatalog(grants(ids));
  for (const id of [...ids.slice(0, 32), '0', '32']) {
    store.show(rows(id));
    await Promise.resolve();
  }
  expect(reads).toEqual(ids);
  expect(store.get('0', 'Thumbnail')?.kind).toBe('image');
  expect(store.get('1', 'Thumbnail')).toBeUndefined();
  expect(store.get('32', 'Thumbnail')?.kind).toBe('image');
});

it('loads a launcher fallback only after the current window icon is unavailable and caches loaded icons across visibility changes', async () => {
  const reads: string[] = [];
  const store = new VisibleWindowAssets({
    subscribe: async () => () => {},
    read: async (id, kind) => {
      reads.push(`${id}/${kind}`);
      return id === 'no-icon'
        ? { kind: 'unavailable' }
        : { kind: 'image', value: { url: id, width: 1, height: 1 } };
    },
  });
  store.setCatalog(grants(['no-icon', 'live', 'launcher', 'unused-fallback']));
  store.show([{ iconId: 'no-icon', fallbackIconId: 'launcher' }]);
  await vi.waitFor(() =>
    expect(store.get('launcher', 'Icon')?.kind).toBe('image'),
  );
  store.show([{ iconId: 'live', fallbackIconId: 'unused-fallback' }]);
  await vi.waitFor(() => expect(store.get('live', 'Icon')?.kind).toBe('image'));
  expect(store.get('unused-fallback', 'Icon')).toBeUndefined();
  expect(store.get('launcher', 'Icon')?.kind).toBe('image');

  store.show([]);
  store.show([{ iconId: 'live', fallbackIconId: 'unused-fallback' }]);
  await Promise.resolve();
  expect(reads).toEqual(['no-icon/Icon', 'launcher/Icon', 'live/Icon']);
});

it('retries transient icon read errors instead of permanently caching unavailable', async () => {
  vi.useFakeTimers();
  try {
    let attempts = 0;
    const store = new VisibleWindowAssets({
      subscribe: async () => () => {},
      read: async (id, kind) => {
        if (kind !== 'Icon') return { kind: 'unavailable' };
        attempts += 1;
        if (attempts < 2) throw new Error('catalog asset workers are busy');
        return {
          kind: 'image',
          value: { url: `/${id}.png`, width: 48, height: 48 },
        };
      },
    });
    store.setCatalog(grants(['vscode']));
    store.show([{ iconId: 'vscode' }]);
    await Promise.resolve();
    expect(store.get('vscode', 'Icon')).toBeUndefined();

    await vi.advanceTimersByTimeAsync(250);
    expect(store.get('vscode', 'Icon')).toEqual({
      kind: 'image',
      value: { url: '/vscode.png', width: 48, height: 48 },
    });
    expect(attempts).toBe(2);
  } finally {
    vi.useRealTimers();
  }
});

it('drops an old-grant frame when the same window is granted again before capture completes', async () => {
  const finish: Array<(asset: Artwork) => void> = [];
  const store = new VisibleWindowAssets({
    subscribe: async () => () => {},
    read: async (_, kind) =>
      kind === 'Thumbnail'
        ? new Promise<Artwork>((done) => finish.push(done))
        : { kind: 'unavailable' },
  });
  store.setCatalog(grants(['w'], 'first'));
  store.show(rows('w'));
  store.setCatalog(grants(['w'], 'second'));
  finish[0]!({
    kind: 'image',
    value: { url: 'previous', width: 2, height: 1 },
  });
  await vi.waitFor(() => expect(finish).toHaveLength(2));
  expect(store.get('w', 'Thumbnail')).toBeUndefined();
  finish[1]!({ kind: 'unavailable' });
  await vi.waitFor(() =>
    expect(store.get('w', 'Thumbnail')).toEqual({ kind: 'unavailable' }),
  );
  expect(store.isDecoded('w')).toBe(false);
});
