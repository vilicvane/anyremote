import { useState } from 'react';
import type { WindowEntry } from '../domain/model';
import { AppIcon } from './primitives';
import './window-thumbnail.css';

export function WindowThumbnail({ entry }: { entry: WindowEntry }) {
  return (
    <ThumbnailImage
      key={`${entry.window.id}:${entry.window.thumbnail?.url ?? ''}`}
      entry={entry}
    />
  );
}

function ThumbnailImage({ entry }: { entry: WindowEntry }) {
  const [state, setState] = useState<'loading' | 'ready' | 'error'>('loading');
  const thumbnail = entry.window.thumbnail;

  return (
    <div className="window-thumbnail" data-state={thumbnail ? state : 'empty'}>
      {thumbnail && state !== 'error' && (
        <img
          className="window-thumbnail-image"
          src={thumbnail.url}
          width={thumbnail.width}
          height={thumbnail.height}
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
