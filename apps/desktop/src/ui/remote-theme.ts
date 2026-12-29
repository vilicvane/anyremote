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

export interface RemoteThemeTokens {
  colorHex: string;
  accentLight: string;
  accentDark: string;
  primary: string;
  primaryHover: string;
  primaryInk: '#FFFFFF' | '#161616';
  primaryKbdBorder: string;
}

/**
 * Default brand accent tokens sampled from the blue band of the Lemon Mist ->
 * Aqua -> Violet brand logo (`#C8E66B -> #3AB6DB -> #7454EC`) when no Remote is
 * selected.
 */
export const BRAND_DEFAULT_THEME: RemoteThemeTokens = {
  colorHex: '#4E94E1',
  accentLight: '#2470C9',
  accentDark: '#5AA6EB',
  primary: '#2873CC',
  primaryHover: '#1F5FB0',
  primaryInk: '#FFFFFF',
  primaryKbdBorder: 'rgb(255 255 255 / 0.3)',
};

const PRESET_THEMES: Record<
  string,
  Omit<RemoteThemeTokens, 'colorHex' | 'primaryKbdBorder'>
> = {
  '#0F62FE': {
    accentLight: '#0F62FE',
    accentDark: '#4589FF',
    primary: '#0F62FE',
    primaryHover: '#0353E9',
    primaryInk: '#FFFFFF',
  },
  '#198038': {
    accentLight: '#198038',
    accentDark: '#42BE65',
    primary: '#198038',
    primaryHover: '#0E6027',
    primaryInk: '#FFFFFF',
  },
  '#D97706': {
    accentLight: '#B45309',
    accentDark: '#F59E0B',
    primary: '#B45309',
    primaryHover: '#92400E',
    primaryInk: '#FFFFFF',
  },
  '#DA1E28': {
    accentLight: '#DA1E28',
    accentDark: '#FF6B72',
    primary: '#DA1E28',
    primaryHover: '#B81921',
    primaryInk: '#FFFFFF',
  },
  '#8A3FFC': {
    accentLight: '#8A3FFC',
    accentDark: '#A56EFF',
    primary: '#8A3FFC',
    primaryHover: '#6929C4',
    primaryInk: '#FFFFFF',
  },
  '#007D79': {
    accentLight: '#007D79',
    accentDark: '#08BDBA',
    primary: '#007D79',
    primaryHover: '#005D5D',
    primaryInk: '#FFFFFF',
  },
  '#0072C3': {
    accentLight: '#0072C3',
    accentDark: '#33B1FF',
    primary: '#0072C3',
    primaryHover: '#00539A',
    primaryInk: '#FFFFFF',
  },
  '#D02670': {
    accentLight: '#D02670',
    accentDark: '#FF7EB6',
    primary: '#D02670',
    primaryHover: '#9F1853',
    primaryInk: '#FFFFFF',
  },
};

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

export function parseHexRgb(hex: string): [number, number, number] {
  const normalized = resolveRemoteColorHex(hex);
  return [
    Number.parseInt(normalized.slice(1, 3), 16),
    Number.parseInt(normalized.slice(3, 5), 16),
    Number.parseInt(normalized.slice(5, 7), 16),
  ];
}

export function mixRgb(
  a: [number, number, number],
  b: [number, number, number],
  t: number,
): string {
  const r = Math.round(a[0] * (1 - t) + b[0] * t);
  const g = Math.round(a[1] * (1 - t) + b[1] * t);
  const bl = Math.round(a[2] * (1 - t) + b[2] * t);
  return `rgb(${r} ${g} ${bl})`;
}

function rgbToHex([r, g, b]: [number, number, number]): string {
  const hex = (n: number) =>
    Math.max(0, Math.min(255, Math.round(n)))
      .toString(16)
      .padStart(2, '0');
  return `#${hex(r)}${hex(g)}${hex(b)}`.toUpperCase();
}

function mixRgbTuple(
  a: [number, number, number],
  b: [number, number, number],
  t: number,
): [number, number, number] {
  return [
    Math.round(a[0] * (1 - t) + b[0] * t),
    Math.round(a[1] * (1 - t) + b[1] * t),
    Math.round(a[2] * (1 - t) + b[2] * t),
  ];
}

function linearizeChannel(channel: number): number {
  const c = channel / 255;
  return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

function relativeLuminance([r, g, b]: [number, number, number]): number {
  return (
    0.2126 * linearizeChannel(r) +
    0.7152 * linearizeChannel(g) +
    0.0722 * linearizeChannel(b)
  );
}

export function contrastRatio(
  a: [number, number, number],
  b: [number, number, number],
): number {
  const la = relativeLuminance(a);
  const lb = relativeLuminance(b);
  return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
}

function ensureContrast(
  base: [number, number, number],
  background: [number, number, number],
  toward: [number, number, number],
  minRatio: number,
): [number, number, number] {
  if (contrastRatio(base, background) >= minRatio) return base;
  let lo = 0;
  let hi = 1;
  for (let i = 0; i < 12; i++) {
    const mid = (lo + hi) / 2;
    if (contrastRatio(mixRgbTuple(base, toward, mid), background) >= minRatio) {
      hi = mid;
    } else {
      lo = mid;
    }
  }
  return mixRgbTuple(base, toward, hi);
}

/**
 * Derives accessible Carbon light/dark launcher accent and primary CTA tokens
 * for any remote appearance color (8 curated presets plus arbitrary custom hex).
 */
export function resolveRemoteTheme(
  appearance?: Partial<RemoteAppearanceView> & Partial<RemoteAppearance>,
): RemoteThemeTokens {
  if (!appearance?.colorHex && !appearance?.color) {
    return BRAND_DEFAULT_THEME;
  }
  const colorHex =
    appearance?.colorHex?.toUpperCase() ??
    resolveRemoteColorHex(appearance?.color);
  const preset = PRESET_THEMES[colorHex];
  if (preset) {
    return {
      colorHex,
      ...preset,
      primaryKbdBorder:
        preset.primaryInk === '#FFFFFF'
          ? 'rgb(255 255 255 / 0.3)'
          : 'rgb(22 22 22 / 0.28)',
    };
  }

  const base = parseHexRgb(colorHex);
  const white: [number, number, number] = [255, 255, 255];
  const black: [number, number, number] = [0, 0, 0];
  const darkSurface: [number, number, number] = [38, 38, 38];
  const darkInk: [number, number, number] = [22, 22, 22];

  const accentLight = rgbToHex(ensureContrast(base, white, black, 4.5));
  const accentDark = rgbToHex(ensureContrast(base, darkSurface, white, 4.5));

  const whiteContrast = contrastRatio(base, white);
  const darkContrast = contrastRatio(base, darkInk);
  const useDarkInk =
    whiteContrast < 4.5 &&
    darkContrast >= 4.5 &&
    relativeLuminance(base) > 0.35;

  const primaryRgb = useDarkInk
    ? ensureContrast(base, darkInk, white, 4.5)
    : ensureContrast(base, white, black, 4.5);
  const hoverRgb = useDarkInk
    ? ensureContrast(mixRgbTuple(primaryRgb, black, 0.1), darkInk, white, 4.5)
    : ensureContrast(mixRgbTuple(primaryRgb, black, 0.16), white, black, 4.5);
  const primaryInk: '#FFFFFF' | '#161616' = useDarkInk ? '#161616' : '#FFFFFF';

  return {
    colorHex,
    accentLight,
    accentDark,
    primary: rgbToHex(primaryRgb),
    primaryHover: rgbToHex(hoverRgb),
    primaryInk,
    primaryKbdBorder:
      primaryInk === '#FFFFFF'
        ? 'rgb(255 255 255 / 0.3)'
        : 'rgb(22 22 22 / 0.28)',
  };
}

export function isLightRemoteColor(hex: string): boolean {
  const [r, g, b] = parseHexRgb(hex);
  return 0.299 * r + 0.587 * g + 0.114 * b > 186;
}

export function nextUnusedRemoteColor(
  usedColors: ReadonlyArray<string>,
): string {
  const used = new Set(usedColors.map((c) => c.toLowerCase()));
  const found = REMOTE_COLOR_PRESETS.find(
    (preset) => !used.has(preset.key) && !used.has(preset.hex.toLowerCase()),
  );
  return (
    found?.key ??
    REMOTE_COLOR_PRESETS[usedColors.length % REMOTE_COLOR_PRESETS.length]!.key
  );
}
