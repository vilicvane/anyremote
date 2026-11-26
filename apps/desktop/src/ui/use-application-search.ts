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
        ? [launchScope]
        : [];
    }),
  );
  const scopes = useMemo((): string[] => JSON.parse(scopeKey), [scopeKey]);
  const term = query.trim();
  const enabled =
    !!term &&
    new TextEncoder().encode(term).length <= 128 &&
    !!gateway.searchApplications &&
    !!gateway.launchApplication;
  const [attempt, setAttempt] = useState(0);
  const key = JSON.stringify([scopeKey, enabled ? term : '', attempt]);
  const queue = useRef(new Map<string, PendingSearch>());
  const [state, setState] = useState<{
    key: string;
    answers: Map<string, Answer>;
  }>();
  const answers = state?.key === key ? state.answers : undefined;
  useEffect(() => {
    if (!enabled) return;
    let current = true;
    for (const scope of scopes) {
      schedule(queue.current, scope, async () => {
        if (!current) return;
        let answer: Answer;
        try {
          answer = await gateway.searchApplications!(scope, term);
        } catch {
          answer = 'failed';
        }
        if (current)
          setState((previous) => ({
            key,
            answers: new Map(previous?.key === key ? previous.answers : []).set(
              scope,
              answer,
            ),
          }));
      });
    }
    return () => {
      current = false;
    };
  }, [gateway, enabled, scopes, key, term]);
  const applications = useMemo(
    () =>
      new Map(
        Array.from(answers ?? []).flatMap(([scope, answer]) =>
          answer === 'failed' ? [] : [[scope, answer.applications] as const],
        ),
      ),
    [answers],
  );
  return {
    applications,
    pending: enabled && scopes.length > (answers?.size ?? 0),
    searchingMultiple: enabled && scopes.length > 1,
    failed: remotes.filter(
      (backend) =>
        backend.commands.launchScope &&
        answers?.get(backend.commands.launchScope) === 'failed',
    ),
    truncated: Array.from(answers?.values() ?? []).some(
      (answer) => answer !== 'failed' && answer.truncated,
    ),
    retry: () => setAttempt((prior) => prior + 1),
  };
}
