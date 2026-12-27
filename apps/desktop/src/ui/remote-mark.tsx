import {
  Laptop,
  LayoutGrid,
  Monitor,
  Server,
  Sparkles,
  Terminal,
  type LucideIcon,
} from 'lucide-react';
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
  Icon: LucideIcon;
}> = [
  { key: 'grid', label: '窗格', Icon: LayoutGrid },
  { key: 'desktop', label: '桌面', Icon: Monitor },
  { key: 'laptop', label: '笔记本', Icon: Laptop },
  { key: 'server', label: '服务器', Icon: Server },
  { key: 'terminal', label: '终端', Icon: Terminal },
  { key: 'spark', label: '星标', Icon: Sparkles },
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

export function nextUnusedRemoteColor(usedColors: ReadonlyArray<string>): string {
  const used = new Set(usedColors.map((c) => c.toLowerCase()));
  const found = REMOTE_COLOR_PRESETS.find(
    (preset) => !used.has(preset.key) && !used.has(preset.hex.toLowerCase()),
  );
  return found?.key ?? REMOTE_COLOR_PRESETS[usedColors.length % REMOTE_COLOR_PRESETS.length]!.key;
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
  const iconEntry =
    REMOTE_ICON_PRESETS.find((item) => item.key === appearance?.icon) ??
    REMOTE_ICON_PRESETS[0]!;
  const Icon = iconEntry.Icon;
  const glyphSize = Math.max(10, Math.round(size * 0.6));
  const radius = Math.max(4, Math.round(size * 0.24));
  return (
    <span
      className="remote-mark"
      style={{
        width: size,
        height: size,
        borderRadius: radius,
        backgroundColor: colorHex,
      }}
      aria-hidden="true"
    >
      <Icon
        style={{ width: glyphSize, height: glyphSize }}
        strokeWidth={2.1}
        aria-hidden="true"
      />
    </span>
  );
}
