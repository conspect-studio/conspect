# Gate 1 — Android TV receiver idle screen

## Proposal

The 1920×1080 mockup in `mockup.png` shows a dark Conspect idle screen. It uses a large “Cast to this TV.” headline, the sender action in two steps, a visible Conspect identity, and a secondary sample version label. It does not claim the receiver is ready, paired, or in a named room.

The implementation replaces the hand-built black centered text view in `MainActivity` with a TV-distance hierarchy. Runtime version text remains bound to `BuildConfig.VERSION_NAME`.

## Independent decisions

| Reviewer | Model | Artifact opened | Decision |
|---|---|---|---|
| Gate 1 visual reviewer | OpenAI GPT-6.3 Astra | `mockup.png` and `mockup.svg`, polished final revision | 9/10, pass. Strong contrast and clear sender action; noted that 'this TV' may be ambiguous if several receivers appear. |
| Gate 1 independent visual reviewer | Anthropic Claude Sonnet 5.5 | `mockup.png`, `mockup.svg` source, prior polish revision | 8/10, pass. Suggested brighter wordmark and slightly larger version; both were applied. |
| Gate 1 accessibility reviewer | OpenAI GPT-6.3 Astra | `mockup.svg`, prior copy revision | 9/10; required corrected copy to name Cast action and avoid unsupported phone/browser promise. |

The required two-reviewer Gate 1 is complete: OpenAI and Anthropic reviewers each scored 8 or more. An additional accessibility decision helped refine the sender copy.
