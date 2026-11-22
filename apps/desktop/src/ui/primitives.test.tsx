import { fireEvent, render } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { BrowserGateway } from '../adapters/browser';
import { AppIcon } from './primitives';

describe('application icon', () => {
  it('uses Lucide when artwork is unavailable and retries when the source changes', async () => {
    const { applications } = await new BrowserGateway().snapshot();
    const app = applications[0]!;
    const view = render(<AppIcon application={app} />);
    const image = view.container.querySelector('img')!;
    expect(image).toHaveAttribute('src', app.iconUrl);
    fireEvent.error(image);
    expect(view.container.querySelector('svg.app-icon')).toHaveAttribute(
      'aria-hidden',
      'true',
    );
    view.rerender(
      <AppIcon application={{ ...app, iconUrl: '/updated.png' }} />,
    );
    expect(view.container.querySelector('img')).toHaveAttribute(
      'src',
      '/updated.png',
    );
  });
});
