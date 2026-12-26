// Settings → Connected apps → Add an app, Added apps and Remove (#1139).
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { UserEvent } from "@testing-library/user-event";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { i18n } from "@lingui/core";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import { ConnectedAppsSection } from "./ConnectedAppsSection";
import { ADD_TIME_LIMIT_MS } from "../api/registeredAppsQueries";
import type { RegisteredApp } from "../api/registeredAppsQueries";
import type { ConnectedApp } from "../api/connectedAppsQueries";
import { I18nProvider as AppI18nProvider } from "../i18n/I18nProvider";
import { messages } from "../locales/en/messages";

i18n.load("en", messages);
i18n.activate("en");

const SECRET = "kJ3nV8qR2mXy7TbL5cWd9PfH1sGzA4eU6oNiKt0YvQx";
const MY = "https://my.home-assistant.io/redirect/oauth";
const SIGN_IN = "https://studio.example.net/mcp";
const STORAGE = "/problems/connected-app-storage";

const at = (iso: string): number => Date.parse(iso) / 1000;
const registered = (over: Partial<RegisteredApp> & { client_id: string }): RegisteredApp => ({
  name: "Home Assistant",
  redirect_uris: [MY],
  added_at: at("2026-12-24T10:12:00Z"),
  ...over,
});
const HA = registered({ client_id: "ha" });
const RUNDOWN = registered({
  client_id: "rd",
  name: "Rundown tool",
  redirect_uris: ["https://rundown.example.com/callback"],
  added_at: at("2026-12-25T16:30:00Z"),
});
const GRANT: ConnectedApp = {
  id: "g1",
  client_id: "ha",
  client_host: "my.home-assistant.io",
  claimed_name: "Home Assistant",
  registered_app_id: "ha",
  access: "operate",
  parent_key_id: "admin",
  connected_at: at("2026-12-24T10:14:00Z"),
  expires_at: at("2027-03-01T00:00:00Z"),
};

let apps: RegisteredApp[] = [];
let grants: ConnectedApp[] = [];
let available = true;
let posted: unknown[] = [];
let lists = 0;

const problem = (status: number, type: string, detail?: string): Response =>
  HttpResponse.json({ type, title: "x", status, detail }, { status });

const added = (body: { name?: string | null }): Response => {
  const app = registered({ client_id: "new-id-123", name: body.name ?? "Home Assistant" });
  apps = [...apps, app];
  return HttpResponse.json({ ...app, client_secret: SECRET }, { status: 201 });
};

const server = setupServer(
  http.get("*/api/v1/connected-apps", () => HttpResponse.json({ sign_in_url: SIGN_IN, apps: grants })),
  http.get("*/api/v1/registered-apps", () => {
    lists += 1;
    return HttpResponse.json({ available, apps });
  }),
);
/** How the next POSTs answer. */
function onAdd(respond: (body: { name?: string }) => Response | Promise<Response>): void {
  server.use(
    http.post("*/api/v1/registered-apps", async ({ request }) => {
      const body = (await request.json()) as { name?: string };
      posted.push(body);
      return respond(body);
    }),
  );
}

beforeAll(() => {
  server.listen();
});
beforeEach(() => {
  apps = [RUNDOWN, HA];
  grants = [GRANT];
  available = true;
  posted = [];
  lists = 0;
  onAdd(added);
});
afterEach(() => {
  server.resetHandlers();
  vi.restoreAllMocks();
  vi.useRealTimers();
});
afterAll(() => {
  server.close();
});

let client: QueryClient;
function renderSection(): void {
  client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  render(
    <QueryClientProvider client={client}>
      <AppI18nProvider>
        <ConnectedAppsSection />
      </AppI18nProvider>
    </QueryClientProvider>,
  );
}

const addButton = (): Promise<HTMLElement> => screen.findByRole("button", { name: "Add an app" });
const dialog = (): HTMLElement => screen.getByRole("dialog");
const removeDialog = (): HTMLElement => screen.getByRole("alertdialog", { name: "Remove this app?" });
const removeButton = (name: string): HTMLElement =>
  screen.getByRole("button", { name: new RegExp(`^Remov(e|ing) ${name}, added`) });
const inDialog = (name: string): HTMLElement => within(dialog()).getByRole("button", { name });
const field = (name: string | RegExp): HTMLElement => within(dialog()).getByRole("textbox", { name });

async function openAdd(user: UserEvent): Promise<void> {
  await user.click(await addButton());
}
async function addHomeAssistant(user: UserEvent): Promise<void> {
  await openAdd(user);
  await user.click(inDialog("Add app"));
  await screen.findByRole("dialog", { name: "Home Assistant was added" });
}

describe("added apps: list", () => {
  it("lists them oldest first with their return host and connection status", async () => {
    renderSection();
    const table = await screen.findByRole("table", { name: "Added apps" });
    const rows = within(table).getAllByRole("row").slice(1);
    expect(rows[0]).toHaveTextContent(/Home Assistant.*Returns to my\.home-assistant\.io.*Connected/);
    expect(rows[1]).toHaveTextContent(/Rundown tool.*Returns to rundown\.example\.com.*Not connected/);
    const signedIn = await screen.findByRole("table", { name: "Signed-in apps" });
    expect(signedIn).toHaveTextContent("Added by an administrator");
    expect(signedIn).not.toHaveTextContent("Calls itself");
  });

  it("says when nothing was added, and when adding is not available", async () => {
    apps = [];
    renderSection();
    expect(await screen.findByText("No apps added")).toBeInTheDocument();
    expect(await addButton()).toBeInTheDocument();
  });

  it("offers no Add button on a server that cannot add", async () => {
    apps = [];
    available = false;
    renderSection();
    expect(await screen.findByText(/Adding apps is not available on this server/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Add an app" })).toBeNull();
  });

  it("says who may add apps on a 403 of this list alone", async () => {
    server.use(http.get("*/api/v1/registered-apps", () => problem(403, "/problems/forbidden")));
    renderSection();
    expect(
      await screen.findByText("Only an administrator with a Conspect key can add or remove apps."),
    ).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Add an app" })).toBeNull();
  });

  it("refuses another app when the list is full, and links past the list", async () => {
    apps = Array.from({ length: 64 }, (_, i) => registered({ client_id: `a${String(i)}`, name: `Tool ${String(i)}` }));
    renderSection();
    const button = await addButton();
    expect(button).toHaveAttribute("aria-disabled", "true");
    expect(button).toHaveAccessibleDescription("The list is full: 64 of 64 apps. Remove one to add another.");
    await userEvent.setup().click(button);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.getByRole("link", { name: "Go to signed-in apps" })).toHaveAttribute(
      "href",
      "#connected-apps-signed-in",
    );
  });
});

describe("add an app: form", () => {
  it("sends the Home Assistant preset on Enter", async () => {
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    expect(within(dialog()).getByRole("radio", { name: /^Home Assistant/ })).toHaveFocus();
    expect(field("Name")).toHaveValue("Home Assistant");
    await user.type(field("Name"), "{Enter}");
    await screen.findByRole("dialog", { name: "Home Assistant was added" });
    expect(posted).toEqual([{ app: "home_assistant", name: "Home Assistant" }]);
  });

  it("sends only the start of an own address", async () => {
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    await user.click(within(dialog()).getByRole("radio", { name: /My own address/ }));
    await user.type(field("Home Assistant address"), "https://ha.example.com/lovelace/0");
    // Enter with several fields needs a real browser: the button is outside the form.
    await user.click(inDialog("Add app"));
    await screen.findByRole("dialog", { name: "Home Assistant was added" });
    expect(posted).toEqual([{ app: "home_assistant", name: "Home Assistant", address: "https://ha.example.com" }]);
  });

  it("sends one return address per line for another app", async () => {
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    await user.click(within(dialog()).getByRole("radio", { name: "Other app" }));
    await user.type(field("Name"), "Gallery");
    await user.type(field("Return addresses"), "https://a.example.com/cb{Enter}{Enter}http://localhost:8000/cb ");
    await user.click(inDialog("Add app"));
    await screen.findByRole("dialog", { name: "Gallery was added" });
    expect(posted).toEqual([
      { app: "other", name: "Gallery", redirect_uris: ["https://a.example.com/cb", "http://localhost:8000/cb"] },
    ]);
  });

  it("names each fault, focuses the first and sends nothing", async () => {
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    await user.click(within(dialog()).getByRole("radio", { name: /My own address/ }));
    await user.clear(field("Name"));
    await user.type(field("Home Assistant address"), "https://192.168.1.4:8123");
    await user.click(inDialog("Add app"));
    expect(field("Name")).toHaveFocus();
    expect(field("Name")).toHaveAttribute("aria-invalid", "true");
    expect(field("Name")).toHaveAccessibleDescription("Enter a name.");
    expect(field("Home Assistant address")).toHaveAccessibleDescription(
      /Enter an address that starts with https:\/\/ and uses a name, not a number/,
    );
    await user.click(within(dialog()).getByRole("radio", { name: "Other app" }));
    await user.type(field("Name"), "Tool");
    await user.type(field("Return addresses"), "https://a.example.com/cb{Enter}http://a.example.com/cb");
    await user.click(inDialog("Add app"));
    expect(field("Return addresses")).toHaveFocus();
    expect(field("Return addresses")).toHaveAccessibleDescription(
      /Address 2, “http:\/\/a\.example\.com\/cb”, must use https:\/\//,
    );
    expect(posted).toEqual([]);
  });

  it("puts a refusal of the server on its field", async () => {
    onAdd(() => problem(422, "/problems/validation", "name: use at most 80 characters"));
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    await user.click(inDialog("Add app"));
    await waitFor(() => {
      expect(field("Name")).toHaveAccessibleDescription("Use a name of at most 80 visible characters.");
    });
    expect(field("Name")).toHaveFocus();
  });

  it("cannot be closed or sent twice while saving", async () => {
    let release: (() => void) | undefined;
    onAdd(async (body) => {
      await new Promise<void>((resolve) => {
        release = resolve;
      });
      return added(body);
    });
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    await user.click(inDialog("Add app"));
    expect(within(dialog()).getByText("Adding the app…").closest('[role="status"]')).not.toBeNull();
    for (const name of ["Cancel", "Close", "Adding…"]) {
      expect(inDialog(name)).toHaveAttribute("aria-disabled", "true");
      await user.click(inDialog(name));
    }
    await user.keyboard("{Escape}");
    await user.type(field("Name"), "x{Enter}");
    expect(field("Name")).toHaveValue("Home Assistant");
    await waitFor(() => {
      expect(release).toBeDefined();
    });
    release?.();
    await screen.findByRole("dialog", { name: "Home Assistant was added" });
    expect(posted).toHaveLength(1);
  });

  it.each([
    ["the save failed", STORAGE, 503],
    ["configuration is locked", "/problems/config_locked", 409],
    ["the server is busy", "/problems/overloaded", 503],
  ])("offers another try when %s, and announces each failure", async (_case, type, status) => {
    onAdd(() => problem(status, type));
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    await user.click(inDialog("Add app"));
    const first = await within(dialog()).findByText("Could not add the app. Try again.");
    expect(first.closest('[role="alert"]')).not.toBeNull();
    const again = inDialog("Try again");
    expect(again).toHaveFocus();
    await user.click(again);
    await waitFor(() => {
      expect(within(dialog()).getByText("Could not add the app. Try again.")).not.toBe(first);
    });
  });

  it("says the list is full when the server does", async () => {
    onAdd(() => problem(409, "/problems/registered-apps-full"));
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    await user.click(inDialog("Add app"));
    expect(await within(dialog()).findByText(/The list is full/)).toBeInTheDocument();
  });

  it.each([
    ["no answer", (): Response => HttpResponse.error()],
    ["a proxy's error page", (): Response => new HttpResponse("<html>bad gateway</html>", { status: 502 })],
    ["a 503 with no problem", (): Response => new HttpResponse(null, { status: 503 })],
    ["a repository error", (): Response => problem(500, "/problems/repository")],
    ["a 201 without a secret", (): Response => HttpResponse.json({}, { status: 201 })],
  ])("does not claim a failure after %s", async (_case, respond) => {
    onAdd(respond);
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    const before = lists;
    await user.click(inDialog("Add app"));
    expect(
      await within(dialog()).findByText(/could not confirm that the app was added.*If it is not there, add it again/),
    ).toBeInTheDocument();
    expect(within(dialog()).queryByRole("textbox")).toBeNull();
    expect(within(dialog()).queryByRole("button", { name: "Try again" })).toBeNull();
    const close = within(dialog())
      .getAllByRole("button", { name: "Close" })
      .find((button) => button.textContent === "Close");
    expect(close).toHaveFocus();
    await waitFor(() => {
      expect(lists).toBeGreaterThan(before);
    });
  });

  it("gives up after the time limit with the result unknown", async () => {
    onAdd(() => new Promise<never>(() => undefined));
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
    renderSection();
    await openAdd(user);
    await user.click(inDialog("Add app"));
    await vi.advanceTimersByTimeAsync(ADD_TIME_LIMIT_MS - 1000);
    expect(within(dialog()).queryByText(/could not confirm/)).toBeNull();
    await vi.advanceTimersByTimeAsync(1100);
    expect(await within(dialog()).findByText(/could not confirm/)).toBeInTheDocument();
  });
});

describe("add an app: the secret", () => {
  it("shows the values once, keeps the secret out of every store and forgets it on close", async () => {
    const logs = (["log", "info", "warn", "error", "debug"] as const).map((level) => vi.spyOn(console, level));
    const user = userEvent.setup();
    renderSection();
    await addHomeAssistant(user);
    expect(field("OAuth client ID")).toHaveValue("new-id-123");
    expect(field("OAuth client secret")).toHaveValue(SECRET);
    expect(field("OAuth client secret")).toHaveAttribute("readonly");
    expect(field("Server address")).toHaveValue(SIGN_IN);
    expect(dialog()).toHaveAccessibleDescription(/The client secret is not shown again/);
    expect(document.activeElement).toHaveClass("ca-scroll");
    expect(within(dialog()).queryByRole("button", { name: "Close" })).toBeNull();
    const stored = (): string =>
      JSON.stringify([
        client.getQueryCache().getAll().map((query) => query.state),
        client.getMutationCache().getAll().map((mutation) => mutation.state),
        Object.entries(window.localStorage),
        Object.entries(window.sessionStorage),
        window.location.href,
        logs.flatMap((spy) => spy.mock.calls.map(String)),
      ]);
    expect(stored()).not.toContain(SECRET);
    await user.click(within(dialog()).getByRole("button", { name: "Copy OAuth client secret" }));
    await user.click(inDialog("Done"));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.body.innerHTML).not.toContain(SECRET);
    expect(stored()).not.toContain(SECRET);
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Add an app" })).toHaveFocus();
    });
    await openAdd(user);
    expect(document.body.innerHTML).not.toContain(SECRET);
  });

  it("asks before closing while the secret was not copied; Escape goes back", async () => {
    const user = userEvent.setup();
    renderSection();
    await addHomeAssistant(user);
    for (const leave of [() => user.click(inDialog("Done")), () => user.keyboard("{Escape}")]) {
      await leave();
      const group = within(dialog()).getByRole("group", { name: "Close without copying the client secret?" });
      const back = within(group).getByRole("button", { name: "Go back" });
      expect(back).toHaveFocus();
      expect(back).toHaveAccessibleDescription("Close without copying the client secret?");
      await user.keyboard("{Escape}");
      expect(within(dialog()).queryByRole("group", { name: /Close without/ })).toBeNull();
      expect(field("OAuth client secret")).toHaveFocus();
    }
    await user.click(inDialog("Done"));
    await user.click(inDialog("Close"));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("closes at once after the secret was copied from its field", async () => {
    const user = userEvent.setup();
    renderSection();
    await addHomeAssistant(user);
    await user.click(field("OAuth client secret"));
    await user.copy();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("copies a value and says so on the button and in a status region", async () => {
    const user = userEvent.setup();
    renderSection();
    await addHomeAssistant(user);
    await user.click(within(dialog()).getByRole("button", { name: "Copy OAuth client ID" }));
    expect(await navigator.clipboard.readText()).toBe("new-id-123");
    expect(within(dialog()).getByRole("button", { name: "Copied OAuth client ID" })).toBeInTheDocument();
    expect(within(dialog()).getByText("OAuth client ID copied.").closest('[role="status"]')).not.toBeNull();
    // Another value was copied, not the secret.
    await user.click(inDialog("Done"));
    expect(within(dialog()).getByText("Close without copying the client secret?")).toBeInTheDocument();
  });

  it("selects the value when copying fails, and announces each failure", async () => {
    const user = userEvent.setup();
    renderSection();
    await addHomeAssistant(user);
    vi.spyOn(navigator.clipboard, "writeText").mockRejectedValue(new Error("denied"));
    expect(within(dialog()).getAllByRole("alert").every((region) => region.textContent === "")).toBe(true);
    const copy = within(dialog()).getByRole("button", { name: "Copy OAuth client secret" });
    await user.click(copy);
    const message = "Could not copy the OAuth client secret. It is selected: copy it now.";
    const first = within(dialog()).getByText(message);
    const secret = field("OAuth client secret") as HTMLTextAreaElement;
    expect(secret).toHaveFocus();
    expect([secret.selectionStart, secret.selectionEnd]).toEqual([0, SECRET.length]);
    await user.click(copy);
    expect(within(dialog()).getByText(message)).not.toBe(first);
    await user.click(inDialog("Done"));
    expect(within(dialog()).getByText("Close without copying the client secret?")).toBeInTheDocument();
  });

  it("gives Home Assistant steps only for Home Assistant", async () => {
    const user = userEvent.setup();
    renderSection();
    await addHomeAssistant(user);
    expect(dialog()).toHaveTextContent("Choose Model Context Protocol Client.");
    expect(dialog()).toHaveTextContent("Choose “Set up new credentials”.");
    expect(dialog()).toHaveTextContent("Choose View only unless Home Assistant must change what is on air.");
  });
});

describe("remove an app", () => {
  /** A DELETE whose answer the test releases. */
  function holdDelete(): { answer: (response: Response) => Promise<void> } {
    let release: ((response: Response) => void) | undefined;
    server.use(
      http.delete("*/api/v1/registered-apps/:id", async ({ params }) => {
        const response = await new Promise<Response>((resolve) => {
          release = resolve;
        });
        if (response.status === 204 || response.status === 404) {
          apps = apps.filter((app) => app.client_id !== params.id);
          grants = grants.filter((grant) => grant.registered_app_id !== params.id);
        }
        return response;
      }),
    );
    return {
      answer: async (response) => {
        await waitFor(() => {
          expect(release).toBeDefined();
        });
        release?.(response);
        release = undefined;
      },
    };
  }
  const gone = (): Response => new HttpResponse(null, { status: 204 });

  async function openRemove(user: UserEvent, name: string): Promise<void> {
    await screen.findByRole("table", { name: "Added apps" });
    await user.click(removeButton(name));
  }
  const confirm = (user: UserEvent): Promise<void> =>
    user.click(within(removeDialog()).getByRole("button", { name: /^(Remove|Try again)$/ }));

  it("says what will happen, for a connected Home Assistant and for an unused app", async () => {
    const user = userEvent.setup();
    renderSection();
    await openRemove(user, "Home Assistant");
    expect(within(removeDialog()).getByRole("button", { name: "Cancel" })).toHaveFocus();
    expect(removeDialog()).toHaveTextContent("Connections1");
    expect(removeDialog()).toHaveTextContent("Its connections end now");
    expect(removeDialog()).toHaveTextContent("open Model Context Protocol Client and delete the entry");
    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(removeButton("Home Assistant")).toHaveFocus();
    });
    await openRemove(user, "Rundown tool");
    expect(removeDialog()).toHaveTextContent("Connections0");
    expect(removeDialog()).not.toHaveTextContent("Its connections end now");
    expect(removeDialog()).not.toHaveTextContent("To connect Home Assistant again later");
  });

  it.each([
    ["a 204", gone],
    ["the server's not found", (): Response => problem(404, "/problems/not-found")],
  ])("removes the app and its connections after %s", async (_case, respond) => {
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await openRemove(user, "Home Assistant");
    await confirm(user);
    expect(removeDialog()).toHaveTextContent("You can close this. Removing will continue.");
    await held.answer(respond());
    const done = await screen.findByText("Home Assistant was removed. Its connections have ended.");
    expect(done.closest('[role="status"]')).not.toBeNull();
    await waitFor(() => {
      expect(removeButton("Rundown tool")).toHaveFocus();
    });
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(screen.queryByRole("button", { name: /Home Assistant/ })).toBeNull();
    expect(await screen.findByText("No apps have signed in")).toBeInTheDocument();
  });

  it("moves focus to the heading after the last row", async () => {
    apps = [RUNDOWN];
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await openRemove(user, "Rundown tool");
    await confirm(user);
    await held.answer(gone());
    expect(await screen.findByText("Rundown tool was removed.")).toBeInTheDocument();
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Added apps" })).toHaveFocus();
    });
  });

  it.each([
    ["a storage failure", STORAGE, 503, /is blocked for now, but this could not be saved/, "Not saved"],
    ["a busy server", "/problems/overloaded", 503, /It may still have access/, "Not removed"],
    ["another 404", "/problems/x", 404, /It may still have access/, "Not removed"],
  ])("reports %s in the dialog, then on the page when that is closed", async (_case, type, status, text, mark) => {
    server.use(http.delete("*/api/v1/registered-apps/:id", () => problem(status, type)));
    const user = userEvent.setup();
    renderSection();
    await openRemove(user, "Home Assistant");
    await confirm(user);
    const first = await within(removeDialog()).findByText(text);
    expect(within(removeDialog()).getByRole("button", { name: "Try again" })).toHaveFocus();
    await confirm(user);
    await waitFor(() => {
      expect(within(removeDialog()).getByText(text)).not.toBe(first);
    });
    await user.click(within(removeDialog()).getByRole("button", { name: "Cancel" }));
    const alert = await screen.findByText(text);
    expect(alert).toHaveTextContent(/Home Assistant, added /);
    expect(alert.closest('[role="alert"]')).not.toBeNull();
    expect(removeButton("Home Assistant")).toHaveAccessibleDescription(mark);
  });

  it("announces a success on the page after the dialog was closed", async () => {
    const held = holdDelete();
    const user = userEvent.setup();
    renderSection();
    await openRemove(user, "Home Assistant");
    await confirm(user);
    await user.keyboard("{Escape}");
    await waitFor(() => {
      expect(removeButton("Home Assistant")).toHaveFocus();
    });
    expect(removeButton("Home Assistant")).toHaveTextContent("Removing…");
    await held.answer(gone());
    expect(await screen.findByText(/was removed/)).toBeInTheDocument();
    expect(removeButton("Rundown tool")).toHaveFocus();
  });
});

describe("blocked for now: no row contradicts the alert", () => {
  const fail = (path: string, type: string): void => {
    server.use(http.delete(path, () => problem(503, type)));
  };
  const addedRow = (): HTMLElement =>
    within(screen.getByRole("table", { name: "Added apps" })).getByRole("row", { name: /Home Assistant/ });
  const signedRows = (): HTMLElement[] =>
    within(screen.getByRole("table", { name: "Signed-in apps" })).getAllByRole("row", { name: /Home Assistant/ });

  async function failRemove(user: UserEvent): Promise<void> {
    await screen.findByRole("table", { name: "Signed-in apps" });
    await user.click(removeButton("Home Assistant"));
    await user.click(within(removeDialog()).getByRole("button", { name: /^(Remove|Try again)$/ }));
    await within(removeDialog()).findByRole("button", { name: "Try again" });
    await user.click(within(removeDialog()).getByRole("button", { name: "Cancel" }));
  }
  async function failDisconnect(user: UserEvent, name: RegExp): Promise<void> {
    await user.click(await screen.findByRole("button", { name }));
    const confirmation = screen.getByRole("alertdialog", { name: "Disconnect this app?" });
    await user.click(within(confirmation).getByRole("button", { name: "Disconnect" }));
    await within(confirmation).findByRole("button", { name: "Try again" });
    await user.click(within(confirmation).getByRole("button", { name: "Cancel" }));
  }

  it("marks the app and its signed-in rows after a Remove that could not be saved", async () => {
    grants = [GRANT, { ...GRANT, id: "g2", access: "view" }];
    fail("*/api/v1/registered-apps/:id", STORAGE);
    const user = userEvent.setup();
    renderSection();
    await failRemove(user);
    expect(addedRow()).toHaveTextContent("Blocked for now");
    expect(addedRow()).not.toHaveTextContent(/Connected|Not connected/);
    expect(signedRows()).toHaveLength(2);
    for (const row of signedRows()) {
      expect(row).toHaveTextContent("Blocked for now");
    }
  });

  it("keeps saying so while the removal is tried again", async () => {
    fail("*/api/v1/registered-apps/:id", STORAGE);
    const user = userEvent.setup();
    renderSection();
    await failRemove(user);
    server.use(http.delete("*/api/v1/registered-apps/:id", () => new Promise<never>(() => undefined)));
    await user.click(removeButton("Home Assistant"));
    await user.click(within(removeDialog()).getByRole("button", { name: "Try again" }));
    await user.keyboard("{Escape}");
    expect(addedRow()).toHaveTextContent("Blocked for now");
    expect(signedRows()[0]).toHaveTextContent("Blocked for now");
  });

  it("claims no block after another kind of failure", async () => {
    fail("*/api/v1/registered-apps/:id", "/problems/overloaded");
    const user = userEvent.setup();
    renderSection();
    await failRemove(user);
    expect(addedRow()).toHaveTextContent("Connected");
    expect(screen.queryByText("Blocked for now")).toBeNull();
  });

  it("marks the app when its only connection could not be disconnected for good", async () => {
    fail("*/api/v1/connected-apps/:id", STORAGE);
    const user = userEvent.setup();
    renderSection();
    await failDisconnect(user, /^Disconnect Home Assistant, key admin/);
    expect(addedRow()).toHaveTextContent("Blocked for now");
    expect(signedRows()[0]).toHaveTextContent("Not saved");
  });

  it("still says Connected while another connection of the app works", async () => {
    grants = [GRANT, { ...GRANT, id: "g2", parent_key_id: "second" }];
    fail("*/api/v1/connected-apps/:id", STORAGE);
    const user = userEvent.setup();
    renderSection();
    await failDisconnect(user, /^Disconnect Home Assistant, key admin/);
    expect(addedRow()).toHaveTextContent("Connected");
    expect(addedRow()).not.toHaveTextContent("Blocked for now");
  });
});

describe("add an app: the secret, without a server address", () => {
  const MISSING =
    "Enter the Conspect server address. Conspect could not show it here. Ask the person who manages the server.";

  it("keeps the step when the signed-in list could not be loaded", async () => {
    server.use(http.get("*/api/v1/connected-apps", () => problem(500, "/problems/repository")));
    const user = userEvent.setup();
    renderSection();
    await addHomeAssistant(user);
    const step = within(dialog()).getByText(MISSING);
    expect(step.closest("li")).not.toBeNull();
    expect(within(dialog()).queryByRole("textbox", { name: "Server address" })).toBeNull();
    expect(dialog()).not.toHaveTextContent("Enter this server address.");
  });

  it("uses the address it already had when a later load fails", async () => {
    const user = userEvent.setup();
    renderSection();
    await screen.findByRole("table", { name: "Signed-in apps" });
    server.use(http.get("*/api/v1/connected-apps", () => problem(500, "/problems/repository")));
    await client.invalidateQueries({ queryKey: ["connected-apps"] });
    await addHomeAssistant(user);
    expect(field("Server address")).toHaveValue(SIGN_IN);
    expect(within(dialog()).queryByText(MISSING)).toBeNull();
  });
});

describe("keyboard focus in a short dialog", () => {
  it("brings each control that takes focus into view, but not the text area", async () => {
    const user = userEvent.setup();
    renderSection();
    await openAdd(user);
    const scrolled: Element[] = [];
    vi.spyOn(Element.prototype, "scrollIntoView").mockImplementation(function (this: Element) {
      scrolled.push(this);
    });
    // The trap wraps without scrolling, both ways.
    for (const shift of [false, true]) {
      for (let step = 0; step < 6; step += 1) {
        scrolled.length = 0;
        await user.tab({ shift });
        expect(scrolled).toContain(document.activeElement);
      }
    }
    scrolled.length = 0;
    dialog().querySelector<HTMLElement>(".ca-scroll")?.focus();
    expect(scrolled).toEqual([]);
  });

  it("does so in the Disconnect dialog too", async () => {
    const user = userEvent.setup();
    renderSection();
    await user.click(await screen.findByRole("button", { name: /^Disconnect Home Assistant/ }));
    const spy = vi.spyOn(Element.prototype, "scrollIntoView");
    await user.tab();
    expect(spy.mock.contexts).toContain(document.activeElement);
  });

  it("names a registered app first when disconnecting it", async () => {
    const user = userEvent.setup();
    renderSection();
    await user.click(await screen.findByRole("button", { name: /^Disconnect Home Assistant/ }));
    const terms = within(screen.getByRole("alertdialog")).getAllByRole("term");
    expect(terms.slice(0, 2).map((term) => term.textContent)).toEqual(["Name", "Returns to"]);
  });
});

describe("focus after a signed-in app is gone", () => {
  it("falls back to the Signed-in apps heading", async () => {
    server.use(http.delete("*/api/v1/connected-apps/:id", () => {
      grants = [];
      return new HttpResponse(null, { status: 204 });
    }));
    const user = userEvent.setup();
    renderSection();
    await user.click(await screen.findByRole("button", { name: /^Disconnect Home Assistant/ }));
    await user.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Disconnect" }));
    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "Signed-in apps" })).toHaveFocus();
    });
  });
});
