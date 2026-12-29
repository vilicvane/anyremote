import { describe, expect, it } from 'vitest';
import {
  REMOTE_COLOR_PRESETS,
  contrastRatio,
  resolveRemoteTheme,
} from './remote-theme';

function hexToRgb(hex: string): [number, number, number] {
  return [
    Number.parseInt(hex.slice(1, 3), 16),
    Number.parseInt(hex.slice(3, 5), 16),
    Number.parseInt(hex.slice(5, 7), 16),
  ];
}

describe('resolveRemoteTheme', () => {
  it('defaults to brand Iris-Violet tokens harmonized with the gradient logo when appearance is omitted', () => {
    const white: [number, number, number] = [255, 255, 255];
    const darkSurface: [number, number, number] = [38, 38, 38];
    const theme = resolveRemoteTheme();
    expect(theme.accentLight).toBe('#5D42D6');
    expect(theme.accentDark).toBe('#9482FF');
    expect(theme.primary).toBe('#6448DF');
    expect(theme.primaryHover).toBe('#5338C9');
    expect(theme.primaryInk).toBe('#FFFFFF');
    expect(
      contrastRatio(hexToRgb(theme.accentLight), white),
    ).toBeGreaterThanOrEqual(4.5);
    expect(
      contrastRatio(hexToRgb(theme.accentDark), darkSurface),
    ).toBeGreaterThanOrEqual(4.5);
    expect(
      contrastRatio(hexToRgb(theme.primary), white),
    ).toBeGreaterThanOrEqual(4.5);
  });

  it('meets WCAG AA 4.5:1 contrast across all 8 Carbon presets in light and dark modes', () => {
    const white: [number, number, number] = [255, 255, 255];
    const darkSurface: [number, number, number] = [38, 38, 38];

    for (const preset of REMOTE_COLOR_PRESETS) {
      const theme = resolveRemoteTheme({ color: preset.key });
      const ink = hexToRgb(theme.primaryInk);
      expect(
        contrastRatio(hexToRgb(theme.accentLight), white),
      ).toBeGreaterThanOrEqual(4.5);
      expect(
        contrastRatio(hexToRgb(theme.accentDark), darkSurface),
      ).toBeGreaterThanOrEqual(4.5);
      expect(
        contrastRatio(hexToRgb(theme.primary), ink),
      ).toBeGreaterThanOrEqual(4.5);
      expect(
        contrastRatio(hexToRgb(theme.primaryHover), ink),
      ).toBeGreaterThanOrEqual(4.5);
    }
  });

  it('derives accessible light, dark, and primary button tokens for custom hex colors', () => {
    const white: [number, number, number] = [255, 255, 255];
    const darkSurface: [number, number, number] = [38, 38, 38];

    for (const hex of ['#FACC15', '#1E3A8A', '#EC4899', '#A3E635', '#111827']) {
      const theme = resolveRemoteTheme({ color: hex });
      const ink = hexToRgb(theme.primaryInk);
      expect(
        contrastRatio(hexToRgb(theme.accentLight), white),
      ).toBeGreaterThanOrEqual(4.5);
      expect(
        contrastRatio(hexToRgb(theme.accentDark), darkSurface),
      ).toBeGreaterThanOrEqual(4.5);
      expect(
        contrastRatio(hexToRgb(theme.primary), ink),
      ).toBeGreaterThanOrEqual(4.5);
      expect(
        contrastRatio(hexToRgb(theme.primaryHover), ink),
      ).toBeGreaterThanOrEqual(4.5);
    }

    // Light yellow keeps dark ink instead of muddy darkening.
    expect(resolveRemoteTheme({ color: '#FACC15' }).primaryInk).toBe('#161616');
  });
});
