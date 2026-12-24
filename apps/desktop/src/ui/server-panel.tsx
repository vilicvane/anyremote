import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import {
  ArrowLeft,
  Copy,
  Download,
  KeyRound,
  RefreshCw,
  ShieldAlert,
} from 'lucide-react';
import type { LocalServerGateway } from '../domain/gateway';
import type {
  LocalServerSnapshot,
  ServerConfigDraft,
  ServerMode,
} from '../domain/model';
import { errorMessage } from '../state/directory';

const statusText = {
  stopped: '未开启',
  starting: '启动中',
  running: '待命中',
  connected: '控制中',
  pausedLocalTakeover: '本机已接回',
  error: '需处理',
} as const;

function toDraft(
  snapshot: LocalServerSnapshot,
  overrides: Partial<ServerConfigDraft> = {},
): ServerConfigDraft {
  return {
    enabled: snapshot.config.enabled,
    mode: snapshot.config.mode,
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
  onOpenRemotes,
  close,
}: {
  localServer: LocalServerGateway;
  onOpenRemotes?: () => void;
  close: () => void;
}) {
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
      if (liveRef.current) setNotice(`已复制${label}`);
    } catch {
      if (liveRef.current) setError(`无法复制${label}，请手动选择复制。`);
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

  const needsExclusiveSetup =
    !!snapshot &&
    snapshot.config.mode === 'exclusiveVirtual' &&
    (!snapshot.exclusiveReadiness.serviceRunning ||
      !snapshot.exclusiveReadiness.credentialConfigured);

  return (
    <main
      className="launcher launcher-page-transition"
      aria-label="本机被控"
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
      <header className="remote-page-heading" data-tauri-drag-region>
        <button
          type="button"
          className="launcher-clear"
          aria-label="返回搜索"
          title="返回搜索"
          disabled={working}
          onClick={close}
        >
          <ArrowLeft aria-hidden="true" />
        </button>
        {onOpenRemotes ? (
          <div
            className="remote-header-tabs"
            role="tablist"
            aria-label="管理视图"
          >
            <button
              type="button"
              role="tab"
              aria-selected={false}
              className="remote-header-tab"
              disabled={working}
              onClick={onOpenRemotes}
            >
              远端连接
            </button>
            <button
              ref={tabRef}
              type="button"
              role="tab"
              aria-selected={true}
              className="remote-header-tab"
            >
              本机被控
            </button>
          </div>
        ) : (
          <h1 ref={headingRef} tabIndex={-1}>
            本机被控
          </h1>
        )}
        <button
          type="button"
          className="launcher-clear"
          aria-label="刷新被控状态"
          title="刷新状态"
          disabled={working}
          onClick={() => void runOp(() => localServer.snapshot(), '', true)}
        >
          <RefreshCw aria-hidden="true" />
        </button>
      </header>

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

          {snapshot && (
            <>
              <section
                className="server-card server-hero"
                aria-label="被控运行状态"
              >
                <div className="server-hero-main">
                  <div className="server-hero-title-row">
                    <span className="server-hero-title">
                      允许受信任设备控制这台电脑
                    </span>
                    <span
                      className="server-status-pill"
                      data-status={snapshot.status}
                    >
                      {statusText[snapshot.status]}
                    </span>
                  </div>
                  <p className="server-hero-detail">{snapshot.statusDetail}</p>
                  {snapshot.candidateAddresses.length > 0 && (
                    <p className="server-hero-endpoints">
                      本机地址：{snapshot.candidateAddresses.join(' · ')}
                    </p>
                  )}
                </div>

                <div className="server-hero-actions">
                  {snapshot.status === 'error' &&
                    snapshot.config.enabled &&
                    snapshot.config.mode === 'exclusiveVirtual' &&
                    snapshot.exclusiveReadiness.serviceRunning && (
                      <button
                        type="button"
                        className="launcher-footer-button launcher-primary"
                        disabled={working}
                        onClick={() =>
                          void runOp(
                            () => localServer.controlSession('restart'),
                            '已请求重新启动虚拟屏独占会话',
                          )
                        }
                      >
                        重试启动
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
                          '已请求重新进入虚拟屏独占待命',
                        )
                      }
                    >
                      重新进入独占待命
                    </button>
                  )}
                  {snapshot.config.enabled &&
                    snapshot.config.mode === 'exclusiveVirtual' &&
                    (snapshot.status === 'running' ||
                      snapshot.status === 'connected') &&
                    snapshot.exclusiveReadiness.serviceRunning && (
                      <button
                        type="button"
                        className="launcher-footer-button"
                        disabled={working}
                        onClick={() =>
                          void runOp(
                            () => localServer.controlSession('returnControl'),
                            '已将控制权交还本机控制台',
                          )
                        }
                      >
                        交还本机控制台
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
                          '已断开当前活动的远端控制连接',
                        )
                      }
                    >
                      断开所有远端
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
                    {snapshot.config.enabled ? '停止被控' : '开启被控'}
                  </button>
                </div>
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-mode`}
              >
                <h2 id={`${id}-mode`} className="server-section-title">
                  被控会话模式
                </h2>
                <div
                  className="server-mode-grid"
                  role="radiogroup"
                  aria-labelledby={`${id}-mode`}
                >
                  {(
                    [
                      {
                        mode: 'directDesktop' as ServerMode,
                        title: '当前桌面直连',
                        desc: '共享当前已登录桌面，无需 Windows 登录密码，本机显示器保持亮屏可用。',
                      },
                      {
                        mode: 'exclusiveVirtual' as ServerMode,
                        title: '虚拟屏独占会话',
                        desc: '接管独立虚拟显示器会话并自动匹配客户端 DPI；本机解锁时自动收回控制权。',
                      },
                    ] as const
                  ).map((item) => {
                    const checked = snapshot.config.mode === item.mode;
                    return (
                      <button
                        key={item.mode}
                        type="button"
                        role="radio"
                        aria-checked={checked}
                        disabled={working}
                        className="server-mode-option"
                        data-checked={checked}
                        onClick={() => {
                          if (!checked) updateConfig({ mode: item.mode });
                        }}
                      >
                        <span className="server-mode-heading">
                          <span>{item.title}</span>
                          <span className="server-mode-tag">
                            {checked ? '当前模式' : '切换'}
                          </span>
                        </span>
                        <span className="server-mode-desc">{item.desc}</span>
                      </button>
                    );
                  })}
                </div>

                {(snapshot.config.mode === 'exclusiveVirtual' ||
                  needsExclusiveSetup) && (
                  <div className="server-card server-service-card">
                    <div className="server-service-header">
                      <ShieldAlert aria-hidden="true" />
                      <div>
                        <div className="server-service-title">
                          虚拟屏独占会话环境与登录凭据
                        </div>
                        <div className="server-service-sub">
                          密码仅通过本机 DPAPI
                          加密存入系统服务保护区，不会以明文落盘。
                        </div>
                      </div>
                    </div>

                    <div className="server-readiness-grid">
                      <div className="server-readiness-item">
                        <span>系统常驻服务</span>
                        <span
                          data-ready={
                            snapshot.exclusiveReadiness.serviceRunning
                          }
                        >
                          {snapshot.exclusiveReadiness.serviceRunning
                            ? '运行中'
                            : snapshot.exclusiveReadiness.serviceInstalled
                              ? '已安装（未运行）'
                              : '待安装'}
                        </span>
                      </div>
                      <div className="server-readiness-item">
                        <span>Windows 登录凭据</span>
                        <span
                          data-ready={
                            snapshot.exclusiveReadiness.credentialConfigured
                          }
                        >
                          {snapshot.exclusiveReadiness.credentialConfigured
                            ? '已配置'
                            : '待配置'}
                        </span>
                      </div>
                      <div className="server-readiness-item">
                        <span>虚拟显示驱动 (IDD)</span>
                        <span
                          data-ready={snapshot.exclusiveReadiness.iddInstalled}
                        >
                          {snapshot.exclusiveReadiness.iddInstalled
                            ? '已就绪'
                            : '配置服务时自动安装'}
                        </span>
                      </div>
                      <div className="server-readiness-item">
                        <span>会话组件与 PowerShell 7</span>
                        <span
                          data-ready={
                            snapshot.exclusiveReadiness.sessionHostPresent &&
                            snapshot.exclusiveReadiness.providerPresent &&
                            snapshot.exclusiveReadiness.pwshAvailable
                          }
                        >
                          {snapshot.exclusiveReadiness.sessionHostPresent &&
                          snapshot.exclusiveReadiness.providerPresent &&
                          snapshot.exclusiveReadiness.pwshAvailable
                            ? '已就绪'
                            : '缺少组件'}
                        </span>
                      </div>
                    </div>

                    <div className="server-inline-fields">
                      <div className="remote-field">
                        <label htmlFor={`${id}-exc-user`}>Windows 账户</label>
                        <input
                          id={`${id}-exc-user`}
                          value={exclusiveUser}
                          onChange={(e) => {
                            setExclusiveUser(e.target.value);
                            setServiceFeedback(null);
                          }}
                          placeholder="当前登录用户名"
                          autoComplete="off"
                        />
                      </div>
                      <div className="remote-field">
                        <label htmlFor={`${id}-exc-domain`}>域 / 主机</label>
                        <input
                          id={`${id}-exc-domain`}
                          value={exclusiveDomain}
                          onChange={(e) => {
                            setExclusiveDomain(e.target.value);
                            setServiceFeedback(null);
                          }}
                          placeholder="当前主机名或域名"
                          autoComplete="off"
                        />
                      </div>
                      <div className="remote-field">
                        <label htmlFor={`${id}-exc-pass`}>Windows 密码</label>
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
                              ? '已配置（留空则保持现有凭据）'
                              : '输入该 Windows 账户登录密码（非 PIN）'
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
                                  text: '请输入要验证的 Windows 登录密码。',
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
                                    text: `凭据验证通过（${verified.domain}\\${verified.user}），可用于虚拟屏独占会话`,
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
                            验证凭据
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
                                text: '首次启用虚拟屏独占会话请输入当前 Windows 登录密码。',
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
                                  text: '已完成系统服务与独占会话凭据配置',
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
                          {snapshot.exclusiveReadiness.serviceRunning &&
                          snapshot.exclusiveReadiness.credentialConfigured
                            ? '更新服务与登录凭据'
                            : '配置并启用系统服务'}
                        </button>
                      </div>
                    </div>
                  </div>
                )}
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-pair`}
              >
                <div className="server-section-header">
                  <h2 id={`${id}-pair`} className="server-section-title">
                    配对新控制设备
                  </h2>
                  <div className="server-section-actions">
                    <button
                      type="button"
                      className="launcher-footer-button"
                      disabled={working}
                      onClick={() =>
                        void runOp(
                          () => localServer.generatePairingCode(),
                          '已生成 5 分钟内有效的一次性配对码',
                        )
                      }
                    >
                      <KeyRound aria-hidden="true" />
                      生成一次性配对码
                    </button>
                    <button
                      type="button"
                      className="launcher-footer-button"
                      disabled={working}
                      onClick={() =>
                        void runOp(async () => {
                          const savedPath =
                            await localServer.exportPairingBundle('授权控制端');
                          if (savedPath && liveRef.current) {
                            setNotice(`已导出配对包：${savedPath}`);
                          }
                          return localServer.snapshot();
                        })
                      }
                    >
                      <Download aria-hidden="true" />
                      导出单文件配对包…
                    </button>
                  </div>
                </div>

                {snapshot.activePairing && (
                  <div className="server-card server-pairing-card">
                    <div className="server-pairing-top">
                      <div>
                        <div className="server-pairing-label">
                          一次性配对码（单次有效）
                        </div>
                        <div
                          className="server-pairing-code"
                          aria-label="当前配对码"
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
                              '配对码',
                            )
                          }
                        >
                          <Copy aria-hidden="true" />
                          复制配对码
                        </button>
                        <button
                          type="button"
                          className="launcher-footer-button launcher-primary"
                          onClick={() =>
                            void copyText(
                              snapshot.activePairing!.uri,
                              '配对链接',
                            )
                          }
                        >
                          <Copy aria-hidden="true" />
                          复制配对链接
                        </button>
                        <button
                          type="button"
                          className="launcher-footer-button"
                          disabled={working}
                          onClick={() =>
                            void runOp(
                              () => localServer.clearPairingCode(),
                              '已关闭当前配对码',
                            )
                          }
                        >
                          关闭
                        </button>
                      </div>
                    </div>
                    <div className="server-pairing-meta">
                      在控制端「添加远端」粘贴配对链接，或填写地址{' '}
                      <code>{snapshot.activePairing.addresses[0]}</code>{' '}
                      与上方配对码。
                      {!snapshot.config.enabled &&
                        '（请先点击上方「开启被控」以接受在线配对连接）'}
                    </div>
                  </div>
                )}
              </section>

              <section
                className="server-section"
                aria-labelledby={`${id}-clients`}
              >
                <h2 id={`${id}-clients`} className="server-section-title">
                  已授权控制设备（{snapshot.authorizedClients.length}）
                </h2>
                {snapshot.authorizedClients.length === 0 ? (
                  <p className="server-empty-note">
                    尚无已授权设备。生成一次性配对码或导出配对包即可授权新的控制端。
                  </p>
                ) : (
                  <ul className="server-client-list" aria-label="已授权设备">
                    {snapshot.authorizedClients.map((client) => (
                      <li key={client.id} className="server-client-row">
                        <div className="remote-profile-text">
                          <span className="remote-profile-name">
                            {client.name}
                          </span>
                          <span className="remote-profile-detail">
                            指纹 {client.fingerprint.slice(0, 16)}…
                            {client.remoteAddress
                              ? ` · ${client.remoteAddress}`
                              : ''}
                          </span>
                        </div>
                        <span
                          className="server-client-status"
                          data-online={client.online}
                        >
                          {client.online ? '在线' : '离线'}
                        </span>
                        <button
                          type="button"
                          className="launcher-footer-button remote-delete"
                          disabled={working}
                          aria-label={`吊销 ${client.name}`}
                          onClick={() =>
                            void runOp(
                              () => localServer.revokeClient(client.id),
                              `已吊销设备「${client.name}」`,
                            )
                          }
                        >
                          吊销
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
                  连接与权限控制
                </h2>
                <div className="server-card server-settings-card">
                  <div className="server-inline-fields">
                    <div className="remote-field">
                      <label htmlFor={`${id}-srv-name`}>本机名称</label>
                      <input
                        id={`${id}-srv-name`}
                        value={serverName}
                        onChange={(e) => setServerName(e.target.value)}
                        autoComplete="off"
                      />
                    </div>
                    <div className="remote-field">
                      <label htmlFor={`${id}-srv-listen`}>监听地址</label>
                      <input
                        id={`${id}-srv-listen`}
                        value={listenAddress}
                        onChange={(e) => setListenAddress(e.target.value)}
                        placeholder="0.0.0.0:47990"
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
                          保存名称与端口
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
                      允许发现现有桌面窗口与整桌面映射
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
                      允许搜索本机已安装应用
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
                      允许按完整路径启动程序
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
                      允许传输远端应用音频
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
                      允许剪贴板与文件交换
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
                      允许通行密钥（WebAuthn / Passkey）转发
                    </label>
                    <label className="server-check">
                      <input
                        type="checkbox"
                        checked={snapshot.autoStartUserLogin}
                        disabled={working}
                        onChange={(e) =>
                          updateConfig({
                            autoStartUserLogin: e.target.checked,
                          })
                        }
                      />
                      登录 Windows 后自动后台常驻
                    </label>
                    {snapshot.config.mode === 'exclusiveVirtual' && (
                      <label className="server-check">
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
                        本机接回控制台后自动重新进入独占待命
                      </label>
                    )}
                  </div>

                  {snapshot.config.mode === 'directDesktop' &&
                    !snapshot.exclusiveReadiness.serviceRunning && (
                      <div className="server-direct-service-row">
                        <span>
                          当前以登录用户后台进程提供直连服务；如需开机即由系统常驻守护，可安装系统服务。
                        </span>
                        <button
                          type="button"
                          className="launcher-footer-button"
                          disabled={working}
                          onClick={() =>
                            void runOp(
                              () =>
                                localServer.setupService({
                                  enableRds: false,
                                }),
                              '已安装并启动系统常驻服务',
                              true,
                            )
                          }
                        >
                          安装系统常驻服务
                        </button>
                      </div>
                    )}
                </div>
              </section>
            </>
          )}
        </div>
      </div>
    </main>
  );
}
