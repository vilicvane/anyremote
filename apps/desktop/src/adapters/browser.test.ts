import { describe, expect, it } from 'vitest';
import { BrowserGateway } from './browser';

describe('demo interaction contract', () => {
  it('reuses a mapping and preserves document selection when refocused', async () => {
    const gateway = new BrowserGateway();
    await gateway.openWindow('code-main', 'workspace-tsx');
    await gateway.openWindow('code-main');
    expect((await gateway.snapshot()).mappings).toEqual([
      { windowId: 'code-main', documentId: 'workspace-tsx' },
    ]);
    await gateway.closeWindow('code-main');
    expect((await gateway.snapshot()).mappings).toEqual([]);
  });

  it('rejects unknown windows and files belonging to a different application', async () => {
    const gateway = new BrowserGateway();
    await expect(gateway.openWindow('missing')).rejects.toThrow();
    await expect(gateway.openWindow('code-main', 'assets')).rejects.toThrow();
    expect((await gateway.snapshot()).revision).toBe(0);
  });

  it('shares playback state and wraps the playlist without starting paused audio', async () => {
    const gateway = new BrowserGateway();
    await gateway.controlMedia('focus-player', 'previous');
    expect((await gateway.snapshot()).mediaSessions[0]).toMatchObject({
      trackIndex: 2,
      playing: false,
    });
    await gateway.controlMedia('focus-player', 'toggle');
    await gateway.controlMedia('focus-player', 'next');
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
