import {
  windowEntries,
  type Backend,
  type DirectorySnapshot,
  type RemoteLaunchTarget,
  type WindowEntry,
} from '../domain/model';
import { MESSAGES, type Messages } from '../i18n/messages';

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
type ItemMessages = Messages['items'];

const windowIdOrder = new Intl.Collator('en', { numeric: true });
const defaultItems = MESSAGES['zh-CN'].items;

function sameTitleOrdinals(entries: WindowEntry[]) {
  const byTitle = new Map<string, string[]>();
  for (const { window } of entries) {
    const ids = byTitle.get(window.title);
    if (ids) ids.push(window.id);
    else byTitle.set(window.title, [window.id]);
  }

  const ordinals = new Map<string, number>();
  for (const ids of byTitle.values()) {
    if (ids.length < 2) continue;
    // The directory can reorder foreground and minimized windows between updates.
    ids.sort(windowIdOrder.compare);
    ids.forEach((id, index) => ordinals.set(id, index + 1));
  }
  return ordinals;
}

export function remoteLabel(backend: Backend, remotes: readonly Backend[]) {
  return remotes.some(
    (other) => other.id !== backend.id && other.name === backend.name,
  )
    ? backend.name + ' · ' + backend.hostname
    : backend.name;
}

export function displayItem(
  display: Display,
  backend: Backend,
  itemsText: ItemMessages = defaultItems,
): LauncherItem {
  return {
    id: display.id,
    backendId: backend.id,
    title: display.name,
    subtitle: `${display.primary ? itemsText.primaryDisplay : itemsText.display} · ${display.width} × ${display.height}`,
    mapped: display.mapped,
    returnControl: backend.commands.returnControl ?? undefined,
  };
}

export function launcherGroups(
  snapshot: DirectorySnapshot,
  discovered: ReadonlyMap<string, readonly AppCandidate[]>,
  itemsText: ItemMessages = defaultItems,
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
    const backendWindows = windows.filter(
      (entry) => entry.backend.id === backend.id,
    );
    const ordinals = sameTitleOrdinals(backendWindows);
    for (const entry of backendWindows) {
      const ordinal = ordinals.get(entry.window.id);
      items.push({
        id: entry.window.id,
        backendId: backend.id,
        title: entry.window.title,
        subtitle: ordinal
          ? itemsText.windowOrdinal(ordinal, entry.application.name)
          : entry.application.name,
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
        id: `${backend.id}:${token}`,
        backendId: backend.id,
        title: label,
        subtitle: itemsText.launchRemoteApp,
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
  itemsText: ItemMessages = defaultItems,
): LauncherItem[] {
  const executable = path.slice(path.lastIndexOf('\\') + 1);
  return remotes.flatMap((backend): LauncherItem[] => {
    const { launchByPath, launchScope } = backend.commands;
    if (backend.status !== 'online' || !launchByPath || !launchScope) return [];
    return [
      {
        id: `${backend.id}:path`,
        backendId: backend.id,
        title: remoteLabel(backend, remotes),
        subtitle: itemsText.launchExecutable(executable),
        mapped: false,
        launch: { scope: launchScope, target: { kind: 'path', path } },
      },
    ];
  });
}
