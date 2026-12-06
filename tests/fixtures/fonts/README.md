# The test face

`DejaVuSans-subset.ttf` is a subset of DejaVu Sans — ASCII plus the em dash,
right single quote, ellipsis and é — cut down from 741 KB to 37 KB with
`fontTools.subset`.

It exists so that a rendering test can be *deterministic*. The same page scored
0% against a baseline rendered on a developer machine and 14% on a CI runner,
because the two machines had different fonts installed. A pixel comparison needs
one face, fixed, in the repository.

Point the viewer at it with:

```sh
FEATHER_FONT=tests/fixtures/fonts/DejaVuSans-subset.ttf feather-viewer --screenshot out.png tests/fixtures/latin.txt
```

## The Devanagari face

`NotoSansDevanagari.ttf` is Noto Sans Devanagari, the variable font Google
ships (`wdth`, `wght`), loaded at its default instance. It is 627 KB, which is
large for a fixture, and it is here for one reason: a shaping test needs a face
whose GSUB and GPOS tables do the work a shaper is supposed to do. With it,
`क्ष` comes out as one glyph and `कि` puts its matra where Devanagari puts it.

```sh
FEATHER_FONT=tests/fixtures/fonts/NotoSansDevanagari.ttf \
  feather render tests/fixtures/devanagari.txt 1 -o page1.png
```

CI renders `tests/fixtures/devanagari.txt` through this face on every push and
fails if the resulting page is small enough to be blank. That is the whole
acceptance test for shaping: a page of glyphs, or a build that says so.

## The emoji face

`NotoColorEmoji-subset.ttf` is a subset of Noto Color Emoji (CBDT/CBLC) cut
down to three glyphs (😀 🚀 ❤) with `fontTools.subset`. It exists so the
bitmap-glyph path in `feather-text` has a deterministic fixture in CI: a
test asserts that these glyphs draw ink, which they could not before the
bitmap-strike fallback was implemented.

## Licence

`NotoSansDevanagari.ttf` is under the SIL Open Font License 1.1 — the full text
is in `LICENSE-OFL.txt`, and the copyright line it requires is the one in that
file: Copyright 2022 The Noto Project Authors. The OFL permits use, modification
and redistribution, including bundling the font with software, provided the
licence travels with it and the font is not sold on its own.

DejaVu fonts are under the Bitstream Vera licence, which permits modification and
redistribution provided the copyright notice travels with the font. It does, in
the font's own name table, and this notice restates it:

> Copyright (c) 2003 by Bitstream, Inc. All Rights Reserved. Bitstream Vera is a
> trademark of Bitstream, Inc. DejaVu changes are in the public domain.
