import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { ClientGateway } from '../domain/gateway';
import type { Backend, RemoteSearchResults } from '../domain/model';
import { matches } from './launcher-items';

type Answer = RemoteSearchResults | 'failed';
type PendingSearch = {
  next?: () => Promise<void>;
  done: Promise<void>;
};
type CachedBackendSearch = {
  latestTerm: string;
  latestApplications: RemoteSearchResults['applications'];
  history: Map<string, RemoteSearchResults['applications']>;
  knownTokens: Set<string>;
};

const SLOW_SEARCH_MS = 120;
const MAX_HISTORY_TERMS = 24;
const MAX_KNOWN_TOKENS = 256;

function normalizeTerm(value: string) {
  return value.normalize('NFKC').toLocaleLowerCase().trim();
}

function retainCandidate(
  label: string,
  previousTerm: string,
  nextTerm: string,
) {
  if (matches(label, nextTerm)) return true;

  const previous = normalizeTerm(previousTerm);
  const next = normalizeTerm(nextTerm);
  return !matches(label, previousTerm) && next.includes(previous);
}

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

  const slot: PendingSearch = {
    next: read,
    done: Promise.resolve(),
  };
  queue.set(scope, slot);
  slot.done = (async () => {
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
    byBackend: Map<string, CachedBackendSearch>;
  }>();

  if (state) {
    const liveIds = new Set(
      remotes
        .filter((backend) => backend.status !== 'offline')
        .map((backend) => backend.id),
    );
    if (Array.from(state.byBackend.keys()).some((id) => !liveIds.has(id))) {
      setState({
        ...state,
        byBackend: new Map(
          Array.from(state.byBackend).filter(([id]) => liveIds.has(id)),
        ),
      });
    }
  }

  const activeState = state?.queryKey === queryKey ? state : undefined;
  const answers = activeState?.answers;
  const retainedByBackend = enabled ? state?.byBackend : undefined;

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
            const nextByBackend = new Map(previous?.byBackend ?? []);

            if (answer === 'failed') {
              nextByBackend.delete(backendId);
            } else {
              const prior = nextByBackend.get(backendId);
              const history = new Map(prior?.history ?? []);
              const key = normalizeTerm(term);
              history.delete(key);
              history.set(key, answer.applications);
              while (history.size > MAX_HISTORY_TERMS) {
                const oldest = history.keys().next().value;
                if (oldest === undefined) break;
                history.delete(oldest);
              }
              const knownTokens = new Set(prior?.knownTokens ?? []);
              for (const app of answer.applications) {
                knownTokens.delete(app.token);
                knownTokens.add(app.token);
              }
              while (knownTokens.size > MAX_KNOWN_TOKENS) {
                const oldest = knownTokens.values().next().value;
                if (oldest === undefined) break;
                knownTokens.delete(oldest);
              }
              nextByBackend.set(backendId, {
                latestTerm: term,
                latestApplications: answer.applications,
                history,
                knownTokens,
              });
            }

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

  const knownTokens = useMemo(() => {
    const map = new Map<string, readonly string[]>();
    if (!state) return map;
    for (const [backendId, cached] of state.byBackend) {
      if (cached.knownTokens.size) {
        map.set(backendId, Array.from(cached.knownTokens));
      }
    }
    return map;
  }, [state]);

  const applications = useMemo(
    () =>
      enabled
        ? new Map(
            targets.flatMap(([backendId, scope]) => {
              const answer = answers?.get(scope);
              if (answer === 'failed') return [];
              if (answer) return [[scope, answer.applications] as const];

              const cached = retainedByBackend?.get(backendId);
              if (!cached) return [];

              const exact = cached.history.get(normalizeTerm(term));
              if (exact) return [[scope, exact] as const];

              const narrowed = cached.latestApplications.filter((app) =>
                retainCandidate(app.label, cached.latestTerm, term),
              );
              return narrowed.length ? [[scope, narrowed] as const] : [];
            }),
          )
        : new Map<string, RemoteSearchResults['applications']>(),
    [enabled, targets, answers, retainedByBackend, term],
  );

  const completedCount = targets.filter(([, scope]) =>
    answers?.has(scope),
  ).length;
  const pending = enabled && targets.length > completedCount;
  const [slowRequestKey, setSlowRequestKey] = useState<string>();
  const slowPending = pending && slowRequestKey === requestKey;

  useEffect(() => {
    if (!pending) return;
    const timer = window.setTimeout(
      () => setSlowRequestKey(requestKey),
      SLOW_SEARCH_MS,
    );
    return () => window.clearTimeout(timer);
  }, [pending, requestKey]);

  const settle = useCallback(
    (scope: string) => queue.current.get(scope)?.done,
    [],
  );

  return {
    applications,
    knownTokens,
    pending,
    slowPending,
    settle,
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
