import {
  useCallback,
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react';
import * as Tooltip from '@radix-ui/react-tooltip';
import { AlertCircle, CheckCircle2, RefreshCw, X } from 'lucide-react';
import { windowEntries } from './domain/model';
import { useI18n } from './i18n/context';
import { I18nProvider } from './i18n/provider';
import { type DirectoryStore, errorMessage } from './state/directory';
import { Launcher } from './ui/launcher';
import { MappedWindow } from './ui/mapped-window';
import { Brand, type RunAction } from './ui/primitives';

function subscribeLocation(callback: () => void) {
  window.addEventListener('hashchange', callback);
  return () => window.removeEventListener('hashchange', callback);
}

export function App({ store }: { store: DirectoryStore }) {
  return (
    <I18nProvider settingsGateway={store.gateway.settings}>
      <AppShell store={store} />
    </I18nProvider>
  );
}

function AppShell({ store }: { store: DirectoryStore }) {
  const { t } = useI18n();
  const state = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const route = useSyncExternalStore(subscribeLocation, () => location.hash);
  const nativeWindowId = new URLSearchParams(location.search).get('window');
  const mappedId =
    nativeWindowId ?? (route.startsWith('#window/') ? route.slice(8) : null);
  const [pending, setPending] = useState<ReadonlySet<string>>(new Set());
  const pendingRef = useRef(new Set<string>());
  const [notice, setNotice] = useState<{ text: string; error: boolean } | null>(
    null,
  );
  const [activationCounter, setActivationCounter] = useState(0);
  const [launcherVisible, setLauncherVisible] = useState(
    store.gateway.environment !== 'desktop',
  );
  useEffect(() => store.connect(), [store]);

  useEffect(() => {
    if (mappedId) return;
    let disposed = false;
    let unsubscribe: (() => void) | undefined;
    void store.gateway
      .subscribeLauncherActivation(() => {
        if (!disposed) {
          setNotice(null);
          setLauncherVisible(true);
          setActivationCounter((counter) => counter + 1);
        }
      })
      .then((stop) => {
        if (disposed) stop();
        else unsubscribe = stop;
      })
      .catch((error: unknown) => {
        if (!disposed) setNotice({ text: errorMessage(error), error: true });
      });
    return () => {
      disposed = true;
      unsubscribe?.();
    };
  }, [store, mappedId]);

  useEffect(() => {
    if (mappedId || !store.gateway.subscribeLauncherVisibility) return;
    let disposed = false;
    let receivedVisibilityEvent = false;
    let unsubscribe: (() => void) | undefined;
    const onFocus = () => {
      if (!disposed) {
        receivedVisibilityEvent = true;
        setLauncherVisible(true);
      }
    };
    window.addEventListener('focus', onFocus);
    void store.gateway
      .subscribeLauncherVisibility((visible) => {
        if (!disposed) {
          receivedVisibilityEvent = true;
          setLauncherVisible(visible);
        }
      })
      .then((stop) => {
        if (disposed) stop();
        else unsubscribe = stop;
      })
      .catch(() => {});
    if (store.gateway.isLauncherVisible) {
      void store.gateway
        .isLauncherVisible()
        .then((visible) => {
          if (!disposed && !receivedVisibilityEvent) {
            setLauncherVisible(visible);
          }
        })
        .catch(() => {});
    }
    return () => {
      disposed = true;
      window.removeEventListener('focus', onFocus);
      unsubscribe?.();
    };
  }, [store, mappedId]);

  const dismissLauncher = useCallback(
    () => store.gateway.dismissLauncher(),
    [store],
  );

  const run: RunAction = useCallback((key, action, success) => {
    if (pendingRef.current.has(key)) return;
    pendingRef.current.add(key);
    setPending(new Set(pendingRef.current));
    setNotice(null);
    void action()
      .then(() => {
        if (success) setNotice({ text: success, error: false });
      })
      .catch((error: unknown) =>
        setNotice({ text: errorMessage(error), error: true }),
      )
      .finally(() => {
        pendingRef.current.delete(key);
        setPending(new Set(pendingRef.current));
      });
  }, []);

  const entry =
    state.snapshot && mappedId
      ? windowEntries(state.snapshot).find(
          (entry) => entry.window.id === mappedId,
        )
      : undefined;
  return (
    <Tooltip.Provider delayDuration={350}>
      {state.snapshot ? (
        mappedId ? (
          entry ? (
            <MappedWindow
              entry={entry}
              gateway={store.gateway}
              run={run}
              pending={pending}
            />
          ) : (
            <div className="boot-state">
              <AlertCircle />
              <h1>{t.app.windowUnavailable}</h1>
              <button
                className="button primary"
                onClick={() =>
                  run('library', () => store.gateway.showLibrary())
                }
              >
                {t.app.backToList}
              </button>
            </div>
          )
        ) : (
          <div className={`launcher-host ${store.gateway.environment}`}>
            {store.gateway.environment === 'browser' &&
            route === '#launcher-closed' ? (
              <button
                className="button primary"
                onClick={() =>
                  run('library', () => store.gateway.showLibrary())
                }
              >
                {t.app.openAnyRemote}
              </button>
            ) : (
              <Launcher
                snapshot={state.snapshot}
                gateway={store.gateway}
                run={run}
                pending={pending}
                onDismiss={dismissLauncher}
                activationCounter={activationCounter}
                launcherVisible={launcherVisible}
              />
            )}
          </div>
        )
      ) : (
        <div className="boot-state">
          <Brand />
          <h1>
            {state.status === 'error'
              ? t.app.bootErrorTitle
              : t.app.bootLoadingTitle}
          </h1>
          {state.error && <p>{state.error}</p>}
          {state.status === 'error' && (
            <button
              className="button primary"
              disabled={pending.has('refresh')}
              onClick={() => run('refresh', () => store.refresh())}
            >
              <RefreshCw size={16} />
              {t.app.retry}
            </button>
          )}
        </div>
      )}
      {notice && (
        <div
          className={`notice ${notice.error ? 'error' : ''}`}
          role={notice.error ? 'alert' : 'status'}
        >
          {notice.error ? (
            <AlertCircle size={18} />
          ) : (
            <CheckCircle2 size={18} />
          )}
          <span>{notice.text}</span>
          <button
            className="icon-button"
            aria-label={t.app.closeNotice}
            onClick={() => setNotice(null)}
          >
            <X size={16} />
          </button>
        </div>
      )}
    </Tooltip.Provider>
  );
}
