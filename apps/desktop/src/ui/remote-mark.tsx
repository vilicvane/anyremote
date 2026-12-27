import { useId } from 'react';
import type { RemoteAppearance, RemoteAppearanceView } from '../domain/model';

export const REMOTE_COLOR_PRESETS = [
  { key: 'cobalt', hex: '#0F62FE', label: '钴蓝' },
  { key: 'emerald', hex: '#198038', label: '翡翠绿' },
  { key: 'amber', hex: '#D97706', label: '琥珀橙' },
  { key: 'rose', hex: '#DA1E28', label: '绯红' },
  { key: 'violet', hex: '#8A3FFC', label: '紫罗兰' },
  { key: 'teal', hex: '#007D79', label: '青碧' },
  { key: 'cyan', hex: '#0072C3', label: '天青' },
  { key: 'magenta', hex: '#D02670', label: '洋红' },
] as const;

export function resolveRemoteColorHex(color?: string): string {
  if (!color) return REMOTE_COLOR_PRESETS[0].hex;
  const trimmed = color.trim();
  const preset = REMOTE_COLOR_PRESETS.find(
    (item) => item.key.toLowerCase() === trimmed.toLowerCase(),
  );
  if (preset) return preset.hex;
  if (/^#[0-9a-f]{6}$/i.test(trimmed)) return trimmed.toUpperCase();
  return REMOTE_COLOR_PRESETS[0].hex;
}

function parseHexRgb(hex: string): [number, number, number] {
  const normalized = resolveRemoteColorHex(hex);
  return [
    Number.parseInt(normalized.slice(1, 3), 16),
    Number.parseInt(normalized.slice(3, 5), 16),
    Number.parseInt(normalized.slice(5, 7), 16),
  ];
}

function mixRgb(
  a: [number, number, number],
  b: [number, number, number],
  t: number,
): string {
  const r = Math.round(a[0] * (1 - t) + b[0] * t);
  const g = Math.round(a[1] * (1 - t) + b[1] * t);
  const bl = Math.round(a[2] * (1 - t) + b[2] * t);
  return `rgb(${r} ${g} ${bl})`;
}

export function isLightRemoteColor(hex: string): boolean {
  const [r, g, b] = parseHexRgb(hex);
  return 0.299 * r + 0.587 * g + 0.114 * b > 186;
}

export function nextUnusedRemoteColor(usedColors: ReadonlyArray<string>): string {
  const used = new Set(usedColors.map((c) => c.toLowerCase()));
  const found = REMOTE_COLOR_PRESETS.find(
    (preset) => !used.has(preset.key) && !used.has(preset.hex.toLowerCase()),
  );
  return (
    found?.key ??
    REMOTE_COLOR_PRESETS[usedColors.length % REMOTE_COLOR_PRESETS.length]!.key
  );
}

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
            <stop stopColor={topColor} />
            <stop offset="1" stopColor={bottomColor} />
          </linearGradient>
        </defs>
        <rect x="2" y="2" width="60" height="60" rx="14" fill={`url(#${gradId})`} />
        <path
          fill={inkColor}
          fillRule="evenodd"
          d="M17 13h30a5 5 0 0 1 5 5v28a5 5 0 0 1-5 5H17a5 5 0 0 1-5-5V18a5 5 0 0 1 5-5Zm0 4a1 1 0 0 0-1 1v5h32v-5a1 1 0 0 0-1-1Zm-1 10v19a1 1 0 0 0 1 1h6V27Zm11 0v20h20a1 1 0 0 0 1-1V27Z"
        />
        <path
          fill={titleColor}
          d="M17 17h30a1 1 0 0 1 1 1v5H16v-5a1 1 0 0 1 1-1Z"
        />
        <path
          fill={sideColor}
          d="M16 27h7v20h-6a1 1 0 0 1-1-1Z"
        />
      </svg>
    </span>
  );
}
