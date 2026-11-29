// Shared strict MSW server for the 29 test files that opted in to failing on
// unmocked HTTP requests. MSW 3 removed `onUnhandledRequest`; an unmatched
// request now emits `request:unhandled`. The factory records each unhandled
// request and fails the owning test deterministically in afterEach, so a thrown
// listener alone cannot be swallowed by application code.
import { setupServer, type SetupServer } from 'msw/node';
import { afterAll, afterEach, beforeAll } from 'vitest';

export function createStrictServer(...handlers: Parameters<typeof setupServer>): SetupServer {
  const server = setupServer(...handlers);
  const unhandled: string[] = [];
  server.events.on('request:unhandled', ({ request }) => {
    unhandled.push(`${request.method} ${request.url}`);
  });
  beforeAll(() => { server.listen(); });
  afterEach(() => {
    const seen = unhandled.splice(0);
    server.resetHandlers();
    if (seen.length > 0) {
      throw new Error(`unmocked HTTP request(s): ${seen.join(', ')}`);
    }
  });
  afterAll(() => { server.close(); });
  return server;
}
