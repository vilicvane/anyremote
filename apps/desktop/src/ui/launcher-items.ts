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

export function remoteLabel(backend: Backend, remotes: readonly Backend[]) {
  return remotes.some(
    (other) => other.id !== backend.id && other.name === backend.name,
  )
    ? backend.hostname
    : backend.name;
}

export function launcherItems(
  snapshot: DirectorySnapshot,
  discovered: ReadonlyMap<string, readonly AppCandidate[]>,
): LauncherItem[] {
  const windows = windowEntries(snapshot).filter(
    (entry) => entry.backend.status === 'online',
  );
  const displays = snapshot.displays.filter((display) =>
    snapshot.backends.some(
      (backend) =>
        backend.id === display.backendId && backend.status === 'online',
    ),
  );
  // APP-only sessions still need a way to hand control back. Use the
  // existing actions panel, including when only a launcher is available.
  const appSessionReturn = (backendId: string) =>
    displays.some((display) => display.backendId === backendId)
      ? undefined
      : (snapshot.backends.find((backend) => backend.id === backendId)?.commands
          .returnControl ?? undefined);
  const items: LauncherItem[] = [
    ...windows.map((entry) => {
      const token = entry.backend.commands.closeApps[entry.application.id];
      return {
        id: entry.window.id,
        backendId: entry.backend.id,
        title: entry.window.title,
        subtitle: entry.application.name,
        mapped: entry.mapped,
        window: entry,
        iconId: entry.window.id,
        closeApp: token,
        returnControl: appSessionReturn(entry.backend.id),
      };
    }),
    ...displays.map((display) => ({
      id: display.id,
      backendId: display.backendId,
      title: displays.length > 1 ? `远端桌面 · ${display.name}` : '远端桌面',
      subtitle: `${display.primary ? '主显示器' : '显示器'} · ${display.width} × ${display.height}`,
      mapped: display.mapped,
      returnControl:
        snapshot.backends.find((backend) => backend.id === display.backendId)
          ?.commands.returnControl ?? undefined,
    })),
    ...snapshot.backends.flatMap((backend): LauncherItem[] => {
      if (backend.status !== 'online') return [];
      const scope = backend.commands.launchScope ?? null;
      const results = (scope && discovered.get(scope)) || [];
      const matches = new Set(results.map((candidate) => candidate.token));
      const candidates = new Map<string, AppCandidate>();
      for (const candidate of [...backend.commands.launchers, ...results]) {
        if (!candidates.has(candidate.token))
          candidates.set(candidate.token, candidate);
      }
      return Array.from(candidates.values(), ({ token, label }) => {
        const iconWindowId = backend.commands.launcherWindows?.[token];
        return {
          id: scope ? `${scope}:${token}` : token,
          backendId: backend.id,
          title: label,
          subtitle: '启动远端应用 · ' + remoteLabel(backend, snapshot.backends),
          mapped: false,
          matchedByRemote: matches.has(token),
          launch: { scope, target: { kind: 'launcher', token } },
          iconId: iconWindowId ?? token,
          fallbackIconId: iconWindowId ? token : undefined,
          returnControl: appSessionReturn(backend.id),
        };
      });
    }),
  ];
  if (snapshot.mode !== 'remote' || snapshot.backends.length < 2) return items;
  // Window and display titles need an origin when shared across hosts.
  const origins = new Map<string, Set<string>>();
  for (const entry of items) {
    const hosts = origins.get(entry.title) ?? new Set<string>();
    hosts.add(entry.backendId);
    origins.set(entry.title, hosts);
  }
  for (const entry of items) {
    if (entry.launch || origins.get(entry.title)!.size < 2) continue;
    const backend = snapshot.backends.find((b) => b.id === entry.backendId)!;
    entry.subtitle += ' · ' + remoteLabel(backend, snapshot.backends);
  }
  return items;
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
