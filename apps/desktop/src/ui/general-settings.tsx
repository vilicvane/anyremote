import { useId, useLayoutEffect, useRef, useState } from 'react';
import type { SettingsTab } from '../domain/gateway';
import type { LanguagePreference } from '../domain/model';
import { useI18n } from '../i18n/context';
import { errorMessage } from '../state/directory';
import { SettingsHeader } from './settings-tabs';

export function GeneralSettingsPanel({
  showRemotes,
  showServer,
  showAutostart,
  onSelectTab,
  close,
}: {
  showRemotes: boolean;
  showServer: boolean;
  showAutostart: boolean;
  onSelectTab: (tab: SettingsTab) => void;
  close: () => void;
}) {
  const id = useId();
  const { locale, preference, settings, t, setLanguage, setAutostart } =
    useI18n();
  const headingRef = useRef<HTMLHeadingElement>(null);
  const tabRef = useRef<HTMLButtonElement>(null);
  const [working, setWorking] = useState(false);
  const [error, setError] = useState('');
  const modifier = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl';

  useLayoutEffect(() => {
    (tabRef.current ?? headingRef.current)?.focus({ preventScroll: true });
  }, []);

  async function runChange(task: () => Promise<void>) {
    if (working) return;
    setWorking(true);
    setError('');
    try {
      await task();
    } catch (cause) {
      setError(errorMessage(cause));
    } finally {
      setWorking(false);
    }
  }

  const languageOptions: { value: LanguagePreference; label: string }[] = [
    { value: 'system', label: t.general.languageSystem },
    { value: 'zh-CN', label: t.general.languageZhCn },
    { value: 'en', label: t.general.languageEn },
  ];

  return (
    <main
      className="launcher launcher-page-transition"
      aria-label={t.general.pageAria}
      onKeyDown={(e) => {
        if (
          e.key === 'Escape' &&
          !e.nativeEvent.isComposing &&
          e.keyCode !== 229 &&
          !working
        ) {
          e.preventDefault();
          close();
        }
      }}
    >
      <SettingsHeader
        activeTab="general"
        showRemotes={showRemotes}
        showServer={showServer}
        disabled={working}
        headingRef={headingRef}
        activeTabRef={tabRef}
        onSelectTab={onSelectTab}
        onClose={close}
      />

      <div className="remote-page-body">
        <div className="server-panel-stack">
          {error && (
            <p role="alert" className="server-banner server-banner-error">
              {error}
            </p>
          )}

          <section
            className="server-section"
            aria-labelledby={`${id}-language`}
          >
            <h2 id={`${id}-language`} className="server-section-title">
              {t.general.sectionLanguage}
            </h2>
            <div className="server-card general-card">
              <div className="general-setting-row">
                <div className="general-setting-copy">
                  <div className="server-service-title">
                    {t.general.languageTitle}
                  </div>
                  <div className="server-service-sub">
                    {t.general.languageDesc}
                  </div>
                  {preference === 'system' && (
                    <div className="general-setting-meta">
                      {t.general.languageCurrentSystem(locale)}
                    </div>
                  )}
                </div>
                <div
                  className="general-segmented"
                  role="radiogroup"
                  aria-label={t.general.languageTitle}
                >
                  {languageOptions.map((opt) => {
                    const checked = preference === opt.value;
                    return (
                      <button
                        key={opt.value}
                        type="button"
                        role="radio"
                        aria-checked={checked}
                        className="general-segment"
                        disabled={working}
                        onClick={() =>
                          void runChange(() => setLanguage(opt.value))
                        }
                      >
                        {opt.label}
                      </button>
                    );
                  })}
                </div>
              </div>
            </div>
          </section>

          {showAutostart && (
            <section
              className="server-section"
              aria-labelledby={`${id}-startup`}
            >
              <h2 id={`${id}-startup`} className="server-section-title">
                {t.general.sectionStartup}
              </h2>
              <div className="server-card general-card">
                <label className="server-check general-autostart-check">
                  <input
                    type="checkbox"
                    checked={Boolean(settings?.autostart)}
                    disabled={working}
                    onChange={(e) =>
                      void runChange(() => setAutostart(e.target.checked))
                    }
                  />
                  <span>
                    <span className="general-check-title">
                      {t.general.autostartLabel}
                    </span>
                    <span className="general-check-sub">
                      {t.general.autostartDesc}
                    </span>
                  </span>
                </label>
              </div>
            </section>
          )}

          <section
            className="server-section"
            aria-labelledby={`${id}-shortcuts`}
          >
            <h2 id={`${id}-shortcuts`} className="server-section-title">
              {t.general.sectionShortcuts}
            </h2>
            <div className="server-card general-shortcuts">
              <div className="general-kv-row">
                <span>{t.general.shortcutOpenLauncher}</span>
                <span className="launcher-keys">
                  <kbd>Win</kbd>
                  <kbd>R</kbd>
                </span>
              </div>
              <div className="general-kv-row">
                <span>{t.general.shortcutOpenSettings}</span>
                <span className="launcher-keys">
                  <kbd>{modifier}</kbd>
                  <kbd>,</kbd>
                </span>
              </div>
              <div className="general-kv-row">
                <span>{t.general.shortcutWindowActions}</span>
                <span className="launcher-keys">
                  <kbd>{modifier}</kbd>
                  <kbd>K</kbd>
                </span>
              </div>
              <div className="general-kv-row">
                <span>{t.general.shortcutDismiss}</span>
                <span className="launcher-keys">
                  <kbd>Esc</kbd>
                </span>
              </div>
            </div>
          </section>

          <section className="server-section" aria-labelledby={`${id}-about`}>
            <h2 id={`${id}-about`} className="server-section-title">
              {t.general.sectionAbout}
            </h2>
            <div className="server-card general-shortcuts">
              <div className="general-kv-row">
                <span>{t.general.sessionModeLabel}</span>
                <span className="general-kv-value">
                  {t.general.sessionModeValue}
                </span>
              </div>
              {settings?.buildId && (
                <div className="general-kv-row">
                  <span>{t.general.versionLabel}</span>
                  <code className="general-build-code">{settings.buildId}</code>
                </div>
              )}
            </div>
          </section>
        </div>
      </div>
    </main>
  );
}
