import {
  useCallback,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react';
import type { AppSettingsGateway } from '../domain/gateway';
import type {
  AppSettings,
  EffectiveLocale,
  LanguagePreference,
} from '../domain/model';
import { I18nContext, type I18nContextValue } from './context';
import { MESSAGES, resolveBrowserLocale } from './messages';

const LOCALE_STORAGE_KEY = 'anyremote.effectiveLocale';
const PREF_STORAGE_KEY = 'anyremote.languagePreference';

function readInitialPreference(): LanguagePreference {
  try {
    const raw = localStorage.getItem(PREF_STORAGE_KEY);
    if (raw === 'system' || raw === 'zh-CN' || raw === 'en') return raw;
  } catch {
    // Ignore storage access restrictions.
  }
  return 'system';
}

function readInitialLocale(preference: LanguagePreference): EffectiveLocale {
  if (preference === 'zh-CN' || preference === 'en') return preference;
  try {
    const raw = localStorage.getItem(LOCALE_STORAGE_KEY);
    if (raw === 'zh-CN' || raw === 'en') return raw;
  } catch {
    // Ignore storage access restrictions.
  }
  return resolveBrowserLocale();
}

function persistHint(preference: LanguagePreference, locale: EffectiveLocale) {
  try {
    localStorage.setItem(PREF_STORAGE_KEY, preference);
    localStorage.setItem(LOCALE_STORAGE_KEY, locale);
  } catch {
    // Ignore storage access restrictions.
  }
}

export function I18nProvider({
  settingsGateway,
  children,
}: {
  settingsGateway?: AppSettingsGateway;
  children: ReactNode;
}) {
  const [preference, setPreference] = useState<LanguagePreference>(
    readInitialPreference,
  );
  const [locale, setLocale] = useState<EffectiveLocale>(() =>
    readInitialLocale(readInitialPreference()),
  );
  const [settings, setSettings] = useState<AppSettings | null>(null);

  const applySettings = useCallback((next: AppSettings) => {
    setSettings(next);
    setPreference(next.language);
    setLocale(next.effectiveLanguage);
    persistHint(next.language, next.effectiveLanguage);
  }, []);

  useEffect(() => {
    document.documentElement.lang = locale;
  }, [locale]);

  useEffect(() => {
    if (!settingsGateway) return;
    let disposed = false;
    let stop: (() => void) | undefined;
    void settingsGateway
      .get()
      .then((initial) => {
        if (!disposed) applySettings(initial);
      })
      .catch(() => {});
    if (settingsGateway.subscribe) {
      void settingsGateway
        .subscribe((next) => {
          if (!disposed) applySettings(next);
        })
        .then((unlisten) => {
          if (disposed) unlisten();
          else stop = unlisten;
        })
        .catch(() => {});
    }
    return () => {
      disposed = true;
      stop?.();
    };
  }, [settingsGateway, applySettings]);

  const setLanguage = useCallback(
    async (language: LanguagePreference) => {
      const nextEffective =
        language === 'system' ? resolveBrowserLocale() : language;
      setPreference(language);
      setLocale(nextEffective);
      persistHint(language, nextEffective);
      if (settingsGateway) {
        const updated = await settingsGateway.update({ language });
        applySettings(updated);
      } else {
        setSettings((prev) =>
          prev ? { ...prev, language, effectiveLanguage: nextEffective } : null,
        );
      }
    },
    [settingsGateway, applySettings],
  );

  const setAutostart = useCallback(
    async (autostart: boolean) => {
      if (settingsGateway) {
        const updated = await settingsGateway.update({ autostart });
        applySettings(updated);
      } else {
        setSettings((prev) => (prev ? { ...prev, autostart } : null));
      }
    },
    [settingsGateway, applySettings],
  );

  const setLauncherShortcut = useCallback(
    async (launcherShortcut: string) => {
      if (settingsGateway) {
        const updated = await settingsGateway.update({ launcherShortcut });
        applySettings(updated);
      } else {
        const normalized = launcherShortcut.trim() || null;
        setSettings((prev) =>
          prev
            ? { ...prev, launcherShortcut: normalized }
            : {
                language: preference,
                effectiveLanguage: locale,
                autostart: false,
                launcherShortcut: normalized,
                microphoneDeviceId: null,
                buildId: '',
              },
        );
      }
    },
    [settingsGateway, applySettings, preference, locale],
  );

  const setMicrophoneDevice = useCallback(
    async (microphoneDeviceId: string) => {
      if (settingsGateway) {
        const updated = await settingsGateway.update({ microphoneDeviceId });
        applySettings(updated);
      } else {
        const normalized = microphoneDeviceId.trim() || null;
        setSettings((prev) =>
          prev
            ? { ...prev, microphoneDeviceId: normalized }
            : {
                language: preference,
                effectiveLanguage: locale,
                autostart: false,
                launcherShortcut: 'Win+R',
                microphoneDeviceId: normalized,
                buildId: '',
              },
        );
      }
    },
    [settingsGateway, applySettings, preference, locale],
  );

  const value = useMemo<I18nContextValue>(
    () => ({
      locale,
      preference,
      settings,
      t: MESSAGES[locale],
      setLanguage,
      setAutostart,
      setLauncherShortcut,
      setMicrophoneDevice,
      settingsGateway,
    }),
    [
      locale,
      preference,
      settings,
      setLanguage,
      setAutostart,
      setLauncherShortcut,
      setMicrophoneDevice,
      settingsGateway,
    ],
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
}
