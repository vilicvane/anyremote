import { useId } from 'react';
import type { RemoteAppearance, RemoteAppearanceView } from '../domain/model';
import {
  isLightRemoteColor,
  mixRgb,
  parseHexRgb,
  resolveRemoteColorHex,
} from './remote-theme';

/**
 * Unified AnyRemote brand mark dynamically tinted with the Remote's chosen
 * color. Shares exact 64x64 `mark.svg` geometry and color-mixing math with
 * `apps/desktop/src-tauri/src/icons.rs` so Settings, Launcher group headers,
 * Windows taskbar anchors, and mapped-window corner badges match 1:1.
 */
export function RemoteMark({
  appearance,
  size = 20,
}: {
  appearance?: Partial<RemoteAppearanceView> & Partial<RemoteAppearance>;
  size?: number;
}) {
  const gradId = useId();
  const colorHex =
    appearance?.colorHex ?? resolveRemoteColorHex(appearance?.color);
  const base = parseHexRgb(colorHex);
  const light = isLightRemoteColor(colorHex);
  const inkRgb: [number, number, number] = light
    ? [24, 26, 30]
    : [255, 255, 255];
  const topColor = mixRgb(base, [255, 255, 255], light ? 0.08 : 0.18);
  const bottomColor = mixRgb(base, [0, 0, 0], light ? 0.16 : 0.22);
  const titleColor = mixRgb(base, inkRgb, light ? 0.22 : 0.7);
  const sideColor = mixRgb(base, inkRgb, light ? 0.12 : 0.45);
  const inkColor = light ? '#181A1E' : '#FFFFFF';

  return (
    <span
      className="remote-mark"
      style={{ width: size, height: size, backgroundColor: 'transparent' }}
      aria-hidden="true"
    >
      <svg
        viewBox="0 0 64 64"
        width={size}
        height={size}
        fill="none"
        aria-hidden="true"
      >
        <defs>
          <linearGradient
            id={gradId}
            x1="0"
            y1="0"
            x2="0.65"
            y2="1"
            gradientUnits="objectBoundingBox"
          >
            <stop style={{ stopColor: topColor }} />
            <stop offset="1" style={{ stopColor: bottomColor }} />
          </linearGradient>
        </defs>
        <rect
          x="2"
          y="2"
          width="60"
          height="60"
          rx="14"
          fill={`url(#${gradId})`}
        />
        <path
          style={{ fill: inkColor }}
          fillRule="evenodd"
          d="M17 13h30a5 5 0 0 1 5 5v28a5 5 0 0 1-5 5H17a5 5 0 0 1-5-5V18a5 5 0 0 1 5-5Zm0 4a1 1 0 0 0-1 1v5h32v-5a1 1 0 0 0-1-1Zm-1 10v19a1 1 0 0 0 1 1h6V27Zm11 0v20h20a1 1 0 0 0 1-1V27Z"
        />
        <path
          style={{ fill: titleColor }}
          d="M17 17h30a1 1 0 0 1 1 1v5H16v-5a1 1 0 0 1 1-1Z"
        />
        <path style={{ fill: sideColor }} d="M16 27h7v20h-6a1 1 0 0 1-1-1Z" />
      </svg>
    </span>
  );
}
