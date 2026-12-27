# Isolated Unicode text provenance

Source-controlled copy of installed ratex-parser0.1.14, copyright erweixin, MIT.
UPSTREAM.json records original source/tests/manifest hashes and VCS identity.
Registry and production dependencies are unchanged. The original precomposed
Unicode scalar is retained as optional runtime-only Accent metadata in text
mode. Explicit/combining accents and math mode carry no such provenance. Serde
skips this field, so old serialized shapes stay stable and deserialization fails
closed to no provenance. Layout consumes it only under a separate experimental
normal-text option and a qualified glyph profile; other roles keep baseline.
