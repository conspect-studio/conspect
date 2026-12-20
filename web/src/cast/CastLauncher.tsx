// The one prominent Cast control, for the shell's top bar and the Outputs page
// header. Idle: a primary "Cast" button opens a small sheet — pick what to
// show, press Cast, Chrome's device picker opens. Casting: the same button
// becomes a live pill ("● Lobby TV") that opens the session on the Cast page.
// Renders nothing outside a `CastProvider`.
import { useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { Cast } from 'lucide-react';
import { Link } from 'react-router-dom';

import { feedFromKey } from '../api/outputRouting';
import { Button } from '../components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle, DialogTrigger } from '../components/ui/dialog';
import { cn } from '../lib/utils';
import { CastFeedPicker, useFeedOptions } from './CastFeedPicker';
import { useCastController, useCastReceiver, useCastSnapshot, useHasCastProvider } from './CastProvider';

export function CastLauncher({ className, labelled = false }: { readonly className?: string; /** Always show the word Cast (page headers); the top bar hides it on narrow screens. */ readonly labelled?: boolean }): JSX.Element | null {
  const hasProvider = useHasCastProvider();
  if (!hasProvider) return null;
  return <LauncherInner labelled={labelled} {...(className !== undefined ? { className } : {})} />;
}

function LauncherInner({ className, labelled }: { readonly className?: string; readonly labelled: boolean }): JSX.Element {
  const { t } = useLingui();
  const controller = useCastController();
  const cast = useCastSnapshot();
  const receiver = useCastReceiver();
  const options = useFeedOptions();
  const [open, setOpen] = useState(false);
  const [key, setKey] = useState('bus:program');
  const casting = cast.status !== 'idle' && !(cast.status === 'error' && cast.streamId === null);

  if (casting) {
    const device = cast.deviceName ?? t`display`;
    return (
      <Button asChild variant="default" className={cn('min-h-11', className)}>
        <Link to="/cast" aria-label={t`Casting to ${device}: open the Cast page`} data-testid="cast-launcher-live">
          <span aria-hidden="true" className="text-status-live motion-safe:animate-pulse">●</span>
          <Cast aria-hidden="true" />
          <span className={labelled ? 'max-w-40 truncate' : 'hidden max-w-28 truncate min-[1700px]:inline'} lang="" dir="auto">{device}</span>
        </Link>
      </Button>
    );
  }

  const option = options.find((o) => o.key === key) ?? options[0];
  const feed = option === undefined ? undefined : feedFromKey(option.key);
  const unsupported = !receiver.supported;
  const start = (): void => {
    if (option === undefined || feed === undefined) return;
    void controller.start({ key: `feed:${option.key}`, name: option.label, feed });
    setOpen(false);
  };
  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogTrigger asChild>
        <Button className={cn('min-h-11', className)} data-testid="cast-launcher" aria-label={t`Cast to a display`}>
          <Cast aria-hidden="true" />
          <span className={labelled ? undefined : 'hidden min-[1500px]:inline'}><Trans>Cast</Trans></span>
        </Button>
      </DialogTrigger>
      <DialogContent>
        <DialogHeader>
          <DialogTitle><Trans>Cast to a display</Trans></DialogTitle>
          <DialogDescription><Trans>Choose a feed, then pick one or more displays on the Cast page.</Trans></DialogDescription>
        </DialogHeader>
        <CastFeedPicker options={options} value={option?.key ?? 'bus:program'} label={t`What to cast`} onChange={(k): void => { setKey(k); }} />
        <Button asChild><Link to={key === 'bus:program' ? '/cast' : `/cast?feed=${encodeURIComponent(key)}`} onClick={(): void => { setOpen(false); }}><Trans>Open the Cast page</Trans></Link></Button>
        <div className="border-t pt-3 text-sm text-muted-foreground"><Trans>Optional: use this browser instead</Trans></div>
        {unsupported ? (
          <p role="status" className="text-sm"><Trans>Browser Cast needs Chrome or Edge. Engine Cast works in any browser.</Trans></p>
        ) : !receiver.ready ? (
          <p role="status" className="text-sm text-muted-foreground"><Trans>Loading the cast settings… If this stays, the engine has no Cast output or receiver app id configured.</Trans></p>
        ) : null}
        <div className="flex flex-wrap justify-between gap-2">
          <Button variant="outline" onClick={start} disabled={unsupported || !receiver.ready || feed === undefined}>
            <Cast aria-hidden="true" />
            <Trans>Choose a display in this browser…</Trans>
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}
