import type { CSSProperties } from 'react';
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

export const REMOTE_ICON_PRESETS: ReadonlyArray<{
  key: string;
  label: string;
}> = [
  { key: 'grid', label: '窗格' },
  { key: 'desktop', label: '桌面' },
  { key: 'laptop', label: '笔记本' },
  { key: 'server', label: '服务器' },
  { key: 'terminal', label: '终端' },
  { key: 'spark', label: '星标' },
];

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

export function isLightRemoteColor(hex: string): boolean {
  const normalized = resolveRemoteColorHex(hex);
  const r = Number.parseInt(normalized.slice(1, 3), 16);
  const g = Number.parseInt(normalized.slice(3, 5), 16);
  const b = Number.parseInt(normalized.slice(5, 7), 16);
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
 * Exact 24x24 geometric glyph definitions shared 1:1 with the native Rust SDF
 * renderer (`apps/desktop/src-tauri/src/icons.rs::glyph_sdf`) so the Settings
 * picker, Launcher group headers, Windows taskbar anchor, and mapped-window
 * corner badges render identically.
 */
export function RemoteGlyph({
  icon,
  style,
}: {
  icon?: string;
  style?: CSSProperties;
}) {
  const key = icon ?? 'grid';
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      style={style}
      aria-hidden="true"
    >
      {key === 'desktop' ? (
        <g
          stroke="currentColor"
          strokeWidth="2.1"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <rect x="3" y="4" width="18" height="12" rx="2" />
          <line x1="12" y1="16" x2="12" y2="20" />
          <line x1="8" y1="20" x2="16" y2="20" />
        </g>
      ) : key === 'laptop' ? (
        <g
          stroke="currentColor"
          strokeWidth="2.1"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <rect x="4.5" y="5" width="15" height="10.5" rx="1.8" />
          <line x1="2.5" y1="19" x2="21.5" y2="19" />
        </g>
      ) : key === 'server' ? (
        <g>
          <rect
            x="3.5"
            y="4"
            width="17"
            height="6.5"
            rx="1.8"
            stroke="currentColor"
            strokeWidth="2.1"
          />
          <rect
            x="3.5"
            y="13.5"
            width="17"
            height="6.5"
            rx="1.8"
            stroke="currentColor"
            strokeWidth="2.1"
          />
          <circle cx="7.25" cy="7.25" r="1.15" fill="currentColor" />
          <circle cx="7.25" cy="16.75" r="1.15" fill="currentColor" />
        </g>
      ) : key === 'terminal' ? (
        <g
          stroke="currentColor"
          strokeWidth="2.1"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <polyline points="4.5 7 10 12 4.5 17" />
          <line x1="12.5" y1="17" x2="19.5" y2="17" />
        </g>
      ) : key === 'spark' ? (
        <path
          d="M 12 3.5 A 8.5 8.5 0 0 0 20.5 12 A 8.5 8.5 0 0 0 12 20.5 A 8.5 8.5 0 0 0 3.5 12 A 8.5 8.5 0 0 0 12 3.5 Z"
          fill="currentColor"
        />
      ) : (
        <g fill="currentColor">
          <rect x="3.5" y="3.5" width="7" height="7" rx="1.8" />
          <rect x="13.5" y="3.5" width="7" height="7" rx="1.8" />
          <rect x="3.5" y="13.5" width="7" height="7" rx="1.8" />
          <rect x="13.5" y="13.5" width="7" height="7" rx="1.8" />
        </g>
      )}
    </svg>
  );
}

export function RemoteMark({
  appearance,
  iconUrl,
  size = 20,
}: {
  appearance?: Partial<RemoteAppearanceView> & Partial<RemoteAppearance>;
  iconUrl?: string | null;
  size?: number;
}) {
  const resolvedUrl = iconUrl ?? appearance?.iconUrl ?? null;
  if (resolvedUrl) {
    return (
      <span
        className="remote-mark remote-mark-custom"
        style={{ width: size, height: size }}
        aria-hidden="true"
      >
        <img src={resolvedUrl} alt="" width={size} height={size} draggable={false} />
      </span>
    );
  }
  const colorHex =
    appearance?.colorHex ?? resolveRemoteColorHex(appearance?.color);
  const glyphSize = Math.max(10, Math.round(size * 0.62));
  const radius = Math.max(4, Math.round(size * 0.24));
  const ink = isLightRemoteColor(colorHex) ? '#161616' : '#ffffff';
  return (
    <span
      className="remote-mark"
      style={{
        width: size,
        height: size,
        borderRadius: radius,
        backgroundColor: colorHex,
        color: ink,
      }}
      aria-hidden="true"
    >
      <RemoteGlyph
        icon={appearance?.icon}
        style={{ width: glyphSize, height: glyphSize }}
      />
    </span>
  );
}
