import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import {
  ChevronDown,
  ChevronUp,
  Copy,
  Download,
  KeyRound,
  RefreshCw,
} from 'lucide-react';
import type { LocalServerGateway, SettingsTab } from '../domain/gateway';
import type { LocalServerSnapshot, ServerConfigDraft } from '../domain/model';
import { useI18n } from '../i18n/context';
import { errorMessage } from '../state/directory';
import { SettingsHeader } from './settings-tabs';

function toDraft(
  snapshot: LocalServerSnapshot,
  overrides: Partial<ServerConfigDraft> = {},
): ServerConfigDraft {
  return {
    enabled: snapshot.config.enabled,
    serverName: snapshot.config.serverName,
    listenAddress: snapshot.config.listenAddress,
    allowDesktop: snapshot.config.allowDesktop,
    allowAppSearch: snapshot.config.allowAppSearch,
    allowLaunchByPath: snapshot.config.allowLaunchByPath,
    allowAppAudio: snapshot.config.allowAppAudio,
    allowClipboardExchange: snapshot.config.allowClipboardExchange,
    allowPasskey: snapshot.config.allowPasskey,
    autoRearmExclusive: snapshot.config.autoRearmExclusive,
    exclusiveUser: snapshot.config.exclusiveUser ?? undefined,
    exclusiveDomain: snapshot.config.exclusiveDomain ?? undefined,
    ...overrides,
  };
}

export function ServerPanel({
  localServer,
  showRemotes = false,
  onSelectTab,
  close,
}: {
  localServer: LocalServerGateway;
  showRemotes?: boolean;
  onSelectTab: (tab: SettingsTab) => void;
  close: () => void;
}) {
  const { t } = useI18n();
  const id = useId();
  const headingRef = useRef<HTMLHeadingElement>(null);
  const tabRef = useRef<HTMLButtonElement>(null);
  const liveRef = useRef(false);
  const busyRef = useRef(false);

  const [snapshot, setSnapshot] = useState<LocalServerSnapshot | null>(null);
  const [serverName, setServerName] = useState('');
  const [listenAddress, setListenAddress] = useState('');
  const [exclusiveUser, setExclusiveUser] = useState('');
  const [exclusiveDomain, setExclusiveDomain] = useState('.');
  const [password, setPassword] = useState('');
  const [working, setWorking] = useState(false);
  const [editingService, setEditingService] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [serviceFeedback, setServiceFeedback] = useState<{
    kind: 'ok' | 'error';
    text: string;
  } | null>(null);

  function applySnapshot(next: LocalServerSnapshot, syncFields = false) {
    setSnapshot(next);
    if (syncFields) {
      setServerName(next.config.serverName);
      setListenAddress(next.config.listenAddress);
      setExclusiveUser(next.config.exclusiveUser ?? '');
      setExclusiveDomain(next.config.exclusiveDomain ?? '.');
    }
  }

  useLayoutEffect(() => {
    liveRef.current = true;
    (tabRef.current ?? headingRef.current)?.focus({ preventScroll: true });
    void localServer
      .snapshot()
      .then((initial) => {
        if (liveRef.current) applySnapshot(initial, true);
      })
      .catch((cause: unknown) => {
        if (liveRef.current) setError(errorMessage(cause));
      });

    return () => {
      liveRef.current = false;
    };
  }, [localServer]);

  useEffect(() => {
    let disposed = false;
    let stopWatcher: (() => void) | undefined;

    const reload = () => {
      void localServer
        .snapshot()
        .then((latest) => {
          if (!disposed && liveRef.current) applySnapshot(latest, false);
        })
        .catch(() => {});
    };

    if (localServer.subscribeChanged) {
      void localServer
        .subscribeChanged(reload)
        .then((stop) => {
          if (disposed) stop();
          else stopWatcher = stop;
        })
        .catch(() => {});
    }

    window.addEventListener('focus', reload);

    return () => {
      disposed = true;
      stopWatcher?.();
      window.removeEventListener('focus', reload);
    };
  }, [localServer]);

  async function runOp(
    task: () => Promise<LocalServerSnapshot | void>,
    message = '',
    syncFields = false,
  ) {
    if (busyRef.current) return;
    busyRef.current = true;
    setWorking(true);
    setError('');
    if (message) setNotice('');
    try {
      const next = await task();
      if (liveRef.current) {
        if (next) applySnapshot(next, syncFields);
        if (message) setNotice(message);
      }
    } catch (cause) {
      if (liveRef.current) setError(errorMessage(cause));
    } finally {
      busyRef.current = false;
      if (liveRef.current) setWorking(false);
    }
  }

  async function copyText(value: string, label: string) {
    try {
      await navigator.clipboard.writeText(value);
      if (liveRef.current) setNotice(t.server.copied(label));
    } catch {
      if (liveRef.current) setError(t.server.copyFailed(label));
    }
  }

  function updateConfig(overrides: Partial<ServerConfigDraft>) {
    if (!snapshot) return;
    void runOp(() =>
      localServer.saveConfig(
        toDraft(snapshot, {
          serverName: serverName.trim() || snapshot.config.serverName,
          listenAddress: listenAddress.trim() || snapshot.config.listenAddress,
          ...overrides,
        }),
      ),
    );
  }

  const endpointDirty =
    !!snapshot &&
    (serverName.trim() !== snapshot.config.serverName ||
      listenAddress.trim() !== snapshot.config.listenAddress);

  const needsExclusiveSetup = !!snapshot && !snapshot.exclusiveReadiness.ready;
  const showServiceForm = needsExclusiveSetup || editingService;

  return (
    <main
      className="launcher launcher-page-transition"
      aria-label={t.server.pageAria}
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
        activeTab="server"
        showRemotes={showRemotes}
        showServer={true}
        serverBadge={Boolean(
          snapshot?.exclusiveReadiness.serviceUpdateAvailable,
        )}
        disabled={working}
        headingRef={headingRef}
        activeTabRef={tabRef}
        onSelectTab={onSelectTab}
        onClose={close}
        trailing={
          <button
            type="button"
            className="launcher-clear"
            aria-label={t.server.refreshAria}
            title={t.server.refreshTitle}
            disabled={working}
            onClick={() => void runOp(() => localServer.snapshot(), '', true)}
          >
            <RefreshCw aria-hidden="true" />
          </button>
        }
      />

      <div className="remote-page-body">
        <div className="server-panel-stack">
          {error && (
            <p role="alert" className="server-banner server-banner-error">
              {error}
            </p>
          )}
          {notice && !error && (
            <p role="status" className="server-banner">
              {notice}
            </p>
          )}
          {snapshot?.exclusiveReadiness.serviceUpdateAvailable && (
            <div role="status" className="server-banner server-banner-update">
              <div className="server-update-copy">
                <div className="server-update-title">
                  {t.server.updateBannerTitle}
                </div>
                <p className="server-update-body">
                  {t.server.updateBannerBody(
                    snapshot.exclusiveReadiness.serviceUpdateReasons ?? [],
                  )}
                </p>
              </div>
              <button
                type="button"
                className="launcher-footer-button launcher-primary"
                disabled={working}
                onClick={() =>
                  void runOp(
                    () =>
                      localServer.setupService({
                        exclusiveUser:
                          exclusiveUser.trim() ||
                          snapshot.config.exclusiveUser ||
                          undefined,
                        exclusiveDomain:
                          exclusiveDomain.trim() ||
                          snapshot.config.exclusiveDomain ||
                          undefined,
                        enableRds: true,
                      }),
                    t.server.updateBannerDone,
                    true,
                  )
                }
              >
                {t.server.updateBannerAction}
              </button>
            </div>
          )}
          {snapshot &&
            snapshot.exclusiveReadiness.hostBinaryFound === false &&
            !snapshot.exclusiveReadiness.serviceInstalled && (
              <p role="alert" className="server-banner server-banner-error">
                {t.server.hostBinaryMissingWarning}
              </p>
            )}

          {snapshot && (
            <>
              <section
                className="server-card server-hero"
                aria-label={t.server.heroAria}
              >
                <div className="server-hero-main">
                  <div className="server-hero-title-row">
                    <span className="server-hero-title">
                      {t.server.heroTitle}
                    </span>
                    <span
                      className="server-status-pill"
                      data-status={snapshot.status}
                    >
                      {t.server.status[snapshot.status]}
                    </span>
                  </div>
                  <p className="server-hero-detail">
                    {t.server.statusDetail(snapshot)}
                  </p>
                  {snapshot.candidateAddresses.length > 0 && (
                    <p className="server-hero-endpoints">
                      {t.server.localAddresses(
                        snapshot.candidateAddresses.join(' · '),
                      )}
                    </p>
                  )}
                </div>

                <div className="server-hero-actions">
                  {snapshot.status === 'error' &&
                    snapshot.config.enabled &&
                    snapshot.exclusiveReadiness.serviceRunning && (
                      <button
                        type="button"
                        className="launcher-footer-button launcher-primary"
                        disabled={working}
                        onClick={() =>
                          void runOp(
                            () => localServer.controlSession('restart'),
                            t.server.retryStartDone,
                          )
                        }
                      >
                        {t.server.retryStart}
                      </button>
                    )}
                  {snapshot.status === 'pausedLocalTakeover' && (
                    <button
                      type="button"
                      className="launcher-footer-button launcher-primary"
                      disabled={working}
                      onClick={() =>
                        void runOp(
                          () => localServer.controlSession('rearmExclusive'),
                          t.server.rearmExclusiveDone,
                        )
                      }
                    >
                      {t.server.rearmExclusive}
                    </button>
                  )}
                  {snapshot.config.enabled &&
                    snapshot.status === 'connected' &&
                    snapshot.exclusiveReadiness.serviceRunning && (
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          void runOp(
                            () => localServer.controlSession('returnControl'),
                            t.server.returnControlDone,
                          )
                        }
                      >
                        {t.server.returnControl}
                      </button>
                    )}
                  {snapshot.activeClientCount > 0 && (
                    <button
                      type="button"
                      className="launcher-footer-button"
                      disabled={working}
                      onClick={() =>
                        void runOp(
                          () => localServer.disconnectClients(),
                          t.server.disconnectAllDone,
                        )
                      }
                    >
                      {t.server.disconnectAll}
                    </button>
                  )}
                  <button
                    type="button"
                    className={
                      snapshot.config.enabled
                        ? 'launcher-footer-button'
                        : 'launcher-footer-button launcher-primary'
                    }
                    disabled={working}
                    onClick={() =>
                      updateConfig({ enabled: !snapshot.config.enabled })
                    }
                  >
                    {snapshot.config.enabled
                      ? t.server.stopServer
                      : t.server.startServer}
                  </button>
                </div>
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-mode`}
              >
                <div className="server-section-header">
                  <h2 id={`${id}-mode`} className="server-section-title">
                    {t.server.sectionExclusiveTitle}
                  </h2>
                  {!needsExclusiveSetup && (
                    <button
                      type="button"
                      className="server-collapse-toggle"
                      aria-expanded={showServiceForm}
                      onClick={() => setEditingService((open) => !open)}
                    >
                      {showServiceForm
                        ? t.server.hideServiceSetup
                        : t.server.editServiceSetup}
                      {showServiceForm ? (
                        <ChevronUp aria-hidden="true" />
                      ) : (
                        <ChevronDown aria-hidden="true" />
                      )}
                    </button>
                  )}
                </div>
                <div className="server-card server-service-card">
                  <div className="server-readiness-grid">
                    <div className="server-readiness-item">
                      <span>{t.server.readinessService}</span>
                      <span
                        data-ready={snapshot.exclusiveReadiness.serviceRunning}
                      >
                        {snapshot.exclusiveReadiness.serviceRunning
                          ? t.server.readinessServiceRunning
                          : snapshot.exclusiveReadiness.serviceInstalled
                            ? t.server.readinessServiceInstalled
                            : t.server.readinessServicePending}
                      </span>
                    </div>
                    <div className="server-readiness-item">
                      <span>{t.server.readinessCred}</span>
                      <span
                        data-ready={
                          snapshot.exclusiveReadiness.credentialConfigured
                        }
                      >
                        {snapshot.exclusiveReadiness.credentialConfigured
                          ? t.server.readinessCredReady
                          : t.server.readinessCredPending}
                      </span>
                    </div>
                    <div className="server-readiness-item">
                      <span>{t.server.readinessRds}</span>
                      <span
                        data-ready={
                          snapshot.exclusiveReadiness.rdsServiceAvailable &&
                          snapshot.exclusiveReadiness.rdsAllowed
                        }
                      >
                        {!snapshot.exclusiveReadiness.rdsServiceAvailable
                          ? t.server.readinessRdsUnsupported
                          : snapshot.exclusiveReadiness.rdsAllowed
                            ? t.server.readinessRdsReady
                            : t.server.readinessRdsAutoEnable}
                      </span>
                    </div>
                  </div>

                  {showServiceForm && (
                    <div className="server-inline-fields server-service-form">
                      <p className="server-service-sub">
                        {t.server.serviceHeaderSub}
                      </p>
                      <div className="remote-field">
                        <label htmlFor={`${id}-exc-user`}>
                          {t.server.accountLabel}
                        </label>
                        <input
                          id={`${id}-exc-user`}
                          value={exclusiveUser}
                          onChange={(e) => {
                            setExclusiveUser(e.target.value);
                            setServiceFeedback(null);
                          }}
                          placeholder={t.server.accountPlaceholder}
                          autoComplete="off"
                        />
                      </div>
                      <div className="remote-field">
                        <label htmlFor={`${id}-exc-domain`}>
                          {t.server.domainLabel}
                        </label>
                        <input
                          id={`${id}-exc-domain`}
                          value={exclusiveDomain}
                          onChange={(e) => {
                            setExclusiveDomain(e.target.value);
                            setServiceFeedback(null);
                          }}
                          placeholder={t.server.domainPlaceholder}
                          autoComplete="off"
                        />
                      </div>
                      <div className="remote-field">
                        <label htmlFor={`${id}-exc-pass`}>
                          {t.server.passwordLabel}
                        </label>
                        <input
                          id={`${id}-exc-pass`}
                          type="password"
                          value={password}
                          onChange={(e) => {
                            setPassword(e.target.value);
                            setServiceFeedback(null);
                          }}
                          placeholder={
                            snapshot.exclusiveReadiness.credentialConfigured
                              ? t.server.passwordConfiguredPlaceholder
                              : t.server.passwordInitialPlaceholder
                          }
                          autoComplete="current-password"
                        />
                      </div>
                      {serviceFeedback && (
                        <p
                          role={
                            serviceFeedback.kind === 'error'
                              ? 'alert'
                              : 'status'
                          }
                          className={
                            serviceFeedback.kind === 'error'
                              ? 'server-inline-feedback server-inline-feedback-error'
                              : 'server-inline-feedback'
                          }
                        >
                          {serviceFeedback.text}
                        </p>
                      )}
                      <div className="server-service-actions">
                        {localServer.verifyCredential && (
                          <button
                            type="button"
                            className="launcher-footer-button"
                            disabled={working}
                            onClick={() => {
                              if (!password) {
                                setServiceFeedback({
                                  kind: 'error',
                                  text: t.server.verifyPasswordMissing,
                                });
                                return;
                              }
                              const verify = localServer.verifyCredential;
                              if (!verify || busyRef.current) return;
                              busyRef.current = true;
                              setWorking(true);
                              setError('');
                              setNotice('');
                              setServiceFeedback(null);
                              void (async () => {
                                try {
                                  const verified = await verify({
                                    password,
                                    exclusiveUser:
                                      exclusiveUser.trim() || undefined,
                                    exclusiveDomain:
                                      exclusiveDomain.trim() || undefined,
                                  });
                                  if (!liveRef.current) return;
                                  setExclusiveUser(verified.user);
                                  setExclusiveDomain(verified.domain);
                                  setServiceFeedback({
                                    kind: 'ok',
                                    text: t.server.verifySuccess(
                                      verified.domain,
                                      verified.user,
                                    ),
                                  });
                                } catch (cause: unknown) {
                                  if (liveRef.current) {
                                    setServiceFeedback({
                                      kind: 'error',
                                      text: errorMessage(cause),
                                    });
                                  }
                                } finally {
                                  busyRef.current = false;
                                  if (liveRef.current) setWorking(false);
                                }
                              })();
                            }}
                          >
                            {t.server.verifyButton}
                          </button>
                        )}
                        <button
                          type="button"
                          className={
                            needsExclusiveSetup
                              ? 'launcher-footer-button launcher-primary'
                              : 'launcher-footer-button'
                          }
                          disabled={working}
                          onClick={() => {
                            if (
                              !snapshot.exclusiveReadiness
                                .credentialConfigured &&
                              !password
                            ) {
                              setServiceFeedback({
                                kind: 'error',
                                text: t.server.setupPasswordMissing,
                              });
                              return;
                            }
                            if (busyRef.current) return;
                            busyRef.current = true;
                            setWorking(true);
                            setError('');
                            setNotice('');
                            setServiceFeedback(null);
                            void (async () => {
                              try {
                                const next = await localServer.setupService({
                                  password: password || undefined,
                                  exclusiveUser:
                                    exclusiveUser.trim() || undefined,
                                  exclusiveDomain:
                                    exclusiveDomain.trim() || undefined,
                                  enableRds: true,
                                });
                                if (!liveRef.current) return;
                                setPassword('');
                                applySnapshot(next, true);
                                setServiceFeedback({
                                  kind: 'ok',
                                  text: t.server.setupSuccess,
                                });
                              } catch (cause: unknown) {
                                if (liveRef.current) {
                                  setServiceFeedback({
                                    kind: 'error',
                                    text: errorMessage(cause),
                                  });
                                }
                              } finally {
                                busyRef.current = false;
                                if (liveRef.current) setWorking(false);
                              }
                            })();
                          }}
                        >
                          {snapshot.exclusiveReadiness.ready
                            ? t.server.setupUpdateButton
                            : t.server.setupEnableButton}
                        </button>
                      </div>
                    </div>
                  )}

                  <label className="server-check server-session-check">
                    <input
                      type="checkbox"
                      checked={snapshot.config.autoRearmExclusive}
                      disabled={working}
                      onChange={(e) =>
                        updateConfig({
                          autoRearmExclusive: e.target.checked,
                        })
                      }
                    />
                    {t.server.autoRearmExclusive}
                  </label>
                </div>
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-pair`}
              >
                <h2 id={`${id}-pair`} className="server-section-title">
                  {t.server.pairSectionTitle}
                </h2>
                <div className="server-card server-pair-box">
                  <div className="server-pair-bar">
                    <p className="server-service-sub">
                      {t.server.pairCardHint}
                    </p>
                    <div className="server-section-actions">
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          void runOp(
                            () => localServer.generatePairingCode(),
                            t.server.generateCodeDone,
                          )
                        }
                      >
                        <KeyRound aria-hidden="true" />
                        {t.server.generateCode}
                      </button>
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          void runOp(async () => {
                            const savedPath =
                              await localServer.exportPairingBundle(
                                t.server.exportDefaultDeviceName,
                              );
                            if (savedPath && liveRef.current) {
                              setNotice(t.server.exportBundleDone(savedPath));
                            }
                            return localServer.snapshot();
                          })
                        }
                      >
                        <Download aria-hidden="true" />
                        {t.server.exportBundle}
                      </button>
                    </div>
                  </div>

                  {snapshot.activePairing && (
                    <div className="server-pairing-active">
                      <div className="server-pairing-top">
                        <div>
                          <div className="server-pairing-label">
                            {t.server.pairingCodeHeading}
                          </div>
                          <div
                            className="server-pairing-code"
                            aria-label={t.server.pairingCodeAria}
                          >
                            {snapshot.activePairing.code}
                          </div>
                        </div>
                        <div className="server-pairing-buttons">
                          <button
                            type="button"
                            className="launcher-footer-button"
                            onClick={() =>
                              void copyText(
                                snapshot.activePairing!.code,
                                t.server.copyCodeLabel,
                              )
                            }
                          >
                            <Copy aria-hidden="true" />
                            {t.server.copyCode}
                          </button>
                          <button
                            type="button"
                            className="launcher-footer-button launcher-primary"
                            onClick={() =>
                              void copyText(
                                snapshot.activePairing!.uri,
                                t.server.copyLinkLabel,
                              )
                            }
                          >
                            <Copy aria-hidden="true" />
                            {t.server.copyLink}
                          </button>
                          <button
                            type="button"
                            className="launcher-footer-button"
                            disabled={working}
                            onClick={() =>
                              void runOp(
                                () => localServer.clearPairingCode(),
                                t.server.closeCodeDone,
                              )
                            }
                          >
                            {t.server.closeCode}
                          </button>
                        </div>
                      </div>
                      <div className="server-pairing-meta">
                        {t.server.pairingHintBeforeAddr}
                        <code>{snapshot.activePairing.addresses[0]}</code>
                        {t.server.pairingHintAfterAddr}
                        {!snapshot.config.enabled &&
                          t.server.pairingHintEnableNote}
                      </div>
                    </div>
                  )}
                </div>
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-clients`}
              >
                <h2 id={`${id}-clients`} className="server-section-title">
                  {t.server.clientsSectionTitle(
                    snapshot.authorizedClients.length,
                  )}
                </h2>
                {snapshot.authorizedClients.length === 0 ? (
                  <p className="server-empty-note">{t.server.clientsEmpty}</p>
                ) : (
                  <ul
                    className="server-client-list"
                    aria-label={t.server.clientsListAria}
                  >
                    {snapshot.authorizedClients.map((client) => (
                      <li key={client.id} className="server-client-row">
                        <div className="remote-profile-text">
                          <span className="remote-profile-name">
                            {client.name}
                          </span>
                          <span className="remote-profile-detail">
                            {t.server.fingerprintPrefix(
                              client.fingerprint.slice(0, 16),
                            )}
                            {client.remoteAddress
                              ? ` · ${client.remoteAddress}`
                              : ''}
                          </span>
                        </div>
                        <span
                          className="server-client-status"
                          data-online={client.online}
                        >
                          {client.online
                            ? t.server.clientOnline
                            : t.server.clientOffline}
                        </span>
                        <button
                          type="button"
                          className="launcher-footer-button remote-delete"
                          disabled={working}
                          aria-label={t.server.revokeAria(client.name)}
                          onClick={() =>
                            void runOp(
                              () => localServer.revokeClient(client.id),
                              t.server.revokeDone(client.name),
                            )
                          }
                        >
                          {t.server.revoke}
                        </button>
                      </li>
                    ))}
                  </ul>
                )}
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-settings`}
              >
                <h2 id={`${id}-settings`} className="server-section-title">
                  {t.server.settingsSectionTitle}
                </h2>
                <div className="server-card server-settings-card">
                  <div className="server-inline-fields">
                    <div className="remote-field">
                      <label htmlFor={`${id}-srv-name`}>
                        {t.server.serverNameLabel}
                      </label>
                      <input
                        id={`${id}-srv-name`}
                        value={serverName}
                        onChange={(e) => setServerName(e.target.value)}
                        autoComplete="off"
                      />
                    </div>
                    <div className="remote-field">
                      <label htmlFor={`${id}-srv-listen`}>
                        {t.server.listenAddressLabel}
                      </label>
                      <input
                        id={`${id}-srv-listen`}
                        value={listenAddress}
                        onChange={(e) => setListenAddress(e.target.value)}
                        placeholder="0.0.0.0:24946"
                        autoComplete="off"
                        spellCheck={false}
                      />
                    </div>
                    {endpointDirty && (
                      <div className="server-service-actions">
                        <button
                          type="button"
                          className="launcher-footer-button launcher-primary"
                          disabled={working}
                          onClick={() =>
                            updateConfig({
                              serverName: serverName.trim(),
                              listenAddress: listenAddress.trim(),
                            })
                          }
                        >
                          {t.server.saveEndpointButton}
                        </button>
                      </div>
                    )}
                  </div>

                  <div className="server-checks-grid">
                    <label className="server-check">
                      <input
                        type="checkbox"
                        checked={snapshot.config.allowDesktop}
                        disabled={working}
                        onChange={(e) =>
                          updateConfig({ allowDesktop: e.target.checked })
                        }
                      />
                      {t.server.allowDesktop}
                    </label>
                    <label className="server-check">
                      <input
                        type="checkbox"
                        checked={snapshot.config.allowAppSearch}
                        disabled={working}
                        onChange={(e) =>
                          updateConfig({ allowAppSearch: e.target.checked })
                        }
                      />
                      {t.server.allowAppSearch}
                    </label>
                    <label className="server-check">
                      <input
                        type="checkbox"
                        checked={snapshot.config.allowLaunchByPath}
                        disabled={working}
                        onChange={(e) =>
                          updateConfig({ allowLaunchByPath: e.target.checked })
                        }
                      />
                      {t.server.allowLaunchByPath}
                    </label>
                    <label className="server-check">
                      <input
                        type="checkbox"
                        checked={snapshot.config.allowAppAudio}
                        disabled={working}
                        onChange={(e) =>
                          updateConfig({ allowAppAudio: e.target.checked })
                        }
                      />
                      {t.server.allowAppAudio}
                    </label>
                    <label className="server-check">
                      <input
                        type="checkbox"
                        checked={snapshot.config.allowClipboardExchange}
                        disabled={working}
                        onChange={(e) =>
                          updateConfig({
                            allowClipboardExchange: e.target.checked,
                          })
                        }
                      />
                      {t.server.allowClipboardExchange}
                    </label>
                    <label className="server-check">
                      <input
                        type="checkbox"
                        checked={snapshot.config.allowPasskey}
                        disabled={working}
                        onChange={(e) =>
                          updateConfig({
                            allowPasskey: e.target.checked,
                          })
                        }
                      />
                      {t.server.allowPasskey}
                    </label>
                  </div>
                </div>
              </section>
            </>
          )}
        </div>
      </div>
    </main>
  );
}
