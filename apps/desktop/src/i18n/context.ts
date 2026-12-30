import { createContext, useContext } from 'react';
import type { AppSettingsGateway } from '../domain/gateway';
import type {
  AppSettings,
  EffectiveLocale,
  LanguagePreference,
} from '../domain/model';
import { MESSAGES, resolveBrowserLocale, type Messages } from './messages';

export interface I18nContextValue {
  locale: EffectiveLocale;
  preference: LanguagePreference;
  settings: AppSettings | null;
  t: Messages;
  setLanguage: (language: LanguagePreference) => Promise<void>;
  setAutostart: (autostart: boolean) => Promise<void>;
  setLauncherShortcut: (shortcut: string) => Promise<void>;
  setMicrophoneDevice: (deviceId: string) => Promise<void>;
  settingsGateway?: AppSettingsGateway;
}

const defaultLocale = (): EffectiveLocale => resolveBrowserLocale();

const fallbackContext: I18nContextValue = {
  get locale() {
    return defaultLocale();
  },
  preference: 'system',
  settings: null,
  get t() {
    return MESSAGES[defaultLocale()];
  },
  setLanguage: async () => {},
  setAutostart: async () => {},
  setLauncherShortcut: async () => {},
  setMicrophoneDevice: async () => {},
};

export const I18nContext = createContext<I18nContextValue>(fallbackContext);

export function useI18n(): I18nContextValue {
  return useContext(I18nContext);
}
