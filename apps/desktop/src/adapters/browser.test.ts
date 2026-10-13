import { describe, expect, it } from 'vitest';
import { BrowserGateway } from './browser';

describe('demo interaction contract', () => {
  it('dismisses only the launcher and preserves a newly opened mapping route', async () => {
    const gateway = new BrowserGateway();
    await gateway.dismissLauncher();
    expect(location.hash).toBe('#launcher-closed');
    await gateway.showLibrary();
    expect(location.hash).toBe('');
    await gateway.openWindow('code-main');
    await gateway.dismissLauncher();
    expect(location.hash).toBe('#window/code-main');
  });

  it('notifies launcher activation until the listener is disposed', async () => {
    const gateway = new BrowserGateway();
    let activations = 0;
    const unsubscribe = await gateway.subscribeLauncherActivation(() => {
      activations += 1;
    });
    await gateway.showLibrary();
    expect(activations).toBe(1);
    unsubscribe();
    await gateway.showLibrary();
    expect(activations).toBe(1);
  });

  it('reuses a mapping without changing the snapshot when refocused', async () => {
    const gateway = new BrowserGateway();
    await gateway.openWindow('code-main');
    const revision = (await gateway.snapshot()).revision;
    await gateway.openWindow('code-main');
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'code-main' },
    ]);
    expect((await gateway.snapshot()).revision).toBe(revision);
    await gateway.closeWindow('code-main');
    expect((await gateway.snapshot()).mappings).toEqual([]);
  });

  it('rejects unknown windows without creating a mapping', async () => {
    const gateway = new BrowserGateway();
    await expect(gateway.openWindow('missing')).rejects.toThrow();
    expect((await gateway.snapshot()).revision).toBe(0);
    expect((await gateway.snapshot()).mappings).toEqual([]);
  });

  it('rejects windows whose backend has disconnected', async () => {
    const gateway = new BrowserGateway();
    const snapshot = await gateway.snapshot();
    snapshot.backends[0]!.status = 'offline';
    await expect(gateway.openWindow('code-main')).rejects.toThrow('后端已离线');
    expect((await gateway.snapshot()).revision).toBe(0);
    expect((await gateway.snapshot()).mappings).toEqual([]);
  });

  it('shares playback state and wraps the playlist without starting paused audio', async () => {
    const gateway = new BrowserGateway();
    const snapshot = await gateway.snapshot();
    snapshot.mediaSessions = [
      {
        id: 'test-player',
        applicationId: 'music',
        playing: false,
        trackIndex: 0,
        tracks: ['First', 'Second', 'Third'].map((title) => ({
          title,
          artist: 'Test artist',
          duration: '3:00',
        })),
      },
    ];
    await gateway.controlMedia('test-player', 'previous');
    expect((await gateway.snapshot()).mediaSessions[0]).toMatchObject({
      trackIndex: 2,
      playing: false,
    });
    await gateway.controlMedia('test-player', 'toggle');
    await gateway.controlMedia('test-player', 'next');
    expect((await gateway.snapshot()).mediaSessions[0]).toMatchObject({
      trackIndex: 0,
      playing: true,
    });
  });

  it('does not mutate state when progress is invalid or unsupported', async () => {
    const gateway = new BrowserGateway();
    await expect(
      gateway.setProgress('code-main', { state: 'normal', value: 50 }),
    ).rejects.toThrow();
    await expect(
      gateway.setProgress('files-main', { state: 'normal', value: 101 }),
    ).rejects.toThrow();
    expect(
      (await gateway.snapshot()).windows.find(
        (window) => window.id === 'files-main',
      )?.progress?.value,
    ).toBe(64);
  });
});
