# Vision inspector and metadata search — #816

Pre-implementation review, 14 December 2026. [Inspection](inspect.png) (`209fc537`) and [search](search.png) (`15634a06`) are concepts with illustrative predictions, not screenshots of a live recorder. The two reviewers inspected the actual images independently.

| Vision reviewer | Inspector | Search |
| --- | ---: | ---: |
| Claude Sonnet 5.5 | 8.5/10 | 9/10 |
| Claude Opus 5.5 | 8.5/10 | 8.5/10 |

After two revisions: distinguish selection from focus, show stopped/error states, lock the source while watching, state the retention limit, separate capture UTC and media time, and make metadata-only deletion explicit. No outstanding design blockers. Implement native controls and verify keyboard operation, contrast, narrow layouts, localization and actual rendering separately.
