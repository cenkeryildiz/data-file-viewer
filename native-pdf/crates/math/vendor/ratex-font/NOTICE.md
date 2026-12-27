# Isolated font-profile experiment

This is a source-controlled copy of RaTeX's `ratex-font` 0.1.14, upstream
commit `08cae05377938391117913ca4f278e6a3ffb6a8a`. Original source hashes are
in `UPSTREAM.json`. RaTeX source is Copyright (c) erweixin, MIT; see `LICENSE`.
The installed Cargo registry and production worker dependencies are unchanged.

Local modifications add 267 paired metrics/outline entries from the installed
`@mathjax/mathjax-newcm-font` 4.1.3 SVG `normal` and `largeop` tables: Main-Regular ASCII and
Greek, Math-Italic Latin and Greek, the original three ellipsis symbols,
and product/integral operators in Size1-Regular and Size2-Regular.
Sixteen finite parenthesis variants reuse the two existing natural glyphs and
add fourteen outlines from the pinned normal, smallop,
largeop and size3-size7 tables plus delimiter thresholds. Their separate lookup
does not alter any of the original 267 glyph mappings. Stacked forms use a separate default-off profile; explicit size/style/font
contexts retain baseline behavior.

Metrics preserve the distinction between advance width, italic correction and
skew. Mathematical Unicode aliases use the same outline/metric pair; the
reserved U+1D455 scalar remains refused (italic h is U+210E).

ASCII circumflex, grave and tilde remain on the original font because RaTeX
also uses those scalar slots for math accents. The font profile cannot infer
that semantic role from FontId/codepoint alone. Other faces, unqualified size variants and
unlisted glyphs retain upstream metrics and bundled KaTeX outlines. Do not
claim complete NewCM support from this profile. The probe's script-spacing
adapter is separately qualified only for horizontal text/display spacing on one profiled
glyph or one-character text run; nested sizes and vertical positions remain limited.

The three original metrics tests for Main-Regular a/A/space now assert the
pinned NewCM reference values with unchanged tolerances. Other font-table
tests retain their upstream checks; original source hashes remain recorded.

MathJax's package declares Apache-2.0. New Computer Modern is derived from
Latin Modern and TeX Gyre; font material is accompanied by the GUST Font
License and LPPL 1.3c supplied with the existing qualified renderer. These
license texts are retained in `licenses/`. The original font data, its package
version, glyph design and source attribution remain identified here; only
its command representation is converted to Rust constants.

The installed normal-face font records the following attribution:

Copyright (c) 2024 MathJax, Inc. (www.mathjax.org).
Original copyright: (C) 2019-2021 Antonis Tsolomitis.
This work is released under the GUST Font License.

Regenerate from the existing font package from `experiments/native-math`:

```sh
node tools/generate_newcm.mjs node_modules/@mathjax/mathjax-newcm-font vendor/ratex-font/src/newcm.rs
cargo fmt --all
```

The generator uses Node because its input is a JavaScript font module. The
probe consumes native Rust constants; it never loads JavaScript at runtime.

The stacked profile adds six pinned normal-table end/extender glyphs. The middle
outlines are checked as the exact axis-aligned rectangles before using the
clipped affine form; no arbitrary curve clipping is inferred. The layout uses
the existing native path emitter with a constant number of pieces at any height.

The opt-in normal-text Turkish profile adds twelve separate scalar mappings: eleven
from hash-pinned dynamic/latin.js normal data and dotless i from pinned normal.js.
The global glyph lookup, including MainRegular, stays unchanged; no
bold/italic/typewriter/sans mapping is aliased to normal. Dynamic data is
extracted only after source verification in a build-time VM without IO, runtime
code generation or a loaded font engine; no JS dependency enters the worker.
