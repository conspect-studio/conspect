// Settings → Connected apps → Added apps (#1139): add, list and remove apps
// that sign in with a client ID and secret.
//
// Remove follows the rules of Disconnect: a row whose request is running or has
// failed stays on screen, a failure is reported in its dialog or, when that is
// closed, on the page, and "blocked for now" is said only for a storage failure.
import { useEffect, useId, useRef, useState } from "react";
import type { JSX, ReactNode } from "react";
import { Trans, useLingui } from "@lingui/react/macro";
import { useMutation, useQueryClient } from "@tanstack/react-query";

import { connectedAppsKey, STORAGE_PROBLEM } from "../api/connectedAppsQueries";
import type { ConnectedApps } from "../api/connectedAppsQueries";
import { OperationApiError } from "../api/operations";
import {
  MAX_REGISTERED_APPS,
  registeredAppsKey,
  removeRegisteredApp,
  useRegisteredApps,
} from "../api/registeredAppsQueries";
import type { RegisteredApp, RegisteredApps } from "../api/registeredAppsQueries";
import { useActiveLocale } from "../i18n/I18nProvider";
import { formatDateTime } from "../i18n/format";
import { AddAppDialog } from "./AddAppDialog";
import { Host, Label, SectionDialog } from "./connectedAppsShared";

interface Attempt {
  readonly app: RegisteredApp;
  readonly state: "busy" | "failed";
  readonly attempt: number;
  /** Only a storage failure says the app is blocked but the change unsaved. */
  readonly unsaved?: boolean;
}

const HOME_ASSISTANT_LINK = "https://my.home-assistant.io/redirect/oauth";

/** The list does not say the kind; the preset return addresses do. */
function isHomeAssistant(app: RegisteredApp): boolean {
  return app.redirect_uris.some(
    (uri) => uri === HOME_ASSISTANT_LINK || uri.endsWith("/auth/external/callback"),
  );
}

function hosts(app: RegisteredApp): string[] {
  const names = app.redirect_uris.map((uri) => {
    try {
      return new URL(uri).host;
    } catch {
      return uri;
    }
  });
  return [...new Set(names)];
}

function ReturnHosts({ app }: { readonly app: RegisteredApp }): JSX.Element {
  return (
    <>
      {hosts(app).map((host, index) => (
        <span key={host}>
          {index > 0 && ", "}
          <Host name={host} />
        </span>
      ))}
    </>
  );
}

export function AddedApps({
  serverAddress,
  connections,
  disconnectedUnsaved,
  blocked,
  onBlocked,
}: {
  readonly serverAddress: string | null;
  /** Live connections per registered app; undefined while that is not known. */
  readonly connections: ReadonlyMap<string, number> | undefined;
  /** Per registered app, its connections that are blocked but not saved. */
  readonly disconnectedUnsaved: ReadonlyMap<string, number>;
  /** Apps whose removal could not be saved: refused until a restart. */
  readonly blocked: ReadonlySet<string>;
  readonly onBlocked: (clientId: string, blocked: boolean) => void;
}): JSX.Element {
  const { t } = useLingui();
  const locale = useActiveLocale();
  const ids = useId();
  const queryClient = useQueryClient();
  const query = useRegisteredApps();
  const [attempts, setAttempts] = useState<ReadonlyMap<string, Attempt>>(new Map());
  const [dialog, setDialog] = useState<RegisteredApp | null>(null);
  const [adding, setAdding] = useState(false);
  const [done, setDone] = useState<{ name: string; ended: boolean; n: number } | null>(null);

  const addingNow = useRef(false);
  const dialogId = useRef<string | null>(null);
  const attemptCount = useRef(0);
  const running = useRef(new Set<string>());
  const rows = useRef<RegisteredApp[]>([]);
  const buttons = useRef(new Map<string, HTMLButtonElement>());
  const heading = useRef<HTMLHeadingElement>(null);
  const addButton = useRef<HTMLButtonElement>(null);
  const cancelButton = useRef<HTMLButtonElement>(null);
  const returnTo = useRef<string | null>(null);
  const scroll = useRef<HTMLDivElement>(null);

  const forbidden = query.error?.status === 403;
  const listed = new Map((query.data?.apps ?? []).map((app) => [app.client_id, app]));
  for (const [id, attempt] of attempts) {
    if (!listed.has(id)) {
      listed.set(id, attempt.app);
    }
  }
  const apps = [...listed.values()].sort(
    (a, b) => a.added_at - b.added_at || a.client_id.localeCompare(b.client_id),
  );
  useEffect(() => {
    rows.current = apps;
  });

  const available = query.data?.available === true;
  const full = apps.length >= MAX_REGISTERED_APPS;

  const focusRow = (id: string | null): void => {
    const button = id === null ? undefined : buttons.current.get(id);
    if (button?.isConnected === true) {
      button.focus();
    } else {
      heading.current?.focus();
    }
  };
  const closeDialog = (): void => {
    dialogId.current = null;
    setDialog(null);
  };

  const remove = useMutation({
    mutationFn: (app: RegisteredApp) => removeRegisteredApp(app.client_id),
    onSuccess: async (_result, app) => {
      const id = app.client_id;
      running.current.delete(id);
      const index = rows.current.findIndex((row) => row.client_id === id);
      const next = rows.current[index + 1]?.client_id ?? null;
      const ended = connections === undefined || (connections.get(id) ?? 0) > 0;
      if (dialogId.current === id) {
        returnTo.current = next;
        closeDialog();
      } else if (buttons.current.get(id) === document.activeElement) {
        focusRow(next);
      }
      await queryClient.cancelQueries({ queryKey: registeredAppsKey });
      await queryClient.cancelQueries({ queryKey: connectedAppsKey });
      queryClient.setQueryData<RegisteredApps>(registeredAppsKey, (data) =>
        data && { ...data, apps: data.apps.filter((row) => row.client_id !== id) },
      );
      queryClient.setQueryData<ConnectedApps>(connectedAppsKey, (data) =>
        data && { ...data, apps: data.apps.filter((row) => row.registered_app_id !== id) },
      );
      setAttempts((current) => {
        const copy = new Map(current);
        copy.delete(id);
        return copy;
      });
      attemptCount.current += 1;
      setDone({ name: app.name, ended, n: attemptCount.current });
      onBlocked(id, false);
      void queryClient.invalidateQueries({ queryKey: registeredAppsKey });
      void queryClient.invalidateQueries({ queryKey: connectedAppsKey });
    },
    onError: (error, app) => {
      running.current.delete(app.client_id);
      attemptCount.current += 1;
      const entry: Attempt = {
        app,
        state: "failed",
        attempt: attemptCount.current,
        unsaved:
          error instanceof OperationApiError &&
          error.status === 503 &&
          error.problemType === STORAGE_PROBLEM,
      };
      setAttempts((current) => new Map(current).set(app.client_id, entry));
      // Kept while a retry runs, so that no row says "Connected" meanwhile.
      onBlocked(app.client_id, entry.unsaved === true);
      void queryClient.invalidateQueries({ queryKey: registeredAppsKey });
    },
  });

  const start = (app: RegisteredApp): void => {
    if (running.current.has(app.client_id)) {
      return;
    }
    running.current.add(app.client_id);
    setDone(null);
    setAttempts((current) =>
      new Map(current).set(app.client_id, { app, state: "busy", attempt: 0 }),
    );
    remove.mutate(app);
  };

  const added = (app: RegisteredApp): string =>
    formatDateTime(locale, new Date(app.added_at * 1000));

  const baseNames = apps.map((app) => {
    const name = app.name;
    const time = added(app);
    return attempts.get(app.client_id)?.state === "busy"
      ? t`Removing ${name}, added ${time}`
      : t`Remove ${name}, added ${time}`;
  });
  const buttonName = (index: number): string => {
    const base = baseNames[index] ?? "";
    const total = baseNames.filter((other) => other === base).length;
    if (total < 2) {
      return base;
    }
    const position = baseNames.slice(0, index + 1).filter((other) => other === base).length;
    return t`${base} (${position} of ${total})`;
  };

  const shown = dialog === null ? undefined : attempts.get(dialog.client_id);
  const busy = shown?.state === "busy";
  const failed = shown?.state === "failed";

  useEffect(() => {
    const focused = document.activeElement;
    if (focused?.closest(".ca-dialog") != null) {
      focused.scrollIntoView({ block: "nearest" });
    }
  }, [shown?.state, shown?.attempt]);

  const failures = [...attempts.values()].filter(
    (a) => a.state === "failed" && a.app.client_id !== dialog?.client_id,
  );

  let body: ReactNode;
  if (forbidden) {
    body = (
      <p className="ca-state ca-muted">
        <Trans>Only an administrator with a Conspect key can add or remove apps.</Trans>
      </p>
    );
  } else if (query.data === undefined && query.errorUpdateCount > 0) {
    body = (
      <div className="ca-state ca-bad">
        <div role="alert">
          <div key={query.errorUpdateCount}>
            <p>
              <strong>
                <span aria-hidden="true">⚠ </span>
                <Trans>Could not load added apps</Trans>
              </strong>
            </p>
            <p className="ca-muted">
              <Trans>Try again. If it still fails, check the server.</Trans>
            </p>
          </div>
        </div>
        <button
          type="button"
          className="ca-btn"
          aria-disabled={query.isFetching}
          onClick={(): void => {
            if (!query.isFetching) {
              void query.refetch().then((result) => {
                if (!result.isError) {
                  heading.current?.focus();
                }
              });
            }
          }}
        >
          <Trans>Try again</Trans>
        </button>
      </div>
    );
  } else if (query.data === undefined) {
    body = (
      <p className="ca-state ca-muted">
        <Trans>Loading added apps…</Trans>
      </p>
    );
  } else if (apps.length === 0) {
    body = (
      <div className="ca-state ca-empty">
        {available ? (
          <>
            <p>
              <strong>
                <Trans>No apps added</Trans>
              </strong>
            </p>
            <p className="ca-muted">
              <Trans>
                Add an app if it asks for a client ID and client secret, as Home
                Assistant does.
              </Trans>
            </p>
          </>
        ) : (
          <p className="ca-muted">
            <Trans>
              Adding apps is not available on this server. Ask the person who
              manages the server.
            </Trans>
          </p>
        )}
      </div>
    );
  } else {
    /* eslint-disable jsx-a11y/no-redundant-roles, jsx-a11y/no-interactive-element-to-noninteractive-role */
    body = (
      <div className="ca-table-wrap">
        <table role="table" aria-labelledby={`${ids}-heading`}>
          <thead role="rowgroup">
            <tr role="row">
              <th scope="col" role="columnheader"><Trans>Name</Trans></th>
              <th scope="col" role="columnheader"><Trans>Added</Trans></th>
              <th scope="col" role="columnheader"><Trans>Status</Trans></th>
              <th scope="col" role="columnheader">
                <span className="ca-vh"><Trans>Actions</Trans></span>
              </th>
            </tr>
          </thead>
          <tbody role="rowgroup">
            {apps.map((app, index) => {
              const attempt = attempts.get(app.client_id);
              const rowBusy = attempt?.state === "busy";
              const mark =
                attempt?.state === "failed" ? `${ids}-${app.client_id}` : undefined;
              const count = connections?.get(app.client_id) ?? 0;
              const refused =
                blocked.has(app.client_id) ||
                (count > 0 && disconnectedUnsaved.get(app.client_id) === count);
              return (
                <tr role="row" key={app.client_id}>
                  <th scope="row" role="rowheader">
                    <b><bdi>{app.name}</bdi></b>
                    <span>
                      <Trans>Returns to <ReturnHosts app={app} /></Trans>
                    </span>
                    {mark !== undefined && (
                      <strong className="ca-mark" id={mark}>
                        <span aria-hidden="true">⚠ </span>
                        {attempt?.unsaved === true ? (
                          <Trans>Not saved</Trans>
                        ) : (
                          <Trans>Not removed</Trans>
                        )}
                      </strong>
                    )}
                  </th>
                  <td role="cell" className="ca-when" data-label={t`Added`}>
                    <span>{added(app)}</span>
                  </td>
                  <td role="cell" data-label={t`Status`}>
                    <span>
                      {refused ? (
                        <Trans>Blocked for now</Trans>
                      ) : connections === undefined ? (
                        <Trans>Unknown</Trans>
                      ) : count > 0 ? (
                        <Trans>Connected</Trans>
                      ) : (
                        <Trans>Not connected</Trans>
                      )}
                    </span>
                  </td>
                  <td role="cell">
                    <button
                      type="button"
                      className={rowBusy ? "ca-btn ca-busy" : "ca-btn"}
                      aria-label={buttonName(index)}
                      aria-describedby={mark}
                      ref={(node): void => {
                        if (node === null) {
                          buttons.current.delete(app.client_id);
                        } else {
                          buttons.current.set(app.client_id, node);
                        }
                      }}
                      onClick={(): void => {
                        returnTo.current = app.client_id;
                        dialogId.current = app.client_id;
                        setDialog(app);
                      }}
                    >
                      <Label reserve={t`Removing…`}>
                        {rowBusy ? <Trans>Removing…</Trans> : <Trans>Remove</Trans>}
                      </Label>
                    </button>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    );
    /* eslint-enable jsx-a11y/no-redundant-roles, jsx-a11y/no-interactive-element-to-noninteractive-role */
  }

  const removal = (): JSX.Element | null => {
    if (dialog === null || forbidden) {
      return null;
    }
    const count = connections?.get(dialog.client_id);
    const name = dialog.name;
    return (
      <SectionDialog
        role="alertdialog"
        title={<Trans>Remove this app?</Trans>}
        describedBy={`${ids}-remove`}
        scrollRef={scroll}
        onEscape={closeDialog}
        onClose={closeDialog}
        initialFocus={(): HTMLElement | null => cancelButton.current}
        returnFocus={(): void => {
          focusRow(returnTo.current);
        }}
        footer={
          <>
            <button ref={cancelButton} type="button" className="ca-btn" onClick={closeDialog}>
              {busy ? <Trans>Close</Trans> : <Trans>Cancel</Trans>}
            </button>
            <button
              type="button"
              className={busy ? "ca-btn ca-busy" : "ca-btn ca-danger"}
              aria-disabled={busy}
              onClick={(): void => {
                start(dialog);
              }}
            >
              <Label reserve={t`Removing…`}>
                {busy ? (
                  <Trans>Removing…</Trans>
                ) : failed ? (
                  <Trans>Try again</Trans>
                ) : (
                  <Trans>Remove</Trans>
                )}
              </Label>
            </button>
          </>
        }
      >
        <div id={`${ids}-remove`}>
          <dl>
            <div>
              <dt><Trans>Name</Trans></dt>
              <dd><bdi>{name}</bdi></dd>
            </div>
            <div>
              <dt><Trans>Returns to</Trans></dt>
              <dd><ReturnHosts app={dialog} /></dd>
            </div>
            <div>
              <dt><Trans>Added</Trans></dt>
              <dd>{added(dialog)}</dd>
            </div>
            <div>
              <dt><Trans>Connections</Trans></dt>
              <dd>{count ?? (connections === undefined ? <Trans>Unknown</Trans> : 0)}</dd>
            </div>
          </dl>
          {shown === undefined && (
            <>
              <p>
                {connections === undefined || (count ?? 0) > 0 ? (
                  <Trans>
                    Its connections end now, and its client ID and secret stop
                    working. To use it again, add it again.
                  </Trans>
                ) : (
                  <Trans>
                    Its client ID and secret stop working. To use it again, add
                    it again.
                  </Trans>
                )}
              </p>
              {isHomeAssistant(dialog) && (
                <p>
                  <Trans>
                    To connect Home Assistant again later: in Home Assistant,
                    open Model Context Protocol Client and delete the entry for
                    this server and its old application credential. Then add the
                    app again here.
                  </Trans>
                </p>
              )}
            </>
          )}
        </div>
        <div role="status">
          {busy && (
            <p>
              <strong>
                <Trans>Removing {name}…</Trans>
              </strong>
            </p>
          )}
        </div>
        {busy && (
          <p>
            <Trans>You can close this. Removing will continue.</Trans>
          </p>
        )}
        <div role="alert">
          {failed && (
            <p className="ca-error" key={shown.attempt}>
              <span aria-hidden="true">⚠ </span>
              {shown.unsaved === true ? (
                <Trans>
                  {name} is blocked for now, but this could not be saved. It may
                  get access back if the server restarts. Try again before you
                  leave this page. If it still fails, ask the person who manages
                  the server.
                </Trans>
              ) : (
                <Trans>
                  Could not remove {name}. It may still have access. Try again.
                  If it still fails, ask the person who manages the server.
                </Trans>
              )}
            </p>
          )}
        </div>
      </SectionDialog>
    );
  };

  return (
    <>
      {available && !forbidden && (
        <>
          <button
            ref={addButton}
            type="button"
            className="ca-btn ca-add"
            aria-disabled={full}
            aria-describedby={full ? `${ids}-full` : undefined}
            onClick={(): void => {
              if (!full) {
                setDone(null);
                addingNow.current = true;
                setAdding(true);
              }
            }}
          >
            <Trans>Add an app</Trans>
          </button>
          {full && (
            <p className="ca-full" id={`${ids}-full`}>
              <Trans>The list is full: 64 of 64 apps. Remove one to add another.</Trans>
            </p>
          )}
        </>
      )}

      <div role="status">
        {done !== null && (
          <p className="ca-done" key={done.n}>
            <span aria-hidden="true">✓ </span>
            {done.ended ? (
              <Trans>{done.name} was removed. Its connections have ended.</Trans>
            ) : (
              <Trans>{done.name} was removed.</Trans>
            )}
          </p>
        )}
      </div>
      <div role="alert" aria-atomic="false">
        {failures.map(({ app, attempt, unsaved }) => {
          const name = app.name;
          const time = added(app);
          return (
            <p className="ca-error ca-page-error" key={`${app.client_id}:${String(attempt)}`}>
              <span aria-hidden="true">⚠ </span>
              {unsaved === true ? (
                <Trans>
                  {name}, added {time}, is blocked for now, but this could not be
                  saved. It may get access back if the server restarts. Try
                  again before you leave this page. If it still fails, ask the
                  person who manages the server.
                </Trans>
              ) : (
                <Trans>
                  Could not remove {name}, added {time}. It may still have
                  access. Try again. If it still fails, ask the person who
                  manages the server.
                </Trans>
              )}
            </p>
          );
        })}
      </div>

      <h3 className="ca-sub" id={`${ids}-heading`} ref={heading} tabIndex={-1}>
        <Trans>Added apps</Trans>
      </h3>
      <p className="ca-line">
        <Trans>Apps you gave a client ID and secret. Removing one also ends its connections.</Trans>
      </p>
      {full && (
        <a className="ca-skip" href="#connected-apps-signed-in">
          <Trans>Go to signed-in apps</Trans>
        </a>
      )}
      {body}

      {removal()}
      {adding && (
        <AddAppDialog
          serverAddress={serverAddress}
          onClose={(): void => {
            addingNow.current = false;
            setAdding(false);
          }}
          onSaved={(): void => {
            void queryClient.invalidateQueries({ queryKey: registeredAppsKey });
          }}
          returnFocus={(): void => {
            // The form is also unmounted when the secret step replaces it.
            if (!addingNow.current) {
              addButton.current?.focus();
            }
          }}
        />
      )}
    </>
  );
}
