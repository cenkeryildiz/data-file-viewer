# Data File Viewer

A VS Code extension for opening, querying, plotting and safely editing data
files, with a native PDF editor alongside. Everything runs locally in bundled
Rust workers: installing it needs no Python, Conda, Cargo, Node DuckDB binding,
MATLAB or Office.

- **Data files:** `.duckdb`, `.parquet`, `.csv`, `.dta` (Stata),
  `.arrow`/`.arrows`/`.feather` (Arrow IPC), `.xlsx`, `.xlsb`, `.ods`, `.xls`,
  `.db`/`.sqlite` (SQLite), kdb+ tables and `.mat` (MATLAB, including v7.3).
  A sidebar lists the tables, a SQL box queries them, and a grid shows the
  result with sorting, filters, column statistics, charts and cell editing.
- **PDF files:** read, search, annotate, draw comments, edit text and
  paragraphs, insert and edit formulas, manage bookmarks, links, headers,
  footers and watermarks, count words, anonymise and redact, and reorganise
  pages. Every change is written to a new, verified copy; the original PDF is
  never modified.

## Platforms and installation

| Platform | Status |
| --- | --- |
| macOS Apple silicon (arm64) | Supported |
| Windows x64 | Supported |
| macOS Intel, Linux, Windows arm64 | Unqualified: no package is published |

Download the VSIX for your platform from the
[latest release](https://github.com/cenkeryildiz/data-file-viewer/releases/latest),
then run **Extensions: Install from VSIX…** in VS Code, or:

```sh
code --install-extension data-file-viewer-<version>-<platform>.vsix
```

Each release binds the VSIX checksum to its exact source commit. Data files
and existing `dataFileViewer` settings are kept across upgrades. Opening data
requires Workspace Trust.

## Opening files

| Format | Opens on double-click | Editable |
| --- | --- | --- |
| `.duckdb` | Yes | Yes |
| `.parquet` | Yes | Yes |
| `.csv` | Yes | Yes |
| `.arrow` / `.arrows` / `.feather` | Yes | Yes |
| `.xlsx` | Yes | Yes, one cell at a time |
| `.xlsb`, `.ods`, `.xls` | Yes | No (read-only) |
| `.sqlite` | Yes | Yes |
| `.db` | No: use **Open With… → Data File Viewer (SQLite)** | Yes |
| `.dta` (Stata) | Yes | No (read-only) |
| kdb+ table files (inside a `…_kdb/` folder) | Yes, inside VS Code | No (read-only) |
| `.mat` (MATLAB) | Yes | No (read-only) |
| `.pdf` | No: use **Open With… → PDF editor** | Into a new copy |

`.db` is deliberately not claimed automatically, because many unrelated
formats use that extension. The PDF editor is registered as an optional
editor, so it never replaces your default PDF viewer unless you raise its
priority. Right-click any supported file and choose **Open in Data File
Viewer** to open it explicitly.

Single-table formats (`.parquet`, `.csv`, `.dta`, Arrow) appear as one sidebar
entry named after the file. The first table is previewed as soon as a file
opens (`SELECT * FROM "<table>" LIMIT 100`); turn this off with
`dataFileViewer.previewFirstTableOnOpen` if very large files should open
without running a query.

### Arrow IPC: `.arrow`, `.arrows` and `.feather`

Both Arrow encodings open: the **stream** encoding (`polars write_ipc_stream`,
pyarrow `RecordBatchStreamWriter`) and the **file** encoding (Feather V2, the
`ARROW1` magic, written by `pyarrow.feather.write_feather`, `polars write_ipc`
and `pandas to_feather`). Which one a file is comes from its first bytes, not
its name. Feather files are converted a record batch at a time, so peak memory
is one batch rather than the whole table, and saving writes the file encoding
back, so pyarrow and pandas can still read the result.

A truncated stream is refused rather than shown as an empty table: the viewer
checks for the end-of-stream marker before reading, because a cut-off stream
otherwise reads as zero rows with the right column headers. A table that truly
has no rows still carries the marker and opens normally. Unsupported
compression codecs are refused by name.

### Spreadsheets

A worksheet is a page, not a table: a title, perhaps a legend, one or more
tables and footnotes beneath them. A workbook therefore gives you two kinds of
object.

**The sheet exactly as the file holds it.** Every declared row and column from
A1, all values as text, columns named by their letters. Grid row 7 is row 7 of
the spreadsheet; nothing is promoted to a header or hidden.

**The tables found inside it**, in their original cells. Each detected table
gets its own sort, text-filter, statistics and plot controls on its header
cells, and operating on one table never moves or filters its neighbour.
Detected tables are typed (numbers are numbers) and addressable in SQL as
`Sheet · Table 1`, `Sheet · Table 2`. A sheet is split on blank rows and blank
columns, so two side-by-side tables stay two tables. Set
`dataFileViewer.sheetTables` to `rows` to split on rows only, or `off` to turn
detection off. On a raw worksheet, **Use as table** lets you choose a header
row (or none) to correct detection without writing to the workbook.

**Named ranges and Excel tables.** Static defined names (workbook- or
sheet-scoped absolute rectangles) and the workbook's declared tables
(`xl/tables`) are listed as SQL targets. Names keep every row of their range
with no header inferred. Dynamic, relative, external, union, invalid or
over-budget names are listed as unavailable with the reason.

**Error cells** such as `#DIV/0!`, `#N/A`, `#REF!` and `#VALUE!` never stop a
sheet from opening. In detected tables they read as empty and the column keeps
its real type; the sheet is named in a warning. The texts treated as "no
value" are set by `dataFileViewer.nullText`.

**Opening is lazy.** Opening a workbook binds every sheet without reading it;
a sheet is decoded and its tables found only when you open that sheet, and
inactive sheets stay unread. Decoded sheets share one 128 MiB cache; a larger
sheet is re-read when needed, and restoring several tables of one sheet decodes
it once.

**Editing `.xlsx` cells.** Nothing is regenerated: the workbook is unzipped,
the single `<c>` element of the edited cell is rewritten inside its worksheet
XML, and the package is zipped back. Other sheets, formulas, styles and number
formats stay byte-identical. The row is located twice, independently (by
DuckDB matching the row's values and by finding the header row in the file),
and the cell must still hold what the grid showed; if the readings disagree,
the edit is refused and the file is untouched. A formula in the edited cell is
replaced by the value you typed, and text is written as an inline string.

- **Data validation:** if the edited cell has a validation rule, the rule's
  stored text is shown and the edit is saved only after you confirm that
  edit. The confirmation is recorded (as a digest, never the value) in the
  edit receipt. Malformed or extension rules whose coverage cannot be
  determined block the edit.
- **Protected sheets** refuse edits.

**Formula inspector.** Double-click, Enter or F2 on a formula cell opens a
read-only inspector: the stored formula text exactly, its cached result, and
its precedents highlighted in colour (same-sheet cells, ranges, rows and
columns; other sheets listed with a jump; static names resolved; structured
references through the workbook's tables). Shared and array formulas show the
master formula translated to the cell. External references, `INDIRECT`,
`OFFSET` and other dynamic references are shown as text with the reason they
cannot be traced. Nothing is recalculated and the workbook is never marked
changed. On value cells, double-click still edits.

**`.xlsb`, `.ods` and legacy `.xls`** open read-only (values), with an edit
refusal naming the format. Upstream cell limits apply (1 million cells for
`.xlsb` and `.ods`, 4 million for `.xls`); imports that would skip or repair
values are refused rather than shown altered.

**Password-protected workbooks** open read-only after a password prompt. The
password is used only to open the file and is never written to disk, logs,
settings, drafts, receipts or recovery files. A wrong password is refused
without revealing anything about the content. The prompt states when the
encrypted package's integrity cannot be verified. Encrypted `.xls`/`.ods` and
unsupported encryption schemes are refused by name.

**Archive safety.** Workbook packages are checked before parsing: 256 MiB
compressed, 512 MiB inflated, 256 MiB per part, 10,000 entries and 10 million
declared cells per sheet. Unsafe archive paths and XML entity declarations are
rejected. Sparse sheets with widely separated cells can still use substantial
memory within the cell limit.

### kdb+ tables

kdb+ splayed table files (for example `Raw_Data` inside `MyData_kdb/`) are
read directly in their own format, with no conversion, and never modified.
You can browse, sort, query and inspect statistics; editing is not available.
Because kdb+ files have no extension, double-clicking from Finder or Explorer
needs a per-file "Open with Visual Studio Code" association; dragging the file
onto VS Code works without setup.

### MATLAB `.mat` files

`.mat` files open read-only without MATLAB or Python: Level-5 (v6/v7) and
v7.3 (HDF5). Browse numeric and logical arrays, exact large integers, complex
values, text, sparse coordinates, cells and structs. Dimension controls select
an N-D slice, and catalogs and children are paged, so large variables are
never fully densified. v7.3 metadata is read without decompressing whole
datasets, decompression is capped, and corrupt chunks, cyclic or dangling
references and index overflow are refused. MAT v4 and MATLAB object values are
unsupported; recognised object classes appear as metadata marked unsupported.
Refresh reopens the source and drops handles from the previous version.

## Working with data

### Grid: sorting, statistics and NULLs

- **Sort** by clicking a column header's sort button (again to reverse). With
  a `LIMIT`, sorting re-sorts the full matching data first, so "top 10 by X" is
  the true top 10. Sorting follows the column's type: numbers numerically (even
  beyond JavaScript's exact range), dates chronologically, NULLs last, and text
  in natural alphabetical order (`apple` before `Zebra`, Turkish `ç ı ö ş ü`
  where expected, `item9` before `item10`).
- **Column statistics** are computed on demand across the whole column, not
  just the visible rows: minimum, maximum, average and 5th/95th percentiles for
  numeric and date columns; NULL count, distinct count and the 20 most frequent
  values otherwise. Average and percentiles are shown to four decimal places;
  minimum and maximum are not rounded.
- **NULLs** are shown dimmed and in italics, distinct from an empty string or
  `0`.
- **Row counts:** the footer reads, for example, `146 of 146 rows shown`: rows
  visible and rows your query matches (ignoring a trailing `LIMIT`, respecting
  `WHERE`). The total fills in after the rows appear.
- **Cell inspector:** double-click a value cell to see its full value, with
  JSON highlighted. When the result is a plain `SELECT * FROM one_table`, the
  format is editable and Safe Mode is off, the same panel edits and saves the
  cell. Rows are matched by every column's value, so fully duplicated rows
  are updated together.

### SQL queries

The **Query table** selector lists the document's tables and their column
types. **Use in SQL** inserts a quoted query, and **Restore draft** returns to
your previous text. The **SQL** button on a detected table carries its current
filters, sort and row limit into the editor. Press **Run** to execute; a burst
of Run clicks keeps only the newest query.

Queries are read-only. The whole statement is checked, not its first word:
`select 1; drop table x` and `with x as (…) delete from t` are both refused,
while text values, comments and quoted names containing `;` or `update` are
fine. Ordinary SELECTs, CTEs, joins, aggregates, `EXPLAIN`, `DESCRIBE` and
`SUMMARIZE` work. SQL file and network access, extension loading,
configuration changes, internal catalogs and user-defined macros are blocked,
including through stored views. Functions are allowed only when every DuckDB
function of that name is a plain scalar or aggregate, so a few text functions
that share a name with a table function are unavailable (`repeat('x', 3)` →
use `rpad('', 3, 'x')`).

A year number is not a date boundary: for a DATE column write
`WHERE "Date" >= DATE '1990-01-01'`; for ISO date text,
`WHERE CAST("Date" AS DATE) >= DATE '1990-01-01'`. Invalid date text remains an
error rather than being silently dropped.

**Limits.** Queries run in a separate reader process with a 30-second
deadline, a 512 MB DuckDB memory limit and no disk spill. SQL text is limited
to 256 KiB, a single value to 4 MiB and a result to 100,000 rows and 32 MiB.
`dataFileViewer.maxResultRows` lowers the row cap; the footer reports
truncation. **Cancel** stops the reader. At most four readers are kept, and
idle ones are released when needed.

**Range previews** use one-based rectangles such as `A1:D929`; SQL-result
ranges require an outer `ORDER BY`.

### Calculated columns

Click **ƒ+** on a result or worksheet column header, enter a new column name
and a SQL expression (for example `price * quantity` or `ln(amount)`), review
the generated SQL, then press **Run**. The computed column appears directly
after the column you chose. It runs as a normal read-only query, so no file is
changed; your previous SQL is kept and **Restore draft** brings it back.
Duplicate or ambiguous names, stale results and anything other than a single
read-only expression are refused.

### Copy a result as a LaTeX table

**Copy as LaTeX** beside the result caption copies the whole current result
(not only the visible rows) to the clipboard as a `table`/`tabular` with
`\hline` rules, using only base LaTeX. Cells appear as the grid displays them,
numeric columns are right-aligned, the ten LaTeX special characters are
escaped, control and bidi characters are replaced, line breaks become spaces,
and non-ASCII text such as Turkish passes through unchanged. Results above 500
rows or 30 columns, or already capped by `dataFileViewer.maxResultRows`, are
refused with a message asking you to narrow the query; a partial table is never
copied. Nothing is written to any file. The button is disabled while a query
runs, without a result and after an error.

### Charts

A 📈 button on every numeric column header opens that column as a line chart in
a tab beside the grid; plotting another column redraws the same tab. The x axis
is, in order: the first `DATE`/`TIMESTAMP` column; otherwise a text column
named `Date` or `Datetime` (parsed as times when possible, otherwise drawn as
categories in table order, for labels such as `1996-1Q`). The **X axis** choice
beside the table picker plots against any other column instead: numbers on a
number line, dates on a time axis, other text as categories. Rows without an x
or y value are left out and counted in the chart heading. In worksheets,
numbers stored as text are read as numbers when the column also holds real
numbers and every text cell parses.

- **Drag** across the plot or use the scroll wheel to zoom; **double-click** or
  **⟲** resets. **∴** toggles between line and scatter, keeping the zoom and
  hidden series.
- At 3,000 visible points or fewer, markers and exact hover values appear;
  above that a crosshair remains for reading positions against the axes.
- The chart plots exactly the query on screen, including its `WHERE`, joins
  and `LIMIT`. Without a limit of its own, a query above
  `dataFileViewer.chartMaxPoints` (200,000) is refused with the real count
  rather than drawing a prefix.
- If the file's `sheet_metadata` table declares a frequency, axis and tooltip
  labels use it (`2020 Q1`, `2020 H2`, `Jan 2020`).
- The chart is always on a white background, styled to match the companion R
  plotting scripts, so the same series looks the same in both.

### Safe Mode, backups and edit receipts

Safe Mode is on by default and blocks editing. Turning it off first makes a
timestamped backup of the file; re-enabling it compares the data against that
backup and shows which tables changed. After a query, rows and cells changed
since the backup are highlighted in the grid. Above
`dataFileViewer.diffRowThreshold` rows (50,000) automatic highlighting is
skipped and a **Diff anyway** button runs it on demand. SQL stays read-only in
both modes; cell saves use a separate, host-controlled path that publishes a
verified copy and records a receipt.

### Live mode

For files another process is still writing, such as a small `*_hot.sqlite`
updated on every poll beside a `*.duckdb` of finalised rows:

- **Combined view.** Opening either half of such a pair attaches the other
  and adds a `<table>_combined` sidebar entry: a read-only union of finalised
  and still-forming rows, tagged with an `is_hot` column and ordered by the
  detected time column. The hot-file names are set by
  `dataFileViewer.hotFilePatterns`.
- **Static / Live toggle** above the grid reruns a read-only query whenever
  the file or its WAL/SHM sidecars change, reposting only when the result
  differs. Editing is locked while Live is on.
- **Interval** in seconds (minimum 0.25), pre-filled from a
  `live_poll_seconds` hint in `sheet_metadata` when present, otherwise from
  `dataFileViewer.liveRefreshIntervalMs` (2,000 ms).
- **Failures** mark the view stale (hover for the error) and retry with
  backoff; a hung tick times out; ticks step aside for your own queries.
  Turning Live off reconnects read-write unless the writer still holds the
  lock, which the status line then says.

## PDF editor

Open a PDF with **Open With… → PDF editor**. The toolbar has four workspaces:
**Read**, **Annotate**, **Edit** and **Organize**, with **Export** at the top
right. Every change goes through undo/redo history and is saved by exporting a
new PDF, which is re-read to verify it; the original file is never written.
Anything the editor cannot change correctly is refused with a message naming
the construct, never applied with a visually wrong result.

### Read

Page navigation, zoom (buttons, percentage entry, trackpad), text selection and
copying (Command-C on macOS, Ctrl-C on Windows).

**Find** (Command-F / Ctrl-F) matches across ligatures, hyphenated line breaks
and canonically equivalent characters, with Turkish and Greek-sigma case
folding, whole-word and case options. Search scopes include the detected
headings and comments. Headings are detected from the document's typography
and shown as an outline for navigation. The search index is kept within a
fixed memory budget and pages are prefetched in the direction you are reading.

**Word count** for the whole document, a page range or the selection.

### Annotate

- **Text markup:** the marking menu applies Yellow, Green, Blue, Pink, Purple,
  Underline or Strikethrough to the selection; the pen button keeps marking
  each new selection until you click it again or press Escape. **Add note**
  attaches a note to a selected passage.
- **Drawing comments:** box, ellipse, line, arrow, ink, text box, callout and
  stamp, drawn by dragging or placed from the keyboard. Selected comments can
  be moved, resized and restyled, and have replies and a review state.
  Comment text is ASCII; callouts on rotated pages are refused.

### Edit

- **Text and lines:** click outlined text, change a word or a whole line, then
  **Apply**. pdfTeX (LaTeX) documents are supported line by line.
- **Paragraph refill:** edit a paragraph and its lines are re-wrapped in the
  document's own font, with an on-page preview. A paragraph that would grow
  taller asks for permission first. A named Inter Regular fallback font is
  offered, and used only if you accept it, when the document's font lacks a
  needed glyph.
- **Formulas** (enable `dataFileViewer.formulaEditing`; off by default):
  **Insert Formula** typesets LaTeX math at a chosen point, size and colour;
  **Edit Formula** re-opens it, longer or shorter, with undo, redo and export.
  The formula is drawn as vector paths with no added fonts or invisible text,
  and its LaTeX source is stored with it so it can be edited again after
  reopening. Malformed LaTeX is refused; chemistry (`\ce`, `\pu`) is not
  available. Unsupported constructs are refused by name.
- **Replacing an existing pdfTeX formula** (same setting): select a formula
  written as text runs and replace it with your LaTeX, typeset to fit the
  freed space or refused. Formulas built with rules or drawn paths
  (fractions, radicals, strokes) are refused.
- **Bookmarks:** add, rename, retarget, move and delete outline entries, and
  promote detected headings to bookmarks, which happens only when you select
  and confirm them. External bookmark actions are preserved, never run.
- **Links:** add, edit and delete links to a page or a web or mail address.
  Links are never followed while editing.
- **Header, footer and page numbers**, and a removable **DRAFT/Preprint
  watermark**, over a chosen page range. Text the bundled font cannot show
  (including some Turkish characters in watermarks) is refused.

### Anonymise and redact

- **Anonymise** edits or clears the Info and XMP metadata and removes hidden
  content (attachments, JavaScript, hidden layers, chosen comments) into a new
  verified copy that lists what was removed.
- **Redact** removes the text, image and vector content under each mark in a
  new copy. It fails closed: where removal cannot be guaranteed (ExtGState
  fonts, some CMaps, rotated text), the whole redaction is refused rather than
  partly applied.

### Organize

- **Pages:** rotate, reorder and delete.
- **Reduce file size** removes superseded revisions and unused objects in a
  verified copy without lowering image quality; the size may stay the same.
- **Recover drafts:** unsaved edits are kept in extension-owned storage and
  restored after a restart or worker crash; individual drafts can be
  discarded. Power-loss durability is not guaranteed.
- **Clean recovery data** lists recovery entries left behind by editor
  sessions that have ended, with their count, size, date and source, and
  deletes them only after confirmation. Active, changed or unverifiable
  entries are kept. This frees disk space; it does not shrink a PDF.

### Not supported

Page assembly (merging/splitting documents), forms, signing, OCR, PDF/A,
version comparison, XFDF, Office export, print layouts, measurements and
two-page reading. Text with contextual or bidirectional shaping, multi-line
style changes, text owned by Form XObjects or marked content, and custom
justification are refused.

## Settings

| Setting | Default | What it does |
| --- | --- | --- |
| `dataFileViewer.previewFirstTableOnOpen` | `true` | Preview the first table as soon as a file opens. |
| `dataFileViewer.maxResultRows` | `50000` | Most rows a query result sends to the grid (the hard cap is 100,000). |
| `dataFileViewer.chartMaxPoints` | `200000` | Most points a chart draws; above this it refuses and reports the count. |
| `dataFileViewer.diffRowThreshold` | `50000` | Above this many rows, automatic backup diff highlighting waits for **Diff anyway**. |
| `dataFileViewer.sheetTables` | `grid` | Table detection inside worksheets: `grid` (blank rows and columns), `rows` (blank rows only) or `off`. |
| `dataFileViewer.nullText` | `#VALUE!`, `#REF!`, `#DIV/0!`, `#NAME?`, `#NUM!`, `#NULL!`, `#N/A`, `N/A`, `NA` | Cell texts read as "no value". |
| `dataFileViewer.numberLocale` | `auto` | Decimal convention for CSV files; `auto` samples the file and leaves ambiguous columns as text. |
| `dataFileViewer.liveRefreshIntervalMs` | `2000` | Default Live refresh interval when the file gives no hint. |
| `dataFileViewer.hotFilePatterns` | `{base}.sqlite`, `{base}_hot.sqlite` | File-name patterns for the hot half of a hot/cold pair. |
| `dataFileViewer.debugLiveRefresh` | `false` | Log Live refresh internals to an output channel. |
| `dataFileViewer.formulaEditing` | `false` | Enable inserting, editing and replacing PDF formulas. |

## Security and privacy

- All processing is local: files, query results and PDFs are never uploaded,
  and the package downloads no components at run time.
- Originals are never written by the PDF editor; data-file edits go through a
  verified copy that replaces the file only after re-reading it.
- Webview messages cannot grant themselves trust: confirmations for edits,
  validation rules and deletions are made by VS Code host dialogs.
- Worker temporary files live in private directories removed when the worker
  exits; an abrupt crash of VS Code or the OS can leave one behind. The worker
  limits are resource bounds, not an operating-system sandbox, and native
  parser memory can exceed the DuckDB memory limit.

## Local development

```sh
npm install
npm run build           # esbuild -> dist/
npm run watch           # rebuild on change
npm run typecheck       # tsc --noEmit
npm test                # unit tests (Node 22+)
npm run test:security   # SQL containment, message boundary, trust, edit integrity
npm run test:browser    # webview DOM in Chrome (Playwright)
npm run test:pdf-ui     # PDF formula and drawing layers in the browser
npm run test:host       # the packaged VSIX in an isolated VS Code host
npm run test:resources  # deadlines, archive bombs, large results (slow)
npm run test:fuzz -- --seed 12345 --runs 20000
npm run test:package    # check the newest VSIX against its file inventory
cargo test --manifest-path native/Cargo.toml --offline --locked --release --workspace
```

Tests use synthetic files, local listeners and throwaway profiles only.

## License

MIT. Third-party licences and notices for the bundled Rust crates, fonts and
math data are included in the package.
