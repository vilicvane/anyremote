import { describe, expect, it, vi } from 'vitest';
import { BrowserGateway } from '../adapters/browser';
import { DirectoryStore } from './directory';
import type { DirectorySnapshot } from '../domain/model';

describe('directory synchronization', () => {
  it('keeps a newer event when an older initial snapshot arrives later', async () => {
    const gateway = new BrowserGateway();
    const seed = await gateway.snapshot();
    let complete!: (snapshot: DirectorySnapshot) => void;
    vi.spyOn(gateway, 'snapshot').mockImplementation(
      () =>
        new Promise((resolve) => {
          complete = resolve;
        }),
    );
    const store = new DirectoryStore(gateway);
    const stop = store.connect();
    await Promise.resolve();
    await gateway.setProgress('files-main', { state: 'normal', value: 75 });
    expect(store.getSnapshot().snapshot?.revision).toBe(1);
    await vi.waitFor(() => expect(complete).toBeTypeOf('function'));
    complete(seed);
    await Promise.resolve();
    expect(
      store
        .getSnapshot()
        .snapshot?.windows.find((window) => window.id === 'files-main')
        ?.progress?.value,
    ).toBe(75);
    stop();
  });

  it('disposes a subscription that completes after its consumer unmounts', async () => {
    const gateway = new BrowserGateway();
    const unsubscribe = vi.fn();
    let subscribed!: (stop: () => void) => void;
    vi.spyOn(gateway, 'subscribe').mockImplementation(
      () =>
        new Promise((resolve) => {
          subscribed = resolve;
        }),
    );
    const store = new DirectoryStore(gateway);
    store.connect()();
    subscribed(unsubscribe);
    await Promise.resolve();
    expect(unsubscribe).toHaveBeenCalledOnce();
    expect(store.getSnapshot().snapshot).toBeNull();
  });

  it('surfaces initialization failure and supports a new connection', async () => {
    const gateway = new BrowserGateway();
    vi.spyOn(gateway, 'snapshot').mockRejectedValueOnce(
      new Error('暂时不可用'),
    );
    const store = new DirectoryStore(gateway);
    const stop = store.connect();
    await vi.waitFor(() => expect(store.getSnapshot().status).toBe('error'));
    stop();
    const stopAgain = store.connect();
    await vi.waitFor(() => expect(store.getSnapshot().status).toBe('ready'));
    stopAgain();
  });

  it('retries a failed subscription before refreshing the snapshot', async () => {
    const gateway = new BrowserGateway();
    vi.spyOn(gateway, 'subscribe').mockRejectedValueOnce(new Error('订阅失败'));
    const store = new DirectoryStore(gateway);
    const stop = store.connect();
    await vi.waitFor(() => expect(store.getSnapshot().status).toBe('error'));
    await store.refresh();
    await gateway.setProgress('files-main', { state: 'normal', value: 75 });
    expect(
      store
        .getSnapshot()
        .snapshot?.windows.find((window) => window.id === 'files-main')
        ?.progress?.value,
    ).toBe(75);
    stop();
  });
});
