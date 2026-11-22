import { expect, it, vi } from 'vitest';
import { VisibleWindowAssets } from './window-assets';
import type { Artwork, AssetKind } from '../domain/model';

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
  store.highlight('old');
  store.show(['a', 'b', 'c', 'd']);
  expect(pending).toHaveLength(3);
  store.highlight('new');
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
  store.show(['w']);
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
  store.show(['one', 'two', 'three']);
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
  expect(store.get('one', 'Thumbnail')).toBeUndefined();
  expect(store.get('two', 'Thumbnail')).toBeUndefined();
});
