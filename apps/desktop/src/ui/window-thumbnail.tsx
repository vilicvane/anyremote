import { useState } from 'react';
import type { WindowEntry } from '../domain/model';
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
const PREVIEW_MAX_HEIGHT = 220;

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
          alt={`${entry.window.title}的缩略图`}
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
              ? '暂无窗口预览'
              : state === 'error'
                ? '预览暂不可用'
                : '正在加载预览…'}
          </span>
        </div>
      )}
    </div>
  );
}
