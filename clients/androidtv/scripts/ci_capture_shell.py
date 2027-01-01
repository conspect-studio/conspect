#!/usr/bin/env python3
"""Verification-only actual-device capture of the #850 shell on a CI-owned phone, tablet or TV emulator.

For a disposable GitHub-hosted runner only (it owns and kills adb and the emulator). It installs no SDK package and
accepts no licence. Nothing is rendered, edited or mocked: every screenshot is `adb screencap` of the real app after
UI automation (uiautomator hierarchy, adb input) reached and asserted the intended state in the foreground activity.

Two real APKs are used, both built from this commit: the RELEASE configuration (throwaway test signature, not the
Play build) proves the launcher shell is unlinked and carries no fixture. Phone and tablet also visit #860 ISO setup
and the empty library, then return with Back, without granting permissions or starting preview. The DEBUG APK carries the non-live
`FixtureShellActivity` (src/debug only) that presents labelled fixture states. Fixture captures prove presentation
and local state handling only. They are NOT camera or microphone sharing, NOT a live link, NOT end-to-end proof.

`<out-dir>/evidence` (screenshots, provenance.json, SHA256SUMS) exists only when every step and attestation passed.

  ci_capture_shell.py <phone|tablet|tv> <out-dir>     needs ANDROID_HOME, JAVA_HOME, HEAD_SHA and the built APKs
"""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ElementTree
import signal
import socket
import zipfile

import ci_capture as cc
import emulator_smoke as es

PROFILES = {
    "phone": {"image": "system-images;android-36;google_apis;x86_64", "device": "pixel_6", "large_text": True},
    "tablet": {"image": "system-images;android-36;google_apis_tablet;x86_64", "device": "pixel_tablet", "large_text": False},
    "tv": {"image": "system-images;android-36;android-tv;x86_64", "device": "tv_1080p", "large_text": False},
}
SHELL = es.APP_ID + "/.link.ShellActivity"
ISO_SETUP = es.APP_ID + "/.iso.ui.IsoActivity"
ISO_LIBRARY = es.APP_ID + "/.iso.library.IsoLibraryActivity"
ISO_ENTRY = "Record ISO offline"
RECORDINGS = "Recordings"
FIXTURE = es.APP_ID + "/.link.FixtureShellActivity"
FIXTURE_CLASS = b"FixtureShellActivity"
# Debug-only classes that must never reach a release APK (#1070 LiveLab: the emulator process-kill check).
DEBUG_ONLY_CLASSES = (FIXTURE_CLASS, b"LiveLabActivity", b"LiveLabInstaller", b"live/lab/", b"LiveLayoutFixture")
DEBUG_APK = es.APKS[es.APP_APK]
RELEASE_STATE = "release launcher shell: unlinked, unconfigured, no fixture"
TEST_APK = es.APKS[es.TEST_APK]
INPUT_TEST_CLASS = es.APP_ID + ".link.TvAcceptInputInstrumentedTest"
INPUT_TIMEOUT = 600
INPUT_HOLD_MS = 1000  # PressGuard.ACCEPT_HOLD_MS
TV_CHORD_MS = 150  # Android TV's OK + Back system key chord window: a Back inside it never reaches the app
# case -> (screen it must leave, [(key, action, focused control or None for any)] that must be delivered in this order)
INPUT_CASES = {
    "early": ("approval", [("DPAD_RIGHT", "down", "Reject"), ("CENTER", "down", "Accept"), ("CENTER", "up", None)]),
    "valid": ("linked", [("CENTER", "down", "Accept"), ("CENTER", "up", None)]),
    "held_before_focus": ("approval", [("CENTER", "down", "Reject"), ("DPAD_RIGHT", "down", "Reject"), ("CENTER", "up", "Accept")]),
    "focus_loss": ("approval", [("CENTER", "down", "Accept"), ("DPAD_LEFT", "down", "Accept"), ("DPAD_RIGHT", "down", "Reject"),
                                ("CENTER", "up", "Accept")]),
    "back": ("pending", [("CENTER", "down", "Accept"), ("BACK", "down", "Accept"), ("BACK", "up", None), ("CENTER", "up", None)]),
    "second_key": ("approval", [("CENTER", "down", "Accept"), ("ENTER", "down", "Accept"), ("ENTER", "up", "Accept"),
                                ("CENTER", "up", "Accept")]),
    "repeat": ("approval", [("CENTER", "down", "Accept"), ("CENTER", "down", "Accept"), ("CENTER", "up", "Accept")]),
    "cancel": ("approval", [("CENTER", "down", "Accept"), ("CENTER", "up", "Accept")]),
    "directional": (None, [("CENTER", "down", "Accept"), ("DPAD_DOWN", "down", "Accept"), ("CENTER", "up", None)]),
}
# Injection of these may not reach the app as asked, so they may stay inconclusive; they are then listed as unproven, never passed.
INPUT_MAY_BE_INCONCLUSIVE = ("repeat", "cancel", "directional")
INPUT_LIMITS = ("Injected key events on one emulator image against the debug fixture activity; not a physical remote, the release "
                "activity or a live grant. Dwell is bracketed by test-side focus and dispatch times; the exact 1 s boundary and "
                "system interruptions are not covered. OK and Back within 150 ms is an Android TV system chord and is not covered.")
DEBUG_VARIANT = "debug, fixture source set src/debug only"
# Exactly what ci_capture.sign_release records (a contract test keeps the two equal).
TEST_SIGNER = "ephemeral test-only key generated for this run; NOT the Play upload or app signing key"
STEP_DEADLINE = 60
SCROLL_STEPS = 30
HINT_GRACE_STEPS = 2
SEEK_STEPS = 8
SWIPE_MS = 700
ACCEPT_WAIT_S = 3.0  # host-side sleep before the later press commands; it is not a measurement of the app's focus dwell
FADE_DP = 28  # the app's ScrollView fading edge (setFadingEdgeLength(dp(28))): pixels inside it are partly faded
FRAME_SLACK_PX = 6
STUCK_LIMIT = 3
MIN_LIT_PIXELS = 500
FIXTURE_ROOT = es.ROOT / "app/src"

# Copy of the shell strings the checks rely on; test_ci_capture_shell.py compares them with strings.xml.
TEXT = {
    "unlinked_title": "Not linked",
    "unconfigured": "Linking is not available in this build yet.",
    "pending_title": "Link waiting for your approval",
    "pending_status": "Pending",
    "review": "Review",
    "approve_title": "Approve this link?",
    "accept": "Accept",
    "reject": "Reject",
    "default_off": "Camera and microphone stay off. You choose each one, and start it, separately.",
    "linked_title": "Linked",
    "denied": "Blocked here.",
    "clear_button": "Clear block",
    "clear_title": "Clear this block?",
    "forget_button": "Forget this link",
    "forget_title": "Forget this link?",
    "cancel": "Cancel",
    "clear_confirm": "Clear block",
    "forget_confirm": "Forget",
    "stop": "Stop",
    "start": "Start",
    "sharing": "Sharing",
    "running": "is sharing to this destination now. Press Stop to end it.",
    "start_to": "Will share to",
    "start_title": "Start sharing?",
    "start_sources": "Sharing: Microphone. Nothing else on this device is used.",
    "start_target": "To: Studio A (fixture) ID: fx-a",
    "start_sources_camera": "Sharing: Camera. Nothing else on this device is used.",
    "ready": "Every line has been shown. Accept is ready.",
    "wordmark": "Conspect",
    "simulated_tag": "(SIMULATED, no media)",
    "simulated_prefix": "SIMULATED (debug fixture):",
    "unavailable": "Not available on this device.",
    "needs_camera": "Start needs the camera chosen and available. Microphone alone is not offered yet.",
    "no_sources": "No instance has asked for a camera or microphone.",
}
# The approval body, one entry per TextView (labels are separate small upper-case TextViews; whitespace normalised).
# Phone and tablet read as one column. TV is one summary panel: identity across the top (account left, organisation
# right), then one row per instance with the instance on the left and its rights on the right, then the default-off note.
TICK = "\u2713"
MAY = "THIS DEVICE MAY"
INSTANCE_A = "Studio A (fixture) ID: fx-a"
INSTANCE_B = "Studio B (fixture) ID: fx-b"
SCREENS, CAMERA, MIC = (f"{TICK} Show screens (receive)", f"{TICK} Share camera (send), asking first",
                        f"{TICK} Share microphone (send), asking first")
APPROVAL_NOTE = TEXT["default_off"]
TITLE_ROWS = ("Approve this link?", "Read every line. Accept stays off until all of it has been shown.")
APPROVAL_COLUMN_LEFT = TITLE_ROWS + ("APPROVED BY", "ops@example.test")
APPROVAL_COLUMN_RIGHT = ("ORGANISATION", "Example Org (fixture)", MAY, SCREENS, CAMERA, MIC, MAY, SCREENS)
TV_LEFT = APPROVAL_COLUMN_LEFT + ("INSTANCE", INSTANCE_A, "INSTANCE", INSTANCE_B, APPROVAL_NOTE)
TV_RIGHT = APPROVAL_COLUMN_RIGHT
APPROVAL_SEQUENCE = TV_LEFT + TV_RIGHT  # TV reading order (left column, then right)
APPROVAL_SEQUENCE_ONE_COLUMN = APPROVAL_COLUMN_LEFT + ("ORGANISATION", "Example Org (fixture)",
    "INSTANCE", INSTANCE_A, MAY, SCREENS, CAMERA, MIC, "INSTANCE", INSTANCE_B, MAY, SCREENS, APPROVAL_NOTE)
HINT = "Accept turns on once every line above has been shown."
ADB_HOST = "127.0.0.1"
ADB_PORT = 15037  # private adb server port for this run; the default 5037 is never used or killed
CONSOLE_PORTS = (cc.PORT, cc.PORT + 1)
# Smallest-width rule the app uses (ShellActivity.formFactor): TV by UI mode, else sw >= 600dp is a tablet.
UI_MODE_TV, UI_MODE_NORMAL = 4, 1


# One honest description for the approval capture; `coverage_proof` in provenance carries the same limit.
APPROVAL_CAPTION = ("fixture approval: UI-automation text dump showed the expected rows in sequence, then enabled "
                    "Reject/Accept with unchanged reported bounds (bounds may be clipped); limited proof, not a "
                    "certification that every row was fully visible, font scale {scale}")


RIGHTS_SHOT = "rights-frame"
OPTIONAL_SHOT = "approval-intermediate"  # exists only when the body needed scrolling and Accept was still off


def release_states(form: str) -> dict[str, tuple[str, str]]:
    states = {f"{form}-release-unlinked.png": (SHELL, RELEASE_STATE)}
    if form in ("phone", "tablet"):
        states.update({
            f"{form}-release-iso-setup.png": (ISO_SETUP, "release: Record ISO offline opens Camera setup before camera access"),
            f"{form}-release-iso-empty-library.png": (ISO_LIBRARY, "release: Recordings shows No recordings yet"),
            f"{form}-release-iso-back-setup.png": (ISO_SETUP, "release: Back from Recordings returns to Camera setup"),
            f"{form}-release-iso-back-unlinked.png": (SHELL, "release: Back from Camera returns to the unlinked shell"),
        })
    return states


def expected_shots(form: str, with_optional: bool = False) -> list[str]:
    def approval(tag: str) -> list[str]:
        mid = [f"{tag}-{OPTIONAL_SHOT}"] if with_optional else []
        if with_optional and (tag == "200" or (tag == "100" and form == "tv")):
            mid = [f"{tag}-{RIGHTS_SHOT}", *mid]
        focus = [f"{tag}-focus-reject", f"{tag}-focus-accept"] if form == "tv" else []
        return [f"{tag}-pending-card", f"{tag}-approval-initial", *mid, f"{tag}-approval-final", *focus,
                f"{tag}-after-back-pending", f"{tag}-reopened-unread"]

    names = approval("100")
    if PROFILES[form]["large_text"]:
        names += approval("200")
    if form == "tv":
        names += ["receive-approval-initial", *([f"receive-{OPTIONAL_SHOT}"] if with_optional else []), "receive-approval-final",
                  "receive-focus-reject", "receive-focus-accept", "receive-after-back-pending",
                  "receive-linked-top", "receive-linked-no-sources"]
    if form == "tv":
        names += ["accept-approval-initial", *([f"accept-{OPTIONAL_SHOT}"] if with_optional else []), "accept-approval-final",
                  "accept-focus-reject", "accept-focus-accept", "accept-after-right-center", "accept-after-longpress-center",
                  "accept-after-center"]
    names += ["unavailable", "camera-only", "will-share-to", "start-confirm", "start-cancelled",
              "linked-top", "denied", "denied-start-blocked", "clear-block-confirm", "clear-block-cancelled", "clear-block-cleared",
              "forget-confirm", "forget-cancelled", "forget-forgotten", "fixture-sharing-state"]
    return list(release_states(form)) + [f"{form}-{n}.png" for n in names]


NOT_CLAIMED = [
    "Fixture states are non-live presentation: not a live link, not web#580 grant API, not engine inventory.",
    "The fixture-sharing-state capture is a presentation-only fixture: no camera or microphone was opened or streamed, and it is never labelled as real sharing.",
    "Not end-to-end proof of the approved screen route or a locally enabled source (gate 2 stays open).",
    "The release APK carries a throwaway test signature; it is not the Play-signed or Play-delivered build.",
    "On TV approval focus is shown on Review, then Reject (D-pad Down), then Accept (D-pad Right); OK/Enter is never sent. "
    "Confirmation dialogs are opened by injected taps on every form, so reaching a dialog's button by remote is not shown. On TV "
    "they are answered by D-pad Right and OK; on phone and tablet by taps. A Start is only ever cancelled.",
    "Instance A's rows may be proven across several overlapping frames, tied to that instance by stacked-row adjacency and a "
    "consistent scroll shift in the text dump; no single frame is claimed to show the whole group.",
    "A row is shown unclipped when its reported bounds lie inside the scroller inset by the 28dp fading edge; UIAutomator bounds "
    "are clipped to the visible part, so this is a bounds proof for those rows only, not a pixel measurement of the image.",
    "Stop to Stopped to fresh setup, and offline Forget, need the live runtime and are not captured.",
    "OK/Enter is sent to Accept only in the TV debug fixture's own tv-accept flow, by key commands and never by a tap; a resulting "
    "Linked state is only the fixture's local state, with no grant, network, media or sensor behind it.",
    "The TV Accept commands record command order and the screen observed afterwards, nothing more. They do not show the app's "
    "key callbacks, its focus dwell, whether a repeat was generated, or that the RIGHT CENTER or --longpress CENTER presses were "
    "delivered to Accept, so they prove no guard behaviour. On TV, accept_input_instrumentation records separately what injected "
    "events showed, and only for the cases it lists as passed.",
    "The fixture-sharing-state capture is a presented fixture state only: no camera or microphone was opened, the app "
    "requests neither permission, and it is not camera streaming or sharing.",
    "Rights coverage is limited proof: uiautomator reports clipped bounds, so full exposure of every rights row is not measured.",
    "Dark dialog styling and system-bar appearance are judged from the images; only observable bars are recorded.",
    "On TV the shell is started by explicit component; the real Leanback launcher stays MainActivity and is covered by the TV idle capture.",
]


def log(message: str) -> None:
    print(f"[shell-capture] {message}", flush=True)


# ------------------------------------------------------------------ pure checks
def ui_nodes(hierarchy: str) -> list[dict]:
    """Nodes of a uiautomator dump drawn by this app (any other package is ignored), or [] if it is not XML."""
    try:
        root = ElementTree.fromstring(hierarchy)
    except ElementTree.ParseError:
        return []
    out = []
    for node in root.iter("node"):
        if node.get("package") != es.APP_ID:
            continue
        box = re.fullmatch(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]", node.get("bounds", ""))
        if not box:
            continue
        left, top, right, bottom = map(int, box.groups())
        out.append({"text": re.sub(r"[ \u00a0]+", " ", node.get("text", "")), "class": node.get("class", ""),
                    "id": node.get("resource-id", ""), "focused": node.get("focused") == "true",
                    "scrollable": node.get("scrollable") == "true",
                    "enabled": node.get("enabled") == "true", "box": (left, top, right, bottom)})
    return out


def has_text(nodes: list[dict], wanted: str) -> bool:
    return any(wanted.casefold() in n["text"].casefold() for n in nodes)


def is_linked(nodes: list[dict]) -> bool:
    """The exact "Linked" title; a substring would also match "Not linked"."""
    return any(n["text"] == TEXT["linked_title"] for n in nodes)


def button(nodes: list[dict], label: str) -> dict | None:
    return next((n for n in nodes if n["text"].casefold() == label.casefold() and n["class"].endswith("Button")), None)


def focus_label(nodes: list[dict]) -> str:
    """What holds D-pad focus in the dump: a button's own label, "review-panel" for the focused scroller, else "none"."""
    for n in nodes:
        if n["focused"] and n["class"].endswith("Button"):
            return norm(n["text"])
    return "review-panel" if any(n["focused"] and n["class"].endswith("ScrollView") for n in nodes) else "none"


def instance_rows_aligned(nodes: list[dict]) -> bool:
    """TV: each INSTANCE label shares its row (same top) with the THIS DEVICE MAY label of its own rights. Vacuous if none visible."""
    inst = sorted(n["box"][1] for n in nodes if norm(n["text"]) == "INSTANCE")
    may = sorted(n["box"][1] for n in nodes if norm(n["text"]) == MAY)
    return len(inst) == len(may) and all(abs(a - b) <= 6 for a, b in zip(inst, may))


def scroll_area(nodes: list[dict], width: int, height: int) -> tuple[int, int, int, int]:
    """Bounds of the app's largest scrollable ScrollView (the body), clamped to the screen; the whole screen if none.

    Swipes are made inside it, so they never start on a pinned footer, a system bar or a gesture edge.
    """
    areas = [n["box"] for n in nodes if n["scrollable"] and n["class"].endswith("ScrollView")]
    if not areas:
        return 0, 0, width, height
    left, top, right, bottom = max(areas, key=lambda b: (b[2] - b[0]) * (b[3] - b[1]))
    return max(left, 0), max(top, 0), min(right, width), min(bottom, height)


def swipe_points(area: tuple[int, int, int, int], up: bool = True) -> tuple[int, int, int, int]:
    """(x, y1, x, y2) well inside `area`: from 75% to 35% of its height to scroll down the page (up=True), reversed otherwise.

    Covering 40% of the viewport keeps consecutive screens overlapping, so no row can be skipped between two dumps.
    """
    left, top, right, bottom = area
    x, span = (left + right) // 2, bottom - top
    far, near = top + span * 75 // 100, top + span * 35 // 100
    return (x, far, x, near) if up else (x, near, x, far)


def first_last(nodes: list[dict]) -> tuple[int, int]:
    """Top of the first and bottom of the last non-button text row: a number that moves when the body scrolls."""
    rows = [n for n in nodes if n["class"].endswith("TextView") and not n["class"].endswith("Button") and norm(n["text"])]
    return (min(n["box"][1] for n in rows), max(n["box"][3] for n in rows)) if rows else (0, 0)


def fully_inside(node: dict, area: tuple[int, int, int, int], margin: int) -> bool:
    """True when the node's reported bounds lie inside the scroller's own bounds, inset by `margin` top and bottom.

    A row cut by the scroller reports bounds that touch its edge, and rows within the fading edge are drawn partly faded.
    Strictly inside the area inset by the fade length proves neither happened: the row is neither clipped nor faded.
    """
    left, top, right, bottom = node["box"]
    a_left, a_top, a_right, a_bottom = area
    return (top >= a_top + margin and bottom <= a_bottom - margin and left >= a_left and right <= a_right
            and bottom - top > 0)


ADJACENT_PX = 12  # rows of one instance are stacked directly: the next row starts where the previous one ends
TV_RIGHTS_KEYS = ("label", "id", "may", "screens", "camera", "mic")
ANCHOR_SKIP = ("approve_title", "wordmark", "ready", "accept", "reject")


# Texts that occur once per instance: when only one copy is in view it can look unique, so they never anchor a scroll shift.
REPEATING_ROWS = ("INSTANCE", MAY, SCREENS)


class ScrollTracker:
    """Places every dump's body rows in document coordinates, so rows can be tied to one instance across frames.

    Only wholly visible rows are kept as rows (a cut row reports clipped bounds). Each new dump must share at least one anchor
    with what was already placed: an unclipped top or bottom edge of a text that occurs once. All anchors must give the same
    shift, and scrolling only moves down. Anything else is a loss of continuity and fails.
    """

    def __init__(self) -> None:
        self.rows: list[dict] = []  # whole rows: {"text", "left", "top", "bottom"} in document coordinates
        self.edges: dict[str, dict] = {}  # unique texts: their known "top"/"bottom" document edges, for anchoring
        self.offset = 0

    @staticmethod
    def body(nodes: list[dict], area: tuple[int, int, int, int]) -> list[dict]:
        """Text rows of the scrolled body (pinned header/footer copy excluded), whole or cut by the scroller."""
        skip = {HINT} | {TEXT[k] for k in ANCHOR_SKIP}
        return [n for n in nodes if n["class"].endswith("TextView") and not n["class"].endswith("Button")
                and norm(n["text"]) and norm(n["text"]) not in skip and n["box"][3] > area[1] and n["box"][1] < area[3]]

    @classmethod
    def whole(cls, nodes: list[dict], area: tuple[int, int, int, int]) -> list[dict]:
        return [n for n in cls.body(nodes, area) if n["box"][1] > area[1] and n["box"][3] < area[3]]

    def observe(self, nodes: list[dict], area: tuple[int, int, int, int]) -> int:
        seen = self.body(nodes, area)
        texts = [norm(n["text"]) for n in seen]
        repeating = {norm(t) for t in REPEATING_ROWS}
        # A cut row's edge on the scroller boundary is the boundary's position, not its own: only interior edges count.
        unique = [(norm(n["text"]), {k: y for k, y in (("top", n["box"][1]), ("bottom", n["box"][3])) if area[1] < y < area[3]})
                  for n in seen if norm(n["text"]) not in repeating and texts.count(norm(n["text"])) == 1]
        if self.edges:
            shifts = [self.edges[text][k] - y for text, edges in unique for k, y in edges.items()
                      if k in self.edges.get(text, {})]
            if not shifts or max(shifts) - min(shifts) > FRAME_SLACK_PX or shifts[0] < self.offset - FRAME_SLACK_PX:
                raise cc.fail(f"scroll continuity lost between dumps: {len(shifts)} anchors, shifts {sorted(set(shifts))}")
            self.offset = shifts[0]
        for text, edges in unique:
            for k, y in edges.items():
                self.edges.setdefault(text, {}).setdefault(k, y + self.offset)
        for n in self.whole(nodes, area):
            row = {"text": norm(n["text"]), "left": n["box"][0], "top": n["box"][1] + self.offset,
                   "bottom": n["box"][3] + self.offset}
            if not any(r["text"] == row["text"] and abs(r["top"] - row["top"]) <= FRAME_SLACK_PX for r in self.rows):
                self.rows.append(row)
        return self.offset

    def instance_a(self) -> dict[str, dict]:
        """Instance A's rows identified by adjacency: label directly above its ID; "may" beside the label; screens, camera and
        microphone stacked directly under "may". Only rows that can be identified this way are returned."""
        def named(text: str) -> list[dict]:
            return sorted((r for r in self.rows if r["text"] == norm(text)), key=lambda r: r["top"])

        def under(upper: dict, text: str) -> dict | None:
            return next((r for r in named(text) if abs(r["top"] - upper["bottom"]) <= ADJACENT_PX
                         and abs(r["left"] - upper["left"]) <= FRAME_SLACK_PX), None)

        ids = named(INSTANCE_A)
        if len(ids) != 1:
            return {}
        found = {"id": ids[0]}
        label = next((r for r in named("INSTANCE") if abs(r["bottom"] - ids[0]["top"]) <= ADJACENT_PX
                      and abs(r["left"] - ids[0]["left"]) <= FRAME_SLACK_PX), None)
        if label is None:
            return found
        found["label"] = label
        may = next((r for r in named(MAY) if abs(r["top"] - label["top"]) <= FRAME_SLACK_PX), None)
        upper = may
        for key, text in (("may", MAY), ("screens", SCREENS), ("camera", CAMERA), ("mic", MIC)):
            row = may if key == "may" else under(upper, text) if upper else None
            if row is None:
                break
            found[key] = upper = row
        return found


def rights_wanted(tv: bool) -> tuple[str, ...]:
    return TV_RIGHTS_KEYS if tv else ("mic",)


def rights_visible(nodes: list[dict], tv: bool, tracker: ScrollTracker, area: tuple[int, int, int, int],
                   margin: int) -> dict[str, tuple[int, int, int, int]]:
    """Which wanted rows this dump shows wholly inside the scroller inset by the fade (screen bounds by key).

    The tracker must already have observed this dump. Phone: the only microphone right on the screen.
    """
    if not tv:
        mic = [n for n in nodes if norm(n["text"]) == norm(MIC)]
        return {"mic": mic[0]["box"]} if len(mic) == 1 and fully_inside(mic[0], area, margin) else {}
    out = {}
    for key, row in tracker.instance_a().items():
        for n in nodes:
            if (norm(n["text"]) == row["text"] and abs(n["box"][1] + tracker.offset - row["top"]) <= FRAME_SLACK_PX
                    and abs(n["box"][0] - row["left"]) <= FRAME_SLACK_PX and fully_inside(n, area, margin)
                    and n["box"][3] - n["box"][1] >= row["bottom"] - row["top"] - FRAME_SLACK_PX):
                out[key] = n["box"]
    return out


def view_key(nodes: list[dict], width: int, height: int) -> tuple:
    """Where the body is scrolled to: every body row with its bounds. Pinned header and footer rows never move, so they are
    excluded; counting them made every TV position look the same."""
    return tuple(sorted((norm(n["text"]), tuple(n["box"])) for n in ScrollTracker.body(nodes, scroll_area(nodes, width, height))))


def center(node: dict) -> tuple[int, int]:
    left, top, right, bottom = node["box"]
    return (left + right) // 2, (top + bottom) // 2


def on_screen(node: dict, width: int, height: int) -> bool:
    left, top, right, bottom = node["box"]
    return 0 <= left < right <= width and 0 <= top < bottom <= height


def norm(text: str) -> str:
    return re.sub(r"\s+", " ", text.replace("\u00a0", " ")).strip()


# Receive-only fixture (TV): two instances with the screen right only, so no sensor row, control or Start may exist.
RECEIVE_A, RECEIVE_B = "Receive A (fixture) ID: fx-r1", "Receive B (fixture) ID: fx-r2"
RECEIVE_TV = (("Read every line. Accept stays off until all of it has been shown.", "APPROVED BY", "ops@example.test",
               "INSTANCE", RECEIVE_A, "INSTANCE", RECEIVE_B, APPROVAL_NOTE),
              ("ORGANISATION", "Example Org (fixture)", MAY, SCREENS, MAY, SCREENS))


def body_columns(nodes: list[dict], split_x: int | None) -> list[list[str]]:
    """Non-button TextView texts per column, top to bottom. `split_x` (TV) puts nodes starting right of it in column 2.

    The pinned Accept hint / ready label (asserted separately) and the brand wordmark are dropped. With `split_x` (TV)
    the approval title is dropped too: it sits in a fixed header above the scroller, not among the scrolled rows.
    """
    columns: list[list[dict]] = [[], []]
    skip = {HINT, TEXT["ready"], TEXT["wordmark"]} | ({TEXT["approve_title"]} if split_x is not None else set())
    for n in nodes:
        if n["class"].endswith("TextView") and not n["class"].endswith("Button") and norm(n["text"]) and norm(n["text"]) not in skip:
            columns[1 if split_x is not None and n["box"][0] >= split_x else 0].append(n)
    return [[norm(n["text"]) for n in sorted(col, key=lambda n: n["box"][1])] for col in columns]


def body_texts(nodes: list[dict]) -> list[str]:
    return body_columns(nodes, None)[0]


def expected_columns(tv: bool) -> list[list[str]]:
    """Expected rows per scrolling column. TV: identity then the default-off note on the left, instances and rights on
    the right (the note is the last child of the left list). One column elsewhere."""
    if tv:  # the title is in the fixed header, asserted separately
        return [[norm(t) for t in column if t != TEXT["approve_title"]] for column in (TV_LEFT, TV_RIGHT)]
    return [[norm(t) for t in APPROVAL_SEQUENCE_ONE_COLUMN]]


class RowCoverage:
    """Which expected rows were each independently observed, from windows of visible rows.

    Every dump's visible rows of a column must be exactly a contiguous window of that column's expected list, so an
    unknown, reordered or regrouped row fails at once. A window that fits at several places (a right repeated for two
    instances) is credited at the place that adds the fewest new rows, never earlier than the last credited window when
    possible, so ambiguity cannot invent coverage. Rows scrolled out of view are simply not credited: no gap is guessed.
    Coverage is of the text dump only (bounds may be clipped).
    """

    def __init__(self, tv: bool, expected: tuple | None = None) -> None:
        self.expected = [[norm(t) for t in c] for c in expected] if expected else expected_columns(tv)
        self.covered: list[set[int]] = [set() for _ in self.expected]
        self.start = [0] * len(self.expected)

    def observe(self, columns: list[list[str]]) -> None:
        for c, view in enumerate(columns[:len(self.expected)]):
            if not view:
                continue
            want, n = self.expected[c], len(view)
            fits = [i for i in range(len(want) - n + 1) if want[i:i + n] == view]
            if not fits:
                raise cc.fail(f"approval column {c} shows rows that are not a window of the expected rows: {view}")
            later = [i for i in fits if i >= self.start[c]] or fits
            # An ambiguous window (a repeated label or right) credits only the rows common to every place it could be.
            common = set.intersection(*(set(range(i, i + n)) for i in later))
            self.covered[c] |= common
            if len(later) == 1:
                self.start[c] = later[0]

    def summary(self) -> dict:
        """Indices only (no text): which expected rows of each column were credited out of how many."""
        return {f"col{c}": {"covered": sorted(self.covered[c]), "of": len(self.expected[c])} for c in range(len(self.expected))}

    def problem(self) -> str:
        missing = [self.expected[c][i] for c in range(len(self.expected)) for i in range(len(self.expected[c]))
                   if i not in self.covered[c]]
        return f"expected rows not yet observed: {missing}" if missing else ""

    def observed(self) -> list[str]:
        return [self.expected[c][i] for c in range(len(self.expected)) for i in sorted(self.covered[c])]


UI_MODE_TOKENS = {"television": 4, "desk": 2, "car": 3, "appliance": 5, "watch": 6, "vrheadset": 7}


def parse_ui_mode(am_config: str) -> dict:
    """UI mode type and smallest width dp from `am get-config`, a hyphen-qualified string such as
    `en-rUS-ldltr-sw540dp-w960dp-h540dp-large-land-television-notnight-...`. A normal mode names no qualifier."""
    tokens = re.split(r"[-\s]+", am_config.strip())
    widths = [int(t[2:-2]) for t in tokens if re.fullmatch(r"sw\d+dp", t)]
    if len(widths) != 1:
        raise cc.fail("could not read exactly one smallest width from the device configuration")
    kinds = [code for token, code in UI_MODE_TOKENS.items() if token in tokens]
    if len(kinds) > 1:
        raise cc.fail(f"device configuration names several UI modes: {kinds}")
    return {"ui_mode_type": kinds[0] if kinds else UI_MODE_NORMAL, "smallest_width_dp": widths[0],
            "config": am_config.strip()[-300:]}


def form_matches(form: str, observed: dict) -> bool:
    kind, width = observed["ui_mode_type"], observed["smallest_width_dp"]
    if form == "tv":
        return kind == UI_MODE_TV
    return kind != UI_MODE_TV and (width >= 600) == (form == "tablet")


def port_free(port: int) -> bool:
    for host, family in (("127.0.0.1", socket.AF_INET), ("::1", socket.AF_INET6)):
        with socket.socket(family) as sock:
            sock.settimeout(1)
            try:
                if sock.connect_ex((host, port)) == 0:
                    return False
            except OSError:
                pass
    return True


MIN_APP_TARGET = 36


def apk_target(badging: str) -> int:
    """Read the packaged app's target, not the compile SDK or AVD image API."""
    packages = [line for line in badging.splitlines() if line.startswith("package:")]
    targets = [line for line in badging.splitlines() if line.startswith("targetSdkVersion:")]
    match = re.fullmatch(r"targetSdkVersion:'([1-9][0-9]{0,2})'", targets[0]) if len(targets) == 1 else None
    if len(packages) != 1 or not packages[0].startswith(f"package: name='{es.APP_ID}' ") or not match:
        raise cc.fail("expected one numeric target SDK for the Conspect APK")
    return int(match.group(1))


def release_is_fixture_free(apk: pathlib.Path) -> None:
    """The release APK must hold no fixture class in any dex and no fixture activity in its manifest."""
    with zipfile.ZipFile(apk) as archive:
        for name in archive.namelist():
            if name.endswith(".dex") or name == "AndroidManifest.xml":
                data = archive.read(name)
                for marker in DEBUG_ONLY_CLASSES:
                    if marker in data:
                        raise cc.fail(f"release APK contains a debug-only class {marker.decode()} ({name})")


def fixture_only_in_debug(source_root: pathlib.Path) -> None:
    """Fixture sources live only under a src/debug source set."""
    for path in source_root.rglob("*"):
        if path.is_file() and "Fixture" in path.name and path.suffix in (".kt", ".java"):
            if path.relative_to(source_root).parts[0] not in ("debug", "test"):
                raise cc.fail(f"fixture source outside debug/test: {path}")


# ------------------------------------------------------------------ device driving
class OwnedDevice(cc.Device):
    """cc.Device that always talks to the private adb server by numeric address and port."""

    def raw(self, *args: str, timeout: int = 60) -> subprocess.CompletedProcess:
        try:
            return subprocess.run([str(self.adb), "-H", ADB_HOST, "-P", str(ADB_PORT), "-s", cc.SERIAL, *args],
                                  capture_output=True, timeout=timeout, check=False, env=owned_env())
        except subprocess.TimeoutExpired as exc:
            raise cc.fail(f"adb {' '.join(args[:3])} exceeded {timeout}s") from exc


# ADBHOST does not start with ADB_, so it is named explicitly.
INHERITED_ROUTE_PREFIXES = ("ADB_", "ADBHOST", "ANDROID_ADB", "ANDROID_SERIAL")


def owned_env() -> dict[str, str]:
    """Environment without any inherited ADB route, pinned to the private server."""
    env = {k: v for k, v in os.environ.items() if not k.startswith(INHERITED_ROUTE_PREFIXES)}
    return env | {"ANDROID_ADB_SERVER_PORT": str(ADB_PORT), "ANDROID_ADB_SERVER_ADDRESS": ADB_HOST}


def listening(port: int) -> bool:
    with socket.socket(socket.AF_INET) as sock:
        sock.settimeout(1)
        return sock.connect_ex((ADB_HOST, port)) == 0


def server_command(adb: pathlib.Path) -> list[str]:
    """The AOSP foreground-server form, as proven in #830: `adb -L tcp:localhost:<port> nodaemon server`.

    The listener is the name `localhost` (not a numeric bind and not `server nodaemon`); clients and the emulator
    then reach it by numeric 127.0.0.1 and the same port.
    """
    return [str(adb), "-L", f"tcp:localhost:{ADB_PORT}", "nodaemon", "server"]


def start_adb_server(adb: pathlib.Path, log_path: pathlib.Path) -> subprocess.Popen:
    """Foreground adb server in its own session, listening on tcp:localhost:ADB_PORT; we hold its process handle."""
    handle = log_path.open("wb")
    server = subprocess.Popen(server_command(adb),
                              stdout=handle, stderr=subprocess.STDOUT, start_new_session=True, env=owned_env())
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if server.poll() is not None:
            raise cc.fail(f"owned adb server exited {server.returncode}")
        if listening(ADB_PORT):
            return server
        time.sleep(0.5)
    terminate_owned(server)
    raise cc.fail("owned adb server never listened")


def terminate_owned(process: subprocess.Popen | None) -> None:
    """SIGTERM then SIGKILL the process group of a process this run started and still holds (never reaped, so no pid reuse)."""
    if process is None or process.poll() is not None:
        return
    for sig, wait in ((signal.SIGTERM, 20), (signal.SIGKILL, 20)):
        try:
            os.killpg(process.pid, sig)
        except ProcessLookupError:
            return
        try:
            process.wait(timeout=wait)
            return
        except subprocess.TimeoutExpired:
            continue


class Driver:
    def __init__(self, device: cc.Device, out: pathlib.Path, form: str) -> None:
        self.device, self.out, self.form, self.shots = device, out, form, []
        self.seen: set[str] = set()
        self.last_nodes: list[dict] = []
        self.last_swipe: tuple[int, int, int] | None = None

    def foreground(self, component: str) -> None:
        now = self.device.foreground()
        if now != component:
            raise cc.fail(f"foreground is {now!r}, expected {component}")

    def dump(self) -> list[dict]:
        self.device.shell("rm", "-f", "/sdcard/ui.xml")
        self.device.shell("uiautomator", "dump", "/sdcard/ui.xml")
        self.last_nodes = ui_nodes(self.device.shell("cat", "/sdcard/ui.xml"))
        return self.last_nodes

    def wait(self, component: str, ok, why: str) -> list[dict]:
        """Poll until the app is the foreground component and `ok(nodes)`; a failed call is retried within the deadline."""
        deadline, last = time.monotonic() + STEP_DEADLINE, "never checked"
        while time.monotonic() < deadline:
            time.sleep(2)
            try:
                self.foreground(component)
                nodes = self.dump()
                self.last_nodes = nodes
                if nodes and ok(nodes):
                    return nodes
                last = "state not reached"
            except es.Fail as exc:
                last = str(exc)
        raise cc.fail(f"{why}: {last}; last dump {self.metrics(self.last_nodes)}")

    def tap(self, node: dict) -> None:
        x, y = center(node)
        self.device.shell("input", "tap", str(x), str(y))

    def margin(self) -> int:
        """Pixels of the fading edge plus slack, from the device density; 6% of the height if the density is unreadable."""
        out = self.device.shell("wm", "density")
        found = re.findall(r"(?:Override|Physical) density:\s*(\d+)", out) if isinstance(out, str) else []
        if found:
            return -(-FADE_DP * int(found[-1]) // 160) + FRAME_SLACK_PX
        return self.size()[1] * 6 // 100

    def swipe(self, up: bool, width: int, height: int) -> None:
        """One slow touch swipe inside the body's own scrollable bounds (slow, so it does not fling past rows)."""
        x1, y1, x2, y2 = swipe_points(scroll_area(self.last_nodes, width, height), up)
        self.last_swipe = (x1, y1, y2)
        self.device.shell("input", "swipe", str(x1), str(y1), str(x2), str(y2), str(SWIPE_MS))

    def swipe_up(self, width: int, height: int) -> None:
        self.swipe(True, width, height)

    def swipe_down(self, width: int, height: int) -> None:
        self.swipe(False, width, height)

    def seek(self, component: str, ok, why: str) -> list[dict]:
        """Bounded, supported scrolling (touch swipes) to bring a state's evidence into the dump, then return its nodes.

        A uiautomator dump omits rows scrolled out of view, so a state judged by text further down (a phone's blocked
        notice, a source's off default) is first looked for where it is, then down the page, then back up. Every assertion
        stays; only where the screen is scrolled to changes. Never used for approval reading, which accumulates rows.
        """
        width, height = self.size()
        self.wait(component, lambda n: bool(n), why)
        for direction in (self.swipe_up, self.swipe_down):
            for _ in range(SEEK_STEPS + 1):
                self.foreground(component)
                nodes = self.dump()
                if ok(nodes):
                    return nodes
                direction(width, height)
                time.sleep(1)
        raise cc.fail(f"{why}: state not reached by scrolling either way; last dump: {self.metrics(nodes)}")

    def progress(self, nodes: list[dict], rows: "RowCoverage", width: int, height: int, steps: int) -> str:
        """Sanitized stuck-scroll evidence: geometry, swipe, coverage indices and metrics; never row text."""
        return json.dumps({"step": steps, "scroll_area": scroll_area(nodes, width, height), "last_swipe": self.last_swipe,
                           "first_last_px": first_last(nodes), "coverage": rows.summary(),
                           "scrollables": [list(n["box"]) for n in nodes if n["scrollable"]],
                           "metrics": json.loads(self.metrics(nodes))}, sort_keys=True)

    @staticmethod
    def metrics(nodes: list[dict]) -> str:
        """Safe diagnostics only: counts, resource ids of this app, button labels from the fixed UI vocabulary, viewport span.

        Free text from the screen is never printed; only labels that equal known copy are named, so nothing arbitrary leaks.
        """
        vocabulary = {norm(v).casefold(): k for k, v in TEXT.items()}
        known = sorted({vocabulary[norm(n["text"]).casefold()] for n in nodes if norm(n["text"]).casefold() in vocabulary})
        tops = [n["box"][1] for n in nodes] or [0]
        bottoms = [n["box"][3] for n in nodes] or [0]
        return json.dumps({"nodes": len(nodes), "textviews": sum(n["class"].endswith("TextView") for n in nodes),
                           "buttons": [vocabulary.get(norm(n["text"]).casefold(), "other") for n in nodes if n["class"].endswith("Button")],
                           "known_text_keys": known, "focus": focus_label(nodes), "span_px": [min(tops), max(bottoms)],
                           "partial_text_hits": {k: any(v.casefold() in n["text"].casefold() for n in nodes)
                                                 for k, v in TEXT.items() if k in ("denied", "linked_title", "forget_button", "clear_button")},
                           "ids": sorted({n["id"].split("/")[-1] for n in nodes if n["id"]})[:20]}, sort_keys=True)

    def size(self) -> tuple[int, int]:
        width, height, _ = cc.png_stats(cc.screencap(self.device))
        return width, height

    def reveal(self, component: str, label: str) -> dict:
        """Scroll (bounded, down the page then back up) until the labelled button is on screen and return its node."""
        width, height = self.size()
        for direction in (self.swipe_up, self.swipe_down):
            for _ in range(SEEK_STEPS + 1):
                self.foreground(component)
                node = button(self.dump(), label)
                if node and on_screen(node, width, height):
                    return node
                direction(width, height)
                time.sleep(1)
        raise cc.fail(f"{label} button never became reachable")

    def shot(self, name: str, component: str, state: str, ok, extra: dict | None = None,
             ignore_enabled: bool = False, seek: bool = False) -> list[dict]:
        """Wait for the intended state, screencap once, then require the same state and foreground afterwards."""
        nodes = self.seek(component, ok, name) if seek else self.wait(component, ok, name)
        data = cc.screencap(self.device)
        width, height, lit = cc.png_stats(data)
        self.foreground(component)
        after = self.dump()
        if not ok(after) or lit < MIN_LIT_PIXELS:
            raise cc.fail(f"{name}: state changed during capture or nothing drew ({lit} lit pixels)")
        controls = (TEXT["accept"], TEXT["reject"])
        if self.form != "tv" and component in (SHELL, ISO_SETUP):
            controls += (ISO_ENTRY, RECORDINGS)
        boxes = lambda ns: [(label, b["box"], b["enabled"] or ignore_enabled) for label in controls
                            if (b := button(ns, label))]
        if boxes(nodes) != boxes(after):
            raise cc.fail(f"{name}: control bounds or enabled state changed across the screenshot")
        (self.out / f"{name}.png").write_bytes(data)
        log(f"captured {name}.png {width}x{height}")
        self.shots.append({"file": f"{name}.png", "state": state, "foreground": component, "width": width,
                           "bars": self.bars(after, height),
                           "height": height, "lit_pixels": lit, "sha256": hashlib.sha256(data).hexdigest()} | (extra or {}))
        return nodes

    def bars(self, nodes: list[dict], height: int) -> dict:
        """What is observable about the system bars: where the app's own content starts and ends. Not a bar measurement."""
        content = [n for n in nodes if n["class"].endswith(("TextView", "Button"))] or nodes  # not the full-screen containers
        top = min(n["box"][1] for n in content)
        bottom = max(n["box"][3] for n in content)
        if top <= 0 and self.form != "tv":
            raise cc.fail("app content starts at the very top: it sits under the status bar or cutout")
        return {"first_content_top_px": top, "last_content_bottom_px": bottom, "screen_height_px": height,
                "note": "content offset from the screen edges by the app's insets; bar drawing itself is judged from the image"}

    def tap_id(self, nodes: list[dict], resource_id: str) -> None:
        node = next((n for n in nodes if n["id"] == resource_id and n["enabled"]), None)
        if node is None:
            raise cc.fail(f"no enabled {resource_id} to tap")
        self.tap(node)

    def launch(self, component: str, scenario: str | None = None) -> None:
        self.device.shell("am", "force-stop", es.APP_ID)
        args = ["-n", component]
        if scenario:
            args += ["--es", "scenario", scenario]
        self.device.start(*args)

    def back(self) -> None:
        self.device.shell("input", "keyevent", "KEYCODE_BACK")

    def rights_failure(self, tag: str, tv: bool, proven: dict, tracker: "ScrollTracker", margin: int, width: int,
                       height: int) -> str:
        """Sanitized geometry for a row never shown whole: heights and document positions by key, never screen text."""
        area = scroll_area(self.last_nodes, width, height)
        found = tracker.instance_a() if tv else {}
        return (f"{tag}: rows never shown wholly inside the scroller: {sorted(set(rights_wanted(tv)) - set(proven))}; "
                + json.dumps({"usable_px": area[3] - area[1] - 2 * margin, "margin_px": margin, "scroll_area": list(area),
                              "offset_px": tracker.offset,
                              "rows_doc_top_height": {k: [r["top"], r["bottom"] - r["top"]] for k, r in found.items()}},
                             sort_keys=True))

    def read_approval(self, component: str, tag: str, scale: str, expected: tuple | None = None,
                      may_fit_one_screen: bool = False, rights_frame: bool = False) -> list[dict]:
        """Capture the initial, (when scrolling leaves Accept off) one intermediate, and the final approval state.

        The title must be on the first screenful; Accept must not be enabled before the expected rows were observed
        (per column: TV has two); the final controls must be enabled, on screen, and unmoved across two dumps. On TV the
        body is read with D-pad Down. Accept is never pressed. This is limited proof: uiautomator bounds may be clipped.
        """
        tv = self.form == "tv"
        width, height = self.size()
        split = width * 2 // 5 if tv else None  # TV right column starts near mid-screen; left content near the margin
        state = f"fixture approval, font scale {scale}, "
        def initial_ok(n: list[dict]) -> bool:
            accept_now, reject_now = button(n, TEXT["accept"]), button(n, TEXT["reject"])
            if TEXT["approve_title"] not in body_texts(n) or accept_now is None or reject_now is None:
                return False  # title and the pinned actions are on the first screen on every form
            if accept_now["enabled"]:
                # Only a body that fits one screen may open ready: then this very dump must show every expected row.
                seen = RowCoverage(tv, expected)
                seen.observe(body_columns(n, split))
                if not may_fit_one_screen or seen.problem():
                    return False
            return not tv or focus_label(n) == "review-panel"

        first = self.shot(f"{tag}-approval-initial", component,
                          state + "first screenful: title and pinned Reject/Accept shown"
                          + (", Review panel holds the initial focus" if tv else ""),
                          initial_ok, ignore_enabled=True)
        accept0 = button(first, TEXT["accept"])
        shots = [self.shots[-1]]
        initial_pos = view_key(first, width, height)
        taken = {initial_pos: self.shots[-1]["file"]}  # scroll position -> the shot already showing it (pixels would repeat)
        margin = self.margin() if rights_frame else 0
        tracker, proven, frames = ScrollTracker(), {}, []  # proven: wanted row -> the image that shows it whole
        rows = RowCoverage(tv, expected)
        intermediate, steps, hint_missing = False, 0, 0
        stuck, previous = 0, None
        for steps in range(SCROLL_STEPS + 1):
            nodes = self.dump()
            self.foreground(component)
            rows.observe(body_columns(nodes, split))
            position = (view_key(nodes, width, height), tuple(map(tuple, body_columns(nodes, split))))
            stuck = stuck + 1 if position == previous and steps > 0 else 0
            previous = position
            if stuck >= STUCK_LIMIT:
                raise cc.fail(f"scrolling made no progress for {stuck} consecutive steps ({'D-pad Down' if tv else 'swipe'}): "
                              f"{self.progress(nodes, rows, width, height, steps)}")
            pos = view_key(nodes, width, height)
            if rights_frame and set(rights_wanted(tv)) - set(proven):
                area = scroll_area(nodes, width, height)
                if tv:
                    tracker.observe(nodes, area)
                visible = rights_visible(nodes, tv, tracker, area, margin)
                new = sorted(set(visible) - set(proven))
                if new:
                    overlap = area[3] - area[1] - (tracker.offset - frames[-1]["offset"]) if frames else None
                    if tv and frames and overlap <= 0:
                        raise cc.fail(f"{tag}: consecutive rights frames do not overlap, so they cannot be tied to one instance")
                    info = {"area": list(area), "margin_px": margin, "scroll_offset_px": tracker.offset,
                            "shows_whole": {k: list(visible[k]) for k in sorted(visible)}, "newly_proven": new}
                    if overlap is not None:
                        info["overlap_with_previous_frame_px"] = overlap
                    if pos in taken:  # already imaged at this position: annotate that image instead of duplicating it
                        image = next(sh for sh in self.shots if sh["file"] == taken[pos])
                        kept = image.setdefault("rights_frame", info)
                        if kept is not info:  # the same view proves more rows: merge, never drop a proof the record cites
                            kept["shows_whole"].update(info["shows_whole"])
                            kept["newly_proven"] = sorted(set(kept["newly_proven"]) | set(new))
                    else:
                        name = f"{tag}-{RIGHTS_SHOT}" + (f"-{1 + sum(RIGHTS_SHOT in f['file'] for f in frames)}"
                                                        if any(RIGHTS_SHOT in f["file"] for f in frames) else "")
                        prior = [sh["sha256"] for sh in self.shots if sh["file"].startswith(f"{tag}-")]
                        self.shot(name, component,
                                  state + ("instance A rows " if tv else "the microphone right ") + ", ".join(new)
                                  + " wholly inside the scroller, inset by the fade length: not clipped, not faded",
                                  lambda n: all(any(x["box"] == visible[k] for x in n) for k in new), {"rights_frame": info})
                        image = self.shots[-1]
                        if image["sha256"] in prior:
                            raise cc.fail(f"{tag}: a rights frame is byte-identical to an earlier approval image")
                        taken[pos] = image["file"]
                        shots.append(image)
                    proven.update({k: image["file"] for k in new})
                    frames.append({"file": image["file"], "offset": tracker.offset})
            accept = button(nodes, TEXT["accept"])
            if accept and accept["enabled"]:
                if rows.problem():
                    raise cc.fail("Accept enabled before the rows were observed: " + rows.problem()
                                  + f"; coverage {rows.summary()}; last dump {self.metrics(nodes)}")
                break
            # The hint sits after the last rows inside the scroll, so it may be out of view until then. It is required
            # only once every expected row has been observed and Accept is still off: absent for more than
            # HINT_GRACE_STEPS such dumps fails closed.
            complete = not rows.problem()
            hint_missing = hint_missing + 1 if complete and not has_text(nodes, HINT) else 0
            if hint_missing > HINT_GRACE_STEPS:
                raise cc.fail("every expected row was observed and Accept is still off, but its hint never appeared")
            if steps >= 1 and not intermediate and pos not in taken:
                # Only a position the scroll really reached, and not one already imaged: the pixels must differ.
                intermediate = True
                self.shot(f"{tag}-{OPTIONAL_SHOT}", component,
                          state + "after scrolling, expected rows not yet all observed or Accept still off; Accept disabled "
                          "(hint shown only if its scroll position is in view)",
                          intermediate_ok(tv), {"hint_in_view": has_text(nodes, HINT)})
                shots.append(self.shots[-1])
                taken[pos] = self.shots[-1]["file"]
                prior = [sh["sha256"] for sh in self.shots[:-1] if sh["file"].startswith(f"{tag}-approval") or sh["file"].startswith(f"{tag}-{RIGHTS_SHOT}")]
                if self.shots[-1]["sha256"] in prior:
                    raise cc.fail(f"{tag}: the intermediate image is byte-identical to an earlier approval image")
            if tv:
                self.device.shell("input", "keyevent", "KEYCODE_DPAD_DOWN")
            else:
                self.swipe_up(width, height)
            time.sleep(1)
        else:
            if rights_frame and set(rights_wanted(tv)) - set(proven):
                raise cc.fail(self.rights_failure(tag, tv, proven, tracker, margin, width, height))
            raise cc.fail("Accept never became enabled after the expected rows were observed: "
                          f"{rows.problem() or 'rows complete'}; {self.progress(self.last_nodes, rows, width, height, steps)}")
        if rights_frame and set(rights_wanted(tv)) - set(proven):
            raise cc.fail(self.rights_failure(tag, tv, proven, tracker, margin, width, height))
        controls = []
        for _ in range(2):
            time.sleep(1)
            nodes = self.dump()
            self.foreground(component)
            accept, reject = button(nodes, TEXT["accept"]), button(nodes, TEXT["reject"])
            if not (accept and reject and accept["enabled"] and reject["enabled"] and on_screen(accept, width, height)
                    and on_screen(reject, width, height)):
                raise cc.fail("approval controls not stable, enabled and on screen after reading")
            controls.append((accept["box"], reject["box"]))
        if controls[0] != controls[1]:
            raise cc.fail("approval controls moved between final dumps")
        layout = action_layout(accept, reject)
        if layout != ("stacked" if self.form == "phone" else "side-by-side"):
            raise cc.fail(f"approval actions are {layout} on {self.form}")
        observed = rows.observed()
        final = self.shot(f"{tag}-approval-final", component,
                          state + f"expected rows observed in order via UI automation, then enabled Reject/Accept ({layout}) with "
                          "unchanged reported bounds (bounds may be clipped); limited proof, not full-rights measurement",
                          approval_ok(width, height), {"accept_enabled_in_first_screenful": bool(accept0 and accept0["enabled"]),
                          "read_steps": steps, "rows_in_order": observed, "action_layout": layout,
                          "intermediate_shot": intermediate, "rights_frame_required": rights_frame, "controls_stable": True, "font_scale": scale,
                          "focus_at_final": focus_label(self.dump()),
                          "accept_ready_label": True, "coverage_proof": COVERAGE_PROOF}
                          | ({"rights_rows_proven_in": proven} if rights_frame else {})
                          | ({"tv_instance_rows_aligned": instance_rows_aligned(nodes)} if tv else {}))
        if tv:
            self.tv_focus_path(component, tag, state)
        return final

    def press(self, *args: str) -> tuple[float, float]:
        """One `input keyevent` process; returns its host start and end on the monotonic clock. Never a tap."""
        started = time.monotonic()
        self.device.shell("input", "keyevent", *args)
        return started, time.monotonic()

    def answer_dialog(self, component: str, nodes: list[dict], button_id: str) -> dict:
        """Answer an open confirmation dialog; returns the evidence for the shot that follows.

        Phone and tablet tap the platform button. TV uses the remote only: Cancel must already hold focus, so OK presses it;
        for the action, one D-pad Right must move focus onto it before OK is sent. Never used to confirm a Start.
        """
        if self.form != "tv":
            self.tap_id(nodes, button_id)
            return {}
        def focused(ns: list[dict]) -> str:
            return next((n["id"] for n in ns if n["focused"] and n["id"] in ("android:id/button1", "android:id/button2")), "none")

        if focused(nodes) != "android:id/button2":
            raise cc.fail(f"dialog does not open with Cancel focused: {focused(nodes)}")
        keys = []
        if button_id == "android:id/button1":
            self.press("KEYCODE_DPAD_RIGHT")
            keys.append("KEYCODE_DPAD_RIGHT")
            time.sleep(1)
            now = self.dump()
            self.foreground(component)
            if focused(now) != button_id:
                raise cc.fail(f"D-pad Right did not move dialog focus to the action: {focused(now)}")
        self.press("KEYCODE_DPAD_CENTER")
        keys.append("KEYCODE_DPAD_CENTER")
        time.sleep(1)
        return {"dialog_remote": {"answered": button_id.split("/")[-1], "keys_sent": keys}}

    def tv_accept_proof(self, component: str, tag: str) -> None:
        """Key commands against the guarded Accept on the debug FIXTURE only (no tap), recording what is observed afterwards.

        Start: focus is on the enabled Accept (tv_focus_path). Left to Reject, then, in this order:
          1. `input keyevent RIGHT CENTER`: the screen is observed still on the approval.
          2. host sleep, `input keyevent --longpress CENTER`: observed still on the approval.
          3. host sleep, `input keyevent CENTER`: the fixture is observed Linked. No grant, network, media or sensor is behind it.
        Only command order and screen states are recorded. The app's callbacks, focus dwell, repeats and whether the first two
        presses reached Accept are unknown; step 3 is a positive control for the plain CENTER command alone.
        """
        def on_approval(nodes: list[dict]) -> bool:
            accept = button(nodes, TEXT["accept"])
            return (TEXT["approve_title"] in body_texts(nodes) and accept is not None and accept["enabled"]
                    and focus_label(nodes) == TEXT["accept"] and not is_linked(nodes))

        def require_on_approval(why: str) -> list[dict]:
            nodes = self.dump()
            self.foreground(component)
            if not on_approval(nodes):
                raise cc.fail(f"{why}: not on the approval with Accept focused and enabled; {self.metrics(nodes)}")
            return nodes

        require_on_approval("before the Accept commands")
        self.press("KEYCODE_DPAD_LEFT")
        time.sleep(1)
        nodes = self.dump()
        if focus_label(nodes) != TEXT["reject"]:
            raise cc.fail(f"Left did not move focus to Reject; {self.metrics(nodes)}")
        _, ended = self.press("KEYCODE_DPAD_RIGHT", "KEYCODE_DPAD_CENTER")
        cases = [{"command": ACCEPT_COMMANDS[0], "observed_after": OBSERVED_APPROVAL}]
        time.sleep(1)
        require_on_approval("after RIGHT CENTER")
        self.shot(f"{tag}-after-right-center", component,
                  f"FIXTURE-ONLY: after `{ACCEPT_COMMANDS[0]}` the screen is still the approval with Accept focused and enabled; "
                  "whether the app received the press is unknown", on_approval, {"accept_command": ACCEPT_COMMANDS[0]})
        time.sleep(ACCEPT_WAIT_S)
        previous = ended
        started, ended = self.press("--longpress", "KEYCODE_DPAD_CENTER")
        cases.append({"command": ACCEPT_COMMANDS[1], "observed_after": OBSERVED_APPROVAL,
                      "host_wait_before_s": round(started - previous, 2)})
        time.sleep(1)
        require_on_approval("after --longpress CENTER")
        self.shot(f"{tag}-after-longpress-center", component,
                  f"FIXTURE-ONLY: after a host-side wait and `{ACCEPT_COMMANDS[1]}` the screen is still the approval with Accept "
                  "focused and enabled; delivery and any repeat are unknown", on_approval, {"accept_command": ACCEPT_COMMANDS[1]})
        time.sleep(ACCEPT_WAIT_S)
        previous = ended
        started, ended = self.press("KEYCODE_DPAD_CENTER")
        cases.append({"command": ACCEPT_COMMANDS[2], "observed_after": OBSERVED_LINKED,
                      "host_wait_before_s": round(started - previous, 2)})
        self.shot(f"{tag}-after-center", component,
                  f"FIXTURE-ONLY: after a host-side wait and `{ACCEPT_COMMANDS[2]}` the fixture's local state is observed Linked; no "
                  "grant, network, media or sensor is behind it",
                  lambda n: is_linked(n) and TEXT["approve_title"] not in body_texts(n),
                  {"accept_command": ACCEPT_COMMANDS[2],
                   "accept_observations": {"cases": cases, "unknown": list(ACCEPT_UNKNOWN)}})

    def tv_focus_path(self, component: str, tag: str, state: str) -> None:
        """The real TV key path with visible focus: Down from Review to Reject, then Right to Accept. Accept is never pressed.

        Only D-pad Down and Right are sent, each a single press, never OK or Enter. Each step must report the expected
        focused control, and Accept must be enabled before Right can land on it. Accept's 1 s hold guard and its press
        are deliberately not exercised: a safe press needs a fresh non-repeat key down and up after >= 1 s of focus dwell
        (not a held OK) and a verified fixture workflow, which is not available here, so the limit is recorded.
        """
        # The reading loop already pressed Down on the Review panel, which scrolls first and then hands focus to Reject, so
        # focus may already be there. Look before pressing; only real key presses are ever counted as sent.
        sent: list[str] = []
        trail: list[dict] = []
        for _ in range(SEEK_STEPS + 1):
            nodes = self.dump()
            self.foreground(component)
            reject = button(nodes, TEXT["reject"])
            trail.append({"focus": focus_label(nodes), "reject_in_view": reject is not None,
                          "reject_focused": bool(reject and reject["focused"]), "span": first_last(nodes)})
            if focus_label(nodes) == TEXT["reject"]:
                break
            if focus_label(nodes) not in ("review-panel", TEXT["accept"]):
                raise cc.fail("TV focus is on neither the Review panel nor an action: " + json.dumps(trail[-3:], sort_keys=True))
            if len(sent) >= SEEK_STEPS:
                break
            # From Accept the table's only way back is Left; from Review it is Down (which first reads further).
            key = "KEYCODE_DPAD_LEFT" if focus_label(nodes) == TEXT["accept"] else "KEYCODE_DPAD_DOWN"
            self.device.shell("input", "keyevent", key)
            sent.append(key)
            time.sleep(1)
        else:
            raise cc.fail("D-pad never moved focus to Reject")
        if trail[-1]["focus"] != TEXT["reject"]:
            raise cc.fail(f"D-pad Down never moved focus to Reject after {len(sent)} presses; trail {json.dumps(trail, sort_keys=True)}")
        self.shot(f"{tag}-focus-reject", component, state + "D-pad Down reached Reject: it holds visible focus, Accept not pressed",
                  lambda n: focus_label(n) == TEXT["reject"] and (b := button(n, TEXT["accept"])) is not None and b["enabled"],
                  {"focus": TEXT["reject"], "reach_reject_key_count": len(sent), "focus_trail": trail}
                  | ({"keys_sent_to_reach_reject": sent} if sent else {}))
        self.device.shell("input", "keyevent", "KEYCODE_DPAD_RIGHT")
        self.shot(f"{tag}-focus-accept", component, state + "D-pad Right reached enabled Accept: it holds visible focus, NOT pressed",
                  lambda n: focus_label(n) == TEXT["accept"] and (b := button(n, TEXT["accept"])) is not None and b["enabled"],
                  {"focus": TEXT["accept"], "keys_sent": sent + ["KEYCODE_DPAD_RIGHT"], "accept_pressed": False})


def action_layout(accept: dict, reject: dict) -> str:
    """"stacked" when Accept sits wholly below Reject, "side-by-side" when they share a row."""
    if accept["box"][1] >= reject["box"][3]:
        return "stacked"
    return "side-by-side" if abs((accept["box"][1] + accept["box"][3]) - (reject["box"][1] + reject["box"][3])) <= 8 else "other"


ACCEPT_COMMANDS = ("input keyevent KEYCODE_DPAD_RIGHT KEYCODE_DPAD_CENTER",
                   "input keyevent --longpress KEYCODE_DPAD_CENTER", "input keyevent KEYCODE_DPAD_CENTER")
OBSERVED_APPROVAL, OBSERVED_LINKED = "approval, Accept focused and enabled", "Linked"
ACCEPT_UNKNOWN = ("app key callbacks", "app focus dwell", "whether a key repeat was generated",
                  "delivery of the RIGHT CENTER and --longpress CENTER presses")
COVERAGE_PROOF = ("limited: uiautomator text dump with clipped bounds, not the app's own view bounds; "
                  "not a certification of full rights exposure")


def intermediate_ok(tv: bool):
    """Mid-reading state: the pinned Accept is present and disabled; on TV, focus is also still on the Review panel."""
    def check(nodes: list[dict]) -> bool:
        accept = button(nodes, TEXT["accept"])
        return accept is not None and not accept["enabled"] and (not tv or focus_label(nodes) == "review-panel")
    return check


def approval_ok(width: int, height: int):
    def check(nodes: list[dict]) -> bool:
        accept, reject = button(nodes, TEXT["accept"]), button(nodes, TEXT["reject"])
        return bool(accept and reject and accept["enabled"] and reject["enabled"] and on_screen(accept, width, height)
                    and on_screen(reject, width, height) and not is_linked(nodes)
                    and has_text(nodes, TEXT["ready"]) and not has_text(nodes, HINT))
    return check


def reopened_ok(width: int, height: int):
    """Only for the long approval fixtures: the first screen cannot earn full credit."""
    def check(nodes: list[dict]) -> bool:
        accept, reject = button(nodes, TEXT["accept"]), button(nodes, TEXT["reject"])
        return bool(accept and reject and not accept["enabled"] and reject["enabled"] and on_screen(accept, width, height)
                    and on_screen(reject, width, height) and not is_linked(nodes)
                    and TEXT["approve_title"] in body_texts(nodes) and has_text(nodes, HINT) and not has_text(nodes, TEXT["ready"]))
    return check


def pending_ok(nodes: list[dict]) -> bool:
    return (has_text(nodes, TEXT["pending_title"]) and has_text(nodes, TEXT["pending_status"])
            and button(nodes, TEXT["review"]) is not None and not has_text(nodes, TEXT["approve_title"])
            and not is_linked(nodes))


def unlinked_ok(nodes: list[dict]) -> bool:
    return (has_text(nodes, TEXT["unlinked_title"]) and has_text(nodes, TEXT["unconfigured"])
            and not is_linked(nodes) and not has_text(nodes, "fixture"))


def run_release_states(drv: Driver) -> None:
    """Only navigate. Never tap the permission, preview or recording controls."""
    form = drv.form
    if form == "tv":
        drv.shot(f"{form}-release-unlinked", SHELL, RELEASE_STATE, unlinked_ok)
        return
    states = release_states(form)
    width, height = drv.size()

    def capture(tag, ok):
        name = f"{form}-release-{tag}"
        return drv.shot(name, *states[name + ".png"], ok)

    def control(nodes, label):
        matches = [n for n in nodes if n["text"] == label and n["class"] == "android.widget.Button"]
        return matches[0] if len(matches) == 1 and matches[0]["enabled"] and on_screen(matches[0], width, height) else None

    def entry(nodes):
        return unlinked_ok(nodes) and control(nodes, ISO_ENTRY) is not None

    def setup(nodes):
        return (any(n["text"] == "Camera" for n in nodes) and not has_text(nodes, "fixture")
                and all(control(nodes, label) for label in ("✓ Record ISO", RECORDINGS, "Allow camera access")))

    def empty_library(nodes):
        labels = {n["text"] for n in nodes if n["class"] == "android.widget.TextView" and on_screen(n, width, height)}
        return {RECORDINGS, "No recordings yet"} <= labels and not has_text(nodes, "fixture")

    drv.tap(control(capture("unlinked", entry), ISO_ENTRY))
    drv.tap(control(capture("iso-setup", setup), RECORDINGS))
    capture("iso-empty-library", empty_library)
    drv.back()
    capture("iso-back-setup", setup)
    drv.back()
    capture("iso-back-unlinked", entry)


# A uiautomator dump holds only rows in the viewport, and the linked page is long: its "Linked" title is at the top while a
# source's notice and its action sit lower. No single viewport holds both, so each state is judged by evidence that
# really co-occurs: the pinned bar (always in view) plus the rows of its own region. "Linked" itself is judged at the top.
def no_dialog(nodes: list[dict]) -> bool:
    return not any(has_text(nodes, TEXT[k]) for k in ("clear_title", "forget_title", "start_title"))


def linked_top_ok(nodes: list[dict]) -> bool:
    """Top of the linked page: the exact "Linked" title, the pinned Forget action, no dialog, not unlinked or pending."""
    return (is_linked(nodes) and button(nodes, TEXT["forget_button"]) is not None and no_dialog(nodes)
            and not has_text(nodes, TEXT["unlinked_title"]) and not has_text(nodes, TEXT["pending_title"]))


def linked_denied_ok(nodes: list[dict]) -> bool:
    """The blocked source region: its blocked notice with Clear block beside it, the pinned Forget, still linked (not unlinked)."""
    return (has_text(nodes, TEXT["denied"]) and button(nodes, TEXT["clear_button"]) is not None
            and button(nodes, TEXT["forget_button"]) is not None and no_dialog(nodes)
            and not has_text(nodes, TEXT["unlinked_title"]))


def linked_cleared_ok(nodes: list[dict]) -> bool:
    """The source region after a clear: no blocked notice and no Clear block, the camera at its off default, Forget pinned."""
    return (not has_text(nodes, TEXT["denied"]) and button(nodes, TEXT["clear_button"]) is None
            and has_text(nodes, "Camera is off") and button(nodes, TEXT["forget_button"]) is not None and no_dialog(nodes)
            and not has_text(nodes, TEXT["unlinked_title"]))


def forgotten_ok(nodes: list[dict]) -> bool:
    return (has_text(nodes, TEXT["unlinked_title"]) and not is_linked(nodes) and button(nodes, TEXT["forget_button"]) is None
            and not has_text(nodes, TEXT["forget_title"]))


def sharing_fixture_ok(nodes: list[dict]) -> bool:
    """The fixture's explicitly SIMULATED sharing state: both simulated labels, Stop pinned, no Start, never the live copy."""
    texts = body_texts(nodes)
    return (any(t.startswith(TEXT["sharing"] + " ") and t.endswith(TEXT["simulated_tag"]) for t in texts)
            and any(t.startswith(TEXT["simulated_prefix"]) for t in texts) and not has_text(nodes, TEXT["running"])
            and button(nodes, TEXT["stop"]) is not None and button(nodes, TEXT["start"]) is None
            and not has_text(nodes, TEXT["start_to"]) and no_dialog(nodes) and not has_text(nodes, TEXT["unlinked_title"]))


def camera_only_ok(nodes: list[dict]) -> bool:
    """Camera chosen and not running, microphone off, Start offered; nothing shared."""
    texts = body_texts(nodes)
    start = button(nodes, TEXT["start"])
    return (any(t.startswith("Camera is chosen but not running") for t in texts)
            and any(t.startswith("Microphone is off") for t in texts) and start is not None and start["enabled"]
            and button(nodes, TEXT["stop"]) is None and not has_text(nodes, TEXT["running"]) and no_dialog(nodes)
            and not has_text(nodes, TEXT["simulated_tag"]) and not has_text(nodes, TEXT["unlinked_title"]))


def start_blocked_ok(nodes: list[dict]) -> bool:
    """Start is offered but disabled, with its reason on screen; no dialog and nothing running."""
    start = button(nodes, TEXT["start"])
    return (start is not None and not start["enabled"] and has_text(nodes, TEXT["needs_camera"])
            and button(nodes, TEXT["stop"]) is None and not has_text(nodes, TEXT["running"]) and no_dialog(nodes)
            and not has_text(nodes, TEXT["unlinked_title"]))


def denied_start_blocked_ok(nodes: list[dict]) -> bool:
    """The denied fixture (camera blocked, microphone alone chosen): Start disabled with its reason, the block still shown."""
    return start_blocked_ok(nodes)


def unavailable_ok(nodes: list[dict]) -> bool:
    """Both sources report absent hardware, and Start cannot be pressed (its reason is shown)."""
    start = button(nodes, TEXT["start"])
    return (body_texts(nodes).count(TEXT["unavailable"]) == 2 and start is not None and not start["enabled"]
            and has_text(nodes, TEXT["needs_camera"])
            and button(nodes, TEXT["stop"]) is None and no_dialog(nodes) and not has_text(nodes, TEXT["unlinked_title"]))


def receive_only_ok(nodes: list[dict]) -> bool:
    """Receive-only grant: says no source was asked for; no switch, Start, Stop or Clear block; Forget pinned."""
    return (has_text(nodes, TEXT["no_sources"]) and button(nodes, TEXT["forget_button"]) is not None
            and not any(n["class"].endswith("Switch") for n in nodes)
            and all(button(nodes, TEXT[k]) is None for k in ("start", "stop", "clear_button"))
            and no_dialog(nodes) and not has_text(nodes, TEXT["unlinked_title"]))


def cancel_first(nodes: list[dict], tv: bool) -> bool:
    """The open dialog puts Cancel (button2) before the action (button1); on TV, Cancel also holds the initial focus."""
    ids = {n["id"]: n for n in nodes if n["id"] in ("android:id/button1", "android:id/button2")}
    if len(ids) != 2:
        return False
    cancel, action = ids["android:id/button2"], ids["android:id/button1"]
    ordered = cancel["box"][2] <= action["box"][0] or cancel["box"][3] <= action["box"][1]
    return ordered and (not tv or (cancel["focused"] and not action["focused"]))


def start_dialog_ok(nodes: list[dict], sources: str = "start_sources") -> bool:
    """The Start confirmation by its own title, chosen sources, visible target and platform buttons.

    Its Start button (button1) may be disabled until the target was scrolled into view; that state is recorded, never forced.
    """
    ids = {n["id"]: n["text"] for n in nodes if n["id"] in ("android:id/button1", "android:id/button2")}
    texts = body_texts(nodes)
    return (TEXT["start_title"] in texts and TEXT[sources] in texts and TEXT["start_target"] in texts
            and norm(ids.get("android:id/button2", "")).casefold() == TEXT["cancel"].casefold()
            and norm(ids.get("android:id/button1", "")).casefold() == TEXT["start"].casefold())


DESTINATION_CARD = "WILL SHARE TO Studio A (fixture) ID: fx-a"


def destination_card_ok(nodes: list[dict]) -> bool:
    """The destination card (exact label and target) with Start offered and nothing running."""
    return (any(norm(n["text"]) == DESTINATION_CARD for n in nodes) and button(nodes, TEXT["start"]) is not None
            and not has_text(nodes, TEXT["running"]) and button(nodes, TEXT["stop"]) is None and no_dialog(nodes)
            and not has_text(nodes, TEXT["unlinked_title"]))


def started_nothing_ok(nodes: list[dict]) -> bool:
    """Back on the linked screen after Cancel: no dialog, no sharing or running copy, no Stop, the Start button still offered."""
    return (not has_text(nodes, TEXT["unlinked_title"]) and not has_text(nodes, TEXT["start_title"])
            and not has_text(nodes, TEXT["running"]) and not has_text(nodes, TEXT["simulated_tag"])
            and not has_text(nodes, TEXT["sharing"] + " ") and button(nodes, TEXT["stop"]) is None
            and button(nodes, TEXT["start"]) is not None and has_text(nodes, "is chosen but not running"))


def dialog_ok(title: str, confirm: str):
    """The dialog's own title and its two buttons by platform id: Cancel (button2) and the named action (button1)."""
    def check(nodes: list[dict]) -> bool:
        ids = {n["id"]: n["text"] for n in nodes if n["id"] in ("android:id/button1", "android:id/button2")}
        return (has_text(nodes, title) and norm(ids.get("android:id/button2", "")).casefold() == TEXT["cancel"].casefold()
                and norm(ids.get("android:id/button1", "")).casefold() == confirm.casefold())
    return check


def run_fixture_states(drv: Driver, large_text: bool) -> None:
    width, height = drv.size()

    def approval_flow(tag: str, scale: str, rights_frame: bool = False) -> None:
        drv.launch(FIXTURE, "pending")
        nodes = drv.shot(f"{tag}-pending-card", FIXTURE, f"fixture pending link card, font scale {scale}", pending_ok)
        drv.tap(button(nodes, TEXT["review"]))
        drv.read_approval(FIXTURE, tag, scale, rights_frame=rights_frame)
        drv.back()  # Back must leave the approval with the link still pending: never approve
        pending = drv.shot(f"{tag}-after-back-pending", FIXTURE,
                           "Back from the approval: pending card, not linked, Accept never pressed", pending_ok)
        drv.tap(button(pending, TEXT["review"]))
        drv.shot(f"{tag}-reopened-unread", FIXTURE,
                 "Same pending request reopened after Back: read hint visible, Accept disabled", reopened_ok(width, height))
        drv.back()
        drv.wait(FIXTURE, pending_ok, "Back from the reopened review should leave the request pending")

    cc.set_font_scale(drv.device, "1.0")
    approval_flow(f"{drv.form}-100", "1.0", rights_frame=drv.form == "tv")
    if large_text:
        cc.set_font_scale(drv.device, "2.0")
        approval_flow(f"{drv.form}-200", "2.0", rights_frame=True)
        cc.set_font_scale(drv.device, "1.0")

    f = drv.form
    tv = f == "tv"

    def opened(check):
        return lambda nodes: check(nodes) and cancel_first(nodes, tv)

    how = ("; Cancel first" + (" and holding initial focus; opened by an injected tap, answered by remote keys" if tv
                                else "; dialog opened and dismissed by injected taps"))
    if tv:
        # Receive-only TV fixture: rendering only, no sensor right, source control or Start.
        drv.launch(FIXTURE, "receive-approval")
        drv.read_approval(FIXTURE, "tv-receive", "1.0", RECEIVE_TV, may_fit_one_screen=True)
        drv.back()
        drv.shot("tv-receive-after-back-pending", FIXTURE,
                 "Back from the receive-only approval: pending card, not linked, Accept never pressed", pending_ok)
        drv.launch(FIXTURE, "receive-linked")
        drv.shot("tv-receive-linked-top", FIXTURE, "FIXTURE-ONLY receive-only linked page, top; no media rendered or captured",
                 linked_top_ok)
        drv.shot("tv-receive-linked-no-sources", FIXTURE,
                 "FIXTURE-ONLY receive-only grant: no camera or microphone asked for, no source control, no Start",
                 receive_only_ok, seek=True)
        # The guarded Accept, on the debug fixture and by remote key events only.
        drv.launch(FIXTURE, "approval")
        drv.read_approval(FIXTURE, "tv-accept", "1.0")
        drv.tv_accept_proof(FIXTURE, "tv-accept")
    drv.launch(FIXTURE, "unavailable")
    drv.shot(f"{f}-unavailable", FIXTURE,
             "FIXTURE-ONLY hardware absent: both sources unavailable, Start disabled with its reason", unavailable_ok, seek=True)
    # First slice: Start needs the camera. Its confirmation is captured on every form from the camera-only fixture, and is only
    # ever cancelled; Start is never confirmed.
    drv.launch(FIXTURE, "camera-only")
    drv.shot(f"{f}-camera-only", FIXTURE,
             "FIXTURE-ONLY camera chosen, microphone off; nothing running, no camera opened", camera_only_ok, seek=True)
    drv.shot(f"{f}-will-share-to", FIXTURE,
             "FIXTURE-ONLY destination card: the exact target Start would share to; Start offered, nothing running",
             destination_card_ok, seek=True)
    drv.tap(drv.reveal(FIXTURE, TEXT["start"]))
    nodes = drv.shot(f"{f}-start-confirm", FIXTURE,
                     "FIXTURE-ONLY Start confirmation for the camera: visible target and chosen source; Start is never confirmed, "
                     "no camera or microphone opened, no capture active" + how,
                     opened(lambda n: start_dialog_ok(n, "start_sources_camera")))
    answered = drv.answer_dialog(FIXTURE, nodes, "android:id/button2")  # Cancel
    drv.shot(f"{f}-start-cancelled", FIXTURE, "after Cancel on Start: chosen but not running, no sharing, no Stop", started_nothing_ok, seek=True, extra=answered)
    drv.launch(FIXTURE, "denied")
    drv.shot(f"{f}-linked-top", FIXTURE,
             "fixture linked page, top: Linked title and the pinned Forget action; no dialog, not unlinked or pending",
             linked_top_ok)
    drv.shot(f"{f}-denied", FIXTURE, "fixture linked state with a locally blocked camera", linked_denied_ok, seek=True)
    drv.shot(f"{f}-denied-start-blocked", FIXTURE,
             "FIXTURE-ONLY denied camera with the microphone alone chosen: Start is disabled and says why; it is not pressed",
             denied_start_blocked_ok, seek=True)
    clear = drv.reveal(FIXTURE, TEXT["clear_button"])
    drv.tap(clear)
    dialog = dialog_ok(TEXT["clear_title"], TEXT["clear_confirm"])
    nodes = drv.shot(f"{f}-clear-block-confirm", FIXTURE, "clear-block confirmation open (dark dialog), nothing cleared" + how, opened(dialog))
    answered = drv.answer_dialog(FIXTURE, nodes, "android:id/button2")  # Cancel
    drv.shot(f"{f}-clear-block-cancelled", FIXTURE, "after Cancel: still blocked, nothing cleared", linked_denied_ok, seek=True, extra=answered)
    drv.tap(drv.reveal(FIXTURE, TEXT["clear_button"]))
    nodes = drv.wait(FIXTURE, dialog, "second clear-block confirmation")
    answered = drv.answer_dialog(FIXTURE, nodes, "android:id/button1")  # Clear block
    drv.shot(f"{f}-clear-block-cleared", FIXTURE,
             "after confirming: Conspect's block removed, camera back to its off default, still linked; no source opened",
             linked_cleared_ok, seek=True, extra=answered)
    drv.tap(drv.reveal(FIXTURE, TEXT["forget_button"]))
    dialog = dialog_ok(TEXT["forget_title"], TEXT["forget_confirm"])
    nodes = drv.shot(f"{f}-forget-confirm", FIXTURE, "forget confirmation open (dark dialog), nothing forgotten" + how, opened(dialog))
    answered = drv.answer_dialog(FIXTURE, nodes, "android:id/button2")
    drv.shot(f"{f}-forget-cancelled", FIXTURE, "after Cancel: still linked, nothing forgotten", linked_cleared_ok, seek=True, extra=answered)
    drv.tap(drv.reveal(FIXTURE, TEXT["forget_button"]))
    nodes = drv.wait(FIXTURE, dialog, "second forget confirmation")
    answered = drv.answer_dialog(FIXTURE, nodes, "android:id/button1")
    drv.shot(f"{f}-forget-forgotten", FIXTURE, "after confirming: link removed locally, unlinked state", forgotten_ok, extra=answered)

    drv.launch(FIXTURE, "sharing")
    drv.shot(f"{f}-fixture-sharing-state", FIXTURE,
             "FIXTURE-ONLY explicitly SIMULATED sharing state and Stop, no Start; NO camera or microphone is open, none was requested, and nothing is streamed",
             sharing_fixture_ok, seek=True)


# ------------------------------------------------------------------ run
def install(device: cc.Device, apk: pathlib.Path, expected_sha256: str) -> None:
    if b"Success" not in device.checked("install", str(apk), timeout=es.INSTALL_TIMEOUT):
        raise cc.fail(f"install of {apk.name} did not report Success")
    paths = device.shell("pm", "path", es.APP_ID).splitlines()
    if len(paths) != 1 or not paths[0].startswith("package:"):
        raise cc.fail(f"unexpected installed package paths {paths}")
    if device.shell("sha256sum", paths[0].removeprefix("package:")).split()[:1] != [expected_sha256]:
        raise cc.fail(f"installed APK is not {apk.name}")


def uninstall(device: cc.Device) -> None:
    if b"Success" not in device.checked("uninstall", es.APP_ID):
        raise cc.fail("uninstall did not report Success")


def prepare_screen(device: cc.Device) -> None:
    for key in ("window_animation_scale", "transition_animation_scale", "animator_duration_scale"):
        device.shell("settings", "put", "global", key, "0")
    device.shell("input", "keyevent", "KEYCODE_WAKEUP")
    device.raw("shell", "wm", "dismiss-keyguard")


def parse_input_cases(out: str) -> list[dict]:
    """The per-case records of a clean `am instrument -r` run: final code -1, no failure, exactly one JUnit test per case."""
    lines = [line.rstrip("\r") for line in out.splitlines()]
    stripped = [line.strip() for line in lines if line.strip()]
    if not stripped or stripped[-1] != "INSTRUMENTATION_CODE: -1":
        raise cc.fail("instrumentation did not finish")
    if any(line.startswith(("INSTRUMENTATION_FAILED", "FAILURES!!!")) or line.strip() in
           ("INSTRUMENTATION_STATUS_CODE: -1", "INSTRUMENTATION_STATUS_CODE: -2") for line in lines):
        raise cc.fail("instrumentation reported a failure")
    if f"OK ({len(INPUT_CASES)} tests)" not in stripped:
        raise cc.fail(f"instrumentation did not run exactly {len(INPUT_CASES)} tests")
    prefix = "INSTRUMENTATION_STATUS: conspect_case="
    try:
        return [json.loads(line[len(prefix):]) for line in lines if line.startswith(prefix)]
    except ValueError as exc:
        raise cc.fail(f"unreadable case record: {exc}") from exc


EVENT_KEYS = {"seq": int, "key": str, "action": str, "repeat": int, "canceled": bool, "focus": str, "down_time_ms": int,
              "device_id": int, "focus_from_ms": int, "focus_by_ms": int, "before_ms": int, "after_ms": int}


def require_events(events: list, where: str) -> None:
    """Recorded deliveries in order, each well-typed; one physical press keeps one (downTime, device) identity."""
    identities: dict = {}
    previous = None
    for event in events:
        require_typed(event if isinstance(event, dict) else {}, EVENT_KEYS, where)
        if event["seq"] < 0 or not 0 <= event["before_ms"] <= event["after_ms"] or (
                previous and (event["seq"] <= previous["seq"] or event["before_ms"] < previous["before_ms"])):
            raise cc.fail(f"{where}: events are not in delivery order")
        identity = (event["down_time_ms"], event["device_id"])
        if identities.setdefault(event["key"], identity) != identity:
            raise cc.fail(f"{where}: {event['key']} events belong to different presses")
        previous = event


def dwell_bounds(event: dict, where: str) -> tuple[int, int]:
    """The (lower, upper) dwell the app can have seen for this event, from its own focus bracket and dispatch times."""
    if event["focus"] != "Accept" or not 0 <= event["focus_from_ms"] <= event["focus_by_ms"] <= event["before_ms"] <= event["after_ms"]:
        raise cc.fail(f"{where}: event {event['seq']} has no valid Accept focus bracket")
    return event["before_ms"] - event["focus_by_ms"], event["after_ms"] - event["focus_from_ms"]


def center_presses(events: list, action: str) -> list:
    return [e for e in events if e["key"] == "KEYCODE_DPAD_CENTER" and e["action"] == action]


def same_focus(a: dict, b: dict) -> bool:
    return (a["focus_from_ms"], a["focus_by_ms"]) == (b["focus_from_ms"], b["focus_by_ms"])


def require_control(control, last: dict, where: str) -> None:
    """Exactly one CENTER down then its up, wholly after the case's last event, both on Accept under one focus bracket."""
    require_typed(control if isinstance(control, dict) else {}, {"outcome": str, "events": list}, where)
    events = control["events"]
    require_events(events, where)
    if control["outcome"] != "linked" or [(e["key"], e["action"]) for e in events] != [
            ("KEYCODE_DPAD_CENTER", "down"), ("KEYCODE_DPAD_CENTER", "up")]:
        raise cc.fail(f"{where}: not exactly one accepted CENTER down then up")
    down, up = events
    if (down["seq"] <= last["seq"] or down["before_ms"] < last["after_ms"] or down["down_time_ms"] < last["after_ms"]
            or up["before_ms"] < down["after_ms"]):
        raise cc.fail(f"{where}: the press is not wholly after the case, down before up")
    if any(e["repeat"] or e["canceled"] for e in events):
        raise cc.fail(f"{where}: the press is a repeat or cancelled")
    lower = dwell_bounds(down, where)[0]
    dwell_bounds(up, where)
    if not same_focus(down, up) or lower < INPUT_HOLD_MS:
        raise cc.fail(f"{where}: no accepted control press under one Accept focus after the hold")


def require_input_case(case: dict) -> None:
    """Judge one record from its delivered events and their focus brackets, not from its own status or numbers."""
    require_typed(case, {"case": str, "status": str, "reason": str, "outcome": str, "events": list}, "input case")
    name, status, where = case["case"], case["status"], f"input case {case['case']}"
    if name not in INPUT_CASES:
        raise cc.fail(f"unknown {where}")
    if status == "inconclusive" and name in INPUT_MAY_BE_INCONCLUSIVE:
        return
    if status != ("observed" if name == "directional" else "pass"):
        raise cc.fail(f"{where} is {status}: {case['reason']}")
    outcome, wanted = INPUT_CASES[name]
    events = case["events"]
    require_events(events, where)
    position, matched = 0, []
    for key, action, focus in wanted:
        key = "KEYCODE_" + (key if key != "CENTER" else "DPAD_CENTER")
        while position < len(events) and not (events[position]["key"] == key and events[position]["action"] == action
                                              and focus in (None, events[position]["focus"])):
            position += 1
        if position == len(events):
            raise cc.fail(f"{where}: {key} {action} was not delivered as required")
        matched.append(events[position])
        position += 1
    downs, ups = center_presses(events, "down"), center_presses(events, "up")
    if len(downs) != (2 if name == "repeat" else 1) or len(ups) != 1:
        raise cc.fail(f"{where}: not exactly the one CENTER press")
    down, up = downs[0], ups[0]
    repeats = [e for e in events if e["repeat"] > 0]
    if repeats != (downs[1:] if name == "repeat" else []):
        raise cc.fail(f"{where}: delivered repeat flags do not fit the case")
    expected_canceled = [up] if name == "cancel" else []
    if name == "back" and matched[2]["canceled"]:
        # API 36 can dispatch a canceled BACK up after platform Back has already
        # left Accept. Never credit a canceled CENTER up for this interruption.
        if (events != matched or not same_focus(down, matched[1]) or down["device_id"] != matched[1]["device_id"]
                or matched[2]["focus"] != "none" or up["focus"] != "none"):
            raise cc.fail(f"{where}: ambiguous platform Back interruption")
        expected_canceled = [matched[2]]
    if [e for e in events if e["canceled"]] != expected_canceled:
        raise cc.fail(f"{where}: delivered cancel flag does not fit the case")
    if outcome is None:
        if case["outcome"] not in ("approval", "linked"):
            raise cc.fail(f"{where}: unreadable observation")
    elif case["outcome"] != outcome:
        raise cc.fail(f"{where}: screen is {case['outcome']}, expected {outcome}")

    # The dwell is bound to one exact event and recomputed here from that event's own bracket.
    at, judged = ("up", up) if name == "held_before_focus" else ("down", down)
    lower, upper = dwell_bounds(judged, where)
    if case.get("dwell") != {"at": at, "seq": judged["seq"], "lower_ms": lower, "upper_ms": upper}:
        raise cc.fail(f"{where}: published dwell is not the one recorded for the matched {at}")
    if not (upper < INPUT_HOLD_MS if name == "early" else lower >= INPUT_HOLD_MS):
        raise cc.fail(f"{where}: dwell bounds do not establish the case")
    if name in ("valid", "second_key", "repeat", "cancel"):
        dwell_bounds(up, where)
        if not same_focus(down, up):
            raise cc.fail(f"{where}: focus changed between the matched down and up")
    elif name == "early" and down["focus_from_ms"] < matched[0]["before_ms"]:
        raise cc.fail(f"{where}: Accept focus does not follow the Right key")
    elif name == "held_before_focus" and down["after_ms"] > up["focus_from_ms"]:
        raise cc.fail(f"{where}: the key was not down before Accept focus")
    elif name == "back" and matched[1]["down_time_ms"] - down["down_time_ms"] <= TV_CHORD_MS:
        raise cc.fail(f"{where}: Back was pressed inside the OK + Back system chord window")
    elif name == "focus_loss":
        dwell_bounds(up, where)
        if up["focus_from_ms"] < down["after_ms"]:
            raise cc.fail(f"{where}: Accept focus was not left and regained during the press")

    control = case.get("control")
    if name in ("valid", "directional"):
        if control is not None:
            raise cc.fail(f"{where}: unexpected control")
        return
    require_control(control, events[-1], f"{where} control")


def input_evidence(cases: list[dict], test_apk_sha256: str) -> dict:
    for case in cases:
        require_input_case(case)
    names = [case["case"] for case in cases]
    if sorted(names) != sorted(INPUT_CASES):
        raise cc.fail(f"input cases {names} are not exactly {sorted(INPUT_CASES)}")
    by_status = lambda status: sorted(c["case"] for c in cases if c["status"] == status)
    summary = {"test_class": INPUT_TEST_CLASS, "test_apk_sha256": test_apk_sha256, "cases": cases,
               "passed": by_status("pass"), "limits": INPUT_LIMITS}
    # Empty lists are omitted rather than recorded as gaps.
    for key, status in (("observed_only", "observed"), ("unproven", "inconclusive")):
        if by_status(status):
            summary[key] = by_status(status)
    return summary


def accept_input_instrumentation(device: cc.Device, logs: pathlib.Path) -> dict:
    """Install the debug instrumentation APK beside the installed debug app and run only the TV Accept input class."""
    sha = hashlib.sha256(TEST_APK.read_bytes()).hexdigest()
    if b"Success" not in device.checked("install", str(TEST_APK), timeout=es.INSTALL_TIMEOUT):
        raise cc.fail("install of the instrumentation APK did not report Success")
    out = device.shell("am", "instrument", "-w", "-r", "-e", "class", INPUT_TEST_CLASS,
                       f"{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner", timeout=INPUT_TIMEOUT)
    (logs / "instrument.log").write_text(out[-65536:])  # fixture-only; uploaded only if the run fails
    return input_evidence(parse_input_cases(out), sha)


def launcher_evidence(form: str) -> dict:
    """How the release shell is reached: started by explicit component on every form; the resolved launcher is separate
    (on TV it stays MainActivity, so nothing here says the Leanback launcher opens the shell)."""
    tv = form == "tv"
    return {"explicit_start": f"am start -n {SHELL}",
            "resolved_launcher_category": "android.intent.category." + ("LEANBACK_LAUNCHER" if tv else "LAUNCHER"),
            "resolved_launcher_component": es.APP_ID + ("/.MainActivity" if tv else "/.link.ShellActivity")}


def collect(form: str, head: str, work: pathlib.Path, staged: pathlib.Path, logs: pathlib.Path) -> dict:
    profile = PROFILES[form]
    sdk = pathlib.Path(os.environ["ANDROID_HOME"])
    image = cc.properties(sdk.joinpath(*profile["image"].split(";")) / "source.properties")
    fixture_only_in_debug(FIXTURE_ROOT)
    signed, release = cc.sign_release(sdk, work)
    release_is_fixture_free(signed)
    debug_sha = hashlib.sha256(DEBUG_APK.read_bytes()).hexdigest()
    aapt = str(sdk / "build-tools" / cc.BUILD_TOOLS / "aapt2")
    release_target = apk_target(cc.tool(aapt, "dump", "badging", str(signed)))
    debug_target = apk_target(cc.tool(aapt, "dump", "badging", str(DEBUG_APK)))
    if release_target != debug_target or release_target < MIN_APP_TARGET:
        raise cc.fail("APK targets must match and meet the unified mobile floor")
    os.environ["ANDROID_AVD_HOME"] = str(work / "avd")
    (work / "avd").mkdir()
    subprocess.run([str(sdk / "cmdline-tools/latest/bin/avdmanager"), "create", "avd", "-n", f"conspect-{form}-ci",
                    "-k", profile["image"], "-d", profile["device"]], input="no\n", text=True, timeout=120, check=True)
    # Ownership: this must be a fresh runner. Any existing adb server, device or emulator console port is a failure and
    # is never killed. The run then uses a private adb server port, so it can only ever stop its own server.
    for key in [k for k in os.environ if k.startswith(INHERITED_ROUTE_PREFIXES)]:
        log(f"scrubbed inherited {key}")
    if not port_free(5037) or not all(port_free(p) for p in (ADB_PORT, *CONSOLE_PORTS)):
        raise cc.fail("an adb server or emulator already exists on this runner; refusing to touch it")
    device = OwnedDevice(sdk)
    emulator = server = None
    try:
        server = start_adb_server(device.adb, work / "adb-server.log")
        with (work / "emulator.log").open("wb") as emulator_log:
            emulator = subprocess.Popen(
                [str(sdk / "emulator/emulator"), "-avd", f"conspect-{form}-ci", "-port", str(cc.PORT), "-accel", "on",
                 "-no-window", "-no-audio", "-no-boot-anim", "-no-snapshot", "-no-metrics", "-gpu", "swiftshader_indirect"],
                stdout=emulator_log, stderr=subprocess.STDOUT, start_new_session=True, env=owned_env())
            cc.wait_for_boot(device, emulator)
            prepare_screen(device)
            drv = Driver(device, staged, form)

            # 1. RELEASE: the launcher shell is unlinked, says it is unconfigured, and has no fixture.
            install(device, signed, release["signed_apk_sha256"])
            if "FixtureShellActivity" in device.shell("dumpsys", "package", es.APP_ID):
                raise cc.fail("release package registers the fixture activity")
            observed = parse_ui_mode(device.shell("am", "get-config"))
            if not form_matches(form, observed):
                raise cc.fail(f"device reports {observed}, which is not a {form} by the app's own rule")
            launcher = launcher_evidence(form)
            category, wanted = launcher["resolved_launcher_category"], launcher["resolved_launcher_component"]
            resolved = device.shell("cmd", "package", "resolve-activity", "--brief", "-a", es.MAIN_ACTION, "-c", category, es.APP_ID)
            if not resolved.endswith(wanted):
                raise cc.fail(f"release launcher resolves to {resolved!r}, expected {wanted}")
            drv.launch(SHELL)
            run_release_states(drv)
            release_shots = sum(shot["state"] == RELEASE_STATE for shot in drv.shots)
            uninstall(device)

            # 2. DEBUG: labelled non-live fixtures drive the implemented approval, denial and confirmation states.
            install(device, DEBUG_APK, debug_sha)
            run_fixture_states(drv, profile["large_text"])
            instrumented = accept_input_instrumentation(device, logs) if form == "tv" else None
            return ({"accept_input_instrumentation": instrumented} if instrumented else {}) | {
                "head_sha": head, "run_url": os.environ.get("RUN_URL", ""), "form_factor": form,
                "observed_device": observed | {"form_matches_app_rule": True}, "launcher": launcher,
                "release_build": release | {"fixture_in_dex_or_manifest": False, "launcher_unlinked_shots": release_shots,
                                            "target_sdk": release_target},
                "debug_build": {"variant": DEBUG_VARIANT, "apk_sha256": debug_sha, "target_sdk": debug_target},
                "system_image": {"package": profile["image"], "revision": image.get("Pkg.Revision", "")},
                "emulator_revision": cc.properties(sdk / "emulator/source.properties").get("Pkg.Revision", ""),
                "device": {"avd_profile": profile["device"], "api": device.shell("getprop", "ro.build.version.sdk"),
                           "abi": device.shell("getprop", "ro.product.cpu.abi"),
                           "fingerprint": device.shell("getprop", "ro.build.fingerprint"),
                           "size": device.shell("wm", "size"), "density": device.shell("wm", "density"),
                           "ui_mode": device.shell("cmd", "uimode", "night")},
                "screenshots": drv.shots, "not_claimed": NOT_CLAIMED,
            }
    except BaseException:
        if (work / "emulator.log").exists():
            (logs / "emulator.log").write_bytes((work / "emulator.log").read_bytes()[-65536:])
        if emulator is not None and emulator.poll() is None:
            try:
                (logs / "crash.log").write_bytes(device.checked("logcat", "-d", "-s", "AndroidRuntime:E", timeout=30)[-65536:])
            except es.Fail as exc:
                log(f"no crash log: {exc}")
        if (work / "adb-server.log").exists():
            (logs / "adb-server.log").write_bytes((work / "adb-server.log").read_bytes()[-65536:])
        raise
    finally:
        stop_owned(emulator, server)


def stop_owned(emulator: subprocess.Popen | None, server: subprocess.Popen | None) -> None:
    """Stop only the emulator and adb server processes started here, emulator first. Bounded; no broad cleanup."""
    terminate_owned(emulator)
    terminate_owned(server)


RECORD_KEYS = {"head_sha": str, "run_url": str, "form_factor": str, "observed_device": dict, "launcher": dict,
               "release_build": dict, "debug_build": dict, "system_image": dict, "emulator_revision": str, "device": dict,
               "screenshots": list, "not_claimed": list}
SHOT_KEYS = {"file": str, "state": str, "foreground": str, "width": int, "height": int, "lit_pixels": int, "sha256": str,
             "bars": dict}
FINAL_KEYS = {"accept_enabled_in_first_screenful": bool, "read_steps": int, "rows_in_order": list, "action_layout": str,
              "intermediate_shot": bool, "rights_frame_required": bool, "controls_stable": bool, "font_scale": str,
              "focus_at_final": str, "accept_ready_label": bool, "coverage_proof": str}


def empty_paths(value, path: str) -> list[str]:
    """Every None or empty string, list or object at any depth, lists included. False and 0 are values, not gaps."""
    if isinstance(value, dict):
        if value:
            return [p for key, item in value.items() for p in empty_paths(item, f"{path}.{key}")]
    elif isinstance(value, (list, tuple)):
        if value:
            return [p for i, item in enumerate(value) for p in empty_paths(item, f"{path}[{i}]")]
    elif value is not None and value != "":
        return []
    return [path]


def require_typed(value: dict, keys: dict, where: str) -> None:
    """Each key present with exactly that type (a bool is not an int)."""
    bad = [k for k, kind in keys.items() if type(value.get(k)) is not kind]
    if bad:
        raise cc.fail(f"missing or mistyped attestation in {where}: {bad}")


def box_ints(value) -> bool:
    return isinstance(value, (list, tuple)) and len(value) == 4 and all(type(v) is int for v in value)


def require_rights_frame(frame, where: str) -> None:
    require_typed(frame if isinstance(frame, dict) else {},
                  {"margin_px": int, "scroll_offset_px": int, "shows_whole": dict, "newly_proven": list}, where)
    area, margin = frame.get("area"), frame["margin_px"]
    if not box_ints(area) or margin <= 0:
        raise cc.fail(f"{where}: invalid scroller area or margin")
    for key, box in frame["shows_whole"].items():
        if (not box_ints(box) or box[1] < area[1] + margin or box[3] > area[3] - margin or box[0] < area[0]
                or box[2] > area[2] or box[1] >= box[3]):
            raise cc.fail(f"{where}: row {key} is not wholly inside the inset scroller")
    if not set(frame["newly_proven"]) <= set(frame["shows_whole"]):
        raise cc.fail(f"{where}: claims a row it does not show")
    if "overlap_with_previous_frame_px" in frame and not (
            type(frame["overlap_with_previous_frame_px"]) is int and frame["overlap_with_previous_frame_px"] > 0):
        raise cc.fail(f"{where}: frames do not overlap")


def require_final(form: str, tag: str, shot: dict, shots: dict) -> None:
    """The final approval of one flow: full expected rows, safe controls and, where required, its rights-frame references."""
    where, tv = shot["file"], form == "tv"
    require_typed(shot, FINAL_KEYS, where)
    expected = [[norm(t) for t in c] for c in RECEIVE_TV] if tag == "receive" else expected_columns(tv)
    required = (form == "tv" and tag == "100") or (form == "phone" and tag == "200")
    if (shot["rows_in_order"] != [row for column in expected for row in column]
            or shot["action_layout"] != ("stacked" if form == "phone" else "side-by-side")
            or not shot["controls_stable"] or not shot["accept_ready_label"]
            or shot["font_scale"] != ("2.0" if tag == "200" else "1.0") or shot["coverage_proof"] != COVERAGE_PROOF
            or shot["rights_frame_required"] is not required or shot["read_steps"] < 0
            or (type(shot.get("tv_instance_rows_aligned")) is bool) is not tv
            or ("tv_instance_rows_aligned" in shot) is not tv or ("rights_rows_proven_in" in shot) is not required):
        raise cc.fail(f"{where}: final approval evidence is incomplete or does not fit this flow")
    if not required:
        return
    proven = shot["rights_rows_proven_in"]
    if not isinstance(proven, dict) or set(proven) != set(rights_wanted(tv)):
        raise cc.fail(f"{where}: rights rows proven {sorted(proven or {})}, need {sorted(rights_wanted(tv))}")
    for key, name in proven.items():
        image = shots.get(name)
        if image is None or not name.startswith(f"{form}-{tag}-") or key not in image.get("rights_frame", {}).get("newly_proven", []):
            raise cc.fail(f"{where}: rights row {key} cites an image that does not prove it")


def require_focus(tag: str, shot: dict, accept: bool) -> None:
    where = shot["file"]
    if accept:
        require_typed(shot, {"focus": str, "keys_sent": list, "accept_pressed": bool}, where)
        keys = shot["keys_sent"]
        if shot["focus"] != TEXT["accept"] or shot["accept_pressed"] or keys[-1:] != ["KEYCODE_DPAD_RIGHT"]:
            raise cc.fail(f"{where}: Accept focus evidence is not the unpressed D-pad path")
    else:
        require_typed(shot, {"focus": str, "reach_reject_key_count": int, "focus_trail": list}, where)
        keys = shot.get("keys_sent_to_reach_reject", [])
        if shot["focus"] != TEXT["reject"] or shot["reach_reject_key_count"] != len(keys):
            raise cc.fail(f"{where}: Reject focus evidence does not match its keys")
    if not all(k in ("KEYCODE_DPAD_DOWN", "KEYCODE_DPAD_LEFT", "KEYCODE_DPAD_RIGHT") for k in keys):
        raise cc.fail(f"{where}: a key other than D-pad navigation was sent")


RELEASE_KEYS = {"version_code": str, "version_name": str, "variant": str, "debuggable": bool, "signer": str, "play_build": bool,
                "test_certificate_sha256": str, "unsigned_apk_sha256": str, "signed_apk_sha256": str,
                "fixture_in_dex_or_manifest": bool, "launcher_unlinked_shots": int}


def require_builds(record: dict, form: str, shots: dict) -> None:
    """The release claim must be what it says (a fixture-free, non-Play, test-signed release) and the images must match it:
    only the release path shows real activities; every other shot shows the debug-only fixture activity."""
    release, debug = record["release_build"], record["debug_build"]
    require_typed(release, RELEASE_KEYS | {"target_sdk": int}, "release_build")
    require_typed(debug, {"variant": str, "apk_sha256": str, "target_sdk": int}, "debug_build")
    if not MIN_APP_TARGET <= release["target_sdk"] == debug["target_sdk"] <= 999:
        raise cc.fail("APK targets must match and meet the unified mobile floor")
    hashes = [release["test_certificate_sha256"], release["unsigned_apk_sha256"], release["signed_apk_sha256"], debug["apk_sha256"]]
    if (release["variant"] != "release" or release["debuggable"] or release["play_build"] or release["signer"] != TEST_SIGNER
            or release["fixture_in_dex_or_manifest"] or debug["variant"] != DEBUG_VARIANT
            or not all(re.fullmatch(r"[0-9a-f]{64}", h) for h in hashes) or len(set(hashes)) != len(hashes)):
        raise cc.fail("release/debug build evidence contradicts a fixture-free, test-signed, non-Play release")
    if record["launcher"] != launcher_evidence(form):
        raise cc.fail("launcher evidence is not the explicit shell start and this form's resolved launcher")
    wanted = release_states(form)
    captions = {state for _, state in wanted.values()}
    released = {name: (shot["foreground"], shot["state"]) for name, shot in shots.items()
                if shot["foreground"] != FIXTURE or shot["state"] in captions}
    if released != wanted or release["launcher_unlinked_shots"] != 1:
        raise cc.fail("screenshots do not separate the release path from the debug fixture shots")


def require_accept_observations(shots: dict) -> None:
    """The TV Accept record holds command order, observed states, host waits and the explicit unknowns, and no other claim."""
    names = ("tv-accept-after-right-center.png", "tv-accept-after-longpress-center.png", "tv-accept-after-center.png")
    for name, command in zip(names, ACCEPT_COMMANDS):
        if shots[name].get("accept_command") != command:
            raise cc.fail(f"{name}: does not record the command that preceded it")
    where = names[-1]
    record = shots[where].get("accept_observations")
    if not isinstance(record, dict) or set(record) != {"cases", "unknown"} or record["unknown"] != list(ACCEPT_UNKNOWN):
        raise cc.fail(f"{where}: Accept observations must be the cases and the explicit unknowns only")
    cases = record["cases"]
    observed = (OBSERVED_APPROVAL, OBSERVED_APPROVAL, OBSERVED_LINKED)
    if not isinstance(cases, list) or len(cases) != 3:
        raise cc.fail(f"{where}: expected three commands")
    for i, case in enumerate(cases):
        keys = {"command", "observed_after"} | ({"host_wait_before_s"} if i else set())
        if (not isinstance(case, dict) or set(case) != keys or case["command"] != ACCEPT_COMMANDS[i]
                or case["observed_after"] != observed[i]):
            raise cc.fail(f"{where}: command {i + 1} is not the recorded order and observed state")
        if i and not (type(case["host_wait_before_s"]) is float and case["host_wait_before_s"] >= ACCEPT_WAIT_S):
            raise cc.fail(f"{where}: command {i + 1} lacks its host-side wait")


# TV shot after each answered dialog -> (button answered, the only key sequence that answers it).
DIALOG_ANSWERS = {name: ("button2", ["KEYCODE_DPAD_CENTER"]) for name in ("start-cancelled", "clear-block-cancelled", "forget-cancelled")} | {
    name: ("button1", ["KEYCODE_DPAD_RIGHT", "KEYCODE_DPAD_CENTER"]) for name in ("clear-block-cleared", "forget-forgotten")}


def require_dialog_answers(shots: dict) -> None:
    for name, (answered, keys) in DIALOG_ANSWERS.items():
        where = f"tv-{name}.png"
        if shots[where].get("dialog_remote") != {"answered": answered, "keys_sent": keys}:
            raise cc.fail(f"{where}: the dialog was not answered by the expected remote keys")


def require_attested(record: dict, staged: pathlib.Path) -> None:
    empty = empty_paths(record, "provenance")
    if empty:
        raise cc.fail(f"missing attestations: {empty}")
    require_typed(record, RECORD_KEYS, "provenance")
    form = record["form_factor"]
    if form not in PROFILES:
        raise cc.fail(f"unknown form factor {form!r}")
    shots: dict[str, dict] = {}
    for i, shot in enumerate(record["screenshots"]):
        require_typed(shot if isinstance(shot, dict) else {}, SHOT_KEYS, f"screenshots[{i}]")
        name = shot["file"]
        require_typed(shot["bars"], {"first_content_top_px": int, "last_content_bottom_px": int, "screen_height_px": int,
                                     "note": str}, name)
        if (not re.fullmatch(r"[a-z0-9][a-z0-9-]*\.png", name) or name in shots or shot["width"] <= 0 or shot["height"] <= 0
                or shot["lit_pixels"] < MIN_LIT_PIXELS or not re.fullmatch(r"[0-9a-f]{64}", shot["sha256"])):
            raise cc.fail(f"invalid screenshot attestation: {name!r}")
        path = staged / name
        if path.is_symlink() or not path.is_file():
            raise cc.fail(f"{name}: no such captured file")
        if hashlib.sha256(path.read_bytes()).hexdigest() != shot["sha256"]:
            raise cc.fail(f"{name} changed after capture")
        if "rights_frame" in shot:
            require_rights_frame(shot["rights_frame"], name)
        shots[name] = shot
    got = list(shots)
    candidates = [expected_shots(form, False), expected_shots(form, True)]
    if got not in candidates and not any_optional_subset(form, got):
        raise cc.fail(f"screenshot set {got} is not an expected set {candidates}")
    if not form_matches(form, record["observed_device"]):
        raise cc.fail("observed device does not match the form factor")
    require_builds(record, form, shots)
    if form == "tv":
        require_accept_observations(shots)
        require_dialog_answers(shots)
    recorded = record.get("accept_input_instrumentation")
    if (form == "tv") != (recorded is not None):
        raise cc.fail("the TV record, and only the TV record, carries the input instrumentation")
    if form == "tv":
        require_typed(recorded, {"test_class": str, "test_apk_sha256": str, "cases": list, "passed": list, "limits": str},
                      "accept_input_instrumentation")
        if (not re.fullmatch(r"[0-9a-f]{64}", recorded["test_apk_sha256"])
                or recorded != input_evidence(recorded["cases"], recorded["test_apk_sha256"])):
            raise cc.fail("input instrumentation summary does not follow from its case records")
    for name, shot in shots.items():
        flow = re.fullmatch(rf"{form}-(100|200|receive|accept)-(approval-final|approval-intermediate|focus-reject|focus-accept)\.png", name)
        if not flow:
            continue
        tag, kind = flow.groups()
        if kind == "approval-final":
            require_final(form, tag, shot, shots)
        elif kind == "approval-intermediate":
            require_typed(shot, {"hint_in_view": bool}, name)
        else:
            require_focus(tag, shot, kind == "focus-accept")


def any_optional_subset(form: str, got: list[str]) -> bool:
    """True when `got` is the required set in order, plus any of the optional approval shots (intermediate, rights frame).

    Optional shots may come in either order between the initial and final shots, so only the required names keep their order.
    """
    full = expected_shots(form, True)
    optional = {n for n in full if OPTIONAL_SHOT in n or RIGHTS_SHOT in n}
    optional |= {n.replace(".png", f"-{i}.png") for n in optional if RIGHTS_SHOT in n for i in range(2, len(TV_RIGHTS_KEYS) + 1)}
    required = [n for n in full if n not in optional]
    return len(got) == len(set(got)) and [n for n in got if n not in optional] == required and set(got) - set(required) <= optional


def write_sums(staged: pathlib.Path) -> None:
    lines = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n" for p in sorted(staged.iterdir()) if p.name != "SHA256SUMS"]
    (staged / "SHA256SUMS").write_text("".join(lines))


def run(form: str, out: pathlib.Path) -> None:
    if form not in PROFILES:
        raise cc.fail(f"unknown form factor {form!r}")
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise cc.fail("this script owns and kills the adb server and emulator; it runs only on a CI runner")
    head = os.environ.get("HEAD_SHA", "")
    if not re.fullmatch(r"[0-9a-f]{40}", head):
        raise cc.fail("HEAD_SHA must be the 40-hex commit under test")
    if subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=es.ROOT, text=True).strip() != head:
        raise cc.fail("checkout is not HEAD_SHA")
    logs, evidence = out / "logs", out / "evidence"
    if evidence.exists():
        raise cc.fail(f"{evidence} already exists")
    logs.mkdir(parents=True, exist_ok=True)
    work = pathlib.Path(tempfile.mkdtemp(prefix=f"conspect-{form}-ci-"))
    try:
        staged = work / "evidence"
        staged.mkdir()
        record = collect(form, head, work, staged, logs)
        require_attested(record, staged)
        (staged / "provenance.json").write_text(json.dumps(record, indent=2) + "\n")
        write_sums(staged)
        shutil.move(staged, evidence)
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: ci_capture_shell.py <phone|tablet|tv> <out-dir>", file=sys.stderr)
        return 2
    try:
        run(argv[0], pathlib.Path(argv[1]))
    except (OSError, subprocess.SubprocessError, zipfile.BadZipFile) as exc:
        print(f"[shell-capture] FAIL[system]: {exc}", file=sys.stderr)
        return 1
    except es.Fail as exc:
        print(f"[shell-capture] FAIL[{exc.code}]: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
