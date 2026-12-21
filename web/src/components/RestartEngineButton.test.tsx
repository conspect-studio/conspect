// The "Restart engine" action: nothing is sent until the operator confirms;
// confirming POSTs the admin restart command, then the UI reports the engine
// is back once the control plane goes away and answers again.
import { afterAll, afterEach, beforeAll, describe, expect, it } from "vitest";
import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import { RestartEngineButton } from "./RestartEngineButton";
import { renderWithProviders } from "../test/render";

let restarts = 0;
let statusCalls = 0;
const server = setupServer(
  http.post("*/api/v1/commands/restart", () => {
    restarts += 1;
    return HttpResponse.json({ operation_id: "op", kind: "restart" }, { status: 202 });
  }),
  // Down for the first poll (the old process exited), then back.
  http.get("*/api/v1/config/boot-model", () => {
    statusCalls += 1;
    return statusCalls === 1
      ? HttpResponse.error()
      : HttpResponse.json({ resumed: true });
  }),
);

beforeAll(() => {
  server.listen({ onUnhandledFrame: 'error' });
});
afterEach(() => {
  server.resetHandlers();
  restarts = 0;
  statusCalls = 0;
});
afterAll(() => {
  server.close();
});

describe("RestartEngineButton", () => {
  it("confirms, restarts, and reports when the engine is back", async () => {
    const user = userEvent.setup();
    renderWithProviders(<RestartEngineButton />);

    await user.click(screen.getByRole("button", { name: "Restart engine" }));
    expect(restarts).toBe(0);
    expect(screen.getByRole("dialog", { name: "Restart the engine?" })).toBeTruthy();

    await user.click(screen.getByRole("button", { name: "Restart now" }));
    await waitFor(
      () => {
        expect(screen.getByText(/Control connection restored/)).toBeTruthy();
      },
      { timeout: 8000 },
    );
    expect(restarts).toBe(1);
    expect(statusCalls).toBe(2);
  }, 15000);

  it.each([403, 409, 503])('reports refusal %i without polling or retry', async (status) => {
    server.use(http.post('*/api/v1/commands/restart', () => {
      restarts += 1;
      return HttpResponse.json({}, { status });
    }));
    const user = userEvent.setup();
    renderWithProviders(<RestartEngineButton />);
    await user.click(screen.getByRole('button', { name: 'Restart engine' }));
    expect(screen.getByText(/interrupts program output/)).toBeTruthy();
    await user.click(screen.getByRole('button', { name: 'Restart now' }));
    expect(await screen.findByText(/Sign in as|Restart blocked|Supervised restart is unavailable/)).toBeTruthy();
    expect(restarts).toBe(1);
    expect(statusCalls).toBe(0);
  });

  it('does not mistake an uninterrupted old response for a restart', async () => {
    server.use(http.get('*/api/v1/config/boot-model', () => {
      statusCalls += 1;
      return HttpResponse.json({ resumed: true });
    }));
    const user = userEvent.setup();
    const view = renderWithProviders(<RestartEngineButton />);
    await user.click(screen.getByRole('button', { name: 'Restart engine' }));
    await user.click(screen.getByRole('button', { name: 'Restart now' }));
    await waitFor(() => { expect(statusCalls).toBeGreaterThanOrEqual(2); }, { timeout: 7000 });
    expect(screen.getByText(/Restart accepted/)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Restart engine' })).toBeDisabled();
    view.unmount();
  }, 10000);

  it('never resends after losing the command response', async () => {
    server.use(http.post('*/api/v1/commands/restart', () => {
      restarts += 1;
      return HttpResponse.error();
    }));
    const user = userEvent.setup();
    renderWithProviders(<RestartEngineButton />);
    await user.click(screen.getByRole('button', { name: 'Restart engine' }));
    await user.click(screen.getByRole('button', { name: 'Restart now' }));
    expect(await screen.findByText(/Restart outcome unknown/)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Restart engine' })).toBeDisabled();
    expect(restarts).toBe(1);
  });

  it("cancel sends nothing", async () => {
    const user = userEvent.setup();
    renderWithProviders(<RestartEngineButton />);
    await user.click(screen.getByRole("button", { name: "Restart engine" }));
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(restarts).toBe(0);
  });
});
