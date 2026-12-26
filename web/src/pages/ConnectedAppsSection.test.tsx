// Settings → Connected apps (#1072): every state, the order, where focus goes,
// and what is announced when a disconnect outlives its dialog.
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { screen, waitFor, within } from "@testing-library/react";
import { focusManager } from "@tanstack/react-query";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import { ConnectedAppsSection } from "./ConnectedAppsSection";
import type { ConnectedApp } from "../api/connectedAppsQueries";
import { I18nProvider as AppI18nProvider } from "../i18n/I18nProvider";
import { formatDateTime } from "../i18n/format";
import { renderWithProviders } from "../test/render";

const at = (iso: string): number => Date.parse(iso) / 1000;

function app(over: Partial<ConnectedApp> & { id: string }): ConnectedApp {
  return {
    client_id: "https://claude.ai/oauth/client.json",
    client_host: "claude.ai",
    claimed_name: "Claude",
    access: "view",
    parent_key_id: "gallery-viewer",
    connected_at: at("2026-12-03T09:00:00Z"),
    last_used_at: at("2026-12-10T09:00:00Z"),
    expires_at: at("2027-03-01T00:00:00Z"),
    ...over,
  };
}

const RECENT = app({ id: "recent", claimed_name: "Recent", last_used_at: at("2026-12-22T09:00:00Z") });
const OLDER = app({ id: "older", claimed_name: "Older" });
const UNUSED = app({ id: "unused", claimed_name: "Unused", connected_at: at("2026-12-15T09:00:00Z"), last_used_at: null });
const OPERATE = app({
  id: "operate",
  claimed_name: "Operator",
  access: "operate",
  parent_key_id: "admin",
  last_used_at: at("2026-12-01T09:00:00Z"),
});

const SIGN_IN = "https://public.example.org/mcp";
let apps: ConnectedApp[] = [];
let signInUrl: string | null = SIGN_IN;
const list = (): Response => HttpResponse.json({ sign_in_url: signInUrl, apps });
const server = setupServer(
  http.get("*/api/v1/connected-apps", list),
  http.get("*/api/v1/registered-apps", () => HttpResponse.json({ available: true, apps: [] })),
);

beforeAll(() => {
  server.listen();
});
beforeEach(() => {
  apps = [OLDER, UNUSED, OPERATE, RECENT];
  signInUrl = SIGN_IN;
});
afterEach(() => {
  server.resetHandlers();
});
afterAll(() => {
  server.close();
});

function renderSection(): void {
  renderWithProviders(
    <AppI18nProvider>
      <ConnectedAppsSection />
    </AppI18nProvider>,
  );
}

const rowButton = (name: string): HTMLElement =>
  screen.getByRole("button", { name: new RegExp(`^Disconnect(ing)? ${name} from`) });

const dialog = (): HTMLElement => screen.getByRole("alertdialog", { name: "Disconnect this app?" });

const STORAGE = "/problems/connected-app-storage";
const ASK = "If it still fails, ask the person who manages the server.";
const unsavedDialog = (name: string): string =>
  `${name} is blocked for now, but this could not be saved. It may get access back if the server restarts. Try again before you leave this page. ${ASK}`;
const unsavedPage = (name: string, time: string): string =>
  `${name} (claude.ai), connected ${time}, is blocked for now, but this could not be saved. It may get access back if the server restarts. Try again before you leave this page. ${ASK}`;
const failedDialog = (name: string): string =>
  `Could not disconnect. ${name} may still have access. Try again. ${ASK}`;
const failedPage = (name: string, time: string): string =>
  `Could not disconnect ${name} (claude.ai), connected ${time}. It may still have access. Try again. ${ASK}`;
const connected = (row: ConnectedApp): string =>
  formatDateTime("en", new Date(row.connected_at * 1000));

/** A DELETE whose answer the test releases. */
function holdDelete(): { answer: (status: number) => void; calls: () => number } {
  // A 503 here is the storage one, as routes/connected_apps.rs sends it.
  let release: ((status: number) => void) | undefined;
  let calls = 0;
  server.use(
    http.delete("*/api/v1/connected-apps/:id", async ({ params }) => {
      calls += 1;
      const status = await new Promise<number>((resolve) => {
        release = resolve;
      });
      // A 503 also drops the app from the server's list (it is not saved).
      apps = apps.filter((row) => row.id !== params.id);
      return status === 204
        ? new HttpResponse(null, { status })
        : HttpResponse.json(
            { type: status === 503 ? STORAGE : status === 404 ? "/problems/not-found" : "/problems/x", title: "x", status },
            { status },
          );
    }),
  );
  return {
    answer: (status) => {
      release?.(status);
      release = undefined;
    },
    calls: () => calls,
  };
}

async function openFor(user: ReturnType<typeof userEvent.setup>, name: string): Promise<void> {
  await user.click(rowButton(name));
}

async function confirm(user: ReturnType<typeof userEvent.setup>): Promise<void> {
  await user.click(within(dialog()).getByRole("button", { name: /^(Disconnect|Try again)$/ }));
}

describe("connected apps: load states", () => {
  it("says it is loading inside a status region", async () => {
    server.use(http.get("*/api/v1/connected-apps", () => new Promise<never>(() => undefined)));
    renderSection();
    const text = await screen.findByText("Loading connected apps…");
    expect(text.closest('[role="status"]')).not.toBeNull();
  });

  it("tells a non-administrator, without the disconnect wording", async () => {
    server.use(
      http.get("*/api/v1/connected-apps", () => HttpResponse.json({ status: 403 }, { status: 403 })),
    );
    renderSection();
    expect(
      await screen.findByText("Only an administrator can see or disconnect connected apps."),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Disconnect or remove/)).toBeNull();
    expect(screen.queryByRole("button")).toBeNull();
  });

  it("offers a retry, announces each failure, and keeps focus after success", async () => {
    let fail = true;
    server.use(
      http.get("*/api/v1/connected-apps", () =>
        fail ? HttpResponse.json({ status: 500 }, { status: 500 }) : list(),
      ),
    );
    const user = userEvent.setup();
    renderSection();
    const title = await screen.findByText("Could not load connected apps");
    const retry = screen.getByRole("button", { name: "Try again" });
    await user.click(retry);
    await waitFor(() => {
      expect(screen.getByText("Could not load connected apps")).not.toBe(title);
    });
    expect(retry).toHaveFocus();
    fail = false;
    await user.click(retry);
    await screen.findByRole("table");
    expect(screen.getByRole("heading", { name: "Connected apps" })).toHaveFocus();
  });

  it("gives the server's sign-in address when no app has signed in", async () => {
    apps = [];
    renderSection();
    expect(await screen.findByText("No apps have signed in")).toBeInTheDocument();
    expect(screen.getByText(SIGN_IN)).toBeInTheDocument();
    expect(document.body).not.toHaveTextContent(window.location.origin);
  });

  it("says sign-in is not available when the server gives no address", async () => {
    apps = [];
    signInUrl = null;
    renderSection();
    expect(
      await screen.findByText("App sign-in is not available"),
    ).toBeInTheDocument();
    expect(screen.getByText("Ask the person who manages the server.")).toBeInTheDocument();
    expect(screen.queryByText("No apps have signed in")).toBeNull();
    expect(screen.queryByText(/add this address/)).toBeNull();
    expect(document.body).not.toHaveTextContent("/mcp");
  });
});

describe("connected apps: list", () => {
  it("puts Operate first, then the most recently used or connected", async () => {
    renderSection();
    await screen.findByRole("table");
    const names = screen
      .getAllByRole("rowheader")
      .map((cell) => /“(.*)”/.exec(cell.textContent)?.[1]);
    expect(names).toEqual(["Operator", "Recent", "Unused", "Older"]);
    expect(screen.getByText("Not used yet")).toBeInTheDocument();
    const time = formatDateTime("en", new Date(RECENT.connected_at * 1000));
    expect(rowButton("Recent")).toHaveAccessibleName(
      `Disconnect Recent from claude.ai, key gallery-viewer, connected ${time}`,
    );
  });

  it("names two otherwise identical apps differently", async () => {
    apps = [app({ id: "a" }), app({ id: "b" })];
    renderSection();
    await screen.findByRole("table");
    const names = screen.getAllByRole("button", { name: /^Disconnect/ }).map((b) => b.getAttribute("aria-label"));
    expect(new Set(names).size).toBe(2);
    expect(names[0]).toMatch(/\(1 of 2\)$/);
    expect(names[1]).toMatch(/\(2 of 2\)$/);
  });

  it("renders outside text as text", async () => {
    apps = [app({ id: "x", claimed_name: "<img src=x onerror=alert(1)>" })];
    renderSection();
    await screen.findByRole("table");
    expect(screen.getByText("<img src=x onerror=alert(1)>")).toBeInTheDocument();
    expect(document.querySelector("img")).toBeNull();
  });
});

describe("connected apps: disconnect", () => {
  it("focuses Cancel, shows the details, and returns focus on Cancel, X and Escape", async () => {
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Operator");
    expect(within(dialog()).getByRole("button", { name: "Cancel" })).toHaveFocus();
    expect(dialog()).toHaveAttribute("aria-modal", "true");
    expect(within(dialog()).getByText("App web address")).toBeInTheDocument();
    expect(within(dialog()).getByText(/It loses access now/)).toBeInTheDocument();
    for (const close of [
      () => user.click(within(dialog()).getByRole("button", { name: "Cancel" })),
      () => user.click(within(dialog()).getByRole("button", { name: "Close" })),
      () => user.keyboard("{Escape}"),
    ]) {
      await close();
      expect(screen.queryByRole("alertdialog")).toBeNull();
      await waitFor(() => {
        expect(rowButton("Operator")).toHaveFocus();
      });
      await openFor(user, "Operator");
    }
  });

  it("traps Tab inside the dialog", async () => {
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    for (let step = 0; step < 5; step += 1) {
      await user.tab();
      expect(dialog().contains(document.activeElement)).toBe(true);
    }
    await user.tab({ shift: true });
    expect(dialog().contains(document.activeElement)).toBe(true);
  });

  it("keeps focus in the dialog while busy, sends once, then moves to the next row", async () => {
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Operator");
    const statusRegions = within(dialog()).getByRole("status");
    expect(statusRegions).toBeEmptyDOMElement();
    await confirm(user);
    const pending = within(dialog()).getByRole("button", { name: "Disconnecting…" });
    expect(pending).toHaveAttribute("aria-disabled", "true");
    expect(pending).toHaveFocus();
    expect(statusRegions).toHaveTextContent("Disconnecting Operator…");
    expect(dialog()).not.toHaveTextContent("It loses access now");
    await user.click(pending);
    await waitFor(() => {
      expect(held.calls()).toBe(1);
    });
    held.answer(204);
    await waitFor(() => {
      expect(screen.queryByRole("alertdialog")).toBeNull();
      expect(rowButton("Recent")).toHaveFocus();
    });
    expect(await screen.findByText(/Operator \(claude\.ai\), connected .* was disconnected\./)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Operator from/ })).toBeNull();
    expect(held.calls()).toBe(1);
  });

  it("moves focus to the heading after the last row, and treats 404 as disconnected", async () => {
    apps = [OLDER];
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    await confirm(user);
    await waitFor(() => {
      expect(held.calls()).toBe(1);
    });
    held.answer(404);
    expect(await screen.findByText(/was disconnected\./)).toBeInTheDocument();
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Connected apps" })).toHaveFocus();
    });
    expect(screen.getByText("No apps have signed in")).toBeInTheDocument();
  });

  it("keeps the row after a 503 the server no longer lists, and announces each failure", async () => {
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    await confirm(user);
    await waitFor(() => {
      expect(held.calls()).toBe(1);
    });
    held.answer(503);
    const unsaved = unsavedDialog("Older");
    const first = await within(dialog()).findByText((_text, node) => node?.matches("p.ca-error") === true && node.textContent === `⚠ ${unsaved}`);
    expect(first.closest('[role="alert"]')).not.toBeNull();
    expect(within(dialog()).getByRole("button", { name: "Try again" })).toHaveFocus();
    await confirm(user);
    await waitFor(() => {
      expect(held.calls()).toBe(2);
    });
    held.answer(503);
    await waitFor(() => {
      const again = within(dialog()).getByText((_text, node) => node?.matches("p.ca-error") === true && node.textContent === `⚠ ${unsaved}`);
      expect(again).not.toBe(first);
    });
    await user.click(within(dialog()).getByRole("button", { name: "Cancel" }));
    await waitFor(() => {
      expect(rowButton("Older")).toHaveFocus();
    });
    expect(screen.getByTestId("disconnect-failures").textContent).toBe(`⚠ ${unsavedPage("Older", connected(OLDER))}`);
    expect(screen.getByRole("rowheader", { name: /Older/ })).toHaveTextContent("Not saved");
    expect(screen.queryByText("Not disconnected")).toBeNull();
  });

  it("announces each repeated 503 on the page with a new alert", async () => {
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    const failOnce = async (call: number): Promise<HTMLElement> => {
      await openFor(user, "Older");
      await confirm(user);
      await user.keyboard("{Escape}");
      await waitFor(() => {
        expect(held.calls()).toBe(call);
      });
      held.answer(503);
      return screen.findByText(/is blocked for now/);
    };
    const first = await failOnce(1);
    const second = await failOnce(2);
    expect(second).not.toBe(first);
    expect(screen.getByTestId("disconnect-failures")).toContainElement(second);
  });

  it("reserves the width of the busy label on both buttons", async () => {
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    const reserved = (button: HTMLElement): string | null | undefined =>
      button.querySelector(".ca-label")?.getAttribute("data-reserve");
    expect(reserved(rowButton("Older"))).toBe("Disconnecting…");
    await openFor(user, "Older");
    expect(reserved(within(dialog()).getByRole("button", { name: "Disconnect" }))).toBe(
      "Disconnecting…",
    );
  });

  it("scrolls the focused button into view after each state and attempt change", async () => {
    const scrolled: { element: Element; options: unknown }[] = [];
    const spy = vi
      .spyOn(Element.prototype, "scrollIntoView")
      .mockImplementation(function (this: Element, options) {
        scrolled.push({ element: this, options });
      });
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    for (const call of [1, 2]) {
      scrolled.length = 0;
      await confirm(user);
      const busyButton = within(dialog()).getByRole("button", { name: "Disconnecting…" });
      expect(scrolled).toContainEqual({ element: busyButton, options: { block: "nearest" } });
      await waitFor(() => {
        expect(held.calls()).toBe(call);
      });
      scrolled.length = 0;
      held.answer(503);
      await within(dialog()).findByRole("button", { name: "Try again" });
      expect(scrolled).toContainEqual({
        element: document.activeElement,
        options: { block: "nearest" },
      });
    }
    spy.mockRestore();
  });

  it("keeps the row marked after closing, then announces success on the page", async () => {
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    await confirm(user);
    await user.click(within(dialog()).getAllByRole("button", { name: "Close" })[0]!);
    await waitFor(() => {
      expect(rowButton("Older")).toHaveFocus();
    });
    expect(rowButton("Older")).toHaveTextContent("Disconnecting…");
    expect(rowButton("Older")).toHaveAccessibleName(/^Disconnecting Older from/);
    await openFor(user, "Older");
    expect(dialog()).toHaveTextContent("You can close this. Disconnecting will continue.");
    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(held.calls()).toBe(1);
    });
    held.answer(204);
    const done = await screen.findByText(/Older \(claude\.ai\), connected .* was disconnected\./);
    expect(done.closest('[role="status"]')).not.toBeNull();
    expect(screen.queryByRole("button", { name: /Older from/ })).toBeNull();
    // Older was the last row, and held focus.
    expect(screen.getByRole("heading", { name: "Connected apps" })).toHaveFocus();
  });

  it("announces a failure on the page after closing, again on each repeat", async () => {
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    const region = screen.getByTestId("disconnect-failures");
    expect(region).toBeEmptyDOMElement();
    const failOnce = async (call: number): Promise<HTMLElement> => {
      await openFor(user, "Older");
      await confirm(user);
      await user.keyboard("{Escape}");
      await waitFor(() => {
        expect(held.calls()).toBe(call);
      });
      held.answer(500);
      return screen.findByText(/It may still have access\. Try again\./);
    };
    const first = await failOnce(1);
    expect(region).toContainElement(first);
    expect(rowButton("Older")).toHaveTextContent(/^Disconnect$/);
    expect(screen.getByRole("rowheader", { name: /Older/ })).toHaveTextContent("Not disconnected");
    expect(screen.queryByText("Not saved")).toBeNull();
    const second = await failOnce(2);
    expect(second).not.toBe(first);
    expect(region).toContainElement(second);
  });

  const otherFailures: readonly (readonly [string, () => Response])[] = [
    [
      "the overload limiter's 503",
      () => HttpResponse.json({ type: "/problems/overloaded", title: "x", status: 503 }, { status: 503 }),
    ],
    ["a proxy's 503 with a page for a body", () => new HttpResponse("<html>busy</html>", { status: 503 })],
    ["a 503 with no body", () => new HttpResponse(null, { status: 503 })],
    [
      "the storage type under another status",
      () => HttpResponse.json({ type: STORAGE, title: "x", status: 500 }, { status: 500 }),
    ],
    ["a gateway timeout", () => new HttpResponse(null, { status: 504 })],
    ["a network error", () => HttpResponse.error()],
  ];

  it.each(otherFailures)("says the app may still have access after %s", async (_case, respond) => {
    server.use(http.delete("*/api/v1/connected-apps/:id", respond));
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    await confirm(user);
    const retry = await within(dialog()).findByRole("button", { name: "Try again" });
    expect(retry).toHaveFocus();
    expect(within(dialog()).getByRole("alert").textContent).toBe(`⚠ ${failedDialog("Older")}`);
    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(screen.getByTestId("disconnect-failures").textContent).toBe(`⚠ ${failedPage("Older", connected(OLDER))}`);
    });
    expect(screen.getByRole("rowheader", { name: /Older/ })).toHaveTextContent("Not disconnected");
    expect(screen.queryByText("Not saved")).toBeNull();
  });

  it.each([
    ["Not saved", STORAGE],
    ["Not disconnected", "/problems/overloaded"],
  ])("describes the failed row's button with its mark: %s", async (mark, type) => {
    server.use(
      http.delete("*/api/v1/connected-apps/:id", () =>
        HttpResponse.json({ type, title: "x", status: 503 }, { status: 503 }),
      ),
    );
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    expect(rowButton("Older")).not.toHaveAttribute("aria-describedby");
    await openFor(user, "Older");
    await confirm(user);
    await within(dialog()).findByRole("button", { name: "Try again" });
    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(rowButton("Older")).toHaveAccessibleDescription(mark);
    });
    expect(rowButton("Recent")).not.toHaveAttribute("aria-describedby");
  });

  it("announces each repeat of another failure inside the dialog, keeping focus", async () => {
    server.use(http.delete("*/api/v1/connected-apps/:id", () => new HttpResponse(null, { status: 503 })));
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    await confirm(user);
    const button = await within(dialog()).findByRole("button", { name: "Try again" });
    const first = within(dialog()).getByText(/Could not disconnect/);
    await user.click(button);
    await waitFor(() => {
      expect(within(dialog()).getByText(/Could not disconnect/)).not.toBe(first);
    });
    expect(within(dialog()).getByRole("button", { name: "Try again" })).toBe(button);
    expect(button).toHaveFocus();
  });

  // Only a 204, or the server's own "not found", says the app has no access.
  const page = (status: number): Response =>
    new HttpResponse("<!doctype html><title>App</title>", { status, headers: { "content-type": "text/html" } });
  const notGone: readonly (readonly [string, () => Response])[] = [
    ["a 404 with no body", () => new HttpResponse(null, { status: 404 })],
    ["a 404 with a page", () => page(404)],
    [
      "a 404 of another problem type",
      () => HttpResponse.json({ type: "/problems/x", title: "x", status: 404 }, { status: 404 }),
    ],
    ["a 200 with a page", () => page(200)],
    ["a 200 with JSON", () => HttpResponse.json({})],
    ["a 200 with no body", () => new HttpResponse(null, { status: 200, headers: { "content-length": "0" } })],
    ["a 202", () => new HttpResponse(null, { status: 202 })],
    ["a redirect that ends in a page", () => new HttpResponse(null, { status: 303, headers: { location: "/sign-in-page" } })],
  ];

  it.each(notGone)("does not say disconnected after %s", async (_case, respond) => {
    server.use(
      http.delete("*/api/v1/connected-apps/:id", respond),
      http.get("*/sign-in-page", () => page(200)),
    );
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    await confirm(user);
    expect(await within(dialog()).findByText(/Could not disconnect/)).toHaveTextContent(failedDialog("Older"));
    expect(screen.queryByText(/was disconnected/)).toBeNull();
    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(rowButton("Older")).toHaveAccessibleDescription("Not disconnected");
    });
  });
});

describe("connected apps: a list request older than the disconnect", () => {
  it("does not bring the row back when it answers afterwards", async () => {
    const releases: (() => void)[] = [];
    let lists = 0;
    server.use(
      http.get("*/api/v1/connected-apps", async () => {
        lists += 1;
        // What the server knew when this request arrived.
        const body = { sign_in_url: SIGN_IN, apps: [...apps] };
        if (lists > 1) {
          await new Promise<void>((resolve) => releases.push(resolve));
        }
        return HttpResponse.json(body);
      }),
      http.delete("*/api/v1/connected-apps/:id", ({ params }) => {
        apps = apps.filter((row) => row.id !== params.id);
        return new HttpResponse(null, { status: 204 });
      }),
    );
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table");
    await openFor(user, "Older");
    // A refetch on window focus is under way when the operator confirms.
    focusManager.setFocused(false);
    focusManager.setFocused(true);
    await waitFor(() => {
      expect(releases).toHaveLength(1);
    });
    await confirm(user);
    await screen.findByText(/was disconnected\./);
    // The refetch after the disconnect is held too.
    await waitFor(() => {
      expect(releases).toHaveLength(2);
    });
    releases[0]?.();
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(screen.queryByRole("button", { name: /Older from/ })).toBeNull();
    releases[1]?.();
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(screen.queryByRole("button", { name: /Older from/ })).toBeNull();
    focusManager.setFocused(undefined);
  });
});

