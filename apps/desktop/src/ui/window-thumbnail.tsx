import { useState } from 'react';
import type { WindowEntry } from '../domain/model';
import { useI18n } from '../i18n/context';
import { AppIcon } from './primitives';
import './window-thumbnail.css';

interface ThumbnailProps {
  entry: WindowEntry;
  decoded?: boolean;
}

export function WindowThumbnail({ entry, decoded }: ThumbnailProps) {
  return (
    <ThumbnailImage
      key={`${entry.window.id}:${entry.window.thumbnail?.url ?? ''}`}
      entry={entry}
      decoded={decoded}
    />
  );
}

const PREVIEW_MAX_WIDTH = 320;
const PREVIEW_MAX_HEIGHT = 240;

function previewDimensions(
  width: number,
  height: number,
): { width: number; height: number } {
  if (width <= 0 || height <= 0) {
    return { width: PREVIEW_MAX_WIDTH, height: PREVIEW_MAX_HEIGHT };
  }
  const scale = Math.min(
    PREVIEW_MAX_WIDTH / width,
    PREVIEW_MAX_HEIGHT / height,
  );
  return {
    width: Math.max(1, Math.round(width * scale)),
    height: Math.max(1, Math.round(height * scale)),
  };
}

function ThumbnailImage({ entry, decoded }: ThumbnailProps) {
  const { t } = useI18n();
  const [state, setState] = useState<'loading' | 'ready' | 'error'>(
    decoded ? 'ready' : 'loading',
  );
  const thumbnail = entry.window.thumbnail;
  const size =
    thumbnail && previewDimensions(thumbnail.width, thumbnail.height);

  return (
    <div className="window-thumbnail" data-state={thumbnail ? state : 'empty'}>
      {thumbnail && size && state !== 'error' && (
        <img
          className="window-thumbnail-image"
          src={thumbnail.url}
          width={size.width}
          height={size.height}
          alt={t.thumbnail.alt(entry.window.title)}
          aria-hidden={state !== 'ready'}
          draggable={false}
          decoding="async"
          onLoad={() => setState('ready')}
          onError={() => setState('error')}
        />
      )}
      {(!thumbnail || state !== 'ready') && (
        <div className="window-thumbnail-placeholder">
          <AppIcon application={entry.application} />
          <span>
            {!thumbnail
              ? t.thumbnail.empty
              : state === 'error'
                ? t.thumbnail.unavailable
                : t.thumbnail.loading}
          </span>
        </div>
      )}
    </div>
  );
}
