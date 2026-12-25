// Connected apps (#1072): the apps that signed in to this server through the
// browser. Unscoped administrators only; a 403 is a state of its own.
import { useQuery } from '@tanstack/react-query';
import type { UseQueryResult } from '@tanstack/react-query';

import { createApiClient } from './client';
import { OperationApiError } from './operations';
import type { components } from './types';

export type ConnectedApp = components['schemas']['ConnectedApp'];

export type ConnectedApps = components['schemas']['ConnectedApps'];

export const connectedAppsKey = ['connected-apps'] as const;

async function listConnectedApps(signal: AbortSignal): Promise<ConnectedApps> {
  const { data, response } = await createApiClient().GET('/api/v1/connected-apps', { signal });
  if (!response.ok || !Array.isArray(data?.apps)) {
    throw new OperationApiError('Could not load connected apps.', response.status);
  }
  return data;
}

/** The problem `type` of the server's own "no such app". */
const NOT_FOUND_PROBLEM = '/problems/not-found';

/** The problem `type` of a disconnect the server applied but could not save. */
export const STORAGE_PROBLEM = '/problems/connected-app-storage';

function problemType(body: unknown): string | undefined {
  return typeof body === 'object' && body !== null && 'type' in body && typeof body.type === 'string'
    ? body.type
    : undefined;
}

/**
 * `DELETE /api/v1/connected-apps/{id}`. Resolving tells the operator the app has
 * no access, so only two answers do: 204, and a 404 of problem type
 * `not-found`, which is the server saying the app is already gone. Everything
 * else rejects, including another 404 (a proxy, a wrong route) and any other
 * 2xx. The problem type is kept, because one status (503) has several causes.
 */
export async function disconnectApp(id: string): Promise<void> {
  const { error, response } = await createApiClient().DELETE('/api/v1/connected-apps/{id}', {
    params: { path: { id } },
  });
  const gone = response.status === 404 && problemType(error) === NOT_FOUND_PROBLEM;
  if (response.status !== 204 && !gone) {
    throw new OperationApiError(
      'Could not disconnect the app.',
      response.status,
      undefined,
      problemType(error),
    );
  }
}

export function useConnectedApps(): UseQueryResult<ConnectedApps, OperationApiError> {
  return useQuery<ConnectedApps, OperationApiError>({
    queryKey: connectedAppsKey,
    // The signal lets `cancelQueries` abort the request itself; its late answer
    // would be dropped in any case.
    queryFn: ({ signal }) => listConnectedApps(signal),
    retry: false,
  });
}
