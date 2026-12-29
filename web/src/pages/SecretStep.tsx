// The one time the client secret is shown (#1139). It lives in the state of the
// dialog that added the app and is gone when that dialog closes: it is never
// stored, cached, logged or put in an address.
import { useCallback, useEffect, useId, useRef, useState } from "react";
import type { JSX } from "react";
import { Trans, useLingui } from "@lingui/react/macro";

import type { AddedApp } from "../api/registeredAppsQueries";
import { Label, SectionDialog } from "./connectedAppsShared";

type Field = "name" | "id" | "secret" | "server";

/** One value with a Copy button. */
function Value({
  field,
  label,
  value,
  long,
  words = false,
  hideLabel = false,
  copied,
  failure,
  keep,
  onCopy,
  onSelectionCopied,
}: {
  readonly field: Field;
  readonly label: string;
  readonly value: string;
  readonly long: boolean;
  readonly words?: boolean;
  readonly hideLabel?: boolean;
  readonly copied: boolean;
  /** Counts failed copies, so that a repeat is announced again; 0: none. */
  readonly failure: number;
  readonly keep: (field: Field, node: HTMLTextAreaElement | HTMLInputElement | null) => void;
  readonly onCopy: (field: Field, label: string, value: string) => Promise<void>;
  readonly onSelectionCopied?: () => void;
}): JSX.Element {
  const { t } = useLingui();
  const id = useId();
  const shared = {
    id,
    ref: (node: HTMLTextAreaElement | HTMLInputElement | null): void => {
      keep(field, node);
    },
    value,
    readOnly: true,
    spellCheck: false,
    onFocus: (event: { currentTarget: HTMLTextAreaElement | HTMLInputElement }): void => {
      event.currentTarget.select();
      event.currentTarget.scrollIntoView({ block: "nearest" });
    },
    onCopy: onSelectionCopied,
  };
  return (
    <div className="ca-value">
      <label className={hideLabel ? "ca-vh" : "ca-lab"} htmlFor={id}>
        <b>{label}</b>
      </label>
      <div className="ca-copyrow">
        {long ? (
          <textarea {...shared} rows={1} className={words ? "ca-words" : undefined} />
        ) : (
          <input {...shared} type="text" />
        )}
        <button
          type="button"
          className="ca-btn"
          aria-label={copied ? t`Copied ${label}` : t`Copy ${label}`}
          onClick={(): void => {
            void onCopy(field, label, value);
          }}
        >
          <Label reserve={t`✓ Copied`}>
            {copied ? (
              <span>
                <span aria-hidden="true">✓ </span>
                <Trans>Copied</Trans>
              </span>
            ) : (
              <Trans>Copy</Trans>
            )}
          </Label>
        </button>
      </div>
      {/* Mounted while empty, so that the first failure is announced. */}
      <div role="alert">
        {failure > 0 && (
          <p className="ca-error" key={failure}>
            <span aria-hidden="true">⚠ </span>
            <Trans>Could not copy the {label}. It is selected: copy it now.</Trans>
          </p>
        )}
      </div>
    </div>
  );
}

export function SecretStep({
  app,
  homeAssistant,
  serverAddress,
  onClose,
  returnFocus,
}: {
  readonly app: AddedApp;
  readonly homeAssistant: boolean;
  readonly serverAddress: string | null;
  readonly onClose: () => void;
  readonly returnFocus: () => void;
}): JSX.Element {
  const { t } = useLingui();
  const onceId = useId();
  const askId = useId();
  const scroll = useRef<HTMLDivElement>(null);
  const goBack = useRef<HTMLButtonElement>(null);
  const done = useRef<HTMLButtonElement>(null);
  const fields = useRef(new Map<Field, HTMLTextAreaElement | HTMLInputElement>());
  const [asking, setAsking] = useState(false);
  const [secretCopied, setSecretCopied] = useState(false);
  const [copied, setCopied] = useState<ReadonlySet<Field>>(new Set());
  const [failures, setFailures] = useState<ReadonlyMap<Field, number>>(new Map());
  const [announced, setAnnounced] = useState<{ readonly label: string; readonly n: number } | null>(
    null,
  );
  const count = useRef(0);
  const wasAsking = useRef(false);

  useEffect(() => {
    if (asking) {
      goBack.current?.focus();
    } else if (wasAsking.current) {
      fields.current.get("secret")?.focus();
    }
    wasAsking.current = asking;
  }, [asking]);

  const copy = async (field: Field, label: string, value: string): Promise<void> => {
    count.current += 1;
    const n = count.current;
    try {
      // Absent outside a secure context (plain HTTP on a network address).
      await navigator.clipboard.writeText(value);
    } catch {
      setCopied((current) => new Set([...current].filter((f) => f !== field)));
      setFailures((current) => new Map(current).set(field, n));
      const node = fields.current.get(field);
      node?.focus();
      node?.select();
      node?.closest(".ca-value")?.scrollIntoView({ block: "nearest" });
      return;
    }
    if (field === "secret") {
      setSecretCopied(true);
    }
    setCopied((current) => new Set(current).add(field));
    setFailures((current) => {
      const next = new Map(current);
      next.delete(field);
      return next;
    });
    setAnnounced({ label, n });
  };

  const close = (): void => {
    if (secretCopied) {
      onClose();
    } else {
      setAsking(true);
    }
  };

  const keep = useCallback((field: Field, node: HTMLTextAreaElement | HTMLInputElement | null) => {
    if (node === null) {
      fields.current.delete(field);
    } else {
      fields.current.set(field, node);
    }
  }, []);
  const state = (field: Field): { copied: boolean; failure: number } => ({
    copied: copied.has(field),
    failure: failures.get(field) ?? 0,
  });

  const name = app.name;
  const other = t`the app`;
  const target = homeAssistant ? "Home Assistant" : other;
  const server =
    serverAddress === null
      ? null
      : (
          <Value
            field="server"
            label={t`Server address`}
            value={serverAddress}
            long={serverAddress.length > 24}
            hideLabel
            {...state("server")}
            keep={keep}
            onCopy={copy}
          />
        );

  return (
    <SectionDialog
      title={<Trans>{name} was added</Trans>}
      describedBy={onceId}
      scrollRef={scroll}
      initialFocus={(): HTMLElement | null => scroll.current}
      returnFocus={returnFocus}
      onEscape={(): void => {
        if (asking) {
          setAsking(false);
        } else {
          close();
        }
      }}
      footer={
        asking ? (
          <div role="group" aria-labelledby={askId} className="ca-ask">
            <p id={askId}>
              <Trans>Close without copying the client secret?</Trans>
            </p>
            <button
              ref={goBack}
              type="button"
              className="ca-btn"
              aria-describedby={askId}
              onClick={(): void => {
                setAsking(false);
              }}
            >
              <Trans>Go back</Trans>
            </button>
            <button type="button" className="ca-btn" onClick={onClose}>
              <Trans>Close</Trans>
            </button>
          </div>
        ) : (
          <button ref={done} type="button" className="ca-btn ca-primary" onClick={close}>
            <Trans>Done</Trans>
          </button>
        )
      }
    >
      <p className="ca-once" id={onceId}>
        <strong>
          <span aria-hidden="true">⚠ </span>
          <Trans>
            Keep this open until the app is connected. The client secret is not
            shown again. If you lose it, remove this app and add it again.
          </Trans>
        </strong>
      </p>
      <Value
        field="name"
        label={t`Name`}
        value={app.name}
        long={app.name.length > 24}
        words
        {...state("name")}
        keep={keep}
        onCopy={copy}
      />
      <Value
        field="id"
        label={t`OAuth client ID`}
        value={app.client_id}
        long
        {...state("id")}
        keep={keep}
        onCopy={copy}
      />
      <Value
        field="secret"
        label={t`OAuth client secret`}
        value={app.client_secret}
        long
        {...state("secret")}
        keep={keep}
        onCopy={copy}
        onSelectionCopied={(): void => {
          setSecretCopied(true);
        }}
      />
      <div className="ca-vh" role="status">
        {announced !== null && (
          <span key={announced.n}>
            <Trans>{announced.label} copied.</Trans>
          </span>
        )}
      </div>
      <h3 className="ca-next">
        <Trans>Next, in {target}</Trans>
      </h3>
      <p>
        <Trans>Have your Conspect key ready.</Trans>
      </p>
      <ol>
        {homeAssistant && (
          <>
            <li>
              <Trans>Open Settings, then Devices &amp; services. Select Add integration.</Trans>
            </li>
            <li>
              <Trans>Choose Model Context Protocol Client.</Trans>
            </li>
          </>
        )}
        <li>
          {server === null ? (
            <Trans>
              Enter the Conspect server address. Conspect could not show it here.
              Ask the person who manages the server.
            </Trans>
          ) : (
            <>
              <Trans>Enter this server address.</Trans>
              {server}
            </>
          )}
        </li>
        {homeAssistant ? (
          <>
            <li>
              <Trans>
                If Home Assistant offers saved credentials, do not use an old
                one. Choose “Set up new credentials”.
              </Trans>
            </li>
            <li>
              <Trans>
                In “Add application credentials”, paste the name, OAuth client
                ID and OAuth client secret. Do not enter a Conspect key or
                “admin” in Home Assistant.
              </Trans>
            </li>
          </>
        ) : (
          <li>
            <Trans>
              Paste the OAuth client ID and OAuth client secret. Do not enter a
              Conspect key or “admin” in the app.
            </Trans>
          </li>
        )}
        <li>
          <Trans>
            Your browser opens a Conspect page. Paste your Conspect key there,
            and only there. Then choose what {target} can do.
          </Trans>
          {homeAssistant && (
            <>
              {" "}
              <Trans>Choose View only unless Home Assistant must change what is on air.</Trans>
            </>
          )}
        </li>
      </ol>
    </SectionDialog>
  );
}
