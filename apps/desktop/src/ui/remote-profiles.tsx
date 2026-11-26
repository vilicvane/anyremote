import { useId, useLayoutEffect, useRef, useState } from 'react';
import { ArrowLeft, FileKey2, Pencil, Plus } from 'lucide-react';
import type { ClientGateway } from '../domain/gateway';
import type { Backend, RemoteProfile } from '../domain/model';
import { errorMessage } from '../state/directory';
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

function RemoteForm({
  remotes,
  profile,
  active,
  back,
  saved,
  removed,
}: {
  remotes: Remotes;
  profile?: RemoteProfile;
  active: boolean;
  back: () => void;
  saved: (profile: RemoteProfile) => Promise<void>;
  removed: () => void;
}) {
  const id = useId();
  const first = useRef<HTMLInputElement>(null);
  const picker = useRef<HTMLButtonElement>(null);
  const [name, setName] = useState(profile?.name ?? '');
  const [address, setAddress] = useState(profile?.address ?? '');
  const [identity, setIdentity] = useState(profile?.identityPath ?? '');
  const [auto, setAuto] = useState(profile?.autoConnect ?? true);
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
      if (path) setIdentity(path);
      picker.current?.focus();
    });
  }
  async function save() {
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
          <div className="remote-field">
            <label htmlFor={id + '-name'}>名称</label>
            <input
              ref={first}
              id={id + '-name'}
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="工作电脑"
              required
              autoComplete="off"
            />
          </div>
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
                {identity ? identity.split(/[\\/]/).pop() : '选择 client.json…'}
              </span>
            </button>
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
          {profile ? '保存' : '保存并连接'}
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
  close,
}: {
  remotes: Remotes;
  backends: Backend[];
  startWithForm: boolean;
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
  }, [remotes, sequence]);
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
  function back() {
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
      className="launcher"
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
          active={backends.some(
            (x) => x.id === page.profile?.id && x.status !== 'offline',
          )}
          back={back}
          removed={() => list()}
          saved={async (profile) => {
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
      ) : (
        <>
          <header className="remote-page-heading" data-tauri-drag-region>
            <Back onClick={close} name="返回搜索" />
            <h1 ref={heading} tabIndex={-1}>
              管理远端
            </h1>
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
