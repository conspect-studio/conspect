// Registered apps (#1139): apps an administrator adds, which sign in with a
// client ID and a client secret. Unscoped administrators with a Conspect key.
//
// The secret is in the answer that adds an app and nowhere else. It must never
// reach a query or mutation cache, so adding is a plain call whose result the
// caller holds in component state: no `useMutation`.
import { useQuery } from '@tanstack/react-query';
import type { UseQueryResult } from '@tanstack/react-query';

import { createApiClient } from './client';
import { OperationApiError } from './operations';
import type { components } from './types';

export type RegisteredApp = components['schemas']['RegisteredApp'];
export type RegisteredApps = components['schemas']['RegisteredApps'];
export type AddedApp = components['schemas']['AddedApp'];
export type NewRegisteredApp = components['schemas']['NewRegisteredApp'];

export const registeredAppsKey = ['registered-apps'] as const;

/** How many apps the server holds at most. */
export const MAX_REGISTERED_APPS = 64;

/** How long adding may take before the result counts as unknown. */
export const ADD_TIME_LIMIT_MS = 20_000;

function problem(body: unknown, field: 'type' | 'detail'): string | undefined {
  if (typeof body !== 'object' || body === null) {
    return undefined;
  }
  const value: unknown = Object.getOwnPropertyDescriptor(body, field)?.value;
  return typeof value === 'string' ? value : undefined;
}

async function listRegisteredApps(signal: AbortSignal): Promise<RegisteredApps> {
  const { data, response } = await createApiClient().GET('/api/v1/registered-apps', { signal });
  if (!response.ok || !Array.isArray(data?.apps)) {
    throw new OperationApiError('Could not load added apps.', response.status);
  }
  return data;
}

export function useRegisteredApps(): UseQueryResult<RegisteredApps, OperationApiError> {
  return useQuery<RegisteredApps, OperationApiError>({
    queryKey: registeredAppsKey,
    queryFn: ({ signal }) => listRegisteredApps(signal),
    retry: false,
  });
}

/**
 * The problem types with which the server says that nothing was added. Any
 * other answer, or none, leaves the result unknown.
 */
const NOTHING_ADDED: ReadonlySet<string> = new Set([
  '/problems/unauthenticated',
  '/problems/forbidden',
  '/problems/validation',
  '/problems/config_locked',
  '/problems/registered-apps-full',
  '/problems/registered-apps-unavailable',
  '/problems/connected-app-storage',
  '/problems/rate-limited',
  '/problems/too-many-requests',
  '/problems/overloaded',
]);

export type AddResult =
  | { readonly kind: 'added'; readonly app: AddedApp }
  | { readonly kind: 'refused'; readonly type: string; readonly detail: string | undefined }
  | { readonly kind: 'unknown' };

/** `POST /api/v1/registered-apps`, with a time limit. Never rejects. */
export async function addRegisteredApp(body: NewRegisteredApp): Promise<AddResult> {
  const limit = new AbortController();
  const timer = setTimeout(() => {
    limit.abort();
  }, ADD_TIME_LIMIT_MS);
  try {
    const { data, error, response } = await createApiClient().POST('/api/v1/registered-apps', {
      body,
      signal: limit.signal,
      cache: 'no-store',
    });
    if (
      response.status === 201 &&
      typeof data?.client_id === 'string' &&
      typeof data.client_secret === 'string'
    ) {
      return { kind: 'added', app: data };
    }
    const type = problem(error, 'type');
    return type !== undefined && !response.ok && NOTHING_ADDED.has(type)
      ? { kind: 'refused', type, detail: problem(error, 'detail') }
      : { kind: 'unknown' };
  } catch {
    return { kind: 'unknown' };
  } finally {
    clearTimeout(timer);
  }
}

/**
 * `DELETE /api/v1/registered-apps/{client_id}`. As for a disconnect, resolving
 * says the app has no access: only a 204, or the server's own "not found".
 */
export async function removeRegisteredApp(clientId: string): Promise<void> {
  const { error, response } = await createApiClient().DELETE(
    '/api/v1/registered-apps/{client_id}',
    { params: { path: { client_id: clientId } } },
  );
  const type = problem(error, 'type');
  const gone = response.status === 404 && type === '/problems/not-found';
  if (response.status !== 204 && !gone) {
    throw new OperationApiError('Could not remove the app.', response.status, undefined, type);
  }
}
