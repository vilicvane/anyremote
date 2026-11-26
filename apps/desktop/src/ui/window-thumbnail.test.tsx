import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { BrowserGateway } from '../adapters/browser';
import { windowEntries } from '../domain/model';
import { WindowThumbnail } from './window-thumbnail';

describe('window thumbnail', () => {
  it('displays a predecoded selection in the first render', async () => {
    const entries = windowEntries(await new BrowserGateway().snapshot());
    const view = render(<WindowThumbnail entry={entries[0]!} decoded />);
    view.rerender(<WindowThumbnail entry={entries[1]!} decoded />);
    expect(screen.getByRole('img')).toHaveAttribute(
      'src',
      entries[1]!.window.thumbnail?.url,
    );
    expect(screen.queryByText('正在加载预览…')).not.toBeInTheDocument();
  });

  it('never displays a previous window image when the next image has not loaded', async () => {
    const entries = windowEntries(await new BrowserGateway().snapshot());
    const first = entries[0]!;
    const next = entries[1]!;
    const view = render(<WindowThumbnail entry={first} />);
    const oldImage = view.container.querySelector(
      'img.window-thumbnail-image',
    )!;
    fireEvent.load(oldImage);
    expect(screen.getByRole('img')).toHaveAttribute(
      'src',
      first.window.thumbnail?.url,
    );

    view.rerender(<WindowThumbnail entry={next} />);
    expect(screen.queryByRole('img')).not.toBeInTheDocument();
    fireEvent.load(oldImage);
    expect(screen.getByText('正在加载预览…')).toBeInTheDocument();
    const newImage = view.container.querySelector(
      'img.window-thumbnail-image',
    )!;
    fireEvent.load(newImage);
    expect(screen.getByRole('img')).toHaveAttribute(
      'src',
      next.window.thumbnail?.url,
    );
  });

  it('handles unavailable images and can recover when a new image arrives for the same window', async () => {
    const entry = windowEntries(await new BrowserGateway().snapshot())[0]!;
    const view = render(<WindowThumbnail entry={entry} />);
    fireEvent.error(
      view.container.querySelector('img.window-thumbnail-image')!,
    );
    expect(screen.getByText('预览暂不可用')).toBeInTheDocument();

    view.rerender(
      <WindowThumbnail
        entry={{ ...entry, window: { ...entry.window, thumbnail: null } }}
      />,
    );
    expect(screen.getByText('暂无窗口预览')).toBeInTheDocument();
    view.rerender(
      <WindowThumbnail
        entry={{
          ...entry,
          window: {
            ...entry.window,
            thumbnail: { ...entry.window.thumbnail!, url: '/new-preview.svg' },
          },
        }}
      />,
    );
    fireEvent.load(view.container.querySelector('img.window-thumbnail-image')!);
    expect(screen.getByRole('img')).toHaveAttribute('src', '/new-preview.svg');
    expect(screen.queryByText('预览暂不可用')).not.toBeInTheDocument();
  });
});
