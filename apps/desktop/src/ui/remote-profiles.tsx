import { useId, useLayoutEffect, useRef, useState } from 'react';
import {
  ArrowLeft,
  Check,
  FileKey2,
  Palette,
  Pencil,
  Plus,
} from 'lucide-react';
import type { ClientGateway, SettingsTab } from '../domain/gateway';
import type { Backend, RemoteProfile } from '../domain/model';
import { useI18n } from '../i18n/context';
import {
  isIdleOfflineDescription,
  localizeBackendDescription,
} from '../i18n/messages';
import { errorMessage } from '../state/directory';
import { RemoteMark } from './remote-mark';
import {
  REMOTE_COLOR_PRESETS,
  isLightRemoteColor,
  nextUnusedRemoteColor,
  resolveRemoteColorHex,
} from './remote-theme';
import { SettingsHeader } from './settings-tabs';
import './remote-profiles.css';

type Remotes = NonNullable<ClientGateway['remotes']>;
type Page = { kind: 'list' } | { kind: 'edit'; profile?: RemoteProfile };

function Back({ onClick, name }: { onClick: () => void; name: string }) {
  return (
    <button
      type="button"
      className="launcher-clear"
      aria-label={name}
      title={name}
      onClick={onClick}
    >
      <ArrowLeft aria-hidden="true" />
    </button>
  );
}

function parsePastedPairingUri(value: string): {
  code?: string;
  name?: string;
} | null {
  const trimmed = value.trim();
  if (!trimmed.toLowerCase().startsWith('anyremote://pair?')) return null;
  try {
    const query = trimmed.slice('anyremote://pair?'.length);
    const params = new URLSearchParams(query);
    return {
      code: params.get('code') ?? undefined,
      name: params.get('name') ?? undefined,
    };
  } catch {
    return null;
  }
}

function RemoteForm({
  remotes,
  profile,
  defaultColor,
  active,
  back,
  saved,
  removed,
}: {
  remotes: Remotes;
  profile?: RemoteProfile;
  defaultColor: string;
  active: boolean;
  back: () => void;
  saved: (profile: RemoteProfile) => Promise<void>;
  removed: () => void;
}) {
  const { t } = useI18n();
  const id = useId();
  const canPair = !profile && !!remotes.pair;
  const [formMode, setFormMode] = useState<'pair' | 'file'>(
    canPair ? 'pair' : 'file',
  );
  const first = useRef<HTMLInputElement>(null);
  const pairingInputRef = useRef<HTMLInputElement>(null);
  const pairingCodeRef = useRef<HTMLInputElement>(null);
  const picker = useRef<HTMLButtonElement>(null);
  const [name, setName] = useState(profile?.name ?? '');
  const [address, setAddress] = useState(profile?.address ?? '');
  const [pairingInput, setPairingInput] = useState('');
  const [pairingCode, setPairingCode] = useState('');
  const [identity, setIdentity] = useState(profile?.identityPath ?? '');
  const [isBundle, setIsBundle] = useState(false);
  const [auto, setAuto] = useState(profile?.autoConnect ?? true);
  const [color, setColor] = useState(
    profile?.appearance?.color ?? defaultColor,
  );
  const [working, setWorking] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const cancelRemove = useRef<HTMLButtonElement>(null);
  const wasConfirming = useRef(false);
  useLayoutEffect(() => {
    if (confirming) cancelRemove.current?.focus();
    else if (wasConfirming.current) first.current?.focus();
    wasConfirming.current = confirming;
  }, [confirming]);
  const [error, setError] = useState('');
  // A native chooser may finish after a Win+R activation has replaced this form.
  const live = useRef(false);
  const busy = useRef(false);
  useLayoutEffect(() => {
    live.current = true;
    if (profile) first.current?.focus();
    else if (formMode === 'pair') pairingInputRef.current?.focus();
    else picker.current?.focus();
    return () => {
      live.current = false;
    };
    // Focus initial primary field once on mount; mode-tab switches manage focus separately.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  async function work(action: () => Promise<void>) {
    if (busy.current) return;
    busy.current = true;
    setWorking(true);
    setError('');
    try {
      await action();
    } catch (cause) {
      if (live.current) setError(errorMessage(cause));
    } finally {
      busy.current = false;
      if (live.current) setWorking(false);
    }
  }
  async function pick() {
    await work(async () => {
      const path = await remotes.pickIdentity();
      if (!live.current) return;
      if (path) {
        setIdentity(path);
        if (remotes.inspectIdentity) {
          try {
            const info = await remotes.inspectIdentity(path);
            if (live.current) {
              setIsBundle(info.isBundle);
              if (info.isBundle) {
                if (!name.trim() && info.suggestedName) {
                  setName(info.suggestedName);
                }
                if (!address.trim() && info.suggestedAddress) {
                  setAddress(info.suggestedAddress);
                }
              }
            }
          } catch {
            if (live.current) setIsBundle(false);
          }
        }
      }
      picker.current?.focus();
    });
  }
  async function save() {
    if (formMode === 'pair' && remotes.pair) {
      const trimmedInput = pairingInput.trim();
      if (!trimmedInput) {
        setError(t.profiles.errMissingPairInput);
        pairingInputRef.current?.focus();
        return;
      }
      const isUri = trimmedInput.toLowerCase().startsWith('anyremote://pair?');
      if (!isUri && !pairingCode.trim()) {
        setError(t.profiles.errMissingPairCode);
        pairingCodeRef.current?.focus();
        return;
      }
      await work(async () => {
        const result = await remotes.pair!({
          name: name.trim() || undefined,
          pairingInput: trimmedInput,
          pairingCode: pairingCode.trim() || undefined,
          autoConnect: auto,
          appearance: {
            color,
            icon: 'anyremote',
          },
        });
        if (live.current) await saved(result);
      });
      return;
    }
    if (!identity) {
      setError(t.profiles.errMissingIdentity);
      picker.current?.focus();
      return;
    }
    await work(async () => {
      const result = await remotes.save({
        ...(profile && { id: profile.id }),
        name: name.trim(),
        address: address.trim(),
        identityPath: identity,
        autoConnect: auto,
        appearance: {
          color,
          icon: 'anyremote',
        },
      });
      if (live.current) await saved(result);
    });
  }
  if (confirming && profile) {
    const cancel = () => {
      setError('');
      setConfirming(false);
    };
    return (
      <div
        className="remote-form-page"
        onKeyDown={(event) => {
          if (
            event.key === 'Escape' &&
            !event.nativeEvent.isComposing &&
            event.keyCode !== 229
          ) {
            event.preventDefault();
            event.stopPropagation();
            if (!working) cancel();
          }
        }}
      >
        <header className="remote-page-heading" data-tauri-drag-region>
          <h1>{t.profiles.deleteTitle}</h1>
        </header>
        <div className="remote-page-body">
          <p className="remote-confirm">
            {t.profiles.deleteConfirm(profile.name, active)}
          </p>
          {error && (
            <p role="alert" className="remote-confirm remote-form-error">
              {error}
            </p>
          )}
        </div>
        <footer className="launcher-footer remote-footer">
          <button
            ref={cancelRemove}
            className="launcher-footer-button"
            onClick={cancel}
            disabled={working}
          >
            {t.profiles.cancel}
          </button>
          <button
            className="launcher-footer-button remote-danger"
            disabled={working}
            onClick={() =>
              void work(async () => {
                await remotes.remove(profile.id);
                if (live.current) removed();
              })
            }
          >
            {t.profiles.confirmDelete}
          </button>
        </footer>
      </div>
    );
  }
  return (
    <div
      className="remote-form-page"
      onKeyDown={(e) => {
        if (working && e.key === 'Escape') {
          e.stopPropagation();
        }
      }}
    >
      <header className="remote-page-heading" data-tauri-drag-region>
        <Back
          onClick={() => {
            if (!working) back();
          }}
          name={t.profiles.back}
        />
        <h1>{profile ? t.profiles.editTitle : t.profiles.addTitle}</h1>
      </header>
      <div className="remote-page-body">
        <form
          id={id}
          className="remote-fields"
          onSubmit={(event) => {
            event.preventDefault();
            void save();
          }}
        >
          {canPair && (
            <div
              className="remote-mode-tabs"
              role="tablist"
              aria-label={t.profiles.addMethodAria}
            >
              <button
                type="button"
                role="tab"
                aria-selected={formMode === 'pair'}
                className="remote-mode-tab"
                disabled={working}
                onClick={() => {
                  setError('');
                  setFormMode('pair');
                }}
              >
                {t.profiles.modePair}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={formMode === 'file'}
                className="remote-mode-tab"
                disabled={working}
                onClick={() => {
                  setError('');
                  setFormMode('file');
                }}
              >
                {t.profiles.modeFile}
              </button>
            </div>
          )}
          {formMode === 'pair' ? (
            <>
              <div className="remote-field">
                <label htmlFor={id + '-pair-input'}>
                  {t.profiles.pairInputLabel}
                </label>
                <input
                  ref={pairingInputRef}
                  id={id + '-pair-input'}
                  value={pairingInput}
                  onChange={(e) => {
                    const nextVal = e.target.value;
                    setPairingInput(nextVal);
                    const parsed = parsePastedPairingUri(nextVal);
                    if (parsed) {
                      if (parsed.code && !pairingCode.trim()) {
                        setPairingCode(parsed.code.toUpperCase());
                      }
                      if (parsed.name && !name.trim()) {
                        setName(parsed.name);
                      }
                    }
                  }}
                  placeholder={t.profiles.pairInputPlaceholder}
                  required
                  autoComplete="off"
                  spellCheck={false}
                />
              </div>
              <div className="remote-field">
                <label htmlFor={id + '-pair-code'}>
                  {t.profiles.pairCodeLabel}
                </label>
                <input
                  ref={pairingCodeRef}
                  id={id + '-pair-code'}
                  value={pairingCode}
                  onChange={(e) => setPairingCode(e.target.value.toUpperCase())}
                  placeholder={t.profiles.pairCodePlaceholder}
                  required={
                    !pairingInput
                      .trim()
                      .toLowerCase()
                      .startsWith('anyremote://pair?')
                  }
                  autoComplete="off"
                  spellCheck={false}
                />
              </div>
              <div className="remote-field">
                <label htmlFor={id + '-name'}>{t.profiles.nameLabel}</label>
                <input
                  ref={first}
                  id={id + '-name'}
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder={t.profiles.namePairPlaceholder}
                  autoComplete="off"
                />
              </div>
            </>
          ) : profile ? (
            <>
              <div className="remote-field">
                <label htmlFor={id + '-name'}>{t.profiles.nameLabel}</label>
                <input
                  ref={first}
                  id={id + '-name'}
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder={t.profiles.nameFilePlaceholder}
                  required
                  autoComplete="off"
                />
              </div>
              <div className="remote-field">
                <label htmlFor={id + '-address'}>
                  {t.profiles.addressLabel}
                </label>
                <input
                  id={id + '-address'}
                  value={address}
                  onChange={(e) => setAddress(e.target.value)}
                  placeholder={t.profiles.addressPlaceholder}
                  required
                  disabled={active}
                  autoComplete="off"
                  spellCheck={false}
                />
              </div>
              <div className="remote-field">
                <label htmlFor={id + '-identity'}>
                  {t.profiles.identityLabel}
                </label>
                <button
                  ref={picker}
                  id={id + '-identity'}
                  type="button"
                  className="identity-picker"
                  title={identity || undefined}
                  aria-label={
                    identity
                      ? t.profiles.changeIdentityAria
                      : t.profiles.pickIdentityAria
                  }
                  disabled={active}
                  aria-disabled={working || active}
                  onClick={() => void pick()}
                >
                  <FileKey2 aria-hidden="true" />
                  <span>
                    {identity
                      ? identity.split(/[\\/]/).pop()
                      : remotes.inspectIdentity
                        ? t.profiles.pickBundlePlaceholder
                        : t.profiles.pickClientPlaceholder}
                  </span>
                </button>
              </div>
              {isBundle && (
                <p className="remote-field-note">
                  {t.profiles.bundleDetectedNote}
                </p>
              )}
            </>
          ) : (
            <>
              <div className="remote-field">
                <label htmlFor={id + '-identity'}>
                  {t.profiles.identityLabel}
                </label>
                <button
                  ref={picker}
                  id={id + '-identity'}
                  type="button"
                  className="identity-picker"
                  title={identity || undefined}
                  aria-label={
                    identity
                      ? t.profiles.changeIdentityAria
                      : t.profiles.pickIdentityAria
                  }
                  disabled={active}
                  aria-disabled={working || active}
                  onClick={() => void pick()}
                >
                  <FileKey2 aria-hidden="true" />
                  <span>
                    {identity
                      ? identity.split(/[\\/]/).pop()
                      : remotes.inspectIdentity
                        ? t.profiles.pickBundlePlaceholder
                        : t.profiles.pickClientPlaceholder}
                  </span>
                </button>
              </div>
              {isBundle && (
                <p className="remote-field-note">
                  {t.profiles.bundleDetectedNote}
                </p>
              )}
              <div className="remote-field">
                <label htmlFor={id + '-name'}>{t.profiles.nameLabel}</label>
                <input
                  ref={first}
                  id={id + '-name'}
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder={t.profiles.nameFilePlaceholder}
                  required
                  autoComplete="off"
                />
              </div>
              <div className="remote-field">
                <label htmlFor={id + '-address'}>
                  {t.profiles.addressLabel}
                </label>
                <input
                  id={id + '-address'}
                  value={address}
                  onChange={(e) => setAddress(e.target.value)}
                  placeholder={t.profiles.addressPlaceholder}
                  required
                  disabled={active}
                  autoComplete="off"
                  spellCheck={false}
                />
              </div>
            </>
          )}
          <div className="remote-field remote-field-appearance">
            <label>{t.profiles.colorLabel}</label>
            <div className="remote-appearance-editor">
              <div className="remote-appearance-top">
                <RemoteMark
                  appearance={{
                    color,
                    colorHex: resolveRemoteColorHex(color),
                  }}
                  size={34}
                />
                <div
                  className="remote-color-swatches"
                  role="radiogroup"
                  aria-label={t.profiles.colorGroupAria}
                >
                  {REMOTE_COLOR_PRESETS.map((preset) => {
                    const selected =
                      color.toLowerCase() === preset.key ||
                      color.toUpperCase() === preset.hex;
                    const colorLabel =
                      t.profiles.colors[preset.key] ?? preset.label;
                    return (
                      <button
                        key={preset.key}
                        type="button"
                        role="radio"
                        aria-checked={selected}
                        aria-label={colorLabel}
                        title={colorLabel}
                        className="remote-color-swatch"
                        style={{ backgroundColor: preset.hex }}
                        disabled={working}
                        onClick={() => setColor(preset.key)}
                      >
                        {selected && <Check aria-hidden="true" />}
                      </button>
                    );
                  })}
                  {(() => {
                    const isCustomColor = !REMOTE_COLOR_PRESETS.some(
                      (preset) =>
                        color.toLowerCase() === preset.key ||
                        color.toUpperCase() === preset.hex,
                    );
                    const customHex = resolveRemoteColorHex(color);
                    return (
                      <label
                        className="remote-color-custom"
                        title={t.profiles.customColor}
                        data-active={isCustomColor}
                        style={
                          isCustomColor
                            ? {
                                backgroundColor: customHex,
                                color: isLightRemoteColor(customHex)
                                  ? '#161616'
                                  : '#ffffff',
                              }
                            : undefined
                        }
                      >
                        <input
                          type="color"
                          aria-label={t.profiles.customColor}
                          value={customHex}
                          disabled={working}
                          onChange={(e) =>
                            setColor(e.target.value.toUpperCase())
                          }
                        />
                        {isCustomColor ? (
                          <Check aria-hidden="true" />
                        ) : (
                          <Palette aria-hidden="true" />
                        )}
                      </label>
                    );
                  })()}
                </div>
              </div>
            </div>
          </div>
          <label className="remote-check">
            <input
              type="checkbox"
              checked={auto}
              onChange={(e) => setAuto(e.target.checked)}
            />
            {t.profiles.autoConnectLabel}
          </label>
          {active && (
            <p className="remote-field-note">{t.profiles.activeEndpointNote}</p>
          )}
          {error && (
            <p role="alert" className="remote-form-error">
              {error}
            </p>
          )}
        </form>
      </div>
      <footer className="launcher-footer remote-footer">
        {profile && (
          <button
            type="button"
            className="launcher-footer-button remote-delete"
            disabled={working}
            onClick={() => {
              setError('');
              setConfirming(true);
            }}
          >
            {t.profiles.deleteTitle}
          </button>
        )}
        <button
          className="launcher-footer-button"
          type="button"
          disabled={working}
          onClick={back}
        >
          {t.profiles.cancel}
        </button>
        <button
          type="submit"
          form={id}
          aria-disabled={working}
          className="launcher-footer-button launcher-primary"
        >
          {profile
            ? t.profiles.save
            : formMode === 'pair'
              ? t.profiles.pairAndConnect
              : t.profiles.saveAndConnect}
        </button>
      </footer>
    </div>
  );
}

export function RemoteProfiles({
  remotes,
  backends,
  startWithForm,
  initialEditId,
  showServer = false,
  serverBadge = false,
  onSelectTab,
  close,
}: {
  remotes: Remotes;
  backends: Backend[];
  startWithForm: boolean;
  initialEditId?: string;
  showServer?: boolean;
  serverBadge?: boolean;
  onSelectTab: (tab: SettingsTab) => void;
  close: () => void;
}) {
  const { t, locale } = useI18n();
  const statusLabel = {
    online: t.profiles.statusOnline,
    offline: t.profiles.statusOffline,
    connecting: t.profiles.statusConnecting,
    restricted: t.profiles.statusRestricted,
  } as const;
  const [page, setPage] = useState<Page>(
    startWithForm ? { kind: 'edit' } : { kind: 'list' },
  );
  const [profiles, setProfiles] = useState<RemoteProfile[]>([]);
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState('');
  const [sequence, refresh] = useState(0);
  const [pending, setPending] = useState('');
  const pendingRef = useRef('');
  const open = useRef(false);
  const heading = useRef<HTMLHeadingElement>(null);
  const activeTabRef = useRef<HTMLButtonElement>(null);
  const afterList = useRef<string | null>(null);
  const editButtons = useRef(new Map<string, HTMLButtonElement>());
  const consumedInitialEdit = useRef(false);
  useLayoutEffect(() => {
    open.current = true;
    return () => {
      open.current = false;
    };
  }, []);
  useLayoutEffect(() => {
    let live = true;
    void remotes
      .list()
      .then((items) => {
        if (live) {
          setProfiles(items);
          if (initialEditId && !consumedInitialEdit.current) {
            consumedInitialEdit.current = true;
            const found = items.find((item) => item.id === initialEditId);
            if (found) setPage({ kind: 'edit', profile: found });
          }
          setLoaded(true);
        }
      })
      .catch((cause: unknown) => {
        if (live) {
          setError(errorMessage(cause));
          setLoaded(true);
        }
      });
    return () => {
      live = false;
    };
  }, [remotes, sequence, initialEditId]);
  useLayoutEffect(() => {
    if (page.kind === 'edit') return;
    const restore =
      page.kind === 'list' && afterList.current
        ? editButtons.current.get(afterList.current)
        : null;
    (restore ?? activeTabRef.current ?? heading.current)?.focus({
      preventScroll: true,
    });
    afterList.current = null;
  }, [page]);
  function list(id?: string) {
    afterList.current = id ?? null;
    setPage({ kind: 'list' });
    setError('');
    refresh((n) => n + 1);
  }
  const directEdit =
    !!initialEditId &&
    page.kind === 'edit' &&
    page.profile?.id === initialEditId;
  function back() {
    if (directEdit) {
      close();
      return;
    }
    if (page.kind === 'edit' && (!startWithForm || profiles.length))
      list(page.profile?.id);
    else close();
  }
  async function command(id: string, action: () => Promise<void>) {
    if (pendingRef.current) return;
    pendingRef.current = id;
    setPending(id);
    setError('');
    try {
      await action();
    } catch (cause) {
      if (open.current) setError(errorMessage(cause));
    } finally {
      pendingRef.current = '';
      if (open.current) setPending('');
    }
  }
  const rows = [
    ...profiles.map((profile) => ({
      id: profile.id,
      profile,
      backend: backends.find((x) => x.id === profile.id),
    })),
    ...backends
      .filter((backend) => !profiles.some((x) => x.id === backend.id))
      .map((backend) => ({ id: backend.id, profile: undefined, backend })),
  ];
  return (
    <main
      className="launcher launcher-page-transition"
      aria-label={t.profiles.pageAria}
      onKeyDown={(e) => {
        if (
          e.key === 'Escape' &&
          !e.nativeEvent.isComposing &&
          e.keyCode !== 229
        ) {
          e.preventDefault();
          back();
        }
      }}
    >
      {page.kind === 'edit' ? (
        <RemoteForm
          key={page.profile?.id ?? 'new'}
          remotes={remotes}
          profile={page.profile}
          defaultColor={nextUnusedRemoteColor(
            profiles
              .map((p) => p.appearance?.color)
              .filter((c): c is string => !!c),
          )}
          active={backends.some(
            (x) => x.id === page.profile?.id && x.status !== 'offline',
          )}
          back={back}
          removed={() => (directEdit ? close() : list())}
          saved={async (profile) => {
            if (directEdit) {
              close();
              return;
            }
            if (page.profile) {
              list(profile.id);
              return;
            }
            try {
              await remotes.connect(profile.id);
            } catch (cause) {
              if (open.current) {
                list(profile.id);
                setError(errorMessage(cause));
              }
              return;
            }
            if (open.current) close();
          }}
        />
      ) : !loaded && initialEditId ? null : (
        <>
          <SettingsHeader
            activeTab="manage"
            showRemotes={true}
            showServer={showServer}
            serverBadge={serverBadge}
            headingRef={heading}
            activeTabRef={activeTabRef}
            onSelectTab={onSelectTab}
            onClose={close}
            trailing={
              <button
                className="launcher-footer-button"
                onClick={() => {
                  setError('');
                  setPage({ kind: 'edit' });
                }}
              >
                <Plus aria-hidden="true" />
                {t.profiles.addRemoteButton}
              </button>
            }
          />
          <div className="remote-page-body">
            <div className="server-panel-stack">
              {error && (
                <p role="alert" className="server-banner server-banner-error">
                  {error}{' '}
                  <button
                    className="remote-link"
                    onClick={() => {
                      setError('');
                      refresh((n) => n + 1);
                    }}
                  >
                    {t.profiles.refreshList}
                  </button>
                </p>
              )}
              {!rows.length && loaded && !error && (
                <p className="server-empty-note">{t.profiles.emptyList}</p>
              )}
              {rows.length > 0 && (
                <ul
                  className="remote-profile-list"
                  aria-label={t.profiles.listAria}
                >
                  {rows.map(({ id, profile, backend }) => {
                    const name = profile?.name ?? backend!.name;
                    const status = backend?.status ?? 'offline';
                    const active = status !== 'offline';
                    const address = profile?.address ?? backend!.hostname;
                    return (
                      <li key={id}>
                        <RemoteMark
                          appearance={
                            backend?.appearance ?? profile?.appearance
                          }
                          size={28}
                        />
                        <div className="remote-profile-text">
                          <span className="remote-profile-name">{name}</span>
                          <span
                            className="remote-profile-detail"
                            title={address}
                          >
                            {address}
                          </span>
                          {backend?.description &&
                            status !== 'online' &&
                            !isIdleOfflineDescription(backend.description) && (
                              <span
                                className="remote-profile-detail"
                                title={localizeBackendDescription(
                                  backend.description,
                                  locale,
                                )}
                              >
                                {localizeBackendDescription(
                                  backend.description,
                                  locale,
                                )}
                              </span>
                            )}
                          {status === 'online' &&
                            backend?.compatibility &&
                            backend.compatibility.state !== 'compatible' && (
                              <span
                                className="remote-profile-detail remote-compat-hint"
                                title={
                                  backend.compatibility.state === 'hostOlder'
                                    ? t.profiles.compatHostOlder(
                                        backend.compatibility.hostVersion,
                                        backend.compatibility.clientVersion,
                                      )
                                    : t.profiles.compatClientOlder(
                                        backend.compatibility.hostVersion,
                                        backend.compatibility.clientVersion,
                                      )
                                }
                              >
                                {backend.compatibility.state === 'hostOlder'
                                  ? t.profiles.compatHostOlder(
                                      backend.compatibility.hostVersion,
                                      backend.compatibility.clientVersion,
                                    )
                                  : t.profiles.compatClientOlder(
                                      backend.compatibility.hostVersion,
                                      backend.compatibility.clientVersion,
                                    )}
                              </span>
                            )}
                        </div>
                        <span
                          className="remote-profile-status"
                          data-status={status}
                        >
                          {statusLabel[status]}
                        </span>
                        <button
                          type="button"
                          disabled={!!pending}
                          className="launcher-footer-button"
                          aria-label={
                            active
                              ? t.profiles.disconnectAria(name)
                              : t.profiles.connectAria(name)
                          }
                          onClick={() =>
                            void command(id, () =>
                              active
                                ? remotes.disconnect(id)
                                : remotes.connect(id),
                            )
                          }
                        >
                          {active ? t.profiles.disconnect : t.profiles.connect}
                        </button>
                        {profile && (
                          <button
                            ref={(el) => {
                              if (el) editButtons.current.set(id, el);
                              else editButtons.current.delete(id);
                            }}
                            className="launcher-clear"
                            aria-label={t.profiles.editAria(name)}
                            title={t.profiles.editTooltip}
                            onClick={() => {
                              setError('');
                              setPage({ kind: 'edit', profile });
                            }}
                          >
                            <Pencil aria-hidden="true" />
                          </button>
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
          </div>
        </>
      )}
    </main>
  );
}
