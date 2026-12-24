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

async function listConnectedApps(): Promise<ConnectedApps> {
  const { data, response } = await createApiClient().GET('/api/v1/connected-apps');
  if (!response.ok || !Array.isArray(data?.apps)) {
    throw new OperationApiError('Could not load connected apps.', response.status);
  }
  return data;
}

/**
 * `DELETE /api/v1/connected-apps/{id}`. A 404 means the app is already gone, so
 * it resolves. Anything else, including 503, rejects: the app may keep access.
 */
export async function disconnectApp(id: string): Promise<void> {
  const { response } = await createApiClient().DELETE('/api/v1/connected-apps/{id}', {
    params: { path: { id } },
  });
  if (!response.ok && response.status !== 404) {
    throw new OperationApiError('Could not disconnect the app.', response.status);
  }
}

export function useConnectedApps(): UseQueryResult<ConnectedApps, OperationApiError> {
  return useQuery<ConnectedApps, OperationApiError>({
    queryKey: connectedAppsKey,
    queryFn: listConnectedApps,
    retry: false,
  });
}
