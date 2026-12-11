# Roadmap

What is done, what is next, and what each thing is waiting on. The design
reasoning behind the decisions here lives in [docs/decisions.md](docs/decisions.md).

## v0.1.0 — released

A read-only viewer that opens PDF, EPUB, CBZ, CBR (with a helper) and images,
plus plain text and Markdown, in one window, from one 9 MB binary, on three
platforms.

- Tiled rendering with a zoom ladder and a 32-megapixel raster ceiling
- Render thread, stale-work cancellation, byte-budgeted tile cache
- Tabs, pinned tabs, per-tab reading position, session restore
- Text selection and copy, in-document search, drag and drop
- Global shortcut (`Ctrl+Alt+F`), single-instance handoff, second windows as
  separate processes
- Desktop registration on Linux and Windows — as a candidate, never seizing the
  default
- CI on three platforms: 50+ tests, dependency budget, binary-size gate,
  headless screenshots of the real interface
- Checksummed release archives for Linux x86-64, Windows x86-64, macOS arm64

Since v0.1.0 was cut: CBR opens in-process through the UnRAR decoder, so no
helper needs installing; the format router no longer mistakes a RAR header for
text, no longer sends a text file that happens to begin `BM` to the image
pipeline, and no longer calls a file binary because byte 512 landed inside a
character; and the numbers quoted on the landing page are now checked in CI.

## v0.2 — text that is not Latin — done

**Shaping.** `fontdue` is gone from `feather-text`; `harfrust` shapes,
`skrifa` scales outlines and `unicode-bidi` orders mixed-direction lines. Same
public API, so no caller changed.

Devanagari clusters form, `क्ष` comes out as one glyph instead of three
characters, matras are placed where the font's GPOS says, Arabic joins and sets
right-to-left, and a line that mixes scripts is drawn in the order Unicode
specifies. `tests/fixtures/devanagari.txt` renders in CI with the committed
face, and a page too small to contain glyphs fails the build.

Two things this milestone did *not* do, stated rather than implied:

- **Font fallback, now implemented (basic).** `TextRenderer` keeps the primary
  face and up to 32 system faces; a run is segmented by which face carries each
  character, so a missing glyph falls through to a face that has it instead of
  drawing blank. Cluster shaping still happens per segment, and faces are tried
  in load order.
- **Colour and bitmap glyphs.** Emoji and other bitmap glyphs now fall back to the
  font's embedded strikes (CBDT/CBLC, sbix, PNG and masked) and blit their
  decoded pixels. COLR/CPAL vector colour glyphs are not yet painted.
  Hinting is now enabled in `feather-text`: a face that carries TrueType or
  CFF instructions gets them applied per glyph per size, falling back to the
  unhinted outline when the face has none or the hinter refuses.

*Measured, release build, this machine:* a page of reflowed Latin text renders
in 14.6 ms, the Devanagari fixture in 20.4 ms — both well inside the §8 page
budget. The old numbers in the README were for PDF pages and are not
comparable.

## v0.3 — selectable PDFs — done

> **The README contradicted this section until 2026-12-11.** It said "PDF cannot yet,
> because hayro hands back a page image" — true before v0.3, false since. Found by
> reading the code rather than the README. If a later cycle is tempted to trust the
> README's limits, this note is why it should not.


**Text extraction.** `feather-pdf` now runs the page's content stream through
hayro's interpreter with a collecting device, maps each glyph through its
font's encoding (`Glyph::as_unicode`), and emits the same `TextLayer` the
reflowable pipelines produce. Selection and search work in PDF without anything
above `feather-pdf` changing — `feather text paper.pdf` prints the page text.

*Done when:* `feather text paper.pdf` prints the page text. Verified on
`tests/fixtures/minimal.pdf` ("Feather - M0 spike" / "one page, drawn by hayro").

Two things this milestone did *not* do, stated rather than implied:

- **Word grouping is whitespace- and line-based.** A glyph run with no space
  between words merges into one `Word` only when it stays on one line; a run
  that changes line or moves backwards starts a new word. Kerning and ligatures
  are not re-segmented.
- **No font fallback, no rotation handling beyond hayro's.** Text in a rotated
  page uses hayro's initial transform; a page whose crop box is not the media
  box is handled by the same transform the rasteriser uses.

## v0.4 — the tray, done properly — done (Linux)

StatusNotifierItem over D-Bus (`ksni`, blocking feature) on Linux, `tray-icon`
on Windows and macOS (cfg-gated, not yet compiled in this environment). Menu:
Open, Summon, Quit. No GTK on any platform — the Linux backend is the D-Bus
portal-free StatusNotifierItem, so the "no system libraries" property holds.

*Limitation:* the Windows/macOS backend is wired in the manifest but has not
been built or tested here; the Linux path compiles and spawns the item.

## v0.5 — windows in one process

Extract `session`, `views`, `selection`, `cursor`, `viewport`, `window` and
`surface` into a `WindowState`; `App` holds a list of them plus the shared cache
and renderer. Mechanical, but a refactor of every method above it.

*Done when:* two windows share one tile cache, one render thread and one hotkey.

## v0.2.1 — the things a desktop app needs

- **An Open dialog.** Done: `o` raises the system file picker through `rfd`
  with the D-Bus portal backend on Linux (no GTK), so the "no system libraries"
  property holds. Filters cover every format the router reads.
- **No console window on Windows.** Done: `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`
  at the top of `crates/feather-app/src/main.rs`.

## Then, if it earns its place

- **Office read mode** — Tier 1 from the plan: parse to blocks, reflow, label it
  approximate. Never page-accurate.
- **EPUB images and light CSS** — currently text only.
- **Phrase search** — done. `TextLayer::find` now treats a needle with
  whitespace as a phrase and matches it across consecutive words, returning the
  starting word index of each hit; single-token needles keep their substring
  behaviour. `find_ranges` and `find_phrase` expose the covered word span for
  callers that want to select the whole phrase.
- **Dropbox** — browse and open a file from a linked Dropbox account. An OAuth
  app, a token store, and a network path in a viewer that has none of those; it
  is the first feature that would make "no cloud" untrue.
- **Multi-page selection** — needs a document-wide text order.
- **`.cbr` in the desktop MIME list** — one line, now that no helper is needed.
- **Lazy RAR extraction** — a comic is fully unpacked on open, so a 25 MB CBR
  costs ~1.5 s before page one appears. The fix is unrar's single-file API:
  open once, pull the page asked for.

## Housekeeping, not features

- Generate and commit `Cargo.lock`, then restore `--locked` in the release build.
- Code signing: a Windows certificate and an Apple Developer ID. Money, not code.
  Until then both platforms warn on first run.
- A pixel-diff baseline for the CI screenshots, if the size check proves too
  coarse.
- Keep the documentation honest automatically — the dependency count and the
  quoted binary size are already asserted against the landing page.

## Not planned

Printing, annotation, editing, cloud sync, plugins, telemetry, an updater, a
settings window, Office formats at page fidelity.

## What v1.0 would mean

Every format in the router selectable and searchable; complex scripts correct;
no deferred feature that a reader would notice; releases signed.
