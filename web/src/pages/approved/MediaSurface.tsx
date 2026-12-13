import { useState } from 'react';
import type { JSX, ReactNode } from 'react';
import { Link } from 'react-router-dom';
import { Trans, useLingui } from '@lingui/react/macro';

import { LibraryBrowser } from '../../components/broadcast/library';
import './media-approved.css';

export type MediaTab = 'transport' | 'capture' | 'library';

export interface MediaSurfaceProps {
  readonly tab: MediaTab;
  readonly onTabChange: (tab: MediaTab) => void;
  /** The working VT transport region. */
  readonly transport: ReactNode;
  readonly capture: ReactNode;
  readonly selector?: ReactNode;
}

/** Clip-library tab: the shared LibraryBrowser in its honest listing-unavailable state. */
export function LibraryTab(): JSX.Element {
  const { t } = useLingui();
  const [query, setQuery] = useState('');
  const [sortId, setSortId] = useState('recent');
  return (
    <div className="lib-card" data-testid="media-library-tab">
      <h2>
        <Trans>Clip library</Trans>
      </h2>
      <p className="rail-note">
        <Trans>
          Temporary state: the media-library listing, save and unload APIs are not shipped yet. Load by asset id
          from the VT transport tab still works.
        </Trans>
      </p>
      <LibraryBrowser
        assets={[]}
        listingGate={{
          supported: false,
          unavailableReason: t`No library listing endpoint exists on this control plane yet, so no clips are listed.`,
        }}
        query={query}
        onSearchChange={setQuery}
        activeFilterOptionIds={[]}
        sortOptions={[
          { id: 'recent', label: t`Most recent` },
          { id: 'name', label: t`Name` },
        ]}
        activeSortId={sortId}
        onSortChange={setSortId}
        selectionMode={false}
        selectedAssetIds={new Set<string>()}
      />
    </div>
  );
}

/** Keep a staged capture alive when the operator checks the transport. */
export function MediaSurface({ tab, onTabChange, transport, capture, selector }: MediaSurfaceProps): JSX.Element {
  const { t } = useLingui();
  const tabs: readonly [MediaTab, string][] = [
    ['transport', t`Transport`],
    ['capture', t`Windy studio`],
    ['library', t`Clip library`],
  ];
  return (
    <div data-approved-page="media" data-mt={tab}>
      <header className="vt-line vt-top">
        <h1>{tab === 'transport' ? t`VT playout` : tab === 'capture' ? t`Windy studio` : t`Clip library`}</h1>
        <nav aria-label={t`Media tasks`}>
          {tabs.map(([id, label]) => (
            <button
              key={id}
              type="button"
              aria-pressed={tab === id}
              onClick={() => {
                onTabChange(id);
              }}
            >
              {label}
            </button>
          ))}
        </nav>
      </header>
      {tab !== 'library' ? selector : null}
      {tab === 'transport' ? transport : null}
      <div hidden={tab !== 'capture'}>{capture}</div>
      {tab === 'library' ? <LibraryTab /> : null}
      <nav className="vt-graphics" data-testid="media-graphics-region" aria-label={t`Graphics workflow`}>
        <Link to="/graphics">
          <Trans>Graphics</Trans>
        </Link>
        <Link to="/graphics/library">
          <Trans>Graphics library</Trans>
        </Link>
        <Link to="/graphics/templates">
          <Trans>Templates</Trans>
        </Link>
        <Link to="/graphics/data">
          <Trans>Data</Trans>
        </Link>
      </nav>
    </div>
  );
}
