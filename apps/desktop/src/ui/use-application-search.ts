import { useEffect, useMemo, useRef, useState } from 'react';
import type { ClientGateway } from '../domain/gateway';
import type { Backend, RemoteSearchResults } from '../domain/model';

type Answer = RemoteSearchResults | 'failed';
type PendingSearch = { next?: () => Promise<void> };

/** Keep paths on the client until the user chooses a specific remote. */
export function executableQuery(input: string): { path?: string } | undefined {
  const text = input.trim();
  if (!/^"?(?:[a-z]:|[\\/]|\.{1,2}[\\/]|%[^%]+%[\\/])/i.test(text)) return;
  const path = (
    text.startsWith('"') && text.endsWith('"') ? text.slice(1, -1) : text
  ).replaceAll('/', '\\');
  if (!/^[a-z]:\\/i.test(path) || !/\.exe$/i.test(path)) return {};
  const segments = path.slice(3).split('\\');
  if (
    segments.some(
      (segment) =>
        !segment || /[<>:"|?*]/.test(segment) || /[. ]$/.test(segment),
    )
  )
    return {};
  if (Array.from(path).some((character) => character.charCodeAt(0) < 32))
    return {};
  return { path };
}

// A slow host gets the latest edit as soon as its outstanding search returns.
// Other hosts can finish independently. Superseded queries never update the UI.
function schedule(
  queue: Map<string, PendingSearch>,
  scope: string,
  read: () => Promise<void>,
) {
  const busy = queue.get(scope);
  if (busy) {
    busy.next = read;
    return;
  }
  const slot: PendingSearch = { next: read };
  queue.set(scope, slot);
  void (async () => {
    try {
      while (slot.next) {
        const current = slot.next;
        slot.next = undefined;
        await current();
      }
    } finally {
      queue.delete(scope);
    }
  })();
}

export function useApplicationSearch(
  gateway: ClientGateway,
  remotes: readonly Backend[],
  query: string,
) {
  // Snapshots are also published for unrelated window and mapping changes.
  const scopeKey = JSON.stringify(
    remotes.flatMap((backend) => {
      const { appSearch, launchScope } = backend.commands;
      return backend.status === 'online' && appSearch && launchScope
        ? [[backend.id, launchScope] as const]
        : [];
    }),
  );
  const targets = useMemo(
    (): Array<readonly [string, string]> => JSON.parse(scopeKey),
    [scopeKey],
  );
  const connectionKey = JSON.stringify(
    remotes.map((backend) => [backend.id, backend.status === 'offline']),
  );
  const term = query.trim();
  const enabled =
    !!term &&
    new TextEncoder().encode(term).length <= 128 &&
    !!gateway.searchApplications &&
    !!gateway.launchApplication;
  const [attempt, setAttempt] = useState(0);
  const queryKey = JSON.stringify([
    connectionKey,
    enabled ? term : '',
    attempt,
  ]);
  const requestKey = JSON.stringify([scopeKey, queryKey]);
  const queue = useRef(new Map<string, PendingSearch>());
  const [state, setState] = useState<{
    queryKey: string;
    answers: Map<string, Answer>;
    byBackend: Map<string, RemoteSearchResults>;
  }>();
  const activeState = state?.queryKey === queryKey ? state : undefined;
  const answers = activeState?.answers;

  useEffect(() => {
    if (!enabled) return;
    let current = true;
    for (const [backendId, scope] of targets) {
      if (answers?.has(scope)) continue;
      schedule(queue.current, scope, async () => {
        if (!current) return;
        let answer: Answer;
        try {
          answer = await gateway.searchApplications!(scope, term);
        } catch {
          answer = 'failed';
        }
        if (current)
          setState((previous) => {
            const sameQuery = previous?.queryKey === queryKey;
            const nextAnswers = new Map(sameQuery ? previous.answers : []).set(
              scope,
              answer,
            );
            const nextByBackend = new Map(sameQuery ? previous.byBackend : []);
            if (answer === 'failed') nextByBackend.delete(backendId);
            else nextByBackend.set(backendId, answer);
            return {
              queryKey,
              answers: nextAnswers,
              byBackend: nextByBackend,
            };
          });
      });
    }
    return () => {
      current = false;
    };
  }, [gateway, enabled, targets, answers, queryKey, requestKey, term]);

  const applications = useMemo(
    () =>
      new Map(
        targets.flatMap(([backendId, scope]) => {
          const answer = answers?.get(scope);
          if (answer === 'failed') return [];
          const resolved = answer ?? activeState?.byBackend.get(backendId);
          return resolved ? [[scope, resolved.applications] as const] : [];
        }),
      ),
    [targets, answers, activeState],
  );
  const completedCount = targets.filter(([, scope]) =>
    answers?.has(scope),
  ).length;
  return {
    applications,
    pending: enabled && targets.length > completedCount,
    searchingMultiple: enabled && targets.length > 1,
    failed: remotes.filter(
      (backend) =>
        backend.commands.launchScope &&
        answers?.get(backend.commands.launchScope) === 'failed',
    ),
    truncated: targets.some(([, scope]) => {
      const answer = answers?.get(scope);
      return !!answer && answer !== 'failed' && answer.truncated;
    }),
    retry: () => setAttempt((prior) => prior + 1),
  };
}
