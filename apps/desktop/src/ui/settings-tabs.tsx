import type { RefObject } from 'react';
import { ArrowLeft } from 'lucide-react';
import type { SettingsTab } from '../domain/gateway';
import { useI18n } from '../i18n/context';

export function SettingsHeader({
  activeTab,
  showRemotes,
  showServer,
  serverBadge = false,
  disabled,
  headingRef,
  activeTabRef,
  onSelectTab,
  onClose,
  trailing,
}: {
  activeTab: SettingsTab;
  showRemotes: boolean;
  showServer: boolean;
  serverBadge?: boolean;
  disabled?: boolean;
  headingRef?: RefObject<HTMLHeadingElement | null>;
  activeTabRef?: RefObject<HTMLButtonElement | null>;
  onSelectTab: (tab: SettingsTab) => void;
  onClose: () => void;
  trailing?: React.ReactNode;
}) {
  const { t } = useI18n();
  const tabs: { id: SettingsTab; label: string }[] = [
    ...(showRemotes
      ? [{ id: 'manage' as const, label: t.settingsTabs.remotes }]
      : []),
    ...(showServer
      ? [{ id: 'server' as const, label: t.settingsTabs.localServer }]
      : []),
    { id: 'general' as const, label: t.settingsTabs.general },
  ];

  const headingLabel =
    activeTab === 'manage'
      ? t.settingsTabs.manageTitle
      : activeTab === 'server'
        ? t.settingsTabs.serverTitle
        : t.settingsTabs.generalTitle;

  return (
    <header className="remote-page-heading" data-tauri-drag-region>
      <button
        type="button"
        className="launcher-clear"
        aria-label={t.settingsTabs.backToSearch}
        title={t.settingsTabs.backToSearch}
        disabled={disabled}
        onClick={onClose}
      >
        <ArrowLeft aria-hidden="true" />
      </button>
      {tabs.length > 1 ? (
        <>
          <h1 ref={headingRef} tabIndex={-1} className="launcher-sr">
            {headingLabel}
          </h1>
          <div
            className="remote-header-tabs"
            role="tablist"
            aria-label={t.settingsTabs.tabListAria}
            onKeyDown={(e) => {
              if (disabled || tabs.length < 2) return;
              if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
              const current = tabs.findIndex((item) => item.id === activeTab);
              if (current < 0) return;
              e.preventDefault();
              const delta = e.key === 'ArrowRight' ? 1 : -1;
              const next = tabs[(current + delta + tabs.length) % tabs.length]!;
              onSelectTab(next.id);
            }}
          >
            {tabs.map((tab) => {
              const selected = tab.id === activeTab;
              return (
                <button
                  key={tab.id}
                  ref={selected ? activeTabRef : undefined}
                  type="button"
                  role="tab"
                  aria-selected={selected}
                  tabIndex={selected ? 0 : -1}
                  className="remote-header-tab"
                  disabled={disabled}
                  onClick={() => {
                    if (!selected) onSelectTab(tab.id);
                  }}
                >
                  <span>{tab.label}</span>
                  {tab.id === 'server' && serverBadge && (
                    <span className="settings-badge-dot" aria-hidden="true" />
                  )}
                </button>
              );
            })}
          </div>
        </>
      ) : (
        <h1 ref={headingRef} tabIndex={-1}>
          {headingLabel}
        </h1>
      )}
      {trailing}
    </header>
  );
}
