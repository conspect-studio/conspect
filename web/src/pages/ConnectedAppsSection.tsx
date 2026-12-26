// Settings → Connected apps (#1072): the apps that signed in to this server,
// and the one action an administrator has on them, disconnecting.
//
// A disconnect outlives its dialog. A row whose request is running or has failed
// is held here even when a refetch no longer lists it: on a 503 the server has
// already dropped the app from the list although the change was not saved, and
// the operator still has to be able to repeat the request.
import { useEffect, useId, useRef, useState } from "react";
import type { JSX, ReactNode } from "react";
import { Trans, useLingui } from "@lingui/react/macro";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import * as DialogPrimitive from "@radix-ui/react-dialog";
import { X } from "lucide-react";

import {
  connectedAppsKey,
  disconnectApp,
  STORAGE_PROBLEM,
  useConnectedApps,
} from "../api/connectedAppsQueries";
import type {
  ConnectedApp,
  ConnectedApps,
} from "../api/connectedAppsQueries";
import { OperationApiError } from "../api/operations";
import {
  Dialog,
  DialogOverlay,
  DialogPortal,
  DialogTitle,
} from "../components/ui/dialog";
import { useActiveLocale } from "../i18n/I18nProvider";
import { formatDateTime } from "../i18n/format";
import { AddedApps } from "./AddedApps";
import { Host } from "./connectedAppsShared";
import { scrollFocusedIntoView } from "./scrollFocusedIntoView";
import "./connected-apps.css";

/** A disconnect that is running or has failed. `attempt` re-announces repeats. */
interface Attempt {
  readonly app: ConnectedApp;
  readonly state: "busy" | "failed";
  readonly attempt: number;
  /**
   * The server said it could not save the disconnect: the app is refused now but
   * may get access back after a restart. No other failure says that much.
   */
  readonly unsaved?: boolean;
}

/** Operate first, then the most recently used (or connected). */
function ordered(apps: readonly ConnectedApp[]): ConnectedApp[] {
  const rank = (app: ConnectedApp): number => (app.access === "operate" ? 1 : 0);
  const recent = (app: ConnectedApp): number => app.last_used_at ?? app.connected_at;
  return [...apps].sort(
    (a, b) => rank(b) - rank(a) || recent(b) - recent(a) || a.id.localeCompare(b.id),
  );
}

function AccessLabel({ access }: { readonly access: ConnectedApp["access"] }): JSX.Element {
  return access === "operate" ? (
    <span className="ca-badge">
      <span aria-hidden="true">⚠ </span>
      <Trans>Operate</Trans>
    </span>
  ) : (
    <Trans>View only</Trans>
  );
}

export function ConnectedAppsSection(): JSX.Element {
  const { t } = useLingui();
  const locale = useActiveLocale();
  const markId = useId();
  const queryClient = useQueryClient();
  const query = useConnectedApps();
  const [attempts, setAttempts] = useState<ReadonlyMap<string, Attempt>>(new Map());
  const [dialog, setDialog] = useState<{ readonly app: ConnectedApp } | null>(null);
  const [done, setDone] = useState<{ readonly app: ConnectedApp; readonly n: number } | null>(null);

  // Registered apps whose removal could not be saved.
  const [blocked, setBlocked] = useState<ReadonlySet<string>>(new Set());
  const onBlocked = (clientId: string, isBlocked: boolean): void => {
    setBlocked((current) => {
      const copy = new Set(current);
      if (isBlocked) {
        copy.add(clientId);
      } else {
        copy.delete(clientId);
      }
      return copy;
    });
  };

  const dialogId = useRef<string | null>(null);
  const attemptCount = useRef(0);
  const running = useRef(new Set<string>());
  const rows = useRef<ConnectedApp[]>([]);
  const buttons = useRef(new Map<string, HTMLButtonElement>());
  const heading = useRef<HTMLHeadingElement>(null);
  const cancelButton = useRef<HTMLButtonElement>(null);
  // The results of a disconnect stand right under this heading.
  const signedHeading = useRef<HTMLHeadingElement>(null);
  const returnTo = useRef<string | null>(null);
  const retried = useRef(false);
  const content = useRef<HTMLDivElement>(null);

  const forbidden = query.error?.status === 403;
  const listed = new Map((query.data?.apps ?? []).map((app) => [app.id, app]));
  for (const [id, attempt] of attempts) {
    if (!listed.has(id)) {
      listed.set(id, attempt.app);
    }
  }
  const apps = ordered([...listed.values()]);
  // Counted over the rows shown: a row held after a failure is still one.
  const connections = query.data === undefined ? undefined : new Map<string, number>();
  const disconnectedUnsaved = new Map<string, number>();
  for (const app of apps) {
    const id = app.registered_app_id;
    if (id != null) {
      connections?.set(id, (connections.get(id) ?? 0) + 1);
      if (attempts.get(app.id)?.unsaved === true) {
        disconnectedUnsaved.set(id, (disconnectedUnsaved.get(id) ?? 0) + 1);
      }
    }
  }

  useEffect(() => {
    rows.current = apps;
  });

  // "Try again" leaves the page with the error box; keep focus in the section.
  useEffect(() => {
    if (retried.current && query.data !== undefined) {
      retried.current = false;
      (signedHeading.current ?? heading.current)?.focus();
    }
  }, [query.data]);

  const focusRow = (id: string | null): void => {
    const button = id === null ? undefined : buttons.current.get(id);
    if (button?.isConnected === true) {
      button.focus();
    } else {
      (signedHeading.current ?? heading.current)?.focus();
    }
  };

  const openDialog = (app: ConnectedApp): void => {
    returnTo.current = app.id;
    dialogId.current = app.id;
    setDialog({ app });
  };

  const closeDialog = (): void => {
    dialogId.current = null;
    setDialog(null);
  };

  const disconnect = useMutation({
    mutationFn: (app: ConnectedApp) => disconnectApp(app.id),
    onSuccess: async (_result, app) => {
      running.current.delete(app.id);
      const index = rows.current.findIndex((row) => row.id === app.id);
      const next = rows.current[index + 1]?.id ?? null;
      if (dialogId.current === app.id) {
        returnTo.current = next;
        closeDialog();
      } else if (buttons.current.get(app.id) === document.activeElement) {
        focusRow(next);
      }
      // Cancelling a list request already in flight aborts it and discards its
      // answer, so an older list cannot bring the row back.
      await queryClient.cancelQueries({ queryKey: connectedAppsKey });
      queryClient.setQueryData<ConnectedApps>(connectedAppsKey, (data) =>
        data && { ...data, apps: data.apps.filter((row) => row.id !== app.id) },
      );
      setAttempts((current) => {
        const copy = new Map(current);
        copy.delete(app.id);
        return copy;
      });
      attemptCount.current += 1;
      setDone({ app, n: attemptCount.current });
      void queryClient.invalidateQueries({ queryKey: connectedAppsKey });
    },
    onError: (error, app) => {
      running.current.delete(app.id);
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
      setAttempts((current) => new Map(current).set(app.id, entry));
      // The caller lost the right to manage apps: let the list say so.
      if (error instanceof OperationApiError && error.status === 403) {
        void queryClient.invalidateQueries({ queryKey: connectedAppsKey });
      }
    },
  });

  const start = (app: ConnectedApp): void => {
    if (running.current.has(app.id)) {
      return;
    }
    running.current.add(app.id);
    setDone(null);
    setAttempts((current) =>
      new Map(current).set(app.id, {
        app,
        state: "busy",
        attempt: 0,
        unsaved: current.get(app.id)?.unsaved === true,
      }),
    );
    disconnect.mutate(app);
  };

  const connectedAt = (app: ConnectedApp): string =>
    formatDateTime(locale, new Date(app.connected_at * 1000));
  const lastUsed = (app: ConnectedApp): string =>
    app.last_used_at == null
      ? t`Not used yet`
      : formatDateTime(locale, new Date(app.last_used_at * 1000));

  // Each button name carries what tells two rows apart; rows that still read the
  // same (same app, key and minute) are numbered.
  const baseNames = apps.map((app) => {
    const name = app.claimed_name;
    const host = app.client_host;
    const key = app.parent_key_id;
    const time = connectedAt(app);
    if (app.registered_app_id != null) {
      return attempts.get(app.id)?.state === "busy"
        ? t`Disconnecting ${name}, key ${key}, connected ${time}`
        : t`Disconnect ${name}, key ${key}, connected ${time}`;
    }
    return attempts.get(app.id)?.state === "busy"
      ? t`Disconnecting ${name} from ${host}, key ${key}, connected ${time}`
      : t`Disconnect ${name} from ${host}, key ${key}, connected ${time}`;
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

  // A failure is reported in its dialog while that is open, else on the page:
  // the app may still have access, so closing the dialog must not hide it.
  const failures = [...attempts.values()].filter(
    (a) => a.state === "failed" && a.app.id !== dialog?.app.id,
  );
  const loadFailed =
    query.data === undefined && !forbidden && (query.isError || query.errorUpdateCount > 0);

  let body: ReactNode;
  if (forbidden) {
    body = (
      <p className="ca-state ca-muted">
        <Trans>Only an administrator can see or disconnect connected apps.</Trans>
      </p>
    );
  } else if (loadFailed) {
    body = (
      <div className="ca-state ca-bad">
        <div role="alert">
          <div key={query.errorUpdateCount}>
            <h3>
              <span aria-hidden="true">⚠ </span>
              <Trans>Could not load signed-in apps</Trans>
            </h3>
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
              retried.current = true;
              void query.refetch().then((result) => {
                if (result.isError) {
                  retried.current = false;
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
    body = null;
  } else if (apps.length === 0) {
    const signInUrl = query.data.sign_in_url;
    body = (
      <div className="ca-state ca-empty">
        {signInUrl === null ? (
          <>
            <p>
              <strong>
              <Trans>App sign-in is not available</Trans>
              </strong>
            </p>
            <p className="ca-muted">
              <Trans>Ask the person who manages the server.</Trans>
            </p>
          </>
        ) : (
          <>
            <p>
              <strong>
              <Trans>No apps have signed in</Trans>
              </strong>
            </p>
            <p className="ca-muted">
              <Trans>To connect one, add this address in the app:</Trans>
            </p>
            <p>
              <code>{signInUrl}</code>
            </p>
            <p className="ca-muted">
              <Trans>If the app asks for a client ID, use Add an app first.</Trans>
            </p>
          </>
        )}
      </div>
    );
  } else {
    /* The explicit table roles keep the semantics when narrow layouts restyle
       the rows as cards. */
    /* eslint-disable jsx-a11y/no-redundant-roles, jsx-a11y/no-interactive-element-to-noninteractive-role */
    body = (
      <div className="ca-table-wrap">
        <table role="table" aria-labelledby="connected-apps-signed-in">
          <thead role="rowgroup">
            <tr role="row">
              <th scope="col" role="columnheader"><Trans>App</Trans></th>
              <th scope="col" role="columnheader"><Trans>Access</Trans></th>
              <th scope="col" role="columnheader"><Trans>Approved with key</Trans></th>
              <th scope="col" role="columnheader"><Trans>Connected</Trans></th>
              <th scope="col" role="columnheader"><Trans>Last used</Trans></th>
              <th scope="col" role="columnheader">
                <span className="ca-vh"><Trans>Actions</Trans></span>
              </th>
            </tr>
          </thead>
          <tbody role="rowgroup">
            {apps.map((app, index) => {
              const attempt = attempts.get(app.id);
              const busy = attempt?.state === "busy";
              const name = app.claimed_name;
              const refused =
                app.registered_app_id != null && blocked.has(app.registered_app_id);
              const mark =
                refused || attempt?.state === "failed" ? `${markId}-${app.id}` : undefined;
              return (
                <tr role="row" key={app.id}>
                  <th scope="row" role="rowheader">
                    {app.registered_app_id != null ? (
                      <>
                        <b><bdi>{name}</bdi></b>
                        <span>
                          <Trans>Added by an administrator</Trans>
                        </span>
                      </>
                    ) : (
                      <>
                        <b><Host name={app.client_host} /></b>
                        <span>
                          <Trans>Calls itself “<bdi>{name}</bdi>”</Trans>
                        </span>
                      </>
                    )}
                    {mark !== undefined && (
                      <strong className="ca-mark" id={mark}>
                        <span aria-hidden="true">⚠ </span>
                        {refused ? (
                          <Trans>Blocked for now</Trans>
                        ) : attempt?.unsaved === true ? (
                          <Trans>Not saved</Trans>
                        ) : (
                          <Trans>Not disconnected</Trans>
                        )}
                      </strong>
                    )}
                  </th>
                  <td role="cell" data-label={t`Access`}>
                    <AccessLabel access={app.access} />
                  </td>
                  <td role="cell" data-label={t`Approved with key`}>
                    <bdi>{app.parent_key_id}</bdi>
                  </td>
                  <td role="cell" className="ca-when" data-label={t`Connected`}>
                    <span>{connectedAt(app)}</span>
                  </td>
                  <td role="cell" className="ca-when" data-label={t`Last used`}>
                    <span>{lastUsed(app)}</span>
                  </td>
                  <td role="cell">
                    <button
                      type="button"
                      className={busy ? "ca-btn ca-busy" : "ca-btn"}
                      aria-label={buttonName(index)}
                      aria-describedby={mark}
                      ref={(node): void => {
                        if (node === null) {
                          buttons.current.delete(app.id);
                        } else {
                          buttons.current.set(app.id, node);
                        }
                      }}
                      onClick={(): void => {
                        openDialog(app);
                      }}
                    >
                      <span className="ca-label" data-reserve={t`Disconnecting…`}>
                        {busy ? <Trans>Disconnecting…</Trans> : <Trans>Disconnect</Trans>}
                      </span>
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

  const shown = dialog === null ? undefined : attempts.get(dialog.app.id);
  const busy = shown?.state === "busy";
  const failed = shown?.state === "failed";

  // New text above the buttons can push the focused one out of a short dialog.
  useEffect(() => {
    const focused = document.activeElement;
    if (content.current?.contains(focused) === true) {
      focused?.scrollIntoView({ block: "nearest" });
    }
  }, [shown?.state, shown?.attempt]);

  return (
    <section
      className="connected-apps rounded-xl border bg-card text-card-foreground shadow-sm lg:col-span-2"
      aria-labelledby="connected-apps-title"
    >
      <h2 id="connected-apps-title" ref={heading} tabIndex={-1}>
        <Trans>Connected apps</Trans>
      </h2>
      <p className="ca-muted ca-intro">
        {forbidden ? (
          <Trans>
            Apps that signed in to this server. Apps that use a Conspect key
            directly are not listed here.
          </Trans>
        ) : (
          <Trans>
            Apps that can sign in to this server. Disconnect or remove any you no
            longer use or do not recognise. Apps that use a Conspect key
            directly are not listed here.
          </Trans>
        )}
      </p>

      {!forbidden && (
        <>
          <AddedApps
            serverAddress={query.data?.sign_in_url ?? null}
            connections={connections}
            disconnectedUnsaved={disconnectedUnsaved}
            blocked={blocked}
            onBlocked={onBlocked}
          />
          <h3 ref={signedHeading} className="ca-sub" id="connected-apps-signed-in" tabIndex={-1}>
            <Trans>Signed-in apps</Trans>
          </h3>
          <p className="ca-line">
            <Trans>Apps that have access now.</Trans>
          </p>
        </>
      )}

      {/* Both live regions stay mounted so that a change of text is announced. */}
      <div role="status" aria-live="polite">
        {query.data === undefined && !forbidden && !loadFailed && (
          <p className="ca-state ca-muted">
            <Trans>Loading connected apps…</Trans>
          </p>
        )}
        {done !== null && !forbidden && (
          <p className="ca-done" key={done.n}>
            <span aria-hidden="true">✓ </span>
            <Trans>
              {done.app.claimed_name} ({done.app.client_host}), connected{" "}
              {connectedAt(done.app)}, was disconnected.
            </Trans>
          </p>
        )}
      </div>
      <div role="alert" aria-live="assertive" aria-atomic="false" data-testid="disconnect-failures">
        {!forbidden &&
          failures.map(({ app, attempt, unsaved }) => (
            <p className="ca-error ca-page-error" key={`${app.id}:${String(attempt)}`}>
              <span aria-hidden="true">⚠ </span>
              {unsaved === true ? (
                <Trans>
                  {app.claimed_name} ({app.client_host}), connected{" "}
                  {connectedAt(app)}, is blocked for now, but this could not be
                  saved. It may get access back if the server restarts. Try
                  again before you leave this page. If it still fails, ask the
                  person who manages the server.
                </Trans>
              ) : (
                <Trans>
                  Could not disconnect {app.claimed_name} ({app.client_host}),
                  connected {connectedAt(app)}. It may still have access. Try
                  again. If it still fails, ask the person who manages the
                  server.
                </Trans>
              )}
            </p>
          ))}
      </div>

      {body}

      <Dialog
        open={dialog !== null && !forbidden}
        onOpenChange={(open): void => {
          if (!open) {
            closeDialog();
          }
        }}
      >
        {dialog !== null && (
          <DialogPortal>
            <DialogOverlay />
            <div className="ca-place">
              <DialogPrimitive.Content
                ref={content}
                className="connected-apps ca-dialog"
                role="alertdialog"
                aria-modal="true"
                aria-describedby="connected-apps-dialog-text"
                onOpenAutoFocus={(event): void => {
                  event.preventDefault();
                  cancelButton.current?.focus();
                }}
                onCloseAutoFocus={(event): void => {
                  event.preventDefault();
                  focusRow(returnTo.current);
                }}
                onFocus={scrollFocusedIntoView}
                onInteractOutside={(event): void => {
                  event.preventDefault();
                }}
              >
                <div className="ca-scroll">
                  <DialogTitle className="ca-title">
                    <Trans>Disconnect this app?</Trans>
                  </DialogTitle>
                  <div id="connected-apps-dialog-text">
                    <dl>
                      {/* A registered app is told by its name, so that comes first. */}
                      {dialog.app.registered_app_id != null ? (
                        <>
                          <div>
                            <dt><Trans>Name</Trans></dt>
                            <dd><bdi>{dialog.app.claimed_name}</bdi></dd>
                          </div>
                          <div>
                            <dt><Trans>Returns to</Trans></dt>
                            <dd><Host name={dialog.app.client_host} /></dd>
                          </div>
                        </>
                      ) : (
                        <>
                          <div>
                            <dt><Trans>App web address</Trans></dt>
                            <dd><Host name={dialog.app.client_host} /></dd>
                          </div>
                          <div>
                            <dt><Trans>Calls itself</Trans></dt>
                            <dd><bdi>{dialog.app.claimed_name}</bdi></dd>
                          </div>
                        </>
                      )}
                      <div>
                        <dt><Trans>Access</Trans></dt>
                        <dd><AccessLabel access={dialog.app.access} /></dd>
                      </div>
                      <div>
                        <dt><Trans>Approved with key</Trans></dt>
                        <dd><bdi>{dialog.app.parent_key_id}</bdi></dd>
                      </div>
                      <div>
                        <dt><Trans>Connected</Trans></dt>
                        <dd>{connectedAt(dialog.app)}</dd>
                      </div>
                      <div>
                        <dt><Trans>Last used</Trans></dt>
                        <dd>{lastUsed(dialog.app)}</dd>
                      </div>
                    </dl>
                    {shown === undefined && (
                      <p>
                        <Trans>It loses access now. To use it again, connect from the app.</Trans>
                      </p>
                    )}
                  </div>
                  <div role="status" aria-live="polite">
                    {busy && (
                      <p>
                        <strong>
                          <Trans>Disconnecting {dialog.app.claimed_name}…</Trans>
                        </strong>
                      </p>
                    )}
                  </div>
                  {busy && (
                    <p>
                      <Trans>You can close this. Disconnecting will continue.</Trans>
                    </p>
                  )}
                  <div role="alert" aria-live="assertive">
                    {failed && (
                      <p className="ca-error" key={shown.attempt}>
                        <span aria-hidden="true">⚠ </span>
                        {shown.unsaved === true ? (
                          <Trans>
                            {dialog.app.claimed_name} is blocked for now, but
                            this could not be saved. It may get access back if
                            the server restarts. Try again before you leave
                            this page. If it still fails, ask the person who
                            manages the server.
                          </Trans>
                        ) : (
                          <Trans>
                            Could not disconnect. {dialog.app.claimed_name} may
                            still have access. Try again. If it still fails, ask
                            the person who manages the server.
                          </Trans>
                        )}
                      </p>
                    )}
                  </div>
                  <div className="ca-foot">
                    <button ref={cancelButton} type="button" className="ca-btn" onClick={closeDialog}>
                      {busy ? <Trans>Close</Trans> : <Trans>Cancel</Trans>}
                    </button>
                    <button
                      type="button"
                      className={busy ? "ca-btn ca-busy" : "ca-btn ca-danger"}
                      aria-disabled={busy}
                      onClick={(): void => {
                        start(dialog.app);
                      }}
                    >
                      <span className="ca-label" data-reserve={t`Disconnecting…`}>
                        {busy ? (
                          <Trans>Disconnecting…</Trans>
                        ) : failed ? (
                          <Trans>Try again</Trans>
                        ) : (
                          <Trans>Disconnect</Trans>
                        )}
                      </span>
                    </button>
                  </div>
                </div>
                <DialogPrimitive.Close className="ca-x" aria-label={t`Close`}>
                  <X size={16} aria-hidden="true" />
                </DialogPrimitive.Close>
              </DialogPrimitive.Content>
            </div>
          </DialogPortal>
        )}
      </Dialog>
    </section>
  );
}
