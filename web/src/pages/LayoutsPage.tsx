// Layouts — a TanStack-Table list of persisted layouts with full CRUD:
// create (link to the editor), edit (link), and delete (optimistic, with a
// confirmation dialog and ETag-aware concurrency). The list reads through the
// typed client; mutations go through the CRUD hooks.
import { useEffect, useMemo, useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { Link } from 'react-router-dom';
import { hashKey, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  flexRender,
  getCoreRowModel,
  useReactTable,
} from '@tanstack/react-table';
import type { ColumnDef } from '@tanstack/react-table';
import { Layers, MonitorPlay, Pencil, Plus, Send, Trash2, Copy } from 'lucide-react';

import { createApiClient } from '../api/client';
import type { MultiviewApiClient } from '../api/client';
import { fetchLayoutForEdit, queryKeys, useDeleteLayout, useLayouts, useSaveLayout } from '../api/queries';
import type { ApiError, Layout } from '../api/queries';
import { getSwitcher } from '../api/switcher';
import { createLayoutInstance, LayoutApiError, patchLayoutBindings } from '../api/layouts';
import { busAddressKey, getBuses } from '../api/buses';
import {
  applyLayoutCommand,
  blockedBySwitcher,
  describeApplyError,
  isSwitcherRefusal,
} from '../layout/applyLayout';
import { isRecord } from '../layout/cellProps';
import { planFeedback, readFeedback } from '../layout/feedback';
import { fromLayoutBody } from '../layout/model';
import { WallPatch } from '../layout/WallPatch';
import {
  DEFAULT_LAYOUT_OVERLAYS,
  overlaysFromBody,
  summarizeOverlays,
  withOverlays,
} from '../layout/overlays';
import type { LayoutOverlays } from '../layout/overlays';
import { HelpLink } from '../components/HelpLink';
import { PageHeader } from '../components/PageHeader';
import { Badge } from '../components/ui/badge';
import { Button } from '../components/ui/button';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '../components/ui/dialog';
import { Label } from '../components/ui/label';
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '../components/ui/table';
import { toast } from '../components/ui/use-toast';

/** A human-readable message for an API failure: the RFC 9457 `detail` when
 * present (the specific reason — e.g. the `routed-layout` 403's explanation
 * of which outputs/sources are missing authorization), else `error.message`. */
function describeApiError(error: ApiError): string {
  return error.detail ?? error.message;
}

/** Count the cells in a layout body (0 when not the editable kind). */
function cellCount(layout: Layout): number {
  const model = fromLayoutBody(layout.id, layout.name, layout.body);
  return model?.cells.length ?? 0;
}

function useColumns(
  onRequestDelete: (layout: Layout) => void,
  onApply: (layout: Layout) => void,
  onEditLayers: (layout: Layout) => void,
  applying: boolean,
  switcherOn: boolean,
  onClone: (layout: Layout, patch?: boolean) => void,
): ColumnDef<Layout>[] {
  const { t } = useLingui();
  return useMemo<ColumnDef<Layout>[]>(
    () => [
      {
        accessorKey: 'name',
        header: t`Name`,
        cell: (ctx): JSX.Element => (
          <span lang="" dir="auto" className="font-medium">
            {ctx.row.original.name}
          </span>
        ),
      },
      {
        accessorKey: 'id',
        header: t`Identifier`,
        cell: (ctx): JSX.Element => (
          <code className="text-xs text-muted-foreground">
            {ctx.row.original.id}
          </code>
        ),
      },
      {
        id: 'cells',
        header: t`Cells`,
        cell: (ctx): JSX.Element => (
          <span className="tabular-nums">{cellCount(ctx.row.original)}</span>
        ),
      },
      {
        id: 'layers',
        header: t`Layers`,
        cell: (ctx): JSX.Element => {
          const summary = summarizeOverlays(overlaysFromBody(ctx.row.original.body));
          return (
            <span className="text-sm">
              {summary.kind === 'all' ? (
                <Trans>All</Trans>
              ) : summary.kind === 'clean' ? (
                <Trans>Clean</Trans>
              ) : (
                <Trans>
                  {summary.on} of {summary.total}
                </Trans>
              )}
            </span>
          );
        },
      },
      {
        id: 'actions',
        header: t`Actions`,
        cell: (ctx): JSX.Element => {
          const layout = ctx.row.original;
          // #307: known in advance — with the switcher on, the Program canvas
          // is the M/E bus. Disabled WITH the reason in text.
          const blocked = blockedBySwitcher(switcherOn);
          const routedOnly = isRecord(layout.body) && Array.isArray(layout.body.routed_feedback) && layout.body.routed_feedback.length > 0;
          const reasonId = `apply-blocked-${layout.id}`;
          return (
            <div className="flex flex-wrap items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                disabled={applying || blocked || routedOnly}
                aria-label={`${t`Apply layout to engine`}: ${layout.name}`}
                aria-describedby={blocked || routedOnly ? reasonId : undefined}
                data-testid={blocked ? 'layout-apply-blocked-by-switcher' : undefined}
                onClick={(): void => {
                  onApply(layout);
                }}
              >
                <Send aria-hidden="true" />
                <Trans>Apply</Trans>
              </Button>
              {routedOnly ? (
                <span id={reasonId} className="text-xs text-muted-foreground">
                  <Trans>Clean feedback requires a routed output. Edit delays in Layers.</Trans>
                </span>
              ) : blocked ? (
                <span
                  id={reasonId}
                  className="text-xs text-muted-foreground"
                  data-testid="layout-apply-blocked-reason"
                >
                  <Trans>
                    The switcher is on: Program is the M/E bus. Take this layout to an output from{' '}
                    <Link to="/outputs" className="underline underline-offset-2">
                      Outputs
                    </Link>
                    .
                  </Trans>
                </span>
              ) : null}
              <Button asChild variant="outline" size="sm">
                <Link to={`/layouts/${encodeURIComponent(layout.id)}`}>
                  <Pencil aria-hidden="true" />
                  <Trans>Edit</Trans>
                </Link>
              </Button>
              <Button type="button" variant="outline" size="sm" aria-label={`${t`Patch cells`}: ${layout.name}`} onClick={(): void => { onClone(layout, true); }}>
                <Trans>Patch cells</Trans>
              </Button>
              <Button type="button" variant="outline" size="sm" aria-label={`${t`Create instance`}: ${layout.name}`} onClick={(): void => { onClone(layout); }}>
                <Copy aria-hidden="true" />
                <Trans>Instance</Trans>
              </Button>
              <Button
                variant="outline"
                size="sm"
                aria-label={`${t`Layers`}: ${layout.name}`}
                onClick={(): void => {
                  onEditLayers(layout);
                }}
              >
                <Layers aria-hidden="true" />
                <Trans>Layers</Trans>
              </Button>
              <Button
                variant="ghost"
                size="sm"
                aria-label={`${t`Delete layout`}: ${layout.name}`}
                onClick={(): void => {
                  onRequestDelete(layout);
                }}
              >
                <Trash2 aria-hidden="true" />
                <Trans>Delete</Trans>
              </Button>
            </div>
          );
        },
      },
    ],
    [t, onRequestDelete, onApply, onEditLayers, applying, switcherOn, onClone],
  );
}

/** One labelled overlay-layer checkbox row, with short help text. */
function LayerRow({
  id,
  label,
  help,
  checked,
  onChange,
  disabled,
}: {
  readonly id: string;
  readonly label: JSX.Element;
  readonly help: JSX.Element;
  readonly checked: boolean;
  readonly onChange: (value: boolean) => void;
  readonly disabled: boolean;
}): JSX.Element {
  return (
    <div className="flex items-start gap-2">
      <input
        id={id}
        type="checkbox"
        className="mt-1 size-4"
        checked={checked}
        disabled={disabled}
        onChange={(e): void => {
          onChange(e.target.checked);
        }}
      />
      <div className="grid gap-0.5">
        <Label htmlFor={id}>{label}</Label>
        <span className="text-xs text-muted-foreground">{help}</span>
      </div>
    </div>
  );
}

/** A fresh same-resource read this dialog session owns: the body it edits
 * and the EXACT `ETag` it must send back as `If-Match` on save. */
interface LayersEditTarget {
  readonly id: string;
  readonly name: string;
  readonly body: unknown;
  readonly etag: string;
}

/**
 * The "Layers" dialog's content for ONE open session. Mounted fresh (by a
 * `key` on the session id in the parent) every time the dialog opens, so
 * Cancel/Escape never leaves a stale draft behind and a reopen always starts
 * from the layout's true current state — never a discarded or outdated one.
 *
 * On open it reads the layout fresh via `GET /api/v1/layouts/{id}` (never the
 * list-derived row, whose body/ETag can already be behind a concurrent
 * editor save) and keeps that read's `ETag` to send back as `If-Match`. A
 * `412` means someone else saved first: nothing is retried with the stale
 * body — the operator is told to reopen, and the list is refetched.
 */
function LayersDialogSession({
  client,
  layoutId,
  layoutName,
  onClose,
  onSaved,
}: {
  readonly client: MultiviewApiClient;
  readonly layoutId: string;
  readonly layoutName: string;
  readonly onClose: () => void;
  readonly onSaved: () => void;
}): JSX.Element {
  const { t } = useLingui();
  const saveLayout = useSaveLayout({ api: client });
  const queryClient = useQueryClient();
  const [target, setTarget] = useState<LayersEditTarget | 'loading' | 'error'>('loading');
  const [draft, setDraft] = useState<LayoutOverlays>(DEFAULT_LAYOUT_OVERLAYS);
  const [box, setBox] = useState(false);
  const [feedback, setFeedback] = useState(() => readFeedback(undefined));
  const history = planFeedback(feedback);
  const [conflict, setConflict] = useState(false);

  useEffect(() => {
    let cancelled = false;
    fetchLayoutForEdit(client, layoutId)
      .then((result): void => {
        if (cancelled) {
          return;
        }
        // Fail closed: without this read's own ETag a save could not be
        // conditional on it, so a concurrent edit could be overwritten.
        const etag = result.etag?.trim();
        if (etag === undefined || etag === '') {
          setTarget('error');
          return;
        }
        setTarget({
          id: result.layout.id,
          name: result.layout.name,
          body: result.layout.body,
          etag,
        });
        setDraft(overlaysFromBody(result.layout.body));
        setFeedback(readFeedback(result.layout.body));
        setBox(isRecord(result.layout.body) && result.layout.body.routed_sampling === 'box');
      })
      .catch((): void => {
        if (!cancelled) {
          setTarget('error');
        }
      });
    return (): void => {
      cancelled = true;
    };
    // Runs exactly once per mounted session (the parent remounts this
    // component, via `key`, for every open — see LayersDialog below).
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const setLayer = (key: keyof LayoutOverlays, value: boolean): void => {
    setDraft((prev) => ({ ...prev, [key]: value }));
  };

  const allOff: LayoutOverlays = {
    labels: false,
    meters: false,
    flags: false,
    tally: false,
    clock: false,
    safe_area: false,
  };

  const loaded = typeof target === 'object';
  const saving = saveLayout.isPending;

  const save = (): void => {
    if (!loaded || !history.valid) {
      return;
    }
    const body = withOverlays(isRecord(target.body) ? target.body : {}, draft);
    if (history.taps.length) body.routed_feedback = history.taps;
    else delete body.routed_feedback;
    if (box) body.routed_sampling = 'box';
    else if (body.routed_sampling === 'box') delete body.routed_sampling;
    saveLayout.mutate(
      {
        id: target.id,
        create: false,
        ifMatch: target.etag,
        input: { name: target.name, body },
      },
      {
        onSuccess: (): void => {
          toast({ title: t`Layers saved` });
          void queryClient.invalidateQueries({ queryKey: ['buses'] });
          onSaved();
        },
        onError: (error): void => {
          if (error.status === 412) {
            setConflict(true);
            return;
          }
          toast({
            title: error.status === 403
              ? t`Could not save layers: this layout is routed`
              : t`Could not save layers`,
            description: describeApiError(error),
            variant: 'destructive',
          });
        },
      },
    );
  };

  return (
    <DialogContent className="max-h-[90dvh] overflow-y-auto">
      <DialogHeader>
        <DialogTitle>
          <Trans>Layers</Trans>
        </DialogTitle>
        <DialogDescription>
          <Trans>
            Which multiview layers {layoutName} bakes when a routed output
            shows it.
          </Trans>
        </DialogDescription>
      </DialogHeader>

      {target === 'loading' ? (
        <p role="status" aria-live="polite" className="text-sm text-muted-foreground">
          <Trans>Loading the current layers…</Trans>
        </p>
      ) : target === 'error' ? (
        <p role="alert" className="text-sm text-destructive">
          <Trans>Could not load this layout's current layers. Close and try again.</Trans>
        </p>
      ) : (
        <>
          {conflict ? (
            <p role="alert" className="text-sm text-destructive" data-testid="layers-conflict">
              <Trans>
                This layout changed elsewhere since it was opened here. Reopen
                Layers to edit the current version — nothing was overwritten.
              </Trans>
            </p>
          ) : null}

          <div className="grid gap-3">
            <LayerRow
              id="layer-labels"
              label={<Trans>Source names</Trans>}
              help={<Trans>Caption each cell with its bound source's name.</Trans>}
              checked={draft.labels}
              disabled={saving || conflict}
              onChange={(v): void => {
                setLayer('labels', v);
              }}
            />
            <LayerRow
              id="layer-meters"
              label={<Trans>Audio meters</Trans>}
              help={<Trans>Per-cell audio level meters.</Trans>}
              checked={draft.meters}
              disabled={saving || conflict}
              onChange={(v): void => {
                setLayer('meters', v);
              }}
            />
            <LayerRow
              id="layer-flags"
              label={<Trans>State &amp; fault flags</Trans>}
              help={
                <Trans>
                  LIVE / STALE / NO SIGNAL and BLACK / FROZEN / NO AUDIO badges.
                </Trans>
              }
              checked={draft.flags}
              disabled={saving || conflict}
              onChange={(v): void => {
                setLayer('flags', v);
              }}
            />
            <LayerRow
              id="layer-tally"
              label={<Trans>Tally borders</Trans>}
              help={
                <Trans>Red = on Program, green = on Preview.</Trans>
              }
              checked={draft.tally}
              disabled={saving || conflict}
              onChange={(v): void => {
                setLayer('tally', v);
              }}
            />
            <LayerRow
              id="layer-clock"
              label={<Trans>Clock</Trans>}
              help={<Trans>The on-screen clock.</Trans>}
              checked={draft.clock}
              disabled={saving || conflict}
              onChange={(v): void => {
                setLayer('clock', v);
              }}
            />
            <LayerRow
              id="layer-safe-area"
              label={<Trans>Safe-area markers</Trans>}
              help={<Trans>Action/graphics safe-area guide lines.</Trans>}
              checked={draft.safe_area}
              disabled={saving || conflict}
              onChange={(v): void => {
                setLayer('safe_area', v);
              }}
            />
          </div>

          <div className="flex flex-wrap gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={saving || conflict}
              onClick={(): void => {
                setDraft(allOff);
              }}
            >
              <Trans>Clean (no overlays)</Trans>
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={saving || conflict}
              onClick={(): void => {
                  setDraft(DEFAULT_LAYOUT_OVERLAYS);
                  setBox(false);
              }}
            >
              <Trans>Reset to defaults</Trans>
            </Button>
          </div>
          <div className="grid gap-2 border-t pt-3">
            <Label htmlFor="routed-sampling"><Trans>Routed cell scaling</Trans></Label>
            <select id="routed-sampling" aria-describedby="sampling-help" disabled={saving || conflict}
              className="h-9 rounded-md border bg-background px-2 text-sm"
              value={box ? 'box' : 'reference'} onChange={(event): void => { setBox(event.currentTarget.value === 'box'); }}>
              <option value="reference">{t`Reference (nearest neighbour)`}</option>
              <option value="box">{t`Box filter (share matching output resizes)`}</option>
            </select>
            <p id="sampling-help" className="text-xs text-muted-foreground">
              <Trans>Box filtering can soften the picture. Aligned cells can reuse a matching source output before encoding. This changes routed layouts, not the Program compositor.</Trans>
            </p>
          </div>
          {feedback.unresolved ? <p role="alert" className="text-sm text-destructive">
            <Trans>Cannot resolve the saved clean feedback. Check cell names and source bindings before editing layers.</Trans>
          </p> : feedback.fields.size ? (
            <fieldset className="grid gap-2 border-t pt-3" disabled={saving || conflict}>
              <legend className="text-sm font-medium"><Trans>Delayed clean feedback</Trans></legend>
              <p id="delay-help" className="text-xs text-muted-foreground">
                <Trans>Show this layout before overlays in an empty cell. Enter whole output ticks, or leave blank for no feedback. Missing frames show the cell slate. Feedback works on routed outputs only, not Program or M/E.</Trans>
              </p>
              <div className="max-h-48 space-y-2 overflow-y-auto">
                {[...feedback.fields].map(([id, value], index) => (
                  <div key={id} className="flex items-center justify-between gap-2 text-sm">
                    <Label htmlFor={`feedback-${String(index)}`} className="break-all"><Trans>Delay in ticks: {id}</Trans></Label>
                    <input id={`feedback-${String(index)}`} type="text" inputMode="numeric" value={value} placeholder={t`Off`} aria-describedby="delay-help delay-cost"
                      className="h-9 w-24 rounded-md border bg-background px-2 tabular-nums"
                      onChange={(event): void => {
                        const next = event.currentTarget.value;
                        setFeedback((prior) => ({ ...prior, fields: new Map(prior.fields).set(id, next) }));
                      }} />
                  </div>
                ))}
              </div>
              <div id="delay-cost" aria-live="polite" className="text-xs">
                {!history.valid && !history.bytes ? <p role="alert" className="text-destructive"><Trans>Use a whole number from 1 to 65535, or clear the field.</Trans></p> : null}
                {history.bytes > 0 ? <p><Trans>Shared frame store: {(history.bytes / 1048576).toFixed(2)} MiB including one spare. All active and priming layouts share 256 MiB.</Trans></p> : null}
                {history.valid && history.bytes > 0 ? <p className="mt-1 font-medium"><Trans>Saving resets history on live outputs. Delayed cells start on slate. If capacity is unavailable, the routed layout can fall back to Program.</Trans></p> : null}
                {!history.valid && history.bytes > 0 ? <p role="alert" className="text-destructive"><Trans>Reduce the longest delay to fit the frame store.</Trans></p> : null}
              </div>
            </fieldset>
          ) : null}
        </>
      )}

      <DialogFooter>
        <Button variant="outline" disabled={saving} onClick={onClose}>
          <Trans>Cancel</Trans>
        </Button>
        <Button disabled={saving || !loaded || conflict || !history.valid} onClick={save}>
          <Trans>Save</Trans>
        </Button>
      </DialogFooter>
    </DialogContent>
  );
}

/**
 * The "Layers" dialog: which multiview layers a routed layout bakes
 * (labels/meters/flags/tally/clock/safe_area — the engine `overlays`
 * sub-document, PR-A). Each open is a fresh {@link LayersDialogSession},
 * remounted via `key` on an incrementing session id so a cancelled/closed
 * draft never leaks into the next open of the same layout, and the session
 * always starts from a just-read, never a stale or cached, body + ETag.
 */
function LayersDialog({
  client,
  layout,
  onClose,
}: {
  readonly client: MultiviewApiClient;
  readonly layout: Layout | null;
  readonly onClose: () => void;
}): JSX.Element {
  // Bump on EVERY closed→open transition (not just a changed id) so React
  // remounts LayersDialogSession from scratch — this is what makes
  // Cancel/Escape-then-reopen of the SAME layout (and reopen after a
  // persisted change) start clean, reading fresh, rather than resuming a
  // discarded draft or an out-of-date one. This is the standard "adjust
  // state during render" pattern (no effect needed): React re-renders once
  // more with the bumped session before committing, so there is no
  // flicker and no extra fetch.
  const isOpen = layout !== null;
  const [session, setSession] = useState(0);
  const [wasOpen, setWasOpen] = useState(false);
  if (isOpen !== wasOpen) {
    setWasOpen(isOpen);
    if (isOpen) {
      setSession((s) => s + 1);
    }
  }

  return (
    <Dialog
      open={layout !== null}
      onOpenChange={(open): void => {
        if (!open) {
          onClose();
        }
      }}
    >
      {layout !== null ? (
        <LayersDialogSession
          key={`${layout.id}-${String(session)}`}
          client={client}
          layoutId={layout.id}
          layoutName={layout.name}
          onClose={onClose}
          onSaved={onClose}
        />
      ) : null}
    </Dialog>
  );
}

/** The layouts management page. */
export function LayoutsPage(): JSX.Element {
  const { t } = useLingui();
  const client = useMemo(() => createApiClient(), []);
  const queryClient = useQueryClient();
  const layouts = useLayouts(client);
  const deleteLayout = useDeleteLayout({ api: client });
  const [pendingDelete, setPendingDelete] = useState<Layout | null>(null);
  const [editingLayers, setEditingLayers] = useState<Layout | null>(null);
  const [applying, setApplying] = useState(false);
  const [instanceTemplate, setInstanceTemplate] = useState<Layout | null>(null);
  const [patching, setPatching] = useState(false);
  const [patchTag, setPatchTag] = useState<string>();
  const [initialBindings, setInitialBindings] = useState<Record<string, string>>({});
  const [instanceName, setInstanceName] = useState('');
  const [instanceSearch, setInstanceSearch] = useState('');
  const [instanceBindings, setInstanceBindings] = useState<Record<string, string>>({});
  const [instanceBusy, setInstanceBusy] = useState(false);
  const [instanceError, setInstanceError] = useState<string | undefined>();
  const buses = useQuery({ queryKey: ['buses'], queryFn: () => getBuses(client), enabled: instanceTemplate !== null, retry: false });
  // The switcher is "on" when the server serves a live M/E state; a 409 (no
  // switcher runtime) or any failure leaves Apply enabled and the server
  // authoritative.
  const switcher = useQuery({
    queryKey: ['switcher', 'me1'],
    queryFn: () => getSwitcher(),
    retry: false,
  });
  const switcherOn = switcher.data !== undefined;

  // Apply is a LIVE action (ADR-W019): the stored layout is resolved + solved
  // at the route and swaps in at the next frame boundary — no export, no
  // restart. A 422 (unknown id / unsolvable body / pinned-canvas mismatch)
  // carries the reason in the problem detail.
  const applyLayout = (layout: Layout): void => {
    setApplying(true);
    applyLayoutCommand(layout.id)
      .then((accepted): void => {
        toast({
          title: t`Layout applied live`,
          description: `${t`Takes effect at the next frame boundary.`} ${t`Operation id`}: ${accepted.operation_id}`,
        });
      })
      .catch((error: unknown): void => {
        toast({
          title: isSwitcherRefusal(error)
            ? t`Layout not applied: the switcher is on`
            : t`Could not apply layout`,
          description: isSwitcherRefusal(error)
            ? `${describeApplyError(error)} ${t`Nothing was changed; the current layout keeps running.`}`
            : describeApplyError(error),
          variant: 'destructive',
        });
      })
      .finally((): void => {
        setApplying(false);
      });
  };

  const openInstance = (layout: Layout, patch = false): void => {
    setPatching(patch);
    setPatchTag(undefined);
    setInstanceTemplate(layout);
    setInstanceName(`${layout.name} instance`);
    setInstanceSearch('');
    setInstanceError(undefined);
    const empty = Object.fromEntries((fromLayoutBody(layout.id, layout.name, layout.body)?.cells ?? []).map(({ id }) => [id, '']));
    setInstanceBindings(empty);
    setInitialBindings({});
    if (!patch) return;
    setInstanceBusy(true);
    void fetchLayoutForEdit(client, layout.id).then(({ layout: current, etag }) => {
      if (!etag?.trim()) throw new Error(t`Cannot patch cells without a layout revision. Reopen to try again.`);
      const model = fromLayoutBody(current.id, current.name, current.body);
      if (!model?.cells.length) throw new Error(t`This layout has no editable cells.`);
      const initial = Object.fromEntries(model.cells.map((cell) => [cell.id, cell.sourceId
        ? busAddressKey({ node: 'local', producer: { kind: 'source', id: cell.sourceId }, plane: 'video' })
        : Object.keys(cell.sourceExtra).length ? 'inline' : '']));
      setInstanceTemplate(current);
      setInitialBindings(initial);
      setInstanceBindings(initial);
      setPatchTag(etag);
    }).catch((error: unknown) => {
      setInstanceError(error instanceof Error ? error.message : String(error));
    }).finally(() => { setInstanceBusy(false); });
  };
  const columns = useColumns(setPendingDelete, applyLayout, setEditingLayers, applying, switcherOn, openInstance);
  const data = useMemo<Layout[]>(() => layouts.data ?? [], [layouts.data]);

  // eslint-disable-next-line react-hooks/incompatible-library -- TanStack Table instance is a leaf; see prior note.
  const table = useReactTable<Layout>({
    data,
    columns,
    getCoreRowModel: getCoreRowModel(),
  });

  const confirmDelete = (): void => {
    const target = pendingDelete;
    if (target === null) {
      return;
    }
    deleteLayout.mutate(target.id, {
      onSuccess: (): void => {
        toast({ title: t`Layout deleted` });
      },
      onError: (error): void => {
        toast({
          title: t`Could not delete layout`,
          description: error.message,
          variant: 'destructive',
        });
      },
    });
    setPendingDelete(null);
  };

  return (
    <>
      <PageHeader
        title={<Trans>Video layouts</Trans>}
        routeKey="/layouts"
        description={
          <span className="inline-flex flex-wrap items-center gap-x-3 gap-y-1">
            <Trans>
              Sources → Layouts → Outputs. The accessible editor offers a
              form-based path equivalent to the drag-and-drop canvas. Save keeps
              a layout; apply asks the running engine to use it now. Saved
              layouts are not separate live renderers.
            </Trans>
            <HelpLink to="/help/features#layouts" label={t`About layouts`} />
          </span>
        }
        actions={
          <div className="flex flex-wrap gap-2">
            <Button asChild variant="outline">
              <Link to="/monitoring">
                <MonitorPlay aria-hidden="true" />
                <Trans>View current engine program</Trans>
              </Link>
            </Button>
            <Button asChild>
            <Link to="/layouts/new">
              <Plus aria-hidden="true" />
              <Trans>New layout</Trans>
            </Link>
            </Button>
          </div>
        }
      />

      {layouts.isPending ? (
        <p role="status" aria-live="polite" className="text-sm text-muted-foreground">
          <Trans>Loading layouts…</Trans>
        </p>
      ) : layouts.isError ? (
        <p role="alert" className="text-sm text-destructive">
          <Trans>Could not load layouts:</Trans> {layouts.error.message}
        </p>
      ) : data.length === 0 ? (
        <div className="rounded-md border border-dashed p-8 text-center">
          <p className="mb-3 text-sm text-muted-foreground">
            <Trans>No layouts are defined yet.</Trans>
          </p>
          <Button asChild>
            <Link to="/layouts/new">
              <Plus aria-hidden="true" />
              <Trans>Create your first layout</Trans>
            </Link>
          </Button>
        </div>
      ) : (
        <Table className="layout-list">
          <TableCaption>{t`All configured layouts.`}</TableCaption>
          <TableHeader>
            {table.getHeaderGroups().map((group) => (
              <TableRow key={group.id}>
                {group.headers.map((header) => (
                  <TableHead key={header.id}>
                    {header.isPlaceholder
                      ? null
                      : flexRender(
                          header.column.columnDef.header,
                          header.getContext(),
                        )}
                  </TableHead>
                ))}
              </TableRow>
            ))}
          </TableHeader>
          <TableBody>
            {table.getRowModel().rows.map((row) => (
              <TableRow key={row.id}>
                {row.getVisibleCells().map((cell) => (
                  <TableCell key={cell.id} data-column={cell.column.id} data-label={typeof cell.column.columnDef.header === 'string' ? cell.column.columnDef.header : undefined}>
                    {flexRender(cell.column.columnDef.cell, cell.getContext())}
                  </TableCell>
                ))}
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}

      <p className="mt-6">
        <Badge variant="outline">
          <Trans>Accessible editing path: Cells form + Inspector in the editor</Trans>
        </Badge>
      </p>

      <Dialog open={instanceTemplate !== null} onOpenChange={(open): void => { if (!open && !instanceBusy) setInstanceTemplate(null); }}>
        <DialogContent className="dark max-h-[94dvh] max-w-6xl overflow-y-auto bg-background text-foreground [color-scheme:dark]">
          <DialogHeader>
            <DialogTitle>{patching ? <Trans>Patch cells: {instanceTemplate?.name}</Trans> : <Trans>Create independent layout instance</Trans>}</DialogTitle>
            <DialogDescription>{patching ? <Trans>Live edit. Routed outputs and switcher sources may change immediately. Audio following a replaced source moves with it or becomes silent when cleared.</Trans> : <Trans>Clone template geometry and assign every cell. This creates an editable snapshot; it does not change any live output.</Trans>}</DialogDescription>
          </DialogHeader>
          {instanceTemplate !== null ? (() => {
            const model = fromLayoutBody(instanceTemplate.id, instanceTemplate.name, instanceTemplate.body);
            const delays = readFeedback(instanceTemplate.body).fields;
            const cells = model?.cells ?? [];
            const available = buses.data ?? [];
            const query = instanceSearch.trim().toLocaleLowerCase();
            const byAddress = new Map(available.map((bus) => [busAddressKey(bus.address), bus]));
            const choices = new Map([...byAddress].filter(([, bus]) => bus.selectable));
            const filtered = [...choices].filter(([key, bus]) => `${bus.label} ${key}`.toLocaleLowerCase().includes(query));
            const edits = cells.filter(({ id }) => !patching || instanceBindings[id] !== initialBindings[id]);
            const consumers = new Set(edits.map(({ id }) => instanceBindings[id] ?? '').filter(Boolean));
            const wallKey = busAddressKey({ node: 'local', plane: 'video', producer: { kind: 'layout', id: instanceTemplate.id } });
            const wall = byAddress.get(wallKey);
            const missing = [...consumers].some((key) => !choices.has(key));
            const impact = [...new Set([...consumers].flatMap((key) => choices.get(key)?.consumers.map((consumer) => {
              const address = busAddressKey(consumer);
              return byAddress.get(address)?.label ?? address;
            }) ?? []))];
            const saveBindings = async (): Promise<void> => {
              setInstanceBusy(true); setInstanceError(undefined);
              try {
                // Review routing changes separately from layout revision changes.
                // This is advisory: the server still checks live grants at commit.
                if (patching) {
                  const { data } = await buses.refetch({ throwOnError: true });
                  const now = new Map(data?.map((bus) => [busAddressKey(bus.address), bus]));
                  const before = wall?.consumers.map(busAddressKey).sort();
                  const after = now.get(wallKey)?.consumers.map(busAddressKey).sort();
                  if (JSON.stringify(before) !== JSON.stringify(after)) {
                    throw new Error(t`Connections changed. Review the affected consumers before applying again.`);
                  }
                  if ([...consumers].some((key) => !now.get(key)?.selectable)) {
                    throw new Error(t`A selected bus is no longer available.`);
                  }
                }
                const fresh = patching ? undefined : await fetchLayoutForEdit(client, instanceTemplate.id);
                const tag = patching ? patchTag : fresh?.etag;
                if (!tag?.trim()) throw new Error(t`The template has no ETag; refresh and try again.`);
                if (fresh && hashKey([fresh.layout.body]) !== hashKey([instanceTemplate.body])) {
                  throw new Error(t`Template changed. Reopen the instance dialog to review its new cells.`);
                }
                const bindings = Object.fromEntries(edits.map((cell) => {
                  const key = instanceBindings[cell.id];
                  const selected = key ? choices.get(key) : undefined;
                  if (key && !selected) throw new Error(t`A selected bus is no longer available.`);
                  return [cell.id, selected?.address ?? null] as const;
                }));
                const id = patching ? instanceTemplate.id : crypto.randomUUID();
                const result = patching ? await patchLayoutBindings(client, id, { bindings }, tag)
                  : await createLayoutInstance(client, instanceTemplate.id, id, { name: instanceName, bindings }, tag);
                if (result.etag !== undefined) {
                  queryClient.setQueryData(queryKeys.etags, (current: Record<string, string> | undefined) => ({ ...(current ?? {}), [id]: result.etag ?? '' }));
                }
                await Promise.all(['layouts', 'buses'].map((key) => queryClient.invalidateQueries({ queryKey: [key] })));
                if (patching) toast({ title: t`Cell bindings saved`, description: instanceTemplate.name });
                setInstanceTemplate(null);
              } catch (error) {
                if (patching && error instanceof LayoutApiError && error.status === 412) setPatchTag(undefined);
                setInstanceError(error instanceof LayoutApiError ? error.detail ?? error.message : error instanceof Error ? error.message : String(error));
              } finally { setInstanceBusy(false); }
            };
            return <div className="space-y-4">
              <div className="grid min-w-0 gap-6 md:grid-cols-[minmax(0,1fr)_minmax(16rem,32%)]">
              {model && <WallPatch model={model} delays={delays} choices={choices} filtered={filtered}
                original={initialBindings} bindings={instanceBindings} busy={instanceBusy}
                assign={(id, key) => { setInstanceBindings(current => ({ ...current, [id]: key })); }} />}
              <div className="min-w-0 space-y-4">
              {patching ? <section aria-label={t`Binding impact`} className="rounded border p-3 text-sm">
                <p className="font-medium"><Trans>Visible downstream consumers</Trans></p>
                {wall?.consumers.length ? <ul>{wall.consumers.map((address) => {
                  const key = busAddressKey(address);
                  return <li key={key}>{byAddress.get(key)?.label ?? key}</li>;
                })}</ul> : <p><Trans>No visible connections. Other consumers may still be affected.</Trans></p>}
              </section> : <div><Label htmlFor="instance-name"><Trans>Instance name</Trans></Label><input id="instance-name" className="mt-1 h-9 w-full rounded-md border bg-transparent px-3 text-sm" value={instanceName} disabled={instanceBusy} onChange={(event): void => { setInstanceName(event.target.value); }} /></div>}
              <div><Label htmlFor="bus-search"><Trans>Search buses</Trans></Label><input id="bus-search" className="mt-1 h-9 w-full rounded-md border bg-transparent px-3 text-sm" value={instanceSearch} onChange={(event): void => { setInstanceSearch(event.target.value); }} placeholder={t`Filter by label or address`} /></div>
              {buses.isPending ? <p role="status"><Trans>Loading buses…</Trans></p> : buses.isError ? <p role="alert">{buses.error.message}</p> : null}
              <div className="max-h-72 space-y-3 overflow-y-auto">
                {cells.map((cell) => {
                  const delay = delays.get(cell.id);
                  if (delay) return <p key={cell.id} className="text-sm"><bdi>{cell.label || cell.id}</bdi> · <Trans>Clean feedback: {delay} ticks. Clear the delay in Layers to patch a source.</Trans></p>;
                  const selected = instanceBindings[cell.id] ?? '';
                  const original = initialBindings[cell.id];
                  const retained = patching && original && !choices.has(original);
                  return <div key={cell.id} className="grid gap-1">
                    <Label htmlFor={`binding-${cell.id}`}>{cell.label || cell.id}</Label>
                    <select id={`binding-${cell.id}`} className="h-9 rounded-md border bg-background px-2"
                      value={selected} disabled={instanceBusy}
                      onChange={(event): void => {
                        const value = event.currentTarget.value;
                        setInstanceBindings((current) => ({ ...current, [cell.id]: value }));
                      }}>
                      <option value=""><Trans>Unbound</Trans></option>
                      {retained ? <option value={original}>{original === 'inline' ? t`Keep inline source` : t`Keep current source: ${cell.sourceId}`}</option> : null}
                      {selected && !(retained && selected === original) && !filtered.some(([key]) => key === selected) ?
                        <option value={selected} disabled={!choices.has(selected)}>{choices.get(selected)?.label ?? t`Bus unavailable`}</option> : null}
                      {filtered.map(([key, bus]) => <option key={key} value={key}>{bus.label}</option>)}
                    </select>
                    {patching && original !== selected ? <span className="text-xs text-muted-foreground"><Trans>Replacing</Trans>: {original ? choices.get(original)?.label ?? cell.sourceId ?? t`Inline source` : t`Unbound`}</span> : null}
                  </div>;
                })}
              </div>
              </div>
              </div>
              {missing ? <p role="alert"><Trans>A selected bus is no longer available.</Trans></p> : null}
              {!patching && impact.length > 0 ? <section aria-label={t`Binding impact`} className="rounded border p-3 text-xs"><p className="font-medium"><Trans>Already using these buses</Trans></p><ul>{impact.map((line) => <li key={line}>{line}</li>)}</ul><p className="mt-2 text-muted-foreground"><Trans>Creating an instance does not reroute these consumers.</Trans></p></section> : null}
              {instanceError !== undefined ? <p role="alert" className="text-sm text-destructive">{instanceError}</p> : null}
              {patching && !patchTag && !instanceBusy ? <p><Trans>Reopen to review the latest revision before applying changes.</Trans></p> : null}
              <DialogFooter><Button type="button" variant="outline" disabled={instanceBusy} onClick={(): void => { setInstanceTemplate(null); }}><Trans>Cancel</Trans></Button>
                <Button type="button" disabled={instanceBusy || missing || buses.isError || buses.isFetching || (patching ? !patchTag : !instanceName.trim()) || !edits.length || !buses.data} onClick={(): void => { void saveBindings(); }}>
                  {patching ? <Trans>Apply cell changes</Trans> : instanceBusy ? <Trans>Creating…</Trans> : <Trans>Create instance</Trans>}
                </Button>
              </DialogFooter>
            </div>;
          })() : null}
        </DialogContent>
      </Dialog>

      <Dialog
        open={pendingDelete !== null}
        onOpenChange={(open): void => {
          if (!open) {
            setPendingDelete(null);
          }
        }}
      >
        <DialogContent>
          <DialogHeader>
            <DialogTitle>
              <Trans>Delete layout?</Trans>
            </DialogTitle>
            <DialogDescription>
              <Trans>
                This permanently removes the layout. Running outputs are not
                affected until a new layout is applied.
              </Trans>
            </DialogDescription>
          </DialogHeader>
          {pendingDelete !== null ? (
            <p className="text-sm">
              <span lang="" dir="auto" className="font-medium">
                {pendingDelete.name}
              </span>
            </p>
          ) : null}
          <DialogFooter>
            <Button
              variant="outline"
              onClick={(): void => {
                setPendingDelete(null);
              }}
            >
              <Trans>Cancel</Trans>
            </Button>
            <Button variant="destructive" onClick={confirmDelete}>
              <Trans>Delete</Trans>
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <LayersDialog
        client={client}
        layout={editingLayers}
        onClose={(): void => {
          setEditingLayers(null);
        }}
      />
    </>
  );
}
