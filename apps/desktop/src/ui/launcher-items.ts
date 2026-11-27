import {
  windowEntries,
  type Backend,
  type DirectorySnapshot,
  type RemoteLaunchTarget,
  type WindowEntry,
} from '../domain/model';

export function matches(value: string, query: string) {
  const text = value.normalize('NFKC').toLocaleLowerCase();
  return query
    .normalize('NFKC')
    .toLocaleLowerCase()
    .trim()
    .split(/\s+/)
    .every((token) => text.includes(token));
}

export interface LauncherItem {
  id: string;
  backendId: string;
  title: string;
  subtitle: string;
  mapped: boolean;
  iconId?: string;
  fallbackIconId?: string;
  matchedByRemote?: boolean;
  window?: WindowEntry;
  launch?: { scope: string | null; target: RemoteLaunchTarget };
  closeApp?: string;
  returnControl?: string;
}

type AppCandidate = Backend['commands']['launchers'][number];
type Display = DirectorySnapshot['displays'][number];

export function remoteLabel(backend: Backend, remotes: readonly Backend[]) {
  return remotes.some(
    (other) => other.id !== backend.id && other.name === backend.name,
  )
    ? backend.name + ' · ' + backend.hostname
    : backend.name;
}

export function displayItem(display: Display, backend: Backend): LauncherItem {
  return {
    id: display.id,
    backendId: backend.id,
    title: display.name,
    subtitle: `${display.primary ? '主显示器' : '显示器'} · ${display.width} × ${display.height}`,
    mapped: display.mapped,
    returnControl: backend.commands.returnControl ?? undefined,
  };
}

export function launcherGroups(
  snapshot: DirectorySnapshot,
  discovered: ReadonlyMap<string, readonly AppCandidate[]>,
) {
  const windows = windowEntries(snapshot);
  return snapshot.backends.map((backend) => {
    const displays =
      backend.status === 'online'
        ? snapshot.displays.filter(
            (display) => display.backendId === backend.id,
          )
        : [];
    const items: LauncherItem[] = [];
    const group = {
      backend,
      label: remoteLabel(backend, snapshot.backends),
      displays,
      items,
    };
    if (backend.status !== 'online') return group;

    // APP-only sessions also expose the control handoff in their item actions.
    const returnControl = displays.length
      ? undefined
      : (backend.commands.returnControl ?? undefined);
    for (const entry of windows) {
      if (entry.backend.id !== backend.id) continue;
      items.push({
        id: entry.window.id,
        backendId: backend.id,
        title: entry.window.title,
        subtitle: entry.application.name,
        mapped: entry.mapped,
        window: entry,
        iconId: entry.window.id,
        closeApp: backend.commands.closeApps[entry.application.id],
        returnControl,
      });
    }
    const scope = backend.commands.launchScope ?? null;
    const results = (scope && discovered.get(scope)) || [];
    const matched = new Set(results.map((candidate) => candidate.token));
    const candidates = new Map<string, AppCandidate>();
    for (const candidate of [...backend.commands.launchers, ...results]) {
      if (!candidates.has(candidate.token))
        candidates.set(candidate.token, candidate);
    }
    for (const { token, label } of candidates.values()) {
      const iconWindowId = backend.commands.launcherWindows?.[token];
      items.push({
        id: `${scope ?? backend.id}:${token}`,
        backendId: backend.id,
        title: label,
        subtitle: '启动远端应用',
        mapped: false,
        matchedByRemote: matched.has(token),
        launch: { scope, target: { kind: 'launcher', token } },
        iconId: iconWindowId ?? token,
        fallbackIconId: iconWindowId ? token : undefined,
        returnControl,
      });
    }
    return group;
  });
}

export function pathLaunchItems(
  path: string,
  remotes: readonly Backend[],
): LauncherItem[] {
  const executable = path.slice(path.lastIndexOf('\\') + 1);
  return remotes.flatMap((backend): LauncherItem[] => {
    const { launchByPath, launchScope } = backend.commands;
    if (backend.status !== 'online' || !launchByPath || !launchScope) return [];
    return [
      {
        id: `${launchScope}:path`,
        backendId: backend.id,
        title: remoteLabel(backend, remotes),
        subtitle: '启动 ' + executable,
        mapped: false,
        launch: { scope: launchScope, target: { kind: 'path', path } },
      },
    ];
  });
}
