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
