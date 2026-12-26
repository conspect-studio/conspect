// Settings → Connected apps → Add an app (#1139): the form, saving, and then
// the secret. Mounted only while open, so closing it forgets everything.
import { useEffect, useId, useRef, useState } from "react";
import type { JSX } from "react";
import { Trans, useLingui } from "@lingui/react/macro";

import { addRegisteredApp } from "../api/registeredAppsQueries";
import type { AddedApp, NewRegisteredApp } from "../api/registeredAppsQueries";
import { Label, SectionDialog } from "./connectedAppsShared";
import { SecretStep } from "./SecretStep";

type Kind = "home_assistant" | "other";
type FieldName = "name" | "address" | "returns";
type Errors = Partial<Record<FieldName, string>>;
type Phase =
  | { readonly step: "form"; readonly failure: "no" | "failed" | "full"; readonly attempt: number }
  | { readonly step: "saving"; readonly attempt: number }
  | { readonly step: "unknown" }
  | { readonly step: "secret"; readonly app: AddedApp; readonly homeAssistant: boolean };

const PRESET_NAME = "Home Assistant";
const LOOPBACK = new Set(["localhost", "127.0.0.1", "[::1]"]);

/** What the server refuses a return address for, as far as the form can tell. */
function addressFault(value: string): "ok" | "number" | "scheme" {
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    return "scheme";
  }
  if (url.protocol === "http:") {
    return LOOPBACK.has(url.hostname) ? "ok" : "scheme";
  }
  if (url.protocol !== "https:") {
    return "scheme";
  }
  return url.hostname.startsWith("[") || /^[\d.]+$/.test(url.hostname) ? "number" : "ok";
}

const lines = (text: string): string[] =>
  text
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line !== "");

export function AddAppDialog({
  serverAddress,
  onClose,
  onSaved,
  returnFocus,
}: {
  readonly serverAddress: string | null;
  readonly onClose: () => void;
  /** Called after every answer: the list may have changed. */
  readonly onSaved: () => void;
  readonly returnFocus: () => void;
}): JSX.Element {
  const { t } = useLingui();
  const id = useId();
  const [kind, setKind] = useState<Kind>("home_assistant");
  const [name, setName] = useState(PRESET_NAME);
  const [own, setOwn] = useState(false);
  const [address, setAddress] = useState("");
  const [returns, setReturns] = useState("");
  const [errors, setErrors] = useState<Errors>({});
  const [phase, setPhase] = useState<Phase>({ step: "form", failure: "no", attempt: 0 });
  const sending = useRef(false);
  const attempts = useRef(0);
  const open = useRef(true);
  const fields = useRef<Partial<Record<FieldName, HTMLElement | null>>>({});
  const firstChoice = useRef<HTMLInputElement>(null);
  const closeButton = useRef<HTMLButtonElement>(null);
  const failureText = useRef<HTMLDivElement>(null);

  useEffect(() => {
    open.current = true;
    return (): void => {
      open.current = false;
    };
  }, []);

  useEffect(() => {
    if (phase.step === "unknown") {
      closeButton.current?.focus();
    } else if (phase.step === "form" && phase.failure !== "no") {
      failureText.current?.scrollIntoView({ block: "nearest" });
    }
  }, [phase]);

  const busy = phase.step === "saving";
  const cancel = (): void => {
    if (!busy) {
      onClose();
    }
  };

  const addressText = t`Enter an address that starts with https:// and uses a name, not a number. If yours does not, turn on My Home Assistant and use the link above.`;

  const validate = (): Errors => {
    const found: Errors = {};
    if (name.trim() === "") {
      found.name = t`Enter a name.`;
    }
    if (kind === "home_assistant") {
      if (own && addressFault(address.trim()) !== "ok") {
        found.address = addressText;
      }
      return found;
    }
    const list = lines(returns);
    if (list.length === 0) {
      found.returns = t`Enter a return address.`;
    } else if (list.length > 8) {
      found.returns = t`Use at most 8 addresses.`;
    } else {
      list.some((value, index) => {
        const fault = addressFault(value);
        const number = index + 1;
        if (fault === "scheme") {
          found.returns = t`Address ${number}, “${value}”, must use https://. http:// works only for this computer.`;
        } else if (fault === "number") {
          found.returns = t`Address ${number}, “${value}”, must use a name, not a number address.`;
        }
        return fault !== "ok";
      });
    }
    return found;
  };

  const showErrors = (found: Errors): boolean => {
    setErrors(found);
    const first = (["name", "address", "returns"] as const).find((f) => found[f] !== undefined);
    if (first !== undefined) {
      const node = fields.current[first];
      node?.focus();
      // Show the first line of a list of addresses, not where typing ended.
      if (node) {
        node.scrollTop = 0;
      }
    }
    return first !== undefined;
  };

  /** A 422 detail starts with the field it is about. */
  const serverErrors = (detail: string): Errors => {
    if (detail.startsWith("name:")) {
      return { name: t`Use a name of at most 80 visible characters.` };
    }
    if (detail.startsWith("address:")) {
      return { address: addressText };
    }
    if (detail.startsWith("redirect_uri")) {
      return {
        returns: t`Conspect cannot use these addresses. Give up to 8 different addresses that start with https:// and a name, or http:// for this computer.`,
      };
    }
    return {};
  };

  const submit = async (): Promise<void> => {
    if (sending.current || showErrors(validate())) {
      return;
    }
    sending.current = true;
    attempts.current += 1;
    const attempt = attempts.current;
    setPhase({ step: "saving", attempt });
    const body: NewRegisteredApp =
      kind === "home_assistant"
        ? { app: kind, name: name.trim(), ...(own ? { address: new URL(address.trim()).origin } : {}) }
        : { app: kind, name: name.trim(), redirect_uris: lines(returns) };
    const result = await addRegisteredApp(body);
    sending.current = false;
    onSaved();
    if (!open.current) {
      return;
    }
    if (result.kind === "added") {
      setPhase({ step: "secret", app: result.app, homeAssistant: body.app === "home_assistant" });
    } else if (result.kind === "unknown") {
      setPhase({ step: "unknown" });
    } else {
      const invalid =
        result.type === "/problems/validation" ? serverErrors(result.detail ?? "") : {};
      const shown = Object.keys(invalid).length > 0;
      setPhase({
        step: "form",
        failure: shown ? "no" : result.type === "/problems/registered-apps-full" ? "full" : "failed",
        attempt,
      });
      if (shown) {
        showErrors(invalid);
      }
    }
  };

  if (phase.step === "secret") {
    return (
      <SecretStep
        app={phase.app}
        homeAssistant={phase.homeAssistant}
        serverAddress={serverAddress}
        onClose={onClose}
        returnFocus={returnFocus}
      />
    );
  }

  const choice = (
    group: string,
    checked: boolean,
    select: () => void,
    title: JSX.Element,
    hint?: JSX.Element,
    ref?: typeof firstChoice,
  ): JSX.Element => (
    <label className="ca-choice">
      <input
        ref={ref}
        type="radio"
        name={`${id}-${group}`}
        checked={checked}
        aria-disabled={busy}
        onChange={(): void => {
          if (!busy) {
            setErrors({});
            select();
          }
        }}
      />
      <span>
        <b>{title}</b>
        {hint !== undefined && <span className="ca-muted">{hint}</span>}
      </span>
    </label>
  );

  const field = (
    fieldName: FieldName,
    label: JSX.Element,
    value: string,
    change: (next: string) => void,
    kindOf: "text" | "url" | "area",
    hint?: JSX.Element,
  ): JSX.Element => {
    const error = errors[fieldName];
    const described = [
      hint === undefined ? null : `${id}-${fieldName}-hint`,
      error === undefined ? null : `${id}-${fieldName}-error`,
    ]
      .filter((part) => part !== null)
      .join(" ");
    const shared = {
      id: `${id}-${fieldName}`,
      value,
      required: true,
      spellCheck: false,
      autoComplete: "off",
      readOnly: busy,
      "aria-invalid": error !== undefined,
      "aria-describedby": described === "" ? undefined : described,
      ref: (node: HTMLElement | null): void => {
        fields.current[fieldName] = node;
      },
      onChange: (event: { target: { value: string } }): void => {
        change(event.target.value);
      },
    };
    return (
      <>
        <label className="ca-field" htmlFor={shared.id}>
          {label}
        </label>
        {hint !== undefined && (
          <p className="ca-muted ca-hint" id={`${id}-${fieldName}-hint`}>
            {hint}
          </p>
        )}
        {kindOf === "area" ? (
          <textarea {...shared} rows={4} />
        ) : (
          <input {...shared} type={kindOf} />
        )}
        {error !== undefined && (
          <p className="ca-error" id={`${id}-${fieldName}-error`}>
            <span aria-hidden="true">⚠ </span>
            {error}
          </p>
        )}
      </>
    );
  };

  const formId = `${id}-form`;
  const failed = phase.step === "form" && phase.failure !== "no";

  return (
    <SectionDialog
      title={<Trans>Add an app</Trans>}
      onEscape={cancel}
      onClose={cancel}
      closeDisabled={busy}
      initialFocus={(): HTMLElement | null => firstChoice.current}
      returnFocus={returnFocus}
      footer={
        phase.step === "unknown" ? (
          <button ref={closeButton} type="button" className="ca-btn" onClick={onClose}>
            <Trans>Close</Trans>
          </button>
        ) : (
          <>
            <button type="button" className="ca-btn" aria-disabled={busy} onClick={cancel}>
              <Trans>Cancel</Trans>
            </button>
            <button
              type="submit"
              form={formId}
              className={busy ? "ca-btn ca-busy" : "ca-btn ca-primary"}
              aria-disabled={busy}
            >
              <Label reserve={t`Try again`}>
                {busy ? (
                  <Trans>Adding…</Trans>
                ) : failed ? (
                  <Trans>Try again</Trans>
                ) : (
                  <Trans>Add app</Trans>
                )}
              </Label>
            </button>
          </>
        )
      }
    >
      {phase.step !== "unknown" && (
        <form
          id={formId}
          noValidate
          onSubmit={(event): void => {
            event.preventDefault();
            void submit();
          }}
        >
          <fieldset>
            <legend>
              <Trans>App</Trans>
            </legend>
            {choice(
              "kind",
              kind === "home_assistant",
              () => {
                setKind("home_assistant");
                if (name === "") {
                  setName(PRESET_NAME);
                }
              },
              <>Home Assistant</>,
              undefined,
              firstChoice,
            )}
            {choice(
              "kind",
              kind === "other",
              () => {
                setKind("other");
                if (name === PRESET_NAME) {
                  setName("");
                }
              },
              <Trans>Other app</Trans>,
            )}
          </fieldset>
          {field("name", <Trans>Name</Trans>, name, setName, "text")}
          {kind === "home_assistant" ? (
            <>
              <fieldset>
                <legend>
                  <Trans>Where Home Assistant returns after sign-in</Trans>
                </legend>
                {choice(
                  "return",
                  !own,
                  () => {
                    setOwn(false);
                  },
                  <Trans>My Home Assistant link (usual)</Trans>,
                  <Trans>Use this unless My Home Assistant is turned off.</Trans>,
                )}
                {choice(
                  "return",
                  own,
                  () => {
                    setOwn(true);
                  },
                  <Trans>My own address</Trans>,
                  <Trans>
                    Use this only if My Home Assistant is turned off. It must
                    start with https:// and use a name, not a number address.
                  </Trans>,
                )}
              </fieldset>
              {own &&
                field(
                  "address",
                  <Trans>Home Assistant address</Trans>,
                  address,
                  setAddress,
                  "url",
                  <Trans>
                    The address you open Home Assistant with, such as
                    https://ha.example.com
                  </Trans>,
                )}
            </>
          ) : (
            field(
              "returns",
              <Trans>Return addresses</Trans>,
              returns,
              setReturns,
              "area",
              <Trans>
                Up to 8, one per line, exactly as the app gives them. Use
                https://, or http:// for an app on your own computer.
              </Trans>,
            )
          )}
        </form>
      )}
      <div role="status">
        {busy && (
          <p>
            <strong>
              <Trans>Adding the app…</Trans>
            </strong>
          </p>
        )}
      </div>
      <div role="alert" ref={failureText}>
        {phase.step === "form" && phase.failure !== "no" && (
          <p className="ca-error ca-failed" key={phase.attempt}>
            <span aria-hidden="true">⚠ </span>
            {phase.failure === "full" ? (
              <Trans>The list is full: 64 of 64 apps. Remove one to add another.</Trans>
            ) : (
              <Trans>Could not add the app. Try again.</Trans>
            )}
          </p>
        )}
        {phase.step === "unknown" && (
          <p className="ca-error ca-failed">
            <span aria-hidden="true">⚠ </span>
            <Trans>
              Conspect could not confirm that the app was added. Close this and
              check Added apps. If it is there, remove it, then add it again. If
              it is not there, add it again.
            </Trans>
          </p>
        )}
      </div>
    </SectionDialog>
  );
}
