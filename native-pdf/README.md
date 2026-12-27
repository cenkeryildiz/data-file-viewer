# PDF engine

The program behind the PDF editor of
[Data File Viewer](https://github.com/cenkeryildiz/data-file-viewer), written in
Rust. The extension starts it as a separate process and talks to it over standard
input and output. It reads, searches, draws and edits PDFs, and writes every result
to a new file that it reads back before reporting success. It never writes the
original and never uses the network.

| Crate | What it does |
| --- | --- |
| `crates/dfv-pdf` | The worker program: sessions, scheduling and messages. |
| `crates/engine` | Text, paragraph, picture, form, tag and page editing, search, redaction, export and recovery. |
| `crates/math` | LaTeX formulas drawn as vector shapes. |
| `crates/protocol` | The message format shared with the extension. |
| `crates/quartz` | Page drawing by macOS on Apple silicon. |

## Build and test

Use the Rust version named in `rust-toolchain.toml`. The first build downloads the
dependencies.

```sh
cargo build --release --locked -p dfv-pdf
cargo test --release --locked --workspace
```

Some tests need fonts from a TeX Live installation and pass without checking
anything when those are missing. Only macOS on Apple silicon is tested.

`scripts/stage-vsix.sh build-pdf` in the extension names the engine commit it was
built from. That commit is in a private repository with the development history;
the files here are the same sources.

## Built on

- [pdfcraft](https://github.com/storytold/pdfcraft) (MIT or Apache-2.0) supplies the
  PDF object model, content streams, fonts, drawing, annotations and compression.
  It is used unchanged at the commit pinned in `Cargo.toml`, together with its
  patched copies of [hayro](https://github.com/LaurenzV/hayro),
  [lopdf](https://github.com/J-F-Liu/lopdf) and `vello_common`.
- RaTeX by erweixin (MIT) lays out formulas. Modified copies are in
  `crates/math/vendor`; each has a `NOTICE.md` listing the changes, and the outlines
  added from MathJax's New Computer Modern font keep their own licences there.
- The [Inter](https://github.com/rsms/inter) typeface (SIL Open Font License 1.1) is
  the last fallback for missing letters.

The complete licence list of the shipped program is in
`native/pdf-third-party-licenses.txt` of the extension.

## License

MIT, except for the parts named above, which keep their own licences.
