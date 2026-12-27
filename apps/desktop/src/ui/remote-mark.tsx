import { useId, type CSSProperties } from 'react';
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
 * Exact 24x24 solid-silhouette geometric glyph definitions shared 1:1 with the
 * native Rust SDF renderer (`apps/desktop/src-tauri/src/icons.rs::glyph_sdf`)
 * so the Settings picker, Launcher group headers, Windows taskbar anchor, and
 * mapped-window corner badges render consistently.
 */
export function RemoteGlyph({
  icon,
  style,
}: {
  icon?: string;
  style?: CSSProperties;
}) {
  const key = icon ?? 'grid';
  const maskId = useId();
  return (
    <svg viewBox="0 0 24 24" fill="none" style={style} aria-hidden="true">
      {key === 'desktop' ? (
        <g fill="currentColor">
          <rect x="3" y="3.75" width="18" height="11.5" rx="2.2" />
          <rect x="10.7" y="14.8" width="2.6" height="4.8" />
          <rect x="7.6" y="18.6" width="8.8" height="2" rx="0.9" />
        </g>
      ) : key === 'laptop' ? (
        <g fill="currentColor">
          <rect x="4.4" y="4.5" width="15.2" height="10.5" rx="2" />
          <rect x="2.2" y="16.8" width="19.6" height="2.4" rx="1.1" />
        </g>
      ) : key === 'server' ? (
        <>
          <defs>
            <mask id={maskId}>
              <rect x="0" y="0" width="24" height="24" fill="white" />
              <circle cx="7.25" cy="7.25" r="1.35" fill="black" />
              <circle cx="7.25" cy="16.75" r="1.35" fill="black" />
            </mask>
          </defs>
          <g fill="currentColor" mask={`url(#${maskId})`}>
            <rect x="3.4" y="3.9" width="17.2" height="6.7" rx="1.9" />
            <rect x="3.4" y="13.4" width="17.2" height="6.7" rx="1.9" />
          </g>
        </>
      ) : key === 'terminal' ? (
        <>
          <defs>
            <mask id={maskId}>
              <rect x="0" y="0" width="24" height="24" fill="white" />
              <g
                stroke="black"
                strokeWidth="2.1"
                strokeLinecap="round"
                strokeLinejoin="round"
                fill="none"
              >
                <polyline points="6.4 9 10 12 6.4 15" />
                <line x1="12.2" y1="15" x2="17.2" y2="15" />
              </g>
            </mask>
          </defs>
          <rect
            x="3"
            y="4.8"
            width="18"
            height="14.4"
            rx="2.4"
            fill="currentColor"
            mask={`url(#${maskId})`}
          />
        </>
      ) : key === 'spark' ? (
        <path
          d="M 12 3.4 A 8.6 8.6 0 0 0 20.6 12 A 8.6 8.6 0 0 0 12 20.6 A 8.6 8.6 0 0 0 3.4 12 A 8.6 8.6 0 0 0 12 3.4 Z"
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
