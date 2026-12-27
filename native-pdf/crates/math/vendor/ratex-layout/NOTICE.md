# Isolated array-row policy experiment

Source-controlled copy of installed RaTeX ratex-layout 0.1.14, Copyright (c)
erweixin, MIT (LICENSE). UPSTREAM.json records original source/test hashes and
upstream commit. Registry and production worker dependencies remain unchanged.

The default-off LayoutOptions.reference_array_rows switch applies reference row
metrics during unruled array/aligned construction, before enclosing delimiter
selection. Simple-cell ordinary arrays and matrices also opt into partial solid outer borders
and single internal rules with independently qualified reference spacing,
thickness and dash phase. Typed matrix layouts use default frame spacing only
when an outer border exists; internal-only rules add no outer padding. The
existing legacy outer-darray workaround is excluded in the probe, without new
source-text recognition. A box-level flag carries that policy to display emission. It is an experiment opt-in, not a user setting. Explicit row
gaps/stretch/tags, full/dashed outer frames, repeated rules, complex cells,
tight styles and untyped/unsupported array kinds
keep the original policy. Probe tests qualify the switch and default behavior;
51 upstream library unit tests pass with the paired font dependency. Upstream
integration tests are retained as provenance and are not silently claimed as a
separately qualified KaTeX parity suite.

The separate default-off reference_parentheses switch pairs finite NewCM
parenthesis metrics and outlines before enclosing layout, using the pinned
symmetric delimiter thresholds. Both options survive style/color derivation.
Explicit sizing/font wrappers, tight styles, non-parenthesis delimiters preserve upstream behavior. No production dependency or
registry file is changed.

The separate default-off reference_stacked_parentheses switch uses the same
finite profile and, above its threshold, pinned top/middle/bottom pieces with
0.07em overlap and the reference symmetric baseline. A single bounded middle
rectangle replaces the reference's clipped scaled rectangle. Non-parenthesis,
explicit-size/font and tight contexts keep upstream behavior. Raw reference
campaigns remain unchanged; a separate canonical-normalized diagnostic exposes
the SVG reader's nested-viewport limitation without replacing those oracles.

The default-off reference_text_unicode profile consumes runtime-only parser
provenance for precomposed normal-text glyphs with paired qualified metrics and
outlines. Explicit/combining accents, math mode and unqualified font roles keep
accent layout; source strings/macros are not rewritten. Parser serialization
remains unchanged. The controlled parser copy retains the original version.
