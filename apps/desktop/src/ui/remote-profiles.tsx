import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { ArrowLeft, Check, FileKey2, ImagePlus, Palette, Pencil, Plus, X } from 'lucide-react';
import type { ClientGateway } from '../domain/gateway';
import type { Backend, RemoteProfile } from '../domain/model';
import { errorMessage } from '../state/directory';
import {
  REMOTE_COLOR_PRESETS,
  REMOTE_ICON_PRESETS,
  RemoteGlyph,
  RemoteMark,
  isLightRemoteColor,
  nextUnusedRemoteColor,
  resolveRemoteColorHex,
} from './remote-mark';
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
  backend,
  defaultColor,
  active,
  back,
  saved,
  removed,
}: {
  remotes: Remotes;
  profile?: RemoteProfile;
  backend?: Backend;
  defaultColor: string;
  active: boolean;
  back: () => void;
  saved: (profile: RemoteProfile) => Promise<void>;
  removed: () => void;
}) {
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
  const [icon, setIcon] = useState(profile?.appearance?.icon ?? 'grid');
  const [customIconPath, setCustomIconPath] = useState<string | null>(
    profile?.appearance?.customIconPath ?? null,
  );
  const [customIconUrl, setCustomIconUrl] = useState<string | null>(
    backend?.appearance?.iconUrl ?? null,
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
    first.current?.focus();
    return () => {
      live.current = false;
    };
  }, []);
  useEffect(() => {
    if (!customIconPath || customIconUrl || !remotes.previewIcon) return;
    let activeLoad = true;
    void remotes
      .previewIcon(customIconPath)
      .then((url) => {
        if (activeLoad && live.current && url) setCustomIconUrl(url);
      })
      .catch(() => {});
    return () => {
      activeLoad = false;
    };
  }, [customIconPath, customIconUrl, remotes]);
  async function pickCustomIcon() {
    if (!remotes.pickIcon) return;
    await work(async () => {
      const picked = await remotes.pickIcon!();
      if (!live.current || !picked) return;
      setCustomIconPath(picked.path);
      setCustomIconUrl(picked.previewUrl ?? null);
    });
  }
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
        setError('请输入远端连接地址或粘贴 anyremote://pair?... 配对链接。');
        pairingInputRef.current?.focus();
        return;
      }
      const isUri = trimmedInput.toLowerCase().startsWith('anyremote://pair?');
      if (!isUri && !pairingCode.trim()) {
        setError('请输入被控端显示的 12 位一次性配对码。');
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
            icon,
            ...(customIconPath ? { customIconPath } : {}),
          },
        });
        if (live.current) await saved(result);
      });
      return;
    }
    if (!identity) {
      setError('请选择这个远端的客户端身份文件。');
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
          icon,
          ...(customIconPath ? { customIconPath } : {}),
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
          <h1>删除远端</h1>
        </header>
        <div className="remote-page-body">
          <p className="remote-confirm">
            从这台电脑移除「{profile.name}」？
            {active && '该远端的连接和窗口映射将关闭。'}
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
            取消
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
            确认删除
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
          name="返回"
        />
        <h1>{profile ? '编辑远端' : '添加远端'}</h1>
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
              aria-label="添加方式"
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
                配对码连接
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
                导入配对包 / 身份文件
              </button>
            </div>
          )}
          <div className="remote-field">
            <label htmlFor={id + '-name'}>名称</label>
            <input
              ref={first}
              id={id + '-name'}
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder={
                formMode === 'pair' ? '可选（默认采用远端主机名）' : '工作电脑'
              }
              required={formMode === 'file'}
              autoComplete="off"
            />
          </div>
          {formMode === 'pair' ? (
            <>
              <div className="remote-field">
                <label htmlFor={id + '-pair-input'}>地址或链接</label>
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
                  placeholder="192.168.1.10:47990 或 anyremote://pair?..."
                  required
                  autoComplete="off"
                  spellCheck={false}
                />
              </div>
              <div className="remote-field">
                <label htmlFor={id + '-pair-code'}>一次性配对码</label>
                <input
                  ref={pairingCodeRef}
                  id={id + '-pair-code'}
                  value={pairingCode}
                  onChange={(e) => setPairingCode(e.target.value.toUpperCase())}
                  placeholder="ABCD-EFGH-JKLM"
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
            </>
          ) : (
            <>
              <div className="remote-field">
                <label htmlFor={id + '-address'}>连接地址</label>
                <input
                  id={id + '-address'}
                  value={address}
                  onChange={(e) => setAddress(e.target.value)}
                  placeholder="192.168.1.10:47990"
                  required
                  disabled={active}
                  autoComplete="off"
                  spellCheck={false}
                />
              </div>
              <div className="remote-field">
                <label htmlFor={id + '-identity'}>身份文件</label>
                <button
                  ref={picker}
                  id={id + '-identity'}
                  type="button"
                  className="identity-picker"
                  title={identity || undefined}
                  aria-label={identity ? '更换身份文件' : '选择身份文件'}
                  disabled={active}
                  aria-disabled={working || active}
                  onClick={() => void pick()}
                >
                  <FileKey2 aria-hidden="true" />
                  <span>
                    {identity
                      ? identity.split(/[\\/]/).pop()
                      : remotes.inspectIdentity
                        ? '选择 .anyremote.json 或 client.json…'
                        : '选择 client.json…'}
                  </span>
                </button>
              </div>
              {isBundle && (
                <p className="remote-field-note">
                  已识别单文件配对包，保存后将自动提取并托管客户端身份。
                </p>
              )}
            </>
          )}
          <div className="remote-field remote-field-appearance">
            <label>任务栏图标</label>
            <div className="remote-appearance-editor">
              <div className="remote-appearance-top">
                <RemoteMark
                  appearance={{
                    color,
                    colorHex: resolveRemoteColorHex(color),
                    icon,
                  }}
                  iconUrl={customIconPath ? customIconUrl : null}
                  size={34}
                />
                <div
                  className="remote-color-swatches"
                  role="radiogroup"
                  aria-label="远端标识配色"
                >
                  {REMOTE_COLOR_PRESETS.map((preset) => {
                    const selected =
                      color.toLowerCase() === preset.key ||
                      color.toUpperCase() === preset.hex;
                    return (
                      <button
                        key={preset.key}
                        type="button"
                        role="radio"
                        aria-checked={selected}
                        aria-label={preset.label}
                        title={preset.label}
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
                        title="自定义颜色"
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
                          aria-label="自定义颜色"
                          value={customHex}
                          disabled={working}
                          onChange={(e) => setColor(e.target.value.toUpperCase())}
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
              <div className="remote-icon-row">
                <div
                  className="remote-icon-options"
                  role="radiogroup"
                  aria-label="远端内置图标"
                >
                  {REMOTE_ICON_PRESETS.map(({ key, label }) => {
                    const selected = !customIconPath && icon === key;
                    return (
                      <button
                        key={key}
                        type="button"
                        role="radio"
                        aria-checked={selected}
                        aria-label={label}
                        title={label}
                        className="remote-icon-option"
                        disabled={working}
                        onClick={() => {
                          setIcon(key);
                          setCustomIconPath(null);
                          setCustomIconUrl(null);
                        }}
                      >
                        <RemoteGlyph icon={key} />
                      </button>
                    );
                  })}
                </div>
                {remotes.pickIcon && (
                  <div className="remote-custom-icon-actions">
                    <button
                      type="button"
                      className="launcher-footer-button remote-custom-icon-btn"
                      disabled={working}
                      onClick={() => void pickCustomIcon()}
                    >
                      <ImagePlus aria-hidden="true" />
                      <span>{customIconPath ? '更换图片' : '自定义图标…'}</span>
                    </button>
                    {customIconPath && (
                      <button
                        type="button"
                        className="launcher-clear"
                        aria-label="恢复内置图标"
                        title="恢复内置图标"
                        disabled={working}
                        onClick={() => {
                          setCustomIconPath(null);
                          setCustomIconUrl(null);
                        }}
                      >
                        <X aria-hidden="true" />
                      </button>
                    )}
                  </div>
                )}
              </div>
            </div>
          </div>
          <label className="remote-check">
            <input
              type="checkbox"
              checked={auto}
              onChange={(e) => setAuto(e.target.checked)}
            />
            启动时自动连接
          </label>
          {active && (
            <p className="remote-field-note">
              断开后可更换连接地址和身份文件。
            </p>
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
            删除远端
          </button>
        )}
        <button
          className="launcher-footer-button"
          type="button"
          disabled={working}
          onClick={back}
        >
          取消
        </button>
        <button
          type="submit"
          form={id}
          aria-disabled={working}
          className="launcher-footer-button launcher-primary"
        >
          {profile ? '保存' : formMode === 'pair' ? '配对并连接' : '保存并连接'}
        </button>
      </footer>
    </div>
  );
}

const statusLabel = {
  online: '已连接',
  offline: '未连接',
  connecting: '连接中',
  restricted: '受限',
} as const;

export function RemoteProfiles({
  remotes,
  backends,
  startWithForm,
  initialEditId,
  onOpenServer,
  close,
}: {
  remotes: Remotes;
  backends: Backend[];
  startWithForm: boolean;
  initialEditId?: string;
  onOpenServer?: () => void;
  close: () => void;
}) {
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
    (restore ?? heading.current)?.focus({ preventScroll: true });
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
      aria-label="远端连接"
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
          backend={backends.find((x) => x.id === page.profile?.id)}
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
          <header className="remote-page-heading" data-tauri-drag-region>
            <Back onClick={close} name="返回搜索" />
            {onOpenServer ? (
              <>
                <h1 ref={heading} tabIndex={-1} className="launcher-sr">
                  管理远端
                </h1>
                <div
                  className="remote-header-tabs"
                  role="tablist"
                  aria-label="管理视图"
                >
                  <button
                    type="button"
                    role="tab"
                    aria-selected={true}
                    className="remote-header-tab"
                  >
                    远端连接
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={false}
                    className="remote-header-tab"
                    onClick={onOpenServer}
                  >
                    本机被控
                  </button>
                </div>
              </>
            ) : (
              <h1 ref={heading} tabIndex={-1}>
                管理远端
              </h1>
            )}
            <button
              className="launcher-footer-button"
              onClick={() => {
                setError('');
                setPage({ kind: 'edit' });
              }}
            >
              <Plus aria-hidden="true" />
              添加远端
            </button>
          </header>
          <div className="remote-page-body">
            {error && (
              <p role="alert" className="remote-confirm remote-form-error">
                {error}{' '}
                <button
                  className="remote-link"
                  onClick={() => {
                    setError('');
                    refresh((n) => n + 1);
                  }}
                >
                  刷新列表
                </button>
              </p>
            )}
            {!rows.length && loaded && !error && (
              <p className="remote-confirm">还没有添加远端</p>
            )}
            <ul className="remote-profile-list" aria-label="远端">
              {rows.map(({ id, profile, backend }) => {
                const name = profile?.name ?? backend!.name;
                const status = backend?.status ?? 'offline';
                const active = status !== 'offline';
                const address = profile?.address ?? backend!.hostname;
                return (
                  <li key={id}>
                    <RemoteMark
                      appearance={backend?.appearance ?? profile?.appearance}
                      size={28}
                    />
                    <div className="remote-profile-text">
                      <span className="remote-profile-name">{name}</span>
                      <span className="remote-profile-detail" title={address}>
                        {address}
                      </span>
                      {backend?.description &&
                        status !== 'online' &&
                        !['尚未连接。', '已断开连接。', '未连接。'].includes(
                          backend.description,
                        ) && (
                          <span
                            className="remote-profile-detail"
                            title={backend.description}
                          >
                            {backend.description}
                          </span>
                        )}
                    </div>
                    <span className="remote-profile-status">
                      {statusLabel[status]}
                    </span>
                    <button
                      type="button"
                      disabled={!!pending}
                      className="launcher-footer-button"
                      aria-label={(active ? '断开 ' : '连接 ') + name}
                      onClick={() =>
                        void command(id, () =>
                          active ? remotes.disconnect(id) : remotes.connect(id),
                        )
                      }
                    >
                      {active ? '断开' : '连接'}
                    </button>
                    {profile && (
                      <button
                        ref={(el) => {
                          if (el) editButtons.current.set(id, el);
                          else editButtons.current.delete(id);
                        }}
                        className="launcher-clear"
                        aria-label={'编辑 ' + name}
                        title="编辑远端"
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
          </div>
        </>
      )}
    </main>
  );
}
